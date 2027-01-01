// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Handing a verified package to the install lifecycle that already owns it.
//!
//! Neuron never copies its own files. Windows Setup installs through the setup program, which
//! signals the running tray's shutdown event, installs (including the protected Chroma broker)
//! and restarts it. A portable copy runs the release's own `neuron-update` script from inside the
//! verified archive, after this process has exited; a small detached wrapper waits for that exit,
//! runs the script with `-NoRelaunch`, records its exit code and relaunches whichever version is
//! then in place.

use super::manifest::Platform;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const WINDOWS_SCRIPT: &str = "skills/neuron-lazy-update/scripts/neuron-update.ps1";
pub const LINUX_SCRIPT: &str = "skills/neuron-lazy-update/scripts/neuron-update.sh";
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

/// A process to start detached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Whether Neuron quits by itself after starting it (the portable wrapper waits for that);
    /// Windows Setup instead signals the shutdown event when it is ready.
    pub self_quit: bool,
}

/// Paths a handoff is built from.
#[derive(Clone, Debug)]
pub struct Inputs<'a> {
    pub platform: Platform,
    /// The verified package on disk.
    pub package: &'a Path,
    /// Directory of the running executable.
    pub install_dir: &'a Path,
    /// Scratch directory for the extracted script, the sums file, the log and the outcome.
    pub work: &'a Path,
    pub package_sha256: &'a str,
    pub pid: u32,
    /// Start the app again once the portable script has finished.
    pub relaunch: bool,
}

pub fn outcome_path(work: &Path) -> PathBuf {
    work.join("outcome.txt")
}

pub fn log_path(work: &Path) -> PathBuf {
    work.join("apply.log")
}

fn lease_path(work: &Path) -> PathBuf {
    work.join("apply.lock")
}

fn ready_path(work: &Path) -> PathBuf {
    work.join("apply.ready")
}

fn cancelled_path(work: &Path) -> PathBuf {
    work.join("apply.cancelled")
}

pub const OUTCOME_PARTIAL_INSTALL: i32 = 10;

fn outcome(pending: &super::state::Pending) -> Option<i32> {
    std::fs::read_to_string(&pending.outcome).ok()?.trim().parse().ok()
}

