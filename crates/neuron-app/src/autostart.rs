// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Start-with-Windows uses a least-privilege scheduled task. The app executable and RAW macros
//! are user-writable, so its `RunLevel` must never be HighestAvailable. The old task name is
//! recognized only long enough to migrate it without losing the user's autostart choice.

#[cfg(windows)]
const TASK: &str = "Neuron";
#[cfg(windows)]
const LEGACY_TASK: &str = "Neuron (elevated tray)";
#[cfg(windows)]
const LEGACY_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const LEGACY_VALUE: &str = "Neuron";

/// Register the current executable without a writable intermediate task XML file. An elevated
/// app reading task XML from the user's temp directory would itself create a code-execution race.
#[cfg(windows)]
fn register_task() -> Result<(), String> {
    const SCRIPT: &str = r"
$ErrorActionPreference = 'Stop'
$user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute $env:NEURON_TASK_EXE -Argument '--tray' -WorkingDirectory $env:NEURON_TASK_DIR
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$trigger.Delay = 'PT15S'
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -MultipleInstances IgnoreNew -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName 'Neuron' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
";
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("exe has no parent directory")?;
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("NEURON_TASK_EXE", &exe)
        .env("NEURON_TASK_DIR", dir)
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[cfg(windows)]
fn delete_named_task(name: &str) -> Result<(), String> {
    const SCRIPT: &str = r"
$ErrorActionPreference = 'Stop'
try {
    Get-ScheduledTask -TaskName $env:NEURON_TASK_NAME -ErrorAction Stop | Out-Null
} catch {
    if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { exit 0 }
    throw
}
Unregister-ScheduledTask -TaskName $env:NEURON_TASK_NAME -Confirm:$false
";
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("NEURON_TASK_NAME", name)
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[cfg(windows)]
fn delete_all_tasks() -> Result<(), String> {
    delete_named_task(TASK)?;
    delete_named_task(LEGACY_TASK)
}

/// Move the historical task to the current name while preserving whether autostart was enabled.
/// An old HighestAvailable instance performs this while it still has the rights to delete itself;
/// a Limited legacy task can migrate without elevation.
#[cfg(windows)]
pub fn migrate_legacy_task() {
    let Some(xml) = query_task_xml_named(LEGACY_TASK) else { return };
    let result = if task_xml_is_enabled(&xml) { register_task() } else { Ok(()) }
        .and_then(|()| delete_named_task(LEGACY_TASK));
    match result {
        Ok(()) => eprintln!("neuron: migrated the legacy autostart task"),
        Err(err) => eprintln!("neuron: could not migrate the legacy autostart task: {err}"),
    }
}

/// Remove the RETIRED HKCU Run-key launcher if it still exists. Beside the task it is a duplicate
/// startup. Ours to delete: the
/// value name is our own. `None` = nothing to reap; `Some(deleted)` reports the DELETE's truth,
/// not the attempt's — a surviving key is the exact failure mode this module exists to
/// eliminate, so it must read as failure everywhere up the chain.
#[cfg(windows)]
pub fn reap_legacy_run_key() -> Option<bool> {
    let present = std::process::Command::new("reg")
        .args(["query", LEGACY_RUN_KEY, "/v", LEGACY_VALUE])
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .is_ok_and(|o| o.status.success());
    if !present {
        return None;
    }
    let deleted = std::process::Command::new("reg")
        .args(["delete", LEGACY_RUN_KEY, "/v", LEGACY_VALUE, "/f"])
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .is_ok_and(|o| o.status.success());
    if deleted {
        eprintln!("neuron: removed the retired unelevated Run-key launcher (the task owns startup)");
    } else {
        eprintln!(
            "neuron: FAILED to remove the retired Run-key launcher — startup will \
             double-launch (unelevated) until HKCU\\...\\Run value 'Neuron' is deleted"
        );
    }
    Some(deleted)
}

/// Migrate a legacy Run-key install while preserving autostart intent: register the limited task,
/// then remove the key. If task registration fails, the key stays.
#[cfg(windows)]
pub fn migrate_legacy_run_key() {
    let present = std::process::Command::new("reg")
        .args(["query", LEGACY_RUN_KEY, "/v", LEGACY_VALUE])
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .is_ok_and(|o| o.status.success());
    if !present {
        return;
    }
    // The task counts as already-holding-the-intent only when its logon trigger is live AND
    // it targets THIS binary — a trigger on a stale/debug target would let the migration
    // delete the working fallback while boots launch the wrong exe. Anything less: re-register
    // (idempotent, also self-heals the stale target) and reap only on success.
    let healthy = query_task_xml()
        .zip(std::env::current_exe().ok())
        .and_then(|(xml, exe)| Some((xml, exe, current_user_sid()?)))
        .is_some_and(|(xml, exe, sid)| {
            task_is_healthy(&xml, &exe.to_string_lossy(), &sid)
        });
    if healthy || register_task().is_ok() {
        // reap prints its own failure detail; only a confirmed delete is a completed migration.
        if reap_legacy_run_key() == Some(true) {
            eprintln!("neuron: migrated autostart from the Run key to a limited task");
        }
    } else {
        eprintln!(
            "neuron: legacy Run-key autostart found but the limited task could not be \
             registered — keeping the key so autostart survives"
        );
    }
}

/// Enable or disable autostart. Manual mode deletes the task so it cannot remain an elevation
/// vehicle; boot mode registers the current executable with least privilege.
#[cfg(windows)]
pub fn set(enabled: bool) -> String {
    let result = if enabled {
        register_task().and_then(|()| delete_named_task(LEGACY_TASK))
    } else {
        delete_all_tasks()
    };
    match result {
        Ok(()) => {
            // reap only AFTER the task holds the user's intent — deleting the legacy launcher
            // on a FAILED registration would erase their autostart instead of migrating it.
            let mut msg: String = if enabled {
                "start-with-Windows enabled (limited task)".into()
            } else {
                "start-with-Windows off (task removed)".into()
            };
            if reap_legacy_run_key() == Some(false) {
                msg.push_str(
                    " — WARNING: the old Run-key launcher survived and will double-launch \
                     unelevated; delete HKCU\\...\\Run value 'Neuron' by hand",
                );
            }
            msg
        }
        Err(err) if err.to_lowercase().contains("denied") => {
            "task change denied; remove the old Neuron task with administrator permission, then retry"
                .into()
        }
        Err(err) => format!("failed to update the startup task: {err}"),
    }
}

/// The registered task's XML, decoded. schtasks emits UTF-16 on some hosts and codepage
/// bytes on others; decode both ways and take whichever parsed.
#[cfg(windows)]
fn query_task_xml_named(name: &str) -> Option<String> {
    let o = std::process::Command::new("schtasks")
        .args(["/query", "/tn", name, "/xml"])
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .ok()?;
    if !o.status.success() {
        return None;
    }
    let as_utf8 = String::from_utf8_lossy(&o.stdout).to_string();
    Some(if as_utf8.contains("<Task") {
        as_utf8
    } else {
        let wide: Vec<u16> = o
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&wide)
    })
}

#[cfg(windows)]
fn query_task_xml() -> Option<String> {
    query_task_xml_named(TASK)
}

pub(crate) fn current_user_sid() -> Option<String> {
    const SCRIPT: &str = "[Security.Principal.WindowsIdentity]::GetCurrent().User.Value";
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .output() // subprocess-exempt: the Windows arm — powershell/reg/schtasks are audited by a Windows run, not by this sweep
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|sid| !sid.is_empty())
}

