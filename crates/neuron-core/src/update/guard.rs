// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Never brick on update. Before a handoff the running version keeps a copy of its own program
//! files (never config). The new version is on probation until it has run [`HEALTHY_AFTER`] with
//! its window, tray and dispatch up; each launch that ends without a clean exit before then counts
//! against it, and after [`MAX_UNPROVEN_STARTS`] such launches the next one restores the kept copy,
//! records the version as skipped, and starts the previous version again.

use super::install::Handoff;
use super::manifest::{is_sha256, payload_path_ok, Platform};
use super::state::{dir, try_lock, Pending, Probation, RolledBack, State};
use super::version::Version;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const HEALTHY_AFTER: Duration = Duration::from_secs(60);
pub const MAX_UNPROVEN_STARTS: u32 = 2;

pub fn kept_dir(run_root: &Path, version: &str) -> PathBuf {
    dir(run_root).join("previous").join(version)
}

/// Relative paths of the files a release package ships, top-level folder stripped.
pub fn package_payload(platform: Platform, package: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut payload = BTreeMap::new();
    let mut add = |name: &str, entry: &mut dyn std::io::Read| -> std::io::Result<()> {
        if let Some((_, rel)) = name.split_once('/').filter(|(_, rel)| payload_path_ok(rel)) {
            let hash = super::client::sha256_reader(entry)?;
            if payload.insert(rel.to_string(), hash).is_some() {
                return Err(std::io::Error::other("duplicate package path"));
            }
        }
        Ok(())
    };
    match platform {
        Platform::WindowsPortable => {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(package)?).map_err(std::io::Error::other)?;
            for i in 0..zip.len() {
                let mut e = zip.by_index(i).map_err(std::io::Error::other)?;
                if e.is_file() {
                    let name = e.name().map_err(std::io::Error::other)?.replace('\\', "/");
                    add(&name, &mut e)?;
                }
            }
        }
        Platform::LinuxPortable => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(package)?));
            for e in tar.entries()? {
                let mut e = e?;
                if e.header().entry_type().is_file() {
                    let name = e.path()?.to_string_lossy().into_owned();
                    add(&name, &mut e)?;
                }
            }
        }
        Platform::WindowsSetup => return Err(std::io::Error::other("setup has no file list")),
    }
    Ok(payload)
}

fn regular_path(root: &Path, relative: &str) -> std::io::Result<Option<bool>> {
    let mut path = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
            Err(e) => return Err(e),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Ok(None);
            }
        }
        if parts.peek().is_none() {
            return Ok(meta.is_file().then_some(true));
        }
        if !meta.is_dir() {
            return Ok(None);
        }
    }
    Ok(None)
}

pub(super) fn introduced_files(install_dir: &Path, payload: &BTreeMap<String, String>, earlier: Option<&Probation>, windows: bool) -> std::io::Result<BTreeMap<String, String>> {
    let mut introduced = earlier.map_or_else(BTreeMap::new, |p| p.introduced.clone());
    for (path, hash) in payload {
        let previous = if windows {
            introduced.keys().find(|old| old.eq_ignore_ascii_case(path)).cloned()
        } else {
            introduced.contains_key(path).then(|| path.clone())
        };
        let previous_hash = previous.and_then(|p| introduced.remove(&p));
        match regular_path(install_dir, path)? {
            Some(false) => { introduced.insert(path.clone(), hash.clone()); }
            Some(true) if previous_hash.is_some_and(|old| {
                super::client::sha256_file(&install_dir.join(path)).is_ok_and(|current| current == old)
            }) => { introduced.insert(path.clone(), hash.clone()); }
            _ => {}
        }
    }
    Ok(introduced)
}

fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to).map(|_| ())
}

pub(super) fn apply_baseline(install_dir: &Path, paths: impl IntoIterator<Item = String>) -> std::io::Result<BTreeMap<String, Option<String>>> {
    paths.into_iter().map(|path| {
        if !payload_path_ok(&path) {
            return Err(std::io::Error::other("invalid update payload path"));
        }
        let digest = match regular_path(install_dir, &path)? {
            Some(true) => Some(super::client::sha256_file(&install_dir.join(&path))?),
            Some(false) => None,
            None => return Err(std::io::Error::other("an update payload path is not a regular file")),
        };
        Ok((path, digest))
    }).collect()
}

pub(super) fn setup_baseline(install_dir: &Path) -> std::io::Result<BTreeMap<String, Option<String>>> {
    let mut work = vec![install_dir.to_path_buf()];
    let mut files = BTreeMap::new();
    while let Some(dir) = work.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name() == ".neuron-update-backup" { continue; }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 { continue; }
            }
            if meta.is_dir() {
                work.push(path);
            } else if meta.is_file() {
                let relative = path.strip_prefix(install_dir).map_err(std::io::Error::other)?;
                let name = relative.to_str().ok_or_else(|| std::io::Error::other("invalid program filename"))?;
                files.insert(name.replace('\\', "/"), Some(super::client::sha256_file(&path)?));
            }
        }
    }
    Ok(files)
}