/// An early launch leaves a live installer alone. Retire an idle attempt before startup can
/// consume its record, so a delayed wrapper cannot subsequently apply it.
pub fn settle_launch(pending: &super::state::Pending) -> std::io::Result<bool> {
    if !pending.leased || outcome(pending) == Some(0) {
        return Ok(true);
    }
    let work = Path::new(&pending.outcome).parent().ok_or_else(|| std::io::Error::other("missing handoff directory"))?;
    let _lease = match super::state::try_lock_file(&lease_path(work)) {
        Ok(lease) => lease,
        // Setup can record a partial install before it finishes copying or unwinding.
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(outcome(pending) == Some(0)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if outcome(pending).is_none() {
        std::fs::File::create(cancelled_path(work))?;
    }
    Ok(true)
}

/// The portable app quits only after the helper has acquired its lease.
pub fn wait_for_lease(child: &mut std::process::Child, pending: &super::state::Pending) -> bool {
    let Some(work) = Path::new(&pending.outcome).parent() else { return false };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        if ready_path(work).is_file() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// A shell wait for `pid` to exit that gives up after 120 s, as the Windows wrappers do: a hung
/// app must not hold an update or a rollback back forever. What runs next checks for itself
/// whether the app is still there.
pub(crate) fn sh_wait_for(pid: u32) -> String {
    format!("n=0; while kill -0 {pid} 2>/dev/null && [ $n -lt 600 ]; do sleep 0.2; n=$((n+1)); done;")
}

/// `p` as a PowerShell single-quoted literal. PowerShell ends such a string on any of the
/// typographic single quotes as well as `'`, so each is doubled: a folder named `Ada’s neuron`
/// stays one path, never path text read as code.
pub(crate) fn ps_literal(p: &Path) -> String {
    let mut out = String::from("'");
    for c in p.to_string_lossy().chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

fn windows_powershell() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe")
}

fn powershell_handoff(work: &Path, body: &str, self_quit: bool) -> Handoff {
    let acquire = format!(
        "$ErrorActionPreference='Stop'\n$lease=[IO.File]::Open({}, 'OpenOrCreate', 'ReadWrite', 'None')\nif ([IO.File]::Exists({})) {{ exit 1 }}\n[IO.File]::WriteAllText({}, '')\n",
        ps_literal(&lease_path(work)), ps_literal(&cancelled_path(work)), ps_literal(&ready_path(work)),
    );
    let utf16: Vec<u8> = acquire.encode_utf16().chain(body.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    Handoff {
        program: windows_powershell(),
        args: ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-EncodedCommand"]
            .into_iter().map(OsString::from).chain(std::iter::once(OsString::from(encoded))).collect(),
        self_quit,
    }
}

fn windows_restart(exe: &Path, dir: &Path) -> String {
    format!("$exe={}\n$alive=@(Get-Process -Name neuron-app -ErrorAction SilentlyContinue | Where-Object {{ try {{ $_.Path -ieq $exe }} catch {{ $false }} }})\nif ($alive.Count -eq 0) {{ Start-Process -FilePath $exe -WorkingDirectory {} }}", ps_literal(exe), ps_literal(dir))
}

/// Copy the update script out of the verified archive. The archive's hash is signed, so its
/// script is the release's own.
pub fn extract_script(platform: Platform, package: &Path, work: &Path) -> std::io::Result<PathBuf> {
    let (suffix, leaf) = match platform {
        Platform::WindowsPortable => (WINDOWS_SCRIPT, "neuron-update.ps1"),
        Platform::LinuxPortable => (LINUX_SCRIPT, "neuron-update.sh"),
        Platform::WindowsSetup => return Err(std::io::Error::other("setup carries no update script")),
    };
    let mut bytes = Vec::new();
    let mut found = 0;
    let mut take = |name: &str, reader: &mut dyn Read| -> std::io::Result<()> {
        let name = name.replace('\\', "/");
        if name.ends_with(suffix) && !name.split('/').any(|s| s == "..") {
            found += 1;
            bytes.clear();
            // one byte past the cap tells an oversized script from one exactly at it: a script cut
            // short must never run
            reader.take(MAX_SCRIPT_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_SCRIPT_BYTES {
                return Err(std::io::Error::other("the update script in the package is too large"));
            }
        }
        Ok(())
    };
    if platform == Platform::WindowsPortable {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(package)?).map_err(std::io::Error::other)?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(std::io::Error::other)?;
            let name = entry.name().map_err(std::io::Error::other)?.into_owned();
            take(&name, &mut entry)?;
        }
    } else {
        let gz = flate2::read::GzDecoder::new(std::fs::File::open(package)?);
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            take(&name, &mut entry)?;
        }
    }
    if found != 1 || bytes.is_empty() {
        return Err(std::io::Error::other("the package does not carry exactly one update script"));
    }
    std::fs::create_dir_all(work)?;
    let out = work.join(leaf);
    std::fs::write(&out, &bytes)?;
    Ok(out)
}

/// Build the handoff for `inputs`. For a portable copy this extracts the script and writes the
/// checksum file the script verifies the archive against.
pub fn plan(inputs: &Inputs<'_>) -> std::io::Result<Handoff> {
    std::fs::create_dir_all(inputs.work)?;
    let _ = std::fs::remove_file(outcome_path(inputs.work));
    match inputs.platform {
        Platform::WindowsSetup => {
            let log = log_path(inputs.work);
            let outcome = outcome_path(inputs.work);
            for p in [inputs.install_dir, log.as_path(), outcome.as_path()] {
                if p.to_string_lossy().chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0')) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Windows installer path contains forbidden quote or control character",
                    ));
                }
            }
            let args = PathBuf::from(format!("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"{}\" /LOG=\"{}\" /NEURONOUTCOME=\"{}\"",
                inputs.install_dir.display(), log.display(), outcome.display()));
            let restart = if inputs.relaunch {
                windows_restart(&inputs.install_dir.join("neuron-app.exe"), inputs.install_dir)
            } else { String::new() };
            let body = format!(
                "$code=1\ntry {{ $proc=Start-Process -FilePath {} -ArgumentList {} -PassThru; $proc.WaitForExit(); $code=$proc.ExitCode }} catch {{ }}\n$out={}\n$legacy=-not [IO.File]::Exists($out)\nif ($legacy) {{ [IO.File]::WriteAllText($out, [string]$code) }} elseif ($code -eq 0 -and [IO.File]::ReadAllText($out).Trim() -eq '10') {{ try {{ [IO.File]::WriteAllText($out, '0') }} catch {{ }} }}\n$lease.Dispose()\nif ($legacy -or $code -ne 0 -or [IO.File]::ReadAllText($out).Trim() -ne '0') {{ {restart} }}\nexit $code",
                ps_literal(inputs.package), ps_literal(&args), ps_literal(&outcome_path(inputs.work)),
            );
            Ok(powershell_handoff(inputs.work, &body, false))
        }
        Platform::WindowsPortable => {
            let script = extract_script(inputs.platform, inputs.package, inputs.work)?;
            let sums = write_sums(inputs)?;
            let exe = inputs.install_dir.join("neuron-app.exe");
            let body = [
                format!("try {{ Wait-Process -Id {} -Timeout 120 -ErrorAction SilentlyContinue }} catch {{ }}", inputs.pid),
                format!("if (Get-Process -Id {} -ErrorAction SilentlyContinue) {{ exit 1 }}", inputs.pid),
                "$ErrorActionPreference='Continue'".into(),
                "$code=1".into(),
                format!(
                    "try {{ & {} -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {} -Action apply -InstallDir {} -ZipPath {} -SumsPath {} -NoRelaunch *> {}; $code=$LASTEXITCODE }} catch {{ $code=1 }}",
                    ps_literal(&windows_powershell()),
                    ps_literal(&script),
                    ps_literal(inputs.install_dir),
                    ps_literal(inputs.package),
                    ps_literal(&sums),
                    ps_literal(&log_path(inputs.work)),
                ),
                format!("[IO.File]::WriteAllText({}, [string]$code)", ps_literal(&outcome_path(inputs.work))),
                "$lease.Dispose()".into(),
                if inputs.relaunch { windows_restart(&exe, inputs.install_dir) } else { String::new() },
            ]
            .join("\n");
            Ok(powershell_handoff(inputs.work, &body, true))
        }
        Platform::LinuxPortable => {
            let script = extract_script(inputs.platform, inputs.package, inputs.work)?;
            let sums = write_sums(inputs)?;
            let app = inputs.install_dir.join("neuron-app");
            let body = format!(
                "trap '' HUP; exec 9<> {lease}; flock -n 9 || exit 1; \
                 test ! -e {cancelled} && touch {ready} || exit 1; \
                 {wait} if kill -0 {pid} 2>/dev/null; then exit 1; fi; \
                 bash {script} --action apply --install-dir {dir} --archive {pkg} --sums {sums} > {log} 2>&1; \
                 echo $? > {out} || exit 1; exec 9>&-; \
                 if {relaunch} && ! pgrep -x neuron-app >/dev/null 2>&1; then cd {dir} && nohup {app} >/dev/null 2>&1 & fi",
                lease = sh_quote(&lease_path(inputs.work)),
                cancelled = sh_quote(&cancelled_path(inputs.work)),
                ready = sh_quote(&ready_path(inputs.work)),
                pid = inputs.pid,
                wait = sh_wait_for(inputs.pid),
                script = sh_quote(&script),
                dir = sh_quote(inputs.install_dir),
                pkg = sh_quote(inputs.package),
                sums = sh_quote(&sums),
                log = sh_quote(&log_path(inputs.work)),
                out = sh_quote(&outcome_path(inputs.work)),
                app = sh_quote(&app),
                relaunch = if inputs.relaunch { "true" } else { "false" },
            );
            Ok(Handoff { program: PathBuf::from("/bin/sh"), args: vec!["-c".into(), body.into()], self_quit: true })
        }
    }
}