fn task_is_healthy(xml: &str, expected_command: &str, current_sid: &str) -> bool {
    task_xml_is_enabled(xml)
        && !task_xml_is_elevated(xml)
        && task_xml_command(xml)
            .is_some_and(|command| command.eq_ignore_ascii_case(expected_command))
        && task_principal_is_current_interactive(xml, current_sid)
}

fn task_xml_is_enabled(xml: &str) -> bool {
    xml.contains("<LogonTrigger>") && !xml.contains("<Enabled>false</Enabled>")
}

fn task_xml_is_elevated(xml: &str) -> bool {
    xml.contains("<RunLevel>HighestAvailable</RunLevel>")
}

fn task_xml_command(xml: &str) -> Option<String> {
    let cmd = xml_element(xml, "Command")?
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&"); // last — the others may decode INTO an ampersand
    Some(cmd.trim().to_string())
}

fn task_principal_is_current_interactive(xml: &str, current_sid: &str) -> bool {
    let Some(principal) = xml_block(xml, "Principal") else {
        return false;
    };
    xml_element(principal, "LogonType").is_some_and(|kind| kind.trim() == "InteractiveToken")
        && xml_element(principal, "UserId")
            .is_some_and(|user| user.trim().eq_ignore_ascii_case(current_sid))
}

