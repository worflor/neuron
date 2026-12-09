// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Start-with-Windows uses a least-privilege scheduled task. The app executable and RAW macros
//! are user-writable, so its `RunLevel` must never be HighestAvailable. The old task name is
//! recognized only long enough to migrate it without losing the user's autostart choice.

use std::io::{Read, Seek, SeekFrom};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const CHILD_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CAPTURE_BYTES: u64 = 1024 * 1024;

/// Run scheduler helpers with file-backed output so descendants cannot keep a pipe open and
/// strand startup. A hung helper is terminated after a fixed bound.
fn run_bounded(command: &mut Command) -> Result<Output, String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = format!("neuron-autostart-{}-{id}", std::process::id());
    let out_path = std::env::temp_dir().join(format!("{stem}.out"));
    let err_path = std::env::temp_dir().join(format!("{stem}.err"));
    let open_capture = |path: &std::path::Path| {
        std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)
    };
    let out = open_capture(&out_path).map_err(|e| e.to_string())?;
    let err = match open_capture(&err_path) {
        Ok(file) => file,
        Err(e) => {
            drop(out);
            let _ = std::fs::remove_file(out_path);
            return Err(e.to_string());
        }
    };
    let result = (|| {
        let read_capture = |mut file: std::fs::File| -> std::io::Result<Vec<u8>> {
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            file.take(MAX_CAPTURE_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_CAPTURE_BYTES {
                return Err(std::io::Error::other("scheduler helper output exceeds 1 MiB"));
            }
            Ok(bytes)
        };
        let mut child = command.stdout(Stdio::from(out.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(err.try_clone().map_err(|e| e.to_string())?)).spawn()
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + CHILD_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.try_wait();
                return Err("scheduler helper timed out".to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let stdout = read_capture(out).map_err(|e| e.to_string())?;
        let stderr = read_capture(err).map_err(|e| e.to_string())?;
        Ok(Output { status, stdout, stderr })
    })();
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let _ = std::fs::remove_file(out_path);
    let _ = std::fs::remove_file(err_path);
    result
}

#[cfg(windows)]
const TASK: &str = "Neuron";
#[cfg(windows)]
const LEGACY_TASK: &str = "Neuron (elevated tray)";
#[cfg(windows)]
const LEGACY_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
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
$settings = New-ScheduledTaskSettingsSet -Priority 4 -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -MultipleInstances IgnoreNew -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName 'Neuron' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
";
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("exe has no parent directory")?;
    let output = run_bounded(std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("NEURON_TASK_EXE", &exe)
        .env("NEURON_TASK_DIR", dir))?;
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
    let output = run_bounded(std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("NEURON_TASK_NAME", name))?;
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

#[cfg(windows)]
fn legacy_registry_status(status: u32) -> std::io::Result<bool> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
    match status {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        other => Err(std::io::Error::from_raw_os_error(other as i32)),
    }
}

#[cfg(windows)]
fn legacy_run_key_present() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_ANY};
    let key: Vec<u16> = LEGACY_RUN_KEY.encode_utf16().chain([0]).collect();
    let value: Vec<u16> = LEGACY_VALUE.encode_utf16().chain([0]).collect();
    let mut size = 0;
    // SAFETY: Both names are NUL-terminated. A null data buffer queries only its size.
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_ANY | RRF_NOEXPAND,
            std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size)
    };
    match legacy_registry_status(status) {
        Ok(present) => Some(present),
        Err(e) => {
            eprintln!("neuron: failed to query legacy Run-key launcher: {e}");
            None
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyRunKeyState {
    Absent,
    Removed,
    Survived,
    Unverified,
}

#[cfg(windows)]
fn reap_legacy_run_key_state() -> LegacyRunKeyState {
    use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_CURRENT_USER};
    let key: Vec<u16> = LEGACY_RUN_KEY.encode_utf16().chain([0]).collect();
    let value: Vec<u16> = LEGACY_VALUE.encode_utf16().chain([0]).collect();
    // SAFETY: Both names are NUL-terminated. This deletes only Neuron's named value.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) };
    match legacy_registry_status(status) {
        Ok(true) => {
            eprintln!("neuron: removed the retired Run-key launcher");
            LegacyRunKeyState::Removed
        }
        Ok(false) => LegacyRunKeyState::Absent,
        Err(e) => {
            eprintln!("neuron: could not remove the retired Run-key launcher: {e}");
            match legacy_run_key_present() {
                Some(true) => LegacyRunKeyState::Survived,
                Some(false) => LegacyRunKeyState::Absent,
                None => LegacyRunKeyState::Unverified,
            }
        }
    }
}

#[cfg(windows)]
pub fn reap_legacy_run_key() -> Option<bool> {
    match reap_legacy_run_key_state() {
        LegacyRunKeyState::Absent | LegacyRunKeyState::Unverified => None,
        LegacyRunKeyState::Removed => Some(true),
        LegacyRunKeyState::Survived => Some(false),
    }
}

/// Migrate a legacy Run-key install while preserving autostart intent: register the limited task,
/// then remove the key. If task registration fails, the key stays.
#[cfg(windows)]
pub fn migrate_legacy_run_key() {
    if legacy_run_key_present() != Some(true) {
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
            match reap_legacy_run_key_state() {
                LegacyRunKeyState::Survived => msg.push_str(
                    " — WARNING: the old Run-key launcher survived and will double-launch \
                     unelevated; delete HKCU\\...\\Run value 'Neuron' by hand",
                ),
                LegacyRunKeyState::Unverified => msg.push_str(
                    " — WARNING: could not verify whether the old Run-key launcher is absent; \
                     check HKCU\\...\\Run value 'Neuron'",
                ),
                LegacyRunKeyState::Absent | LegacyRunKeyState::Removed => {}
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
    let o = run_bounded(std::process::Command::new("schtasks")
        .args(["/query", "/tn", name, "/xml"]))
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
    let output = run_bounded(std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        )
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
        && task_xml_priority_is_normal(xml)
        && task_xml_has_expected_launch(xml, expected_command)
        && task_principal_is_current_interactive(xml, current_sid)
}

fn task_xml_has_expected_launch(xml: &str, expected_command: &str) -> bool {
    let Some(actions) = xml_block(xml, "Actions").map(str::trim) else { return false };
    let Some((open, exec)) = actions.split_once('>') else { return false };
    let Some(attrs) = open.strip_prefix("<Exec") else { return false };
    let Some((exec, remaining)) = exec.split_once("</Exec>") else { return false };
    (attrs.is_empty() || attrs.starts_with(char::is_whitespace))
        && remaining.is_empty()
        && task_xml_command(exec).is_some_and(|command| command.eq_ignore_ascii_case(expected_command))
        && xml_element(exec, "Arguments").is_some_and(|args| args.trim() == "--tray")
}

fn task_xml_priority_is_normal(xml: &str) -> bool {
    xml_block(xml, "Settings")
        .and_then(|settings| xml_element(settings, "Priority"))
        .and_then(|priority| priority.trim().parse::<u8>().ok())
        .is_some_and(|priority| priority <= 4)
}

fn task_needs_priority_repair(xml: &str, expected_command: &str) -> bool {
    task_xml_is_enabled(xml)
        && !task_xml_is_elevated(xml)
        && task_xml_has_expected_launch(xml, expected_command)
        && !task_xml_priority_is_normal(xml)
}

/// Give this binary's enabled, limited startup task normal CPU and memory priority.
#[cfg(windows)]
pub fn repair_task_priority() {
    const SCRIPT: &str = r"
$ErrorActionPreference = 'Stop'
$task = Get-ScheduledTask -TaskName 'Neuron' -TaskPath '\'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [string]$task.Principal.UserId
if ($principal -notlike 'S-1-*') {
    $principal = ([Security.Principal.NTAccount]::new($principal)).Translate([Security.Principal.SecurityIdentifier]).Value
}
if ($principal -ne $identity.User.Value -or $task.Principal.LogonType -ne 'Interactive' -or
    $task.Principal.RunLevel -ne 'Limited' -or -not $task.Settings.Enabled -or
    $task.Settings.Priority -le 4 -or @($task.Actions).Count -ne 1 -or
    $task.Actions[0].Execute -ne $env:NEURON_TASK_EXE -or $task.Actions[0].Arguments -ne '--tray' -or
    -not ($task.Triggers | Where-Object { $_.Enabled -and $_.CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger' })) {
    return
}
$task.Settings.Priority = 4
$updated = Set-ScheduledTask -TaskName 'Neuron' -TaskPath '\' -Settings $task.Settings
if ($updated.Settings.Priority -ne 4) { throw 'scheduled task priority did not update' }
";
    let Some(xml) = query_task_xml() else { return };
    let Some(exe) = std::env::current_exe().ok() else { return };
    if !task_needs_priority_repair(&xml, &exe.to_string_lossy()) {
        return;
    }
    match run_bounded(std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("NEURON_TASK_EXE", exe))
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => eprintln!("neuron: could not repair autostart task priority: {}",
            String::from_utf8_lossy(&output.stderr).trim()),
        Err(err) => eprintln!("neuron: could not repair autostart task priority: {err}"),
    }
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

#[cfg(not(windows))]
pub fn set(_enabled: bool) -> String {
    "autostart: Windows-only".into()
}

#[cfg(not(windows))]
pub fn is_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn reap_legacy_run_key() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-100-200-300-1001";
    const HEALTHY_TASK: &str = r#"<Task>
  <Principals><Principal id="Author"><UserId>S-1-5-21-100-200-300-1001</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings><Enabled>true</Enabled><Priority>4</Priority></Settings>
  <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>
  <Actions><Exec><Command>C:\Neuron\neuron-app.exe</Command><Arguments>--tray</Arguments></Exec></Actions>
</Task>"#;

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

    #[test]
    fn task_health_requires_normal_priority_and_detects_repairable_tasks() {
        let missing_priority = HEALTHY_TASK.replace("<Priority>4</Priority>", "");
        let below_normal = HEALTHY_TASK.replace("<Priority>4</Priority>", "<Priority>7</Priority>");
        let above_normal = HEALTHY_TASK.replace("<Priority>4</Priority>", "<Priority>3</Priority>");

        assert!(!task_is_healthy(&missing_priority, r"C:\Neuron\neuron-app.exe", SID));
        assert!(!task_is_healthy(&below_normal, r"C:\Neuron\neuron-app.exe", SID));
        assert!(task_is_healthy(&above_normal, r"C:\Neuron\neuron-app.exe", SID));

        assert!(task_needs_priority_repair(&missing_priority, r"C:\Neuron\neuron-app.exe"));
        assert!(task_needs_priority_repair(&below_normal, r"C:\Neuron\neuron-app.exe"));
        assert!(!task_needs_priority_repair(HEALTHY_TASK, r"C:\Neuron\neuron-app.exe"));
        assert!(!task_needs_priority_repair(&below_normal, r"C:\Other\neuron-app.exe"));
        assert!(!task_needs_priority_repair(
            &below_normal.replace("LeastPrivilege", "HighestAvailable"),
            r"C:\Neuron\neuron-app.exe"
        ));
        assert!(!task_needs_priority_repair(
            &below_normal.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>"),
            r"C:\Neuron\neuron-app.exe"
        ));
    }

    #[test]
    fn task_health_requires_one_tray_exec_action() {
        let no_args = HEALTHY_TASK.replace("<Arguments>--tray</Arguments>", "");
        let wrong_args = HEALTHY_TASK.replace("--tray", "--safe");
        let two_execs = HEALTHY_TASK.replace(
            "</Actions>",
            "<Exec><Command>C:\\Other\\app.exe</Command><Arguments>--tray</Arguments></Exec></Actions>",
        );
        let other_action = HEALTHY_TASK.replace("</Actions>", "<ComHandler><ClassId>{00000000-0000-0000-0000-000000000000}</ClassId></ComHandler></Actions>");
        assert!(!task_is_healthy(&no_args, r"C:\Neuron\neuron-app.exe", SID));
        assert!(!task_is_healthy(&wrong_args, r"C:\Neuron\neuron-app.exe", SID));
        assert!(!task_is_healthy(&two_execs, r"C:\Neuron\neuron-app.exe", SID));
        assert!(!task_is_healthy(&other_action, r"C:\Neuron\neuron-app.exe", SID));
        assert!(task_is_healthy(HEALTHY_TASK, r"C:\Neuron\neuron-app.exe", SID));
    }

    #[cfg(windows)]
    #[test]
    fn reg_query_distinguishes_absent_from_query_error() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
        assert!(legacy_registry_status(ERROR_SUCCESS).unwrap());
        assert!(!legacy_registry_status(ERROR_FILE_NOT_FOUND).unwrap());
        assert!(!legacy_registry_status(ERROR_PATH_NOT_FOUND).unwrap());
        assert_eq!(legacy_registry_status(ERROR_ACCESS_DENIED).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    }
}