fn write_sums(inputs: &Inputs<'_>) -> std::io::Result<PathBuf> {
    let name = inputs.package.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let sums = inputs.work.join("SHA256SUMS.txt");
    std::fs::write(&sums, format!("{}  {name}\n", inputs.package_sha256))?;
    Ok(sums)
}

/// Start `h` so it outlives this process.
/// A detached helper that waits for process `pid` to exit (at most 30 s) and then starts `exe`
/// from its folder: "restart" for a copy whose files were already replaced under it.
#[must_use]
pub fn relaunch_after(pid: u32, exe: &Path) -> Handoff {
    let dir = exe.parent().unwrap_or(Path::new("."));
    if cfg!(windows) {
        let body = format!(
            "try {{ Wait-Process -Id {pid} -Timeout 30 -ErrorAction SilentlyContinue }} catch {{ }}; Start-Process -FilePath {} -WorkingDirectory {}",
            ps_literal(exe),
            ps_literal(dir),
        );
        use base64::Engine as _;
        let utf16: Vec<u8> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        Handoff {
            program: windows_powershell(),
            args: ["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-EncodedCommand"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::once(OsString::from(encoded)))
                .collect(),
            self_quit: true,
        }
    } else {
        let body = format!(
            "trap '' HUP; n=0; while kill -0 {pid} 2>/dev/null && [ $n -lt 150 ]; do sleep 0.2; n=$((n+1)); done; cd {} && nohup {} >/dev/null 2>&1 &",
            sh_quote(dir),
            sh_quote(exe),
        );
        Handoff { program: PathBuf::from("/bin/sh"), args: vec!["-c".into(), body.into()], self_quit: true }
    }
}