fn xml_element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn xml_block<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("<{name}");
    let start = xml.match_indices(&prefix).find_map(|(i, _)| {
        let after = xml.as_bytes().get(i + prefix.len()).copied()?;
        (after.is_ascii_whitespace() || after == b'>').then_some(i)
    })?;
    let body_start = xml[start..].find('>')? + start + 1;
    let close = format!("</{name}>");
    let body_end = xml[body_start..].find(&close)? + body_start;
    Some(&xml[body_start..body_end])
}

/// Whether autostart is on: the task exists AND it carries the logon trigger. Parsed from the
/// task XML (locale-stable — `/fo list` prints localized field names).
#[cfg(windows)]
pub fn is_enabled() -> bool {
    [TASK, LEGACY_TASK].iter().any(|name| {
        query_task_xml_named(name).is_some_and(|xml| task_xml_is_enabled(&xml))
    })
}

/// Enable or disable autostart on Linux: a freedesktop autostart entry in the user's
/// `~/.config/autostart` (honored by GNOME, KDE, XFCE and every other desktop that follows the
/// spec). The Exec is the running binary's real path plus `--tray`, so a source-build launch
/// registers the source-build binary and a packaged one registers the packaged one — the same
/// "register what you are" rule the Windows task uses.
/// How long a `systemctl --user` call may take. A user manager that has stopped answering is a broken
/// session, not a slow one, and the answer is only ever a yes/no about a launch entry.
#[cfg(target_os = "linux")]
const SYSTEMCTL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

#[cfg(target_os = "linux")]
pub fn set(enabled: bool) -> String {
    set_mechanism(enabled, neuron::desktop::Session::detect())
}

/// The autostart mechanism this session honours. XDG autostart where a session manager exists; a
/// systemd user unit where none does — see [`neuron::desktop::Session::honors_xdg_autostart`].
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// `~/.config/autostart/neuron.desktop`, read by GNOME, KDE, XFCE, MATE, Cinnamon, Budgie,
    /// LXQt and every X11 session manager.
    DesktopFile,
    /// `~/.config/systemd/user/neuron-autostart.service`, wanted by `graphical-session.target` —
    /// the one start-at-login hook a wlroots compositor or a tiling WM honours.
    SystemdUserUnit,
}

#[cfg(target_os = "linux")]
impl Mechanism {
    /// The mechanism this session reads. The question is the session's own: a desktop with a session
    /// manager reads the freedesktop entry, and a compositor with none reads nothing — so an unknown
    /// session gets the systemd unit, because a file nobody reads is a feature that does not work.
    #[must_use]
    pub fn for_session(session: neuron::desktop::Session) -> Self {
        if session.honors_xdg_autostart() {
            Self::DesktopFile
        } else {
            Self::SystemdUserUnit
        }
    }