fn copy_tree(from: &Path, to: &Path, skip: &dyn Fn(&Path) -> bool) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        if skip(&path) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()), skip)?;
        } else if kind.is_file() {
            copy_file(&path, &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Copy the running version's program files to `dest`. A portable copy keeps exactly the paths
/// the incoming package will overwrite (its config sits beside them and is left alone); a Setup
/// install keeps its whole program directory, which holds no config. The copy is staged and
/// renamed into place, so a partial copy is never mistaken for a complete one.
pub fn keep_previous(platform: Platform, install_dir: &Path, package: &Path, dest: &Path) -> std::io::Result<()> {
    let payload = if platform == Platform::WindowsSetup { BTreeMap::new() } else { package_payload(platform, package)? };
    keep_payload(platform, install_dir, &payload, dest)
}

pub(super) fn keep_payload(platform: Platform, install_dir: &Path, payload: &BTreeMap<String, String>, dest: &Path) -> std::io::Result<()> {
    stage_backup(dest, |stage| {
        if platform == Platform::WindowsSetup {
            copy_tree(install_dir, stage, &|p| p.file_name().is_some_and(|n| n == ".neuron-update-backup"))
        } else {
            for rel in payload.keys() {
                if regular_path(install_dir, rel)? == Some(true) {
                    copy_file(&install_dir.join(rel), &stage.join(rel))?;
                }
            }
            Ok(())
        }
    })
}

pub(super) fn keep_chained(install_dir: &Path, kept: &Path, payload: &BTreeMap<String, String>, earlier: &Probation, windows: bool, dest: &Path) -> std::io::Result<()> {
    stage_backup(dest, |stage| {
        copy_tree(kept, stage, &|_| false)?;
        for rel in payload.keys() {
            if stage.join(rel).exists() || regular_path(install_dir, rel)? != Some(true) {
                continue;
            }
            let source = install_dir.join(rel);
            let original = earlier.introduced.iter().find(|(path, _)| {
                if windows { path.eq_ignore_ascii_case(rel) } else { *path == rel }
            }).map(|(_, hash)| hash);
            // An intervening user edit makes this a file we must preserve on rollback.
            if original.is_none_or(|hash| !super::client::sha256_file(&source).is_ok_and(|actual| actual == hash.as_str())) {
                copy_file(&source, &stage.join(rel))?;
            }
        }
        Ok(())
    })
}

fn stage_backup(dest: &Path, backup: impl FnOnce(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    let stage = dest.with_extension("staging");
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(dest);
    std::fs::create_dir_all(&stage)?;
    if let Err(e) = backup(&stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    std::fs::rename(&stage, dest)
}

/// What this launch should do about a pending probation.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Continue,
    /// This version is still proving itself.
    Probation,
    /// Exit now and let `Handoff` restore the previous version.
    RollBack(Handoff),
    /// Recovery is required, but the restore could not be prepared.
    Blocked(String),
}

/// Run at the very start of a launch, before any device is touched.
pub fn on_launch(run_root: &Path, current: &Version, install_dir: &Path, pid: u32, crash_log: &Path, relaunch: bool) -> Verdict {
    launch_check(run_root, current, install_dir, pid, crash_log, relaunch, true)
}

/// CLI launch guard: blocks while an installer is live and triggers rollback when the running
/// version has already exceeded its probation limit, without consuming a GUI probation start on
/// ordinary short-lived CLI commands.
pub fn on_cli_launch(run_root: &Path, current: &Version, install_dir: &Path, pid: u32, crash_log: &Path) -> Verdict {
    launch_check(run_root, current, install_dir, pid, crash_log, false, false)
}

fn launch_check(
    run_root: &Path,
    current: &Version,
    install_dir: &Path,
    pid: u32,
    crash_log: &Path,
    relaunch: bool,
    count_start: bool,
) -> Verdict {
    let initial = State::load(run_root);
    if initial.probation.is_none() && initial.pending.is_none() && initial.rolled_back.is_none() {
        return Verdict::Continue;
    }
    // The helper and every launch share the lock even before an attempt ID exists.
    let restore_dir = dir(run_root).join("restore");
    let _lock = match try_lock(run_root) {
        Ok(lock) => lock,
        Err(e) => return Verdict::Blocked(e.to_string()),
    };
    let mut st = State::load(run_root);
    if st.probation.as_ref().is_some_and(|p| !super::state::matches_directory(p.install_dir.as_deref(), install_dir)) {
        return Verdict::Continue;
    }
    if let Some(pending) = st.pending.as_ref() {
        if !pending.matches_install_dir(install_dir) {
            return Verdict::Continue;
        }
        match super::install::settle_launch(pending) {
            Ok(true) => {}
            Ok(false) => return Verdict::Blocked("an installer is still running".into()),
            Err(e) => return Verdict::Blocked(e.to_string()),
        }
    }
    let current_is = |v: &str| Version::parse(v).as_ref() == Some(current);
    let interrupted = st.probation.as_ref().and_then(|p| p.interrupted.as_deref()).is_some_and(current_is);
    // Older builds recorded a completed rollback before starting the helper.
    if let Some(rb) = st.rolled_back.as_ref().filter(|rb| super::state::matches_directory(rb.install_dir.as_deref(), install_dir)) {
        let legacy_outcome = super::install::outcome_path(&dir(run_root).join("restore"));
        if interrupted || current_is(&rb.from) || (current_is(&rb.to) && !rb.confirmed && !rb.kept.is_empty()
            && !std::fs::read_to_string(legacy_outcome).is_ok_and(|s| s.trim() == "0"))
        {
            if st.probation.is_none() {
                st.probation = Some(Probation {
                    version: rb.from.clone(), previous: rb.to.clone(), kept: rb.kept.clone(),
                    install_dir: rb.install_dir.clone(),
                    starts: MAX_UNPROVEN_STARTS + 1, ..Probation::default()
                });
            }
            st.rolled_back = None;
            if st.skip.as_ref() == st.probation.as_ref().map(|p| &p.version) {
                st.skip = None;
            }
        }
    }
    if st.probation.as_ref().is_none_or(|p| p.restore.is_none()) {
        if let Some(pending) = st.pending.as_ref().filter(|p| current_is(&p.from) || current_is(&p.to)) {
            if super::install::partial_install_failed(pending, install_dir) {
                let Some(mut p) = pending.next_probation.clone() else {
                    return Verdict::Blocked("the partial install has no rollback copy".into());
                };
                p.starts = MAX_UNPROVEN_STARTS + 1;
                p.interrupted = Some(pending.from.clone());
                st.probation = Some(p);
                st.pending = None;
            }
        }
    }
    let next = st.pending.as_ref().filter(|p| current_is(&p.to)).and_then(|p| p.next_probation.as_ref());
    let mut superseded_kept = None;
    if st.probation.as_ref().is_none_or(|p| !current_is(&p.version)) {
        if let Some(next) = next {
            superseded_kept = st.probation.replace(next.clone())
                .filter(|old| old.kept != next.kept && st.rolled_back.as_ref().is_none_or(|rb| rb.kept != old.kept))
                .map(|old| old.kept);
        }
    }
    let Some(mut p) = st.probation.take() else { return Verdict::Continue };
    let recovering = st.rolled_back.is_none()
        && p.starts > MAX_UNPROVEN_STARTS
        && (current_is(&p.version) || current_is(&p.previous) || p.interrupted.as_deref().is_some_and(current_is));
    if !current_is(&p.version) && !recovering {
        // Only the pre-update version launching cleanly can conclude that an update did not land.
        // An unrelated third version sharing the same run root must never discard rollback state.
        if count_start && current_is(&p.previous) && st.save(run_root).is_ok()
            && st.rolled_back.as_ref().is_none_or(|rb| rb.kept != p.kept)
        {
            let _ = std::fs::remove_dir_all(&p.kept);
        }
        return Verdict::Continue;
    }
    if !count_start && p.starts <= MAX_UNPROVEN_STARTS {
        return Verdict::Probation;
    }
    if !count_start && crate::livesync::app_on_root(run_root).is_some() {
        return Verdict::Blocked("the resident app still owns this installation".into());
    }
    p.starts = p.starts.saturating_add(1);
    if p.starts <= MAX_UNPROVEN_STARTS {
        st.probation = Some(p);
        return match st.save(run_root) {
            Ok(()) => {
                if let Some(kept) = superseded_kept {
                    let _ = std::fs::remove_dir_all(kept);
                }
                Verdict::Probation
            }
            Err(e) => Verdict::Blocked(e.to_string()),
        };
    }
    let attempt = *p.restore.get_or_insert_with(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
    });
    let work = restore_dir.join(attempt.to_string());
    st.probation = Some(p.clone());
    if let Err(e) = st.save(run_root) {
        return Verdict::Blocked(e.to_string());
    }
    let kept = PathBuf::from(&p.kept);
    let crash_copy = dir(run_root).join(format!("failed-{}-crash.log", p.version));
    let kept_log = crash_copy.is_file() || (current_is(&p.version) && std::fs::copy(crash_log, &crash_copy).is_ok());
    st.skip = Some(p.version.clone());
    st.rolled_back = Some(RolledBack {
        from: p.version.clone(),
        to: p.previous.clone(),
        crash_log: if kept_log { crash_copy.to_string_lossy().into_owned() } else { String::new() },
        kept: p.kept.clone(),
        confirmed: true,
        install_dir: p.install_dir.clone(),
    });
    st.pending = None;
    st.fresh_install = None;
    st.probation = None;
    match restore_plan(RestoreInputs {
        kept: &kept,
        install_dir,
        work: &work,
        pid,
        relaunch,
        completed: &st,
        state: &State::path(run_root),
        probation: &p,
    }) {
        Ok(handoff) => Verdict::RollBack(handoff),
        Err(e) => Verdict::Blocked(e.to_string()),
    }
}

fn handing_off(p: Option<&Pending>, current: &Version) -> bool {
    p.is_some_and(|p| Version::parse(&p.from).as_ref() == Some(current))
}

/// A launch that exits cleanly before proving itself does not count against it.
pub fn clean_exit(run_root: &Path, current: &Version) {
    let _ = State::edit(run_root, |st| -> std::io::Result<_> {
        if !handing_off(st.pending.as_ref(), current) {
            if let Some(p) = st.probation.as_mut().filter(|p| {
                p.starts <= MAX_UNPROVEN_STARTS && Version::parse(&p.version).as_ref() == Some(current)
                    && owns_current_executable(p.install_dir.as_deref())
            }) {
                p.starts = p.starts.saturating_sub(1);
            }
        }
        Ok(())
    });
}

fn owns_current_executable(install_dir: Option<&Path>) -> bool {
    install_dir.is_none_or(|expected| {
        std::env::current_exe().is_ok_and(|exe| {
            exe.parent().is_some_and(|parent| super::state::matches_directory(Some(expected), parent))
        })
    })
}

/// The running version has proved itself: end probation and delete the kept copy.
pub fn proved_healthy(run_root: &Path, current: &Version) -> bool {
    let Ok((Some(kept), _)) = State::edit(run_root, |st| -> std::io::Result<_> {
        let Some(p) = st.probation.as_ref() else { return Ok(None) };
        if p.starts > MAX_UNPROVEN_STARTS || handing_off(st.pending.as_ref(), current)
            || Version::parse(&p.version).as_ref() != Some(current) || !owns_current_executable(p.install_dir.as_deref())
        {
            return Ok(None);
        }
        Ok(st.probation.take().map(|p| PathBuf::from(p.kept)))
    }) else { return false };
    let _ = std::fs::remove_dir_all(kept);
    true
}

/// After a rollback has run: the line to show once, and the kept copy cleaned up.
pub fn take_rollback_notice(run_root: &Path, current: &Version) -> Option<RolledBack> {
    let (rb, _) = State::edit(run_root, |st| -> std::io::Result<_> {
        let matches = st.rolled_back.as_ref().is_some_and(|rb| {
            Version::parse(&rb.to).as_ref() == Some(current) && owns_current_executable(rb.install_dir.as_deref())
        });
        Ok(matches.then(|| st.rolled_back.take()).flatten())
    }).ok()?;
    let rb = rb?;
    let _ = std::fs::remove_dir_all(&rb.kept);
    Some(rb)
}

use super::install::ps_literal;

fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

struct RestoreInputs<'a> {
    kept: &'a Path,
    install_dir: &'a Path,
    work: &'a Path,
    pid: u32,
    relaunch: bool,
    completed: &'a State,
    state: &'a Path,
    probation: &'a Probation,
}

/// Restore the executable last so an interrupted copy leaves the guard available for a retry.
fn restore_plan(inputs: RestoreInputs<'_>) -> std::io::Result<Handoff> {
    let RestoreInputs { kept, install_dir, work, pid, relaunch, completed, state, probation } = inputs;
    let lock_path = work.parent().ok_or_else(|| std::io::Error::other("missing restore directory"))?.join("restore.lock");
    let app = if cfg!(windows) { "neuron-app.exe" } else { "neuron-app" };
    if kept.as_os_str().is_empty() || !kept.join(app).is_file() {
        return Err(std::io::Error::other("the previous executable is missing from the kept copy"));
    }
    std::fs::create_dir_all(work)?;
    let mut transition_state = completed.clone();
    transition_state.probation = Some(probation.clone());
    let transition = work.join("transition.json");
    crate::salvage::atomic_write(&transition, &serde_json::to_vec_pretty(&transition_state).map_err(std::io::Error::other)?)?;
    let commit = work.join("complete.json");
    crate::salvage::atomic_write(&commit, &serde_json::to_vec_pretty(completed).map_err(std::io::Error::other)?)?;
    let remove = work.join("introduced.txt");
    let files: String = probation.introduced.iter()
        .filter(|(path, sha)| payload_path_ok(path) && is_sha256(sha) && !kept.join(path).exists())
        .map(|(path, sha)| format!("{sha}\t{path}\n"))
        .collect();
    crate::salvage::atomic_write(&remove, files.as_bytes())?;
    let outcome = super::install::outcome_path(work);
    let exe = install_dir.join(app);
    if cfg!(windows) {
        let body = [
            "$ErrorActionPreference='Stop'".to_string(),
            format!("Wait-Process -Id {pid} -Timeout 120 -ErrorAction SilentlyContinue; if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 1 }}"),
            format!("$kept={}; $dir={}; $exe={}; $transition={}; $commit={}; $state={}; $out={}; $introduced={}", ps_literal(kept), ps_literal(install_dir), ps_literal(&exe), ps_literal(&transition), ps_literal(&commit), ps_literal(state), ps_literal(&outcome), ps_literal(&remove)),
            format!("try {{ $lock=[IO.File]::Open({}, 'OpenOrCreate', 'ReadWrite', 'None') }} catch {{ exit 1 }}", ps_literal(&lock_path)),
            r#"
try {
    if (-not [IO.File]::Exists($commit)) { exit 0 }
    if (-not ([IO.File]::Exists($out) -and [IO.File]::ReadAllText($out).Trim() -eq '0')) {
        $root=[IO.Path]::GetFullPath($kept).TrimEnd('\')
        $oldExe=Join-Path $root 'neuron-app.exe'
        Get-ChildItem -LiteralPath $root -Recurse -File -Force | ForEach-Object {
            if ($_.FullName -ine $oldExe) {
                $rel=$_.FullName.Substring($root.Length).TrimStart('\')
                $dest=Join-Path $dir $rel
                [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest)) | Out-Null
                # a helper (the CLI, a scanner) may hold a file for a moment
                for ($try = 0; ; $try++) {
                    try { [IO.File]::Copy($_.FullName, $dest, $true); break }
                    catch { if ($try -ge 20) { throw }; Start-Sleep -Milliseconds 250 }
                }
            }
        }
        foreach ($line in [IO.File]::ReadAllLines($introduced)) {
            $sha, $rel = $line.Split([char]9, 2)
            $dest = $dir
            foreach ($part in $rel.Split('/')) {
                $dest = Join-Path $dest $part
                $item = Get-Item -LiteralPath $dest -Force -ErrorAction SilentlyContinue
                if ($null -eq $item -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { break }
            }
            if ($item -is [IO.FileInfo] -and -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -and
                $dest -ieq (Join-Path $dir $rel.Replace('/', '\')) -and
                [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes($dest))).Replace('-', '') -ieq $sha) {
                [IO.File]::Delete($dest)
            }
        }
        $stage=Join-Path $dir ('.neuron-restore-' + [Guid]::NewGuid().ToString('N'))
        try {
            [IO.File]::Copy($oldExe, $stage)
            if ([IO.File]::Exists($state)) {
                [IO.File]::Replace($transition, $state, [NullString]::Value)
            } else {
                [IO.File]::Move($transition, $state)
            }
            if ([IO.File]::Exists($exe)) {
                [IO.File]::Replace($stage, $exe, [NullString]::Value)
            } else {
                [IO.File]::Move($stage, $exe)
            }
        } finally {
            if ([IO.File]::Exists($stage)) { [IO.File]::Delete($stage) }
        }
        [IO.File]::WriteAllText($out, '0')
    }
    if ([IO.File]::Exists($state)) {
        [IO.File]::Replace($commit, $state, [NullString]::Value)
    } else {
        [IO.File]::Move($commit, $state)
    }
} catch {
    if (-not ([IO.File]::Exists($out) -and [IO.File]::ReadAllText($out).Trim() -eq '0')) {
        [IO.File]::WriteAllText($out, '1')
    }
    exit 1
} finally {
    $lock.Dispose()
}"#.into(),
            if relaunch { "Start-Process -FilePath $exe -WorkingDirectory $dir".into() } else { String::new() },
        ]
        .join("\n");
        let utf16: Vec<u8> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        Ok(Handoff {
            program: root.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"),
            args: ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-EncodedCommand"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::once(OsString::from(encoded)))
                .collect(),
            self_quit: true,
        })
    } else {
        let body = format!(
            r#"trap '' HUP
{wait}
if kill -0 {pid} 2>/dev/null; then exit 1; fi
kept={kept}
dir={dir}
work={work}
out={out}
transition={transition}
commit={commit}
state={state}
introduced={introduced}
exec 9<> {lock}
flock -n 9 || exit 1
test -f "$commit" || exit 0
restore() {{
    (cd "$kept" && find . -type f ! -path ./neuron-app -print0) > "$work/files" || return 1
    while IFS= read -r -d '' rel; do
        dest="$dir/$rel"
        test ! -d "$dest" || return 1
        mkdir -p -- "$(dirname -- "$dest")" && cp -a --remove-destination -- "$kept/$rel" "$dest" || return 1
    done < "$work/files"
    while IFS=$'\t' read -r sha rel; do
        IFS=/ read -r -a parts <<< "$rel"
        dest="$dir"
        for part in "${{parts[@]}}"; do
            dest="$dest/$part"
            if [ -L "$dest" ] || [ ! -e "$dest" ]; then break; fi
        done
        if [ "$dest" = "$dir/$rel" ] && [ -f "$dest" ] && [ ! -L "$dest" ]; then
            actual=$(sha256sum < "$dest") || return 1
            if [ "${{actual%% *}}" = "$sha" ]; then rm -- "$dest" || return 1; fi
        fi
    done < "$introduced"
    stage=$(mktemp -- "$dir/.neuron-restore-XXXXXXXX") || return 1
    trap 'rm -f -- "$stage"' EXIT
    cp -p -- "$kept/neuron-app" "$stage" && mv -fT -- "$transition" "$state" && mv -fT -- "$stage" "$dir/neuron-app" || return 1
}}
if ! grep -qx 0 "$out" 2>/dev/null; then
    if ! restore; then echo 1 > "$out"; exit 1; fi
    echo 0 > "$out" || exit 1
fi
mv -fT -- "$commit" "$state" || exit 1
exec 9>&-
if {relaunch}; then cd "$dir" && nohup ./neuron-app >/dev/null 2>&1 & fi
"#,
            wait = super::install::sh_wait_for(pid),
            kept = sh_quote(kept),
            dir = sh_quote(install_dir),
            work = sh_quote(work),
            out = sh_quote(&outcome),
            transition = sh_quote(&transition),
            commit = sh_quote(&commit),
            state = sh_quote(state),
            introduced = sh_quote(&remove),
            lock = sh_quote(&lock_path),
            relaunch = if relaunch { "true" } else { "false" },
        );
        Ok(Handoff { program: PathBuf::from("/bin/bash"), args: vec!["-c".into(), body.into()], self_quit: true })
    }
}

/// While `current` is on probation with its kept copy still on disk: the proven version that copy
/// holds and where it is. An update installed now rolls back to that, not to `current`.
#[must_use]
pub fn probation_rollback_target(st: &State, current: &Version) -> Option<(Version, PathBuf)> {
    let p = st.probation.as_ref()?;
    if Version::parse(&p.version).as_ref() != Some(current) {
        return None;
    }
    let kept = PathBuf::from(&p.kept);
    Some((Version::parse(&p.previous)?, kept)).filter(|(_, k)| k.is_dir())
}

pub(super) fn probation(from: &Version, to: &Version, kept: &Path) -> Probation {
    Probation { version: to.to_string(), previous: from.to_string(), kept: kept.to_string_lossy().into_owned(), ..Probation::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process id no process holds, so a restore's wait for the old app ends at once. (pid 1
    /// never exits, and as root a wait for it never ended.)
    const GONE: u32 = 0x7fff_fffe;
    const APP: &str = if cfg!(windows) { "neuron-app.exe" } else { "neuron-app" };

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("neuron-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    /// An install dir running the "new" version, a kept copy of the old one, and config beside.
    fn installed(root: &Path) -> (PathBuf, PathBuf) {
        let install = root.join("app");
        std::fs::create_dir_all(install.join("docs")).unwrap();
        std::fs::write(install.join(APP), "new").unwrap();
        std::fs::write(install.join("docs").join("x.md"), "new docs").unwrap();
        std::fs::write(install.join("app.toml"), "config = 1").unwrap();
        let kept = kept_dir(root, "0.1.7");
        std::fs::create_dir_all(kept.join("docs")).unwrap();
        std::fs::write(kept.join(APP), "old").unwrap();
        std::fs::write(kept.join("docs").join("x.md"), "old docs").unwrap();
        (install, kept)
    }

    fn begin_probation(st: &mut State, from: &Version, to: &Version, kept: &Path) {
        st.probation = Some(probation(from, to, kept));
    }

    #[test]
    fn a_launch_cannot_mutate_probation_while_the_restore_helper_holds_the_lock() {
        let root = scratch("restore-lock");
        let (install, kept) = installed(&root);
        let current = v("0.1.8");
        let crash = root.join("neuron-crash.log");
        let mut state = State::default();
        begin_probation(&mut state, &v("0.1.7"), &current, &kept);
        state.save(&root).unwrap();

        let helper = try_lock(&root).unwrap();
        assert!(matches!(on_launch(&root, &current, &install, GONE, &crash, false), Verdict::Blocked(_)));
        assert_eq!(State::load(&root), state);
        drop(helper);

        assert_eq!(on_launch(&root, &current, &install, GONE, &crash, false), Verdict::Probation);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_launch_cannot_consume_the_backup_while_an_install_helper_is_active() {
        let root = scratch("live-install");
        let (install, kept) = installed(&root);
        let work = dir(&root).join("handoff").join("attempt");
        std::fs::create_dir_all(&work).unwrap();
        let (old, new) = (v("0.1.7"), v("0.1.8"));
        let pending = Pending {
            from: old.to_string(), to: new.to_string(), leased: true,
            outcome: super::super::install::outcome_path(&work).to_string_lossy().into_owned(),
            next_probation: Some(probation(&old, &new, &kept)), ..Pending::default()
        };
        let state = State { pending: Some(pending), ..State::default() };
        state.save(&root).unwrap();
        let lease = super::super::state::try_lock_file(&work.join("apply.lock")).unwrap();
        assert!(matches!(on_launch(&root, &old, &install, GONE, &root.join("crash.log"), false), Verdict::Blocked(_)));
        assert_eq!(State::load(&root), state);
        assert!(kept.is_dir());
        std::fs::write(super::super::install::outcome_path(&work), "0").unwrap();
        assert_eq!(on_launch(&root, &new, &install, GONE, &root.join("crash.log"), false), Verdict::Probation);
        assert_eq!(State::load(&root).probation.unwrap().kept, kept.to_string_lossy().into_owned());
        drop(lease);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn setup_keeps_program_files_even_when_the_new_manifest_lists_its_payload() {
        let root = scratch("setup-inventory");
        let (install, _) = installed(&root);
        std::fs::write(install.join("portable.flag"), "previous marker").unwrap();
        std::fs::write(install.join("unins000.dat"), "previous uninstall record").unwrap();
        let payload = BTreeMap::from([(APP.into(), "a".repeat(64))]);
        let dest = root.join("backup");
        keep_payload(Platform::WindowsSetup, &install, &payload, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("portable.flag")).unwrap(), "previous marker");
        assert_eq!(std::fs::read_to_string(dest.join("unins000.dat")).unwrap(), "previous uninstall record");
        assert_eq!(std::fs::read_to_string(dest.join("docs/x.md")).unwrap(), "new docs");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_version_that_never_proves_itself_rolls_back_and_is_skipped() {
        let root = scratch("rollback");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        begin_probation(&mut st, &v("0.1.7"), &v("0.1.8"), &kept);
        st.save(&root).unwrap();
        let crash = root.join("neuron-crash.log");
        std::fs::write(&crash, "[panic] boom").unwrap();
        let new = v("0.1.8");
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Probation, "first start");
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Probation, "phoenix restart");
        let Verdict::RollBack(handoff) = on_launch(&root, &new, &install, GONE, &crash, false) else { panic!("third start rolls back") };
        assert!(handoff.self_quit);
        let st = State::load(&root);
        assert!(st.skip.is_none() && st.rolled_back.is_none());
        let attempt = st.probation.unwrap().restore.unwrap();

        let mut child = crate::update::install::spawn(&handoff).unwrap();
        assert!(child.wait().unwrap().success());
        let work = dir(&root).join("restore").join(attempt.to_string());
        assert_eq!(std::fs::read_to_string(crate::update::install::outcome_path(&work)).unwrap().trim(), "0");
        assert_eq!(std::fs::read_to_string(install.join(APP)).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(install.join("docs").join("x.md")).unwrap(), "old docs");
        assert_eq!(std::fs::read_to_string(install.join("app.toml")).unwrap(), "config = 1", "config is never touched");

        let old = v("0.1.7");
        let st = State::load(&root);
        assert_eq!(st.skip.as_deref(), Some("0.1.8"));
        assert!(st.probation.is_none());
        assert!(!crate::update::policy::offer_unskipped(&new, &old, st.skip.as_deref()));
        assert!(crate::update::policy::offer_unskipped(&v("0.1.9"), &old, st.skip.as_deref()));
        assert_eq!(on_launch(&root, &old, &install, GONE, &crash, false), Verdict::Continue);
        let notice = take_rollback_notice(&root, &old).unwrap();
        assert_eq!(notice.from, "0.1.8");
        assert_eq!(std::fs::read_to_string(&notice.crash_log).unwrap(), "[panic] boom");
        assert!(!kept.exists(), "the kept copy goes once the restore is confirmed");
        assert!(take_rollback_notice(&root, &old).is_none(), "said once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_removes_only_unchanged_payload_files_absent_before_install() {
        let root = scratch("introduced-payload");
        let (install, kept) = installed(&root);
        let (old, new) = (v("0.1.7"), v("0.1.8"));
        let hash = super::super::client::sha256_bytes(b"payload");
        let payload = BTreeMap::from([
            ("docs/added.md".into(), hash.clone()),
            ("docs/edited.md".into(), hash.clone()),
            ("docs/existing.md".into(), hash.clone()),
        ]);
        std::fs::write(install.join("docs/existing.md"), "payload").unwrap();
        let mut p = probation(&old, &new, &kept);
        p.starts = MAX_UNPROVEN_STARTS;
        p.introduced = introduced_files(&install, &payload, None, cfg!(windows)).unwrap();
        std::fs::write(install.join("docs/added.md"), "payload").unwrap();
        std::fs::write(install.join("docs/edited.md"), "edited by user").unwrap();
        std::fs::write(install.join("docs/extra.md"), "untracked").unwrap();
        State { probation: Some(p), ..State::default() }.save(&root).unwrap();

        let Verdict::RollBack(handoff) = on_launch(&root, &new, &install, GONE, &root.join("crash.log"), false) else { panic!("expected a restore") };
        assert!(crate::update::install::spawn(&handoff).unwrap().wait().unwrap().success());
        assert!(!install.join("docs/added.md").exists());
        assert_eq!(std::fs::read_to_string(install.join("docs/edited.md")).unwrap(), "edited by user");
        assert_eq!(std::fs::read_to_string(install.join("docs/existing.md")).unwrap(), "payload");
        assert_eq!(std::fs::read_to_string(install.join("docs/extra.md")).unwrap(), "untracked");
        assert_eq!(std::fs::read_to_string(install.join("app.toml")).unwrap(), "config = 1");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_restore_that_never_started_is_planned_again_next_launch() {
        let root = scratch("unstarted");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        begin_probation(&mut st, &v("0.1.7"), &v("0.1.8"), &kept);
        st.save(&root).unwrap();
        let new = v("0.1.8");
        let crash = root.join("none.log");
        on_launch(&root, &new, &install, GONE, &crash, false);
        on_launch(&root, &new, &install, GONE, &crash, false);
        assert!(matches!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::RollBack(_)));
        let st = State::load(&root);
        assert!(st.rolled_back.is_none() && st.skip.is_none());
        assert!(kept.is_dir(), "the kept copy stays for the retry");
        assert!(matches!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::RollBack(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_copy_keeps_the_executable_and_retries_the_whole_restore() {
        let root = scratch("failed-copy");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        let bad = v("0.1.8");
        let old = v("0.1.7");
        let mut p = probation(&old, &bad, &kept);
        p.starts = MAX_UNPROVEN_STARTS;
        st.probation = Some(p);
        st.save(&root).unwrap();
        let conflict = install.join("docs").join("x.md");
        std::fs::remove_file(&conflict).unwrap();
        std::fs::create_dir(&conflict).unwrap();
        let crash = root.join("crash.log");
        let Verdict::RollBack(first) = on_launch(&root, &bad, &install, GONE, &crash, true) else { panic!("expected a restore") };
        assert!(!crate::update::install::spawn(&first).unwrap().wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(install.join(APP)).unwrap(), "new");
        let st = State::load(&root);
        assert!(st.rolled_back.is_none() && st.skip.is_none());
        assert!(st.probation.as_ref().unwrap().starts > MAX_UNPROVEN_STARTS);
        clean_exit(&root, &bad);
        assert!(!proved_healthy(&root, &bad));
        assert_eq!(State::load(&root), st);
        assert!(kept.is_dir());

        std::fs::remove_dir(&conflict).unwrap();
        std::fs::remove_file(install.join(APP)).unwrap();
        let Verdict::RollBack(second) = on_launch(&root, &bad, &install, GONE, &crash, false) else { panic!("expected a retry") };
        assert!(crate::update::install::spawn(&second).unwrap().wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&conflict).unwrap(), "old docs");
        assert_eq!(std::fs::read_to_string(install.join(APP)).unwrap(), "old");
        assert_eq!(State::load(&root).skip.as_deref(), Some("0.1.8"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_kept_executable_blocks_the_failed_version() {
        let root = scratch("missing-exe");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        let bad = v("0.1.8");
        let mut p = probation(&v("0.1.7"), &bad, &kept);
        p.starts = MAX_UNPROVEN_STARTS;
        st.probation = Some(p);
        st.save(&root).unwrap();
        std::fs::remove_file(kept.join(APP)).unwrap();
        assert!(matches!(on_launch(&root, &bad, &install, GONE, &root.join("crash.log"), true), Verdict::Blocked(_)));
        let st = State::load(&root);
        assert!(st.probation.is_some() && st.skip.is_none() && st.rolled_back.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn chained_backup_preserves_an_edit_to_a_file_added_by_an_earlier_update() {
        let root = scratch("chained-edit");
        let (install, kept) = installed(&root);
        let mut earlier = probation(&v("0.1.7"), &v("0.1.8"), &kept);
        let hash = super::super::client::sha256_bytes(b"earlier payload");
        for (name, contents) in [("edited", "user edit"), ("unchanged", "earlier payload")] {
            earlier.introduced.insert(name.into(), hash.clone());
            std::fs::write(install.join(name), contents).unwrap();
        }
        let next_hash = super::super::client::sha256_bytes(b"next payload");
        let payload = BTreeMap::from([
            ("edited".into(), next_hash.clone()),
            ("unchanged".into(), next_hash),
        ]);
        let next = root.join("next-keep");
        keep_chained(&install, &kept, &payload, &earlier, cfg!(windows), &next).unwrap();
        assert_eq!(std::fs::read_to_string(next.join("edited")).unwrap(), "user edit");
        assert!(!next.join("unchanged").exists());
        let introduced = introduced_files(&install, &payload, Some(&earlier), cfg!(windows)).unwrap();
        assert!(!introduced.contains_key("edited"));
        assert_eq!(introduced.get("unchanged"), payload.get("unchanged"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_failed_chained_install_keeps_the_running_versions_probation() {
        let root = scratch("chained-unlanded");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        let (a, b, c) = (v("0.1.7"), v("0.1.8"), v("0.1.9"));
        let mut original = probation(&a, &b, &kept);
        original.starts = 1;
        st.probation = Some(original.clone());
        st.pending = Some(Pending {
            from: b.to_string(), to: c.to_string(), next_probation: Some(probation(&a, &c, &kept)), ..Pending::default()
        });
        st.save(&root).unwrap();
        assert!(!proved_healthy(&root, &b), "the in-flight install still needs the kept copy");
        let crash = root.join("crash.log");
        assert_eq!(on_launch(&root, &b, &install, GONE, &crash, false), Verdict::Probation);
        original.starts += 1;
        assert_eq!(State::load(&root).probation, Some(original));
        assert!(kept.is_dir());
        assert_eq!(on_launch(&root, &c, &install, GONE, &crash, false), Verdict::Probation);
        let landed = State::load(&root).probation.unwrap();
        assert_eq!((landed.version, landed.previous, landed.starts), (c.to_string(), a.to_string(), 1));
        assert_eq!(Path::new(&landed.kept), kept);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_healthy_version_commits_and_drops_the_kept_copy() {
        let root = scratch("healthy");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        begin_probation(&mut st, &v("0.1.7"), &v("0.1.8"), &kept);
        st.save(&root).unwrap();
        let new = v("0.1.8");
        let crash = root.join("none.log");
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Probation);
        clean_exit(&root, &new);
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Probation);
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Probation, "a clean exit did not count");
        assert!(proved_healthy(&root, &new));
        assert!(!kept.exists());
        assert!(State::load(&root).probation.is_none());
        assert_eq!(on_launch(&root, &new, &install, GONE, &crash, false), Verdict::Continue);
        assert_eq!(std::fs::read_to_string(install.join(APP)).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_update_during_probation_rolls_back_to_the_proven_version() {
        let root = scratch("chained");
        let (_install, kept) = installed(&root);
        let mut st = State::default();
        begin_probation(&mut st, &v("0.1.7"), &v("0.1.8"), &kept);
        assert_eq!(probation_rollback_target(&st, &v("0.1.8")), Some((v("0.1.7"), kept.clone())));
        assert_eq!(probation_rollback_target(&st, &v("0.1.7")), None, "not the version on probation");
        let _ = std::fs::remove_dir_all(&kept);
        assert_eq!(probation_rollback_target(&st, &v("0.1.8")), None, "no kept copy left to fall back on");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_install_that_did_not_land_ends_probation_quietly() {
        let root = scratch("unlanded");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        begin_probation(&mut st, &v("0.1.7"), &v("0.1.8"), &kept);
        st.save(&root).unwrap();
        assert_eq!(on_launch(&root, &v("0.1.7"), &install, GONE, &root.join("x"), false), Verdict::Continue);
        assert!(!kept.exists());
        assert!(State::load(&root).probation.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_portable_copy_keeps_only_what_the_package_replaces() {
        let root = scratch("keep");
        let install = root.join("app");
        std::fs::create_dir_all(install.join("skills")).unwrap();
        std::fs::write(install.join("neuron-app.exe"), "old").unwrap();
        std::fs::write(install.join("skills").join("s.md"), "old s").unwrap();
        std::fs::write(install.join("app.toml"), "config").unwrap();
        let pkg = root.join("p.zip");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&pkg).unwrap());
            for name in ["neuron-v0.1.8-windows-x86_64/neuron-app.exe", "neuron-v0.1.8-windows-x86_64/skills/s.md", "neuron-v0.1.8-windows-x86_64/new.txt"] {
                w.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                std::io::Write::write_all(&mut w, b"x").unwrap();
            }
            w.finish().unwrap();
        }
        let dest = kept_dir(&root, "0.1.7");
        keep_previous(Platform::WindowsPortable, &install, &pkg, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("neuron-app.exe")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(dest.join("skills").join("s.md")).unwrap(), "old s");
        assert!(!dest.join("app.toml").exists(), "config is not part of the kept copy");
        assert!(!dest.join("new.txt").exists());
        let setup_dest = kept_dir(&root, "setup");
        keep_previous(Platform::WindowsSetup, &install, &pkg, &setup_dest).unwrap();
        assert!(setup_dest.join("app.toml").exists(), "a Setup directory is kept whole");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn transition_state_settles_on_both_failed_and_restored_versions() {
        let root = scratch("transition");
        let (install, kept) = installed(&root);
        let (old, bad) = (v("0.1.7"), v("0.1.8"));
        let hash = super::super::client::sha256_bytes(b"payload");
        let mut p = probation(&old, &bad, &kept);
        p.starts = MAX_UNPROVEN_STARTS;
        p.introduced.insert("docs/added.md".into(), hash);
        std::fs::write(install.join("docs/added.md"), "payload").unwrap();
        State { probation: Some(p), ..State::default() }.save(&root).unwrap();

        let crash = root.join("crash.log");
        assert!(matches!(on_launch(&root, &bad, &install, GONE, &crash, false), Verdict::RollBack(_)));
        let attempt = State::load(&root).probation.unwrap().restore.unwrap();
        let transition = std::fs::read(dir(&root).join("restore").join(attempt.to_string()).join("transition.json")).unwrap();
        std::fs::write(State::path(&root), &transition).unwrap();

        // Interrupted before the executable swap: the failed version retries with its introduced list intact.
        let Verdict::RollBack(retry) = on_launch(&root, &bad, &install, GONE, &crash, false) else {
            panic!("failed version must retry from transition state");
        };
        assert_eq!(State::load(&root).probation.unwrap().introduced.len(), 1);
        assert!(crate::update::install::spawn(&retry).unwrap().wait().unwrap().success());
        assert!(!install.join("docs/added.md").exists());

        // Interrupted after the executable swap: the restored version preserves the notice and skip record.
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(State::path(&root), &transition).unwrap();
        assert_eq!(on_launch(&root, &old, &install, GONE, &crash, false), Verdict::Continue);
        let settled = State::load(&root);
        assert!(settled.probation.is_none());
        assert_eq!(settled.skip.as_deref(), Some("0.1.8"));
        assert!(kept.is_dir());
        assert_eq!(take_rollback_notice(&root, &old).unwrap().from, "0.1.8");
        assert!(!kept.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn another_version_on_shared_run_root_preserves_probation_and_kept_copy() {
        let root = scratch("shared-other-version");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        let mut p = probation(&v("0.1.7"), &v("0.1.8"), &kept);
        p.starts = MAX_UNPROVEN_STARTS;
        st.probation = Some(p.clone());
        st.save(&root).unwrap();

        let crash = root.join("crash.log");
        assert_eq!(on_launch(&root, &v("0.2.0"), &install, GONE, &crash, false), Verdict::Continue);
        assert_eq!(State::load(&root).probation, Some(p), "unrelated version must not clear probation");
        assert!(kept.is_dir(), "unrelated version must not delete the kept backup");
        assert!(matches!(on_launch(&root, &v("0.1.8"), &install, GONE, &crash, false), Verdict::RollBack(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_launch_guard_triggers_rollback_when_over_limit_without_consuming_normal_probation() {
        let root = scratch("cli-guard");
        let (install, kept) = installed(&root);
        let mut st = State::default();
        let mut p = probation(&v("0.1.7"), &v("0.1.8"), &kept);
        p.starts = 1;
        st.probation = Some(p.clone());
        st.save(&root).unwrap();

        let crash = root.join("crash.log");
        assert_eq!(on_cli_launch(&root, &v("0.1.8"), &install, GONE, &crash), Verdict::Probation);
        assert_eq!(State::load(&root).probation.unwrap().starts, 1, "short CLI runs do not burn GUI probation starts");

        p.starts = MAX_UNPROVEN_STARTS;
        State { probation: Some(p.clone()), ..State::default() }.save(&root).unwrap();
        assert_eq!(on_cli_launch(&root, &v("0.1.8"), &install, GONE, &crash), Verdict::Probation);
        assert_eq!(State::load(&root).probation.unwrap().starts, MAX_UNPROVEN_STARTS);

        p.starts += 1;
        State { probation: Some(p), ..State::default() }.save(&root).unwrap();
        let stamp = root.join("app.pid");
        std::fs::write(&stamp, std::process::id().to_string()).unwrap();
        assert!(matches!(on_cli_launch(&root, &v("0.1.8"), &install, GONE, &crash), Verdict::Blocked(_)));
        std::fs::remove_file(stamp).unwrap();
        let Verdict::RollBack(handoff) = on_cli_launch(&root, &v("0.1.8"), &install, GONE, &crash) else {
            panic!("over-limit probation must trigger rollback from CLI launch");
        };
        assert!(handoff.self_quit);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_version_in_another_directory_leaves_a_handoff_intact() {
        let root = scratch("other-install");
        let (install, kept) = installed(&root);
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        let (old, target) = (v("0.1.7"), v("0.1.8"));
        let state = State {
            pending: Some(Pending {
                from: old.to_string(), to: target.to_string(),
                install_dir: Some(std::fs::canonicalize(&install).unwrap()),
                next_probation: Some(probation(&old, &target, &kept)),
                ..Pending::default()
            }),
            ..State::default()
        };
        state.save(&root).unwrap();
        assert_eq!(on_launch(&root, &target, &other, GONE, &root.join("crash.log"), false), Verdict::Continue);
        assert_eq!(State::load(&root), state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn chained_failure_compares_with_the_running_install_and_retries_from_it() {
        let root = scratch("chained-partial");
        let (install, kept) = installed(&root);
        let (proven, running, offered) = (v("0.1.7"), v("0.1.8"), v("0.1.9"));
        let old = probation(&proven, &running, &kept);
        let outcome = root.join("apply.outcome");
        std::fs::write(&outcome, "1").unwrap();
        let pending = Pending {
            from: running.to_string(), to: offered.to_string(),
            outcome: outcome.to_string_lossy().into_owned(),
            next_probation: Some(probation(&proven, &offered, &kept)),
            apply_baseline: Some(apply_baseline(&install, [APP.into(), "docs/x.md".into()]).unwrap()),
            ..Pending::default()
        };
        State { probation: Some(old), pending: Some(pending), ..State::default() }.save(&root).unwrap();
        let crash = root.join("crash.log");
        assert_eq!(on_launch(&root, &running, &install, GONE, &crash, false), Verdict::Probation);
        assert_eq!(State::load(&root).probation.unwrap().version, running.to_string());
        std::fs::write(install.join("docs/x.md"), "incoming payload").unwrap();
        assert!(matches!(on_launch(&root, &running, &install, GONE, &crash, false), Verdict::RollBack(_)));
        let Verdict::RollBack(retry) = on_launch(&root, &running, &install, GONE, &crash, false) else {
            panic!("the interrupted source version can retry recovery");
        };
        assert!(crate::update::install::spawn(&retry).unwrap().wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(install.join("docs/x.md")).unwrap(), "old docs");
        assert_eq!(State::load(&root).skip.as_deref(), Some("0.1.9"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn partial_failed_install_restores_from_kept_on_launch() {
        let root = scratch("partial-install");
        let (install, kept) = installed(&root);
        let work = root.join("handoff");
        std::fs::create_dir_all(&work).unwrap();
        let outcome = super::super::install::outcome_path(&work);
        std::fs::write(&outcome, super::super::install::OUTCOME_PARTIAL_INSTALL.to_string()).unwrap();

        let pending = Pending {
            from: "0.1.7".into(),
            to: "0.1.8".into(),
            started: 0,
            outcome: outcome.to_string_lossy().into_owned(),
            leased: false,
            next_probation: Some(probation(&v("0.1.7"), &v("0.1.8"), &kept)),
            ..Pending::default()
        };
        State { pending: Some(pending), ..State::default() }.save(&root).unwrap();

        let crash = root.join("crash.log");
        let Verdict::RollBack(handoff) = on_launch(&root, &v("0.1.7"), &install, GONE, &crash, false) else {
            panic!("partial install must restore the kept copy instead of discarding it");
        };
        assert!(crate::update::install::spawn(&handoff).unwrap().wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(install.join(APP)).unwrap(), "old");
        let _ = std::fs::remove_dir_all(&root);
    }
}