pub fn spawn(h: &Handoff) -> std::io::Result<std::process::Child> {
    let mut cmd = std::process::Command::new(&h.program);
    // PowerShell 7 exports its own module path; Windows PowerShell inheriting it loads Core-only
    // modules and loses cmdlets the helper scripts use. Without it, each builds its own default.
    cmd.env_remove("PSModulePath");
    cmd.args(&h.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = cmd.spawn() {
            return Ok(child);
        }
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    cmd.spawn()
}

/// What a previous handoff came to, read at the next launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Landed {
    Updated(String),
    Failed { to: String, reason: String },
}

/// Compare the running version with a recorded handoff.
pub fn landed(pending: &super::state::Pending, running: &super::version::Version) -> Landed {
    let to = super::version::Version::parse(&pending.to);
    let code = outcome(pending);
    if to.as_ref() == Some(running) && code.is_none_or(|c| c == 0) {
        return Landed::Updated(pending.to.clone());
    }
    let work = Path::new(&pending.outcome).parent().map(Path::to_path_buf);
    let flag = work.as_deref().and_then(|w| std::fs::read(log_path(w)).ok()).and_then(|b| last_flag(&decode_log(&b)));
    let reason = match (flag, code) {
        (Some(f), _) => f,
        (None, Some(c)) if c != 0 => setup_exit_reason(c),
        (None, _) => "install did not take".into(),
    };
    Landed::Failed { to: pending.to.clone(), reason }
}

fn non_reparse_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    meta.is_file()
}

fn tree_matches(kept: &Path, install: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(kept) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        let dst = install.join(entry.file_name());
        if kind.is_dir() {
            if !tree_matches(&entry.path(), &dst) {
                return false;
            }
        } else if kind.is_file() {
            if !non_reparse_file(&dst) {
                return false;
            }
            let Ok(src_meta) = entry.metadata() else {
                return false;
            };
            let Ok(dst_meta) = std::fs::symlink_metadata(&dst) else {
                return false;
            };
            if src_meta.len() != dst_meta.len() {
                return false;
            }
            let Ok(src_hash) = super::client::sha256_file(&entry.path()) else {
                return false;
            };
            let Ok(dst_hash) = super::client::sha256_file(&dst) else {
                return false;
            };
            if src_hash != dst_hash {
                return false;
            }
        }
    }
    true
}