    /// What the interface says after a write, naming the mechanism so "autostart: on" is never a
    /// claim the user has to take on faith.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::DesktopFile => "starts with your desktop session",
            Self::SystemdUserUnit => "starts with your session (systemd user unit)",
        }
    }
}

#[cfg(target_os = "linux")]
pub fn set_mechanism(enabled: bool, session: neuron::desktop::Session) -> String {
    let mechanism = Mechanism::for_session(session);
    let Some(exe) = std::env::current_exe().ok() else {
        return "autostart: cannot resolve the running binary".into();
    };
    set_with(mechanism, enabled, &exe)
}

/// Write or remove the autostart registration for an explicit mechanism and binary. Split from the
/// session-facing entry point so tests drive a scratch directory, and so the two mechanisms can be
/// tested on a machine that honours only one of them.
#[cfg(target_os = "linux")]
pub fn set_with(mechanism: Mechanism, enabled: bool, exe: &std::path::Path) -> String {
    // Clear the OTHER registration first, whatever happens next. Two live registrations mean two
    // copies of a tray app on two desktops, each with its own dispatchers and its own claim on the
    // device — and the mechanism is a preference about which file to KEEP, not about which files are
    // allowed to exist.
    let other = match mechanism {
        Mechanism::DesktopFile => Mechanism::SystemdUserUnit,
        Mechanism::SystemdUserUnit => Mechanism::DesktopFile,
    };
    forget(other);
    match mechanism {
        Mechanism::DesktopFile => {
            let Some(dir) = desktop_path().parent().map(std::path::Path::to_path_buf) else {
                return "autostart: no config directory".into();
            };
            set_in(&dir, enabled, Some(exe))
        }
        Mechanism::SystemdUserUnit => set_unit(enabled, exe),
    }
}

/// Remove one mechanism's registration without touching the other, and say nothing about failures: it
/// is cleanup before a write, and a registration that was never there is the normal case.
#[cfg(target_os = "linux")]
fn forget(mechanism: Mechanism) {
    match mechanism {
        Mechanism::DesktopFile => {
            let _ = std::fs::remove_file(desktop_path());
        }
        Mechanism::SystemdUserUnit => {
            let _ = std::fs::remove_file(unit_path());
            // Bounded: a hung systemd user manager must not hang the app's UI thread, which is where this
            // is called from. `disable` first, then reload, so systemd's own database stops naming a unit
            // whose file is already gone.
            let _ = neuron::ipc::run(
                "systemctl",
                &[
                    "--user".to_string(),
                    "disable".to_string(),
                    unit_path().display().to_string(),
                ],
                SYSTEMCTL_TIMEOUT,
            );
            let _ = neuron::ipc::run(
                "systemctl",
                &["--user".to_string(), "daemon-reload".to_string()],
                SYSTEMCTL_TIMEOUT,
            );
        }
    }
}