/// Whether `install_dir` still holds an untouched copy matching `pending`'s backed-up files.
pub fn kept_matches_install_dir(pending: &super::state::Pending, install_dir: &Path) -> bool {
    let Some(prob) = pending.next_probation.as_ref() else {
        return true;
    };
    let kept = Path::new(&prob.kept);
    if !kept.is_dir() || !tree_matches(kept, install_dir) {
        return false;
    }
    prob.introduced
        .keys()
        .all(|rel| matches!(std::fs::symlink_metadata(install_dir.join(rel)), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
}

/// True when a failed handoff may have left partial update files inside `install_dir`.
pub fn partial_install_failed(pending: &super::state::Pending, install_dir: &Path) -> bool {
    match outcome(pending) {
        Some(0) => return false,
        Some(OUTCOME_PARTIAL_INSTALL) => return true,
        _ => {}
    }
    if let Some(baseline) = &pending.apply_baseline {
        let current = if pending.baseline_whole_tree {
            super::guard::setup_baseline(install_dir)
        } else {
            super::guard::apply_baseline(install_dir, baseline.keys().cloned())
        };
        return !current.is_ok_and(|current| &current == baseline);
    }
    pending.next_probation.as_ref().is_some_and(|p| p.previous == pending.from)
        && !kept_matches_install_dir(pending, install_dir)
}

/// PowerShell's `*>` writes UTF-16; bash writes UTF-8.
fn decode_log(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// The last `FLAG: CODE - text` an update script printed, as `code` in a few words.
pub fn last_flag(log: &str) -> Option<String> {
    log.lines().rev().find_map(|l| l.trim().strip_prefix("FLAG: ")).and_then(|rest| rest.split_whitespace().next()).map(|code| code.to_ascii_lowercase().replace('_', " "))
}

/// Wait for `child` to exit, at most `limit`. Its exit code (`-1` when a signal ended it), or
/// `None` when it is still running. An overrunning setup is left alone: it may be waiting on the
/// person or partway through copying, and killing it there would leave a half-written install.
pub fn wait_within(child: &mut std::process::Child, limit: std::time::Duration) -> Option<i32> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) => {}
            Err(_) => return Some(-1),
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Inno Setup exit codes in a few words.
pub fn setup_exit_reason(code: i32) -> String {
    match code {
        0 => "installed".into(),
        2 | 5 => "setup cancelled".into(),
        7 | 8 => "setup stopped before install".into(),
        OUTCOME_PARTIAL_INSTALL => "setup stopped partway through install".into(),
        other => format!("setup failed ({other})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::state::Pending;

    fn shell(script: &str) -> std::process::Child {
        let (program, flag) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
        std::process::Command::new(program).args([flag, script]).spawn().unwrap()
    }

    #[test]
    fn a_setup_that_exits_reports_its_code() {
        let mut child = shell("exit 3");
        assert_eq!(wait_within(&mut child, std::time::Duration::from_secs(30)), Some(3));
    }

    #[test]
    fn a_setup_that_overruns_is_left_running() {
        let mut child = shell(if cfg!(windows) { "ping -n 30 127.0.0.1 >nul" } else { "sleep 30" });
        assert_eq!(wait_within(&mut child, std::time::Duration::from_millis(300)), None);
        assert!(child.try_wait().unwrap().is_none(), "still running");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_powershell_literal_doubles_every_kind_of_single_quote() {
        assert_eq!(ps_literal(Path::new(r"C:\it's")), r"'C:\it''s'");
        assert_eq!(ps_literal(Path::new("D:\\Ada\u{2019}s neuron")), "'D:\\Ada\u{2019}\u{2019}s neuron'");
        assert_eq!(ps_literal(Path::new("\u{2018}x\u{201A}\u{201B}")), "'\u{2018}\u{2018}x\u{201A}\u{201A}\u{201B}\u{201B}'");
    }
    use crate::update::version::Version;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("neuron-install-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn zip_with(path: &Path, entries: &[(&str, &[u8])]) {
        let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, body) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut w, body).unwrap();
        }
        w.finish().unwrap();
    }

    fn decoded_command(handoff: &Handoff) -> String {
        use base64::Engine as _;
        let encoded = handoff.args.last().unwrap().to_string_lossy();
        let raw = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()).unwrap();
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn setup_handoff_uses_the_silent_inno_flags_for_this_directory() {
        let work = scratch("setup");
        let dir = Path::new(r"C:\Users\Some One\AppData\Local\Programs\Neuron");
        let pkg = work.join("neuron-v0.1.8-windows-x86_64-setup.exe");
        let h = plan(&Inputs { platform: Platform::WindowsSetup, package: &pkg, install_dir: dir, work: &work, package_sha256: "", pid: 1, relaunch: false }).unwrap();
        let script = decoded_command(&h);
        assert!(script.contains(&ps_literal(&pkg)));
        assert!(script.contains("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART"));
        assert!(script.contains(&format!("/DIR=\"{}\"", dir.display())));
        assert!(script.contains(&format!("/NEURONOUTCOME=\"{}\"", outcome_path(&work).display())));
        assert!(script.find("apply.lock").unwrap() < script.find("Start-Process").unwrap());
        assert!(!h.self_quit, "setup signals the running tray itself");
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn portable_handoff_runs_the_archives_own_script_after_exit() {
        let work = scratch("portable");
        let pkg = work.join("neuron-v0.1.8-windows-x86_64.zip");
        zip_with(&pkg, &[
            ("neuron-v0.1.8-windows-x86_64/neuron-app.exe", b"MZ"),
            ("neuron-v0.1.8-windows-x86_64/skills/neuron-lazy-update/scripts/neuron-update.ps1", b"# the release script"),
        ]);
        let dir = work.join("it's installed");
        let h = plan(&Inputs { platform: Platform::WindowsPortable, package: &pkg, install_dir: &dir, work: &work.join("w"), package_sha256: &"d".repeat(64), pid: 4242, relaunch: true }).unwrap();
        assert!(h.self_quit);
        assert_eq!(std::fs::read(work.join("w").join("neuron-update.ps1")).unwrap(), b"# the release script");
        let sums = std::fs::read_to_string(work.join("w").join("SHA256SUMS.txt")).unwrap();
        assert_eq!(sums, format!("{}  neuron-v0.1.8-windows-x86_64.zip\n", "d".repeat(64)));
        let script = decoded_command(&h);
        assert!(script.contains("Wait-Process -Id 4242"));
        assert!(script.contains("-Action apply") && script.contains("-NoRelaunch") && script.contains("-SumsPath"));
        assert!(script.contains("it''s installed"), "paths are PowerShell literals");
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn an_archive_without_exactly_one_script_is_refused() {
        let work = scratch("noscript");
        let pkg = work.join("p.zip");
        zip_with(&pkg, &[("x/neuron-app.exe", b"MZ")]);
        assert!(extract_script(Platform::WindowsPortable, &pkg, &work).is_err());
        zip_with(&pkg, &[("a/skills/neuron-lazy-update/scripts/neuron-update.ps1", b"1"), ("b/skills/neuron-lazy-update/scripts/neuron-update.ps1", b"2")]);
        assert!(extract_script(Platform::WindowsPortable, &pkg, &work).is_err());
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn linux_handoff_extracts_from_the_tarball() {
        let work = scratch("linux");
        let pkg = work.join("neuron-v0.1.8-linux-x86_64.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(std::fs::File::create(&pkg).unwrap(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            let body = b"#!/bin/bash\necho apply\n";
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(body.len() as u64);
            hdr.set_mode(0o755);
            hdr.set_cksum();
            tar.append_data(&mut hdr, "neuron-v0.1.8-linux-x86_64/skills/neuron-lazy-update/scripts/neuron-update.sh", &body[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let dir = work.join("app");
        let h = plan(&Inputs { platform: Platform::LinuxPortable, package: &pkg, install_dir: &dir, work: &work.join("w"), package_sha256: &"e".repeat(64), pid: 77, relaunch: true }).unwrap();
        assert_eq!(h.program, PathBuf::from("/bin/sh"));
        let body = h.args[1].to_string_lossy();
        assert!(body.contains("kill -0 77") && body.contains("--action apply") && body.contains("--archive"));
        assert_eq!(std::fs::read(work.join("w").join("neuron-update.sh")).unwrap(), b"#!/bin/bash\necho apply\n");
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn the_next_launch_learns_whether_the_install_took() {
        let work = scratch("landed");
        let pending = Pending { from: "0.1.7".into(), to: "0.1.8".into(), started: 1, outcome: outcome_path(&work).to_string_lossy().into_owned(), ..Pending::default() };
        assert_eq!(landed(&pending, &Version::parse("0.1.8").unwrap()), Landed::Updated("0.1.8".into()));
        let old = Version::parse("0.1.7").unwrap();
        assert_eq!(landed(&pending, &old), Landed::Failed { to: "0.1.8".into(), reason: "install did not take".into() });
        std::fs::write(outcome_path(&work), "7").unwrap();
        assert_eq!(landed(&pending, &old), Landed::Failed { to: "0.1.8".into(), reason: "setup stopped before install".into() });
        std::fs::write(outcome_path(&work), "1").unwrap();
        let new = Version::parse("0.1.8").unwrap();
        assert_eq!(landed(&pending, &new), Landed::Failed { to: "0.1.8".into(), reason: "setup failed (1)".into() });
        let mut utf16 = vec![0xFF, 0xFE];
        for u in "install_dir: x\r\nFLAG: HASH_MISMATCH - the zip does not match\r\nRESULT: blocked\r\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(log_path(&work), utf16).unwrap();
        assert_eq!(landed(&pending, &old), Landed::Failed { to: "0.1.8".into(), reason: "hash mismatch".into() });
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn legacy_setup_baseline_detects_changed_and_new_files_before_the_app_changes() {
        let work = scratch("legacy-setup-baseline");
        let install = work.join("install");
        std::fs::create_dir(&install).unwrap();
        std::fs::write(install.join("neuron-app.exe"), "app").unwrap();
        let cli = install.join("neuron.exe");
        std::fs::write(&cli, "old cli").unwrap();
        let outcome = outcome_path(&work);
        std::fs::write(&outcome, "1").unwrap();
        let pending = Pending {
            outcome: outcome.to_string_lossy().into_owned(),
            baseline_whole_tree: true,
            apply_baseline: Some(super::super::guard::setup_baseline(&install).unwrap()),
            ..Pending::default()
        };
        assert!(!partial_install_failed(&pending, &install));
        std::fs::write(&cli, "new cli").unwrap();
        assert!(partial_install_failed(&pending, &install));
        std::fs::write(&cli, "old cli").unwrap();
        std::fs::write(install.join("added.dll"), "new dll").unwrap();
        assert!(partial_install_failed(&pending, &install));
        std::fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn a_launch_waits_for_a_live_installer_and_retires_an_unstarted_one() {
        let work = scratch("lease");
        let pending = Pending { outcome: outcome_path(&work).to_string_lossy().into_owned(), leased: true, ..Pending::default() };
        let lease = super::super::state::try_lock_file(&lease_path(&work)).unwrap();
        assert!(!settle_launch(&pending).unwrap());
        assert!(!cancelled_path(&work).exists());

        std::fs::write(outcome_path(&work), OUTCOME_PARTIAL_INSTALL.to_string()).unwrap();
        assert!(!settle_launch(&pending).unwrap());
        assert!(!cancelled_path(&work).exists());
        std::fs::write(outcome_path(&work), "0").unwrap();
        assert!(settle_launch(&pending).unwrap());
        assert!(!cancelled_path(&work).exists());
        drop(lease);

        std::fs::remove_file(outcome_path(&work)).unwrap();
        assert!(settle_launch(&pending).unwrap());
        assert!(cancelled_path(&work).is_file());
        std::fs::remove_dir_all(work).unwrap();
    }
}