/// Write or remove the systemd user unit. `systemctl --user enable --now` does the enabling, so the
/// enabled state is the systemd database's own — read back with `is-enabled`, never inferred from
/// the file existing (a unit can be disabled but present, or masked).
#[cfg(target_os = "linux")]
fn set_unit(enabled: bool, exe: &std::path::Path) -> String {
    let unit_dir = unit_path().parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    if unit_dir.as_os_str().is_empty() {
        return "autostart: no systemd user configuration directory".into();
    }
    if enabled {
        if let Err(err) = std::fs::create_dir_all(&unit_dir) {
            return format!("autostart: cannot create {} ({err})", unit_dir.display());
        }
        let body = unit_file(exe);
        if let Err(err) = neuron::salvage::atomic_write(&unit_path(), body.as_bytes()) {
            return format!("autostart: could not write {} ({err})", unit_path().display());
        }
    } else if let Err(err) = std::fs::remove_file(unit_path()) {
        if err.kind() != std::io::ErrorKind::NotFound {
            return format!("autostart: could not remove {} ({err})", unit_path().display());
        }
    }
    // Enable/disable either way, so a switch of mechanism never leaves a stale registration
    // starting a second copy of the app.
    let verb = if enabled { "enable" } else { "disable" };
    let unit = unit_path().display().to_string();
    // Bounded, for the same reason: this runs while the app is starting, and a systemd user manager
    // that has stopped answering is a broken session rather than a slow one.
    let enabling = neuron::ipc::run(
        "systemctl",
        &["--user".to_string(), verb.to_string(), unit.clone()],
        SYSTEMCTL_TIMEOUT,
    );
    let _ = neuron::ipc::run(
        "systemctl",
        &["--user".to_string(), "daemon-reload".to_string()],
        SYSTEMCTL_TIMEOUT,
    );
    match enabling {
        // The verb's own answer is the evidence, and a unit systemd accepted is a unit that starts.
        Ok(_) => format!("autostart: on ({})", Mechanism::SystemdUserUnit.label()),
        Err(why) => {
            if enabled {
                format!("autostart: wrote the unit but systemctl refused ({why})")
            } else {
                format!("autostart: off (systemctl said: {why})")
            }
        }
    }
}

/// The command line BOTH mechanisms launch: the tray, never the main window.
///
/// One function for both formats, because they agree: a desktop entry's `Exec=` and a systemd unit's
/// `ExecStart=` both split on whitespace unless the whole binary is quoted, so a path with a space is
/// quoted the same way in each. The flag lives here too — the systemd arm shipped without it, which
/// meant the full window popped open at every login on exactly the desktops that read the unit.
#[cfg(target_os = "linux")]
fn tray_command(exe: &std::path::Path) -> String {
    let exe = exe.display().to_string();
    let exe = if exe.contains(' ') { format!("\"{exe}\"") } else { exe };
    format!("{exe} --tray")
}

/// The unit itself. `graphical-session.target` is the freedesktop activation point every
/// systemd-integrated desktop pulls in when a graphical session starts — so the tray starts with
/// the session, not at boot into a headless user manager with no display.
///
/// `After=graphical-session-pre.target` and no `WantedBy=default.target`: the unit must never be
/// pulled into a session-less login, where a tray app has nothing to draw on and would exit into a
/// restart loop. `RemainAfterExit=yes` marks the start as done, so a `daemon-reload` does not run it
/// again — the process it started is the tray itself, and nothing re-launches it.
#[cfg(target_os = "linux")]
const UNIT_NAME: &str = "neuron-autostart.service";

#[cfg(target_os = "linux")]
fn unit_file(exe: &std::path::Path) -> String {
    format!(
        "[Unit]\n\
         Description=Neuron (tray resident)\n\
         Documentation=https://github.com/woflolabs/neuron\n\
         PartOf=graphical-session.target\n\
         After=graphical-session-pre.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        tray_command(exe)
    )
}

#[cfg(target_os = "linux")]
fn unit_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| std::path::PathBuf::from(".config"));
    base.join("systemd/user").join(UNIT_NAME)
}

/// The write/remove itself, over a caller-chosen config directory: the entry points supply the real
/// one, and tests supply a scratch directory instead of touching the user's autostart.
#[cfg(target_os = "linux")]
fn set_in(config_dir: &std::path::Path, enabled: bool, exe: Option<&std::path::Path>) -> String {
    let dir = config_dir.join("autostart");
    let path = dir.join("neuron.desktop");
    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => "autostart: off".into(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "autostart: already off".into(),
            Err(err) => format!("autostart: could not remove {} ({err})", path.display()),
        };
    }
    let Some(exe) = exe else {
        return "autostart: cannot resolve the running binary".into();
    };
    if let Err(err) = std::fs::create_dir_all(&dir) {
        return format!("autostart: cannot create {} ({err})", dir.display());
    }
    let display = exe.display();
    // %u is deliberately absent: the entry runs once per user session. `Exec` is the SAME command
    // line the systemd arm launches, from the same builder, quoting included.
    let body = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Neuron\n\
         Comment=Anti-Synapse device control (tray resident)\n\
         Exec={}\n\
         TryExec={display}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n\
         X-GNOME-Autostart-Delay=3\n",
        tray_command(exe)
    );
    match neuron::salvage::atomic_write(&path, body.as_bytes()) {
        Ok(()) => format!("autostart: on ({})", Mechanism::DesktopFile.label()),
        Err(err) => format!("autostart: could not write {} ({err})", path.display()),
    }
}

#[cfg(target_os = "linux")]
fn desktop_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| std::path::PathBuf::from(".config"));
    base.join("autostart").join("neuron.desktop")
}

/// Whether the autostart entry exists. The desktop spec has no "disabled but present" state a
/// plain enable check could honor (`Hidden=true`/`X-GNOME-Autostart-enabled=false` are respected
/// by the session but not by other tools), so [set] writes or removes the file and this reads it.
#[cfg(target_os = "linux")]
pub fn is_enabled() -> bool {
    match Mechanism::for_session(neuron::desktop::Session::detect()) {
        Mechanism::DesktopFile => desktop_path().exists(),
        // The unit's own database entry is the truth: a present file can be disabled, and a masked
        // unit can be absent and still refuse to start.
        Mechanism::SystemdUserUnit => unit_enabled(),
    }
}

/// `systemctl --user is-enabled`, read as three states folded into a bool: `enabled` is on, and
/// anything else (disabled, static, masked, no systemd at all) is off. A missing `systemctl` is
/// off, not an error — the alternative is a UI that cannot be opened on a box without systemd.
#[cfg(target_os = "linux")]
fn unit_enabled() -> bool {
    // Bounded: this is re-derived from the UI on every settings visit, and an unbounded `systemctl` here
    // is a settings page that never opens. `is-enabled` exits non-zero for anything that is not `enabled`
    // — disabled, static, masked, no systemd at all — which is exactly the "off" this folds them into.
    neuron::ipc::run(
        "systemctl",
        &[
            "--user".to_string(),
            "is-enabled".to_string(),
            unit_path().display().to_string(),
        ],
        SYSTEMCTL_TIMEOUT,
    )
    .is_ok()
}

/// No Linux equivalent of the Windows Run key — nothing to reap.
#[cfg(target_os = "linux")]
pub fn reap_legacy_run_key() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn set(_enabled: bool) -> String {
    "autostart: unsupported on this platform".into()
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn is_enabled() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn reap_legacy_run_key() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-100-200-300-1001";
    const HEALTHY_TASK: &str = r#"<Task>
  <Principals><Principal id="Author"><UserId>S-1-5-21-100-200-300-1001</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings><Enabled>true</Enabled></Settings>
  <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>
  <Actions><Exec><Command>C:\Neuron\neuron-app.exe</Command></Exec></Actions>
</Task>"#;

    /// The unit file is checked, not exercised: it runs once per login, which is exactly when a
    /// mistake is invisible. These assertions are the regression net for "it silently didn't start".
    #[cfg(target_os = "linux")]
    #[test]
    fn the_systemd_unit_starts_with_the_graphical_session_and_nothing_else() {
        let unit = unit_file(std::path::Path::new("/opt/Neuron/neuron-app"));
        assert!(unit.contains("WantedBy=graphical-session.target"), "{unit}");
        assert!(unit.contains("PartOf=graphical-session.target"), "{unit}");
        // Never wanted by the default target: a session-less login would start a tray app with no
        // display, and `Restart=on-failure` would turn that into a loop.
        assert!(!unit.contains("WantedBy=default.target"), "{unit}");
        assert!(!unit.contains("graphical-session.target.wants"), "{unit}");
        // No shell, no interpolation: a path with a space or a quote is not a syntax error.
        assert!(unit.contains("ExecStart=/opt/Neuron/neuron-app"), "{unit}");
        assert!(!unit.contains("sh -c"), "{unit}");
        // RemainAfterExit so the unit is not re-run on every `systemctl --user daemon-reload`.
        assert!(unit.contains("RemainAfterExit=yes"), "{unit}");
    }

    /// A binary path with a space is the case a naive unit gets wrong; systemd splits ExecStart on
    /// whitespace unless the whole path is quoted.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_with_a_space_is_quoted() {
        let unit = unit_file(std::path::Path::new("/home/a b/My Apps/neuron-app"));
        assert!(
            unit.contains("ExecStart=\"/home/a b/My Apps/neuron-app\" --tray"),
            "{unit}"
        );
    }

    /// Autostart launches the TRAY on every mechanism. The systemd arm shipped `ExecStart=<exe>` with
    /// no flag, so on sway and Hyprland — the desktops that exist because they read the unit instead
    /// of the desktop file — the full window popped open at every login.
    #[cfg(target_os = "linux")]
    #[test]
    fn every_autostart_mechanism_launches_the_tray() {
        let exe = std::path::Path::new("/opt/neuron/neuron-app");
        assert_eq!(tray_command(exe), "/opt/neuron/neuron-app --tray");
        let unit = unit_file(exe);
        assert!(unit.contains("ExecStart=/opt/neuron/neuron-app --tray"), "{unit}");
        // And the desktop-file arm uses the same builder, so the two cannot drift again.
        let scratch = std::env::temp_dir().join("neuron-autostart-command-test");
        let _ = std::fs::create_dir_all(&scratch);
        let written = set_in(&scratch, true, Some(exe));
        assert!(written.starts_with("autostart: on"), "{written}");
        let body = std::fs::read_to_string(scratch.join("autostart/neuron.desktop")).expect("entry");
        assert!(body.contains(&format!("Exec={}\n", tray_command(exe))), "{body}");
        assert!(body.contains(&tray_command(exe)), "the same command both arms use");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// The quoting is per PATH, not per line: a space in the binary needs quotes in both formats,
    /// and the flags stay outside them. One builder, so the two cannot drift.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_quoted_path_keeps_its_flags_outside() {
        assert_eq!(tray_command(std::path::Path::new("/opt/neuron/neuron-app")), "/opt/neuron/neuron-app --tray");
        assert_eq!(
            tray_command(std::path::Path::new("/home/a b/neuron-app")),
            "\"/home/a b/neuron-app\" --tray"
        );
    }

    /// The mechanism is the session's, and both arms are reachable from one code path so a
    /// wlroots user is not left with a desktop file nobody reads.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_mechanism_is_chosen_by_the_session() {
        use neuron::desktop::Session;
        assert_eq!(Mechanism::for_session(Session::Gnome), Mechanism::DesktopFile);
        assert_eq!(Mechanism::for_session(Session::Kde), Mechanism::DesktopFile);
        assert_eq!(Mechanism::for_session(Session::X11), Mechanism::DesktopFile);
        assert_eq!(Mechanism::for_session(Session::Wlroots), Mechanism::SystemdUserUnit);
        assert_eq!(Mechanism::for_session(Session::Hyprland), Mechanism::SystemdUserUnit);
        // Every desktop that ships a session manager takes the desktop file, INCLUDING an unknown one:
        // the session manager is the thing that decides, and a user on a session nobody here can name is
        // more likely to have one than not. The old answer here sent every unnamed Wayland session to the
        // systemd unit, which is a unit that session manager may ignore entirely.
        assert_eq!(Mechanism::for_session(Session::Unknown), Mechanism::DesktopFile);
        assert_eq!(Mechanism::for_session(Session::Cosmic), Mechanism::DesktopFile);
        assert_eq!(Mechanism::for_session(Session::Xfce), Mechanism::DesktopFile);
        // The label is what the user reads back; it must name the mechanism, not just say "on".
        assert!(Mechanism::SystemdUserUnit.label().contains("systemd"));
        assert!(Mechanism::DesktopFile.label().contains("desktop session"));
    }

    #[test]
    fn migration_accepts_current_users_interactive_limited_task() {
        assert!(task_is_healthy(
            HEALTHY_TASK,
            r"C:\Neuron\neuron-app.exe",
            SID
        ));
    }

    #[test]
    fn migration_rejects_wrong_user_and_noninteractive_principals() {
        let wrong_user = HEALTHY_TASK.replace(SID, "S-1-5-21-999-999-999-1002");
        assert!(!task_is_healthy(
            &wrong_user,
            r"C:\Neuron\neuron-app.exe",
            SID
        ));

        let noninteractive = HEALTHY_TASK.replace("InteractiveToken", "S4U");
        assert!(!task_is_healthy(
            &noninteractive,
            r"C:\Neuron\neuron-app.exe",
            SID
        ));
    }

    #[test]
    fn migration_still_rejects_disabled_elevated_or_stale_tasks() {
        assert!(!task_is_healthy(
            &HEALTHY_TASK.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>"),
            r"C:\Neuron\neuron-app.exe",
            SID
        ));
        assert!(!task_is_healthy(
            &HEALTHY_TASK.replace("LeastPrivilege", "HighestAvailable"),
            r"C:\Neuron\neuron-app.exe",
            SID
        ));
        assert!(!task_is_healthy(
            HEALTHY_TASK,
            r"C:\Other\neuron-app.exe",
            SID
        ));
    }

    /// Scratch config directory for the Linux entry tests. Never the real one: these call the same
    /// `set_in` the product calls, and a test that rewrote the user's autostart would be a test
    /// that arms something.
    #[cfg(target_os = "linux")]
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("neuron-autostart-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch config dir");
        dir
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_entry_is_a_valid_autostart_desktop_file() {
        let dir = scratch("write");
        let exe = std::path::Path::new("/opt/neuron/bin/neuron-app");
        assert!(set_in(&dir, true, Some(exe)).starts_with("autostart: on"));

        let body = std::fs::read_to_string(dir.join("autostart/neuron.desktop")).expect("entry");
        // Per the desktop entry spec: a Type, the Exec that actually runs, and no shell string.
        assert!(body.starts_with("[Desktop Entry]\n"));
        assert!(body.contains("Type=Application\n"));
        // The Exec line is the SAME builder the systemd unit uses: quote the binary only when its
        // path needs it (both the desktop-entry spec and systemd split on whitespace otherwise).
        assert!(body.contains(&format!("Exec={}\n", tray_command(exe))), "{body}");
        assert!(body.contains(" --tray\n"), "{body}");
        assert!(body.contains("TryExec=/opt/neuron/bin/neuron-app\n"));
        assert!(body.contains("X-GNOME-Autostart-enabled=true\n"));
        // `--tray` only means "start in tray mode"; whether the window opens is the user's
        // start-minimized preference, same as the Windows task. Autostart must not encode it.
        assert!(!body.contains("start_minimized"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_disable_removes_the_entry_and_is_idempotent() {
        let dir = scratch("disable");
        let exe = std::path::Path::new("/opt/neuron/bin/neuron-app");
        set_in(&dir, true, Some(exe));
        assert!(dir.join("autostart/neuron.desktop").exists());

        assert_eq!(set_in(&dir, false, Some(exe)), "autostart: off");
        assert!(!dir.join("autostart/neuron.desktop").exists());
        assert_eq!(set_in(&dir, false, Some(exe)), "autostart: already off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Enabling needs the real binary to point Exec at; without it the honest report is the
    /// refusal, and no half-written entry is left behind for the session manager to launch.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_enable_without_a_binary_reports_and_writes_nothing() {
        let dir = scratch("noexe");
        assert!(set_in(&dir, true, None).starts_with("autostart: cannot"));
        assert!(!dir.join("autostart/neuron.desktop").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
