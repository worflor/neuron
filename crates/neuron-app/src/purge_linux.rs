// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The Linux counterpart of the Synapse purge: no Razer software for Linux exists, but OTHER
//! Linux projects can hold the same devices — chiefly `openrazer` (a kernel-driver + daemon
//! stack). This module detects those competing owners and, on an explicit purge request, stops
//! the user-scoped daemon that would fight neuron for the hardware. Detection is pure
//! filesystem/proc scanning; the stop is a fixed-argv `systemctl --user stop`, reported honestly.
//! Nothing is ever killed by force: a foreign process is the user's, not ours to terminate.

use std::path::Path;

/// One competing owner found on this machine.
struct Conflict {
    what: &'static str,
    detail: String,
    /// The exact user-facing remedy, when the conflict is daemon-shaped.
    remedy: Option<&'static str>,
}

/// Scan for Linux-side owners of Razer hardware. Reads /sys/module for the openrazer out-of-tree
/// drivers, /proc for the daemon processes, and the standard udev rule path — no shell, no
/// elevation, nothing mutated.
fn scan() -> Vec<Conflict> {
    let mut found = Vec::new();

    // openrazer's kernel drivers register modules named razer*.
    if let Ok(modules) = std::fs::read_dir("/sys/module") {
        let razer: Vec<String> = modules
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("razer"))
            .collect();
        if !razer.is_empty() {
            found.push(Conflict {
                what: "openrazer kernel driver",
                detail: razer.join(", "),
                remedy: Some("these claim the hardware at the kernel level; unload with modprobe -r or remove the DKMS package"),
            });
        }
    }

    // The daemon runs as the user (systemd user unit) or sometimes as a system service — and the
    // SCOPE decides the only stop command that can work, so the scan records it per process. The
    // test is the process's own uid from `/proc/<pid>/status`: 0 is a system unit, anything else a
    // user unit. The old scan never recorded a scope at all, so the stop decision pattern-matched a
    // "system scope" string that nothing produced — the `--user` branch always ran, and against a
    // system unit it exits 5 ("unit not found"), which the remedy then told the user to type again.
    let mut daemons = Vec::new();
    let (mut has_system_daemon, mut has_user_daemon) = (false, false);
    if let Ok(proc) = std::fs::read_dir("/proc") {
        for entry in proc.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                let comm = comm.trim();
                if comm == "openrazer-daemon" || comm == "razer-daemon" {
                    let system = std::fs::read_to_string(entry.path().join("status"))
                        .ok()
                        .and_then(|status| {
                            status
                                .lines()
                                .find_map(|line| line.strip_prefix("Uid:"))
                                .and_then(|fields| fields.split_whitespace().nth(1))
                                .and_then(|uid| uid.parse::<u32>().ok())
                                .map(|uid| uid == 0)
                        })
                        .unwrap_or(false);
                    if system { has_system_daemon = true; } else { has_user_daemon = true; }
                    let scope = if system { "system scope" } else { "user scope" };
                    daemons.push(format!("{comm} (pid {name}, {scope})"));
                }
            }
        }
    }
    if !daemons.is_empty() {
        found.push(Conflict {
            what: "openrazer daemon",
            detail: daemons.join(", "),
            // Scope-correct remedy: the stop path works per scope below, so the report names
            // the command for the scope(s) actually found — never a `--user` remedy for a
            // system unit (which exits 5, unit not found).
            remedy: Some(match (has_system_daemon, has_user_daemon) {
                (true, true) => "stop the system one with: sudo systemctl stop openrazer-daemon; the user one with: systemctl --user stop openrazer-daemon",
                (true, false) => "stop it with: sudo systemctl stop openrazer-daemon",
                _ => "stop it with: systemctl --user stop openrazer-daemon",
            }),
        });
    }

    // The distro udev rule that hands the device to openrazer's group before ours runs.
    if Path::new("/etc/udev/rules.d/99-razer.rules").exists() {
        found.push(Conflict {
            what: "openrazer udev rule",
            detail: "/etc/udev/rules.d/99-razer.rules".into(),
            remedy: Some("neuron's own rule (70-neuron.rules) takes priority by number only if this one is removed"),
        });
    }

    found
}

/// How long a systemd stop may take before the arm gives up on it. Generous, because a daemon asked to
/// shut down cleanly can take a moment; bounded, because it is a subprocess.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One-line-per-conflict report for the UI and the scan log. Always succeeds: an empty machine
/// reports the honest truth.
pub fn conflict_report() -> String {
    report_of(&scan())
}

/// The report itself, over conflicts already found — so ONE scan can produce both the report and the
/// decision, and the two cannot disagree.
fn report_of(found: &[Conflict]) -> String {
    use std::fmt::Write as _;
    if found.is_empty() {
        return "no Linux-side Razer owners conflict with neuron".into();
    }
    let mut out = String::new();
    for conflict in found {
        let _ = write!(out, "found {}: {}", conflict.what, conflict.detail);
        if let Some(remedy) = conflict.remedy {
            let _ = write!(out, " — {remedy}");
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// The purge an explicit user request triggers on Linux: stop the openrazer user daemon if it is
/// running (a fixed command with a definite scope), and report everything found. Kernel modules
/// and system udev rules are REPORTED, never unloaded/removed — that needs root and is the user's
/// call, matching the honesty rule for device-adjacent changes.
pub fn run_purge_and_log() -> String {
    let mut lines = vec!["Synapse purge — Linux: Synapse itself does not exist here.".to_string()];
    // Scanned ONCE. The report and the stop decision used to come from two independent scans, so the
    // printed report and what the arm actually acted on could disagree.
    let conflicts = scan();
    lines.push(format!("scan: {}", report_of(&conflicts)));

    let daemon = conflicts.iter().find(|conflict| conflict.what == "openrazer daemon");
    match daemon {
        None => lines.push("nothing to stop — no competing daemon is running".into()),
        Some(conflict) => {
            // Stop EVERY scope actually found: a mixed session (user daemon + stale
            // system one) needs both commands — stopping one and reporting "stopped"
            // would leave the other conflicting daemon running.
            // Each entry is "is system-scoped": present scopes only, defaulting to the user stop.
            let mut scopes: Vec<bool> = Vec::new();
            if conflict.detail.contains("system scope") {
                scopes.push(true);
            }
            if conflict.detail.contains("user scope") {
                scopes.push(false);
            }
            if scopes.is_empty() {
                scopes.push(false);
            }
            for system_scoped in scopes {
                // The scope decides the only command that can work: a packaged daemon is a SYSTEM
                // unit on every current distro, and `--user` on it exits 5 ("unit not found").
                // `sudo -n`: never prompt invisibly on a nulled stdin (the GUI button would
                // burn the whole timeout on a password nobody can type) — fail fast to the
                // manual remedy line instead. Works instantly where sudo is cached/nopasswd.
                let (program, argv): (&str, Vec<String>) = if system_scoped {
                    ("sudo", vec!["-n".to_string(), "systemctl".to_string(), "stop".to_string(), "openrazer-daemon".to_string()])
                } else {
                    ("systemctl", vec!["--user".to_string(), "stop".to_string(), "openrazer-daemon".to_string()])
                };
                let stop_command = if system_scoped {
                    "sudo systemctl stop openrazer-daemon"
                } else {
                    "systemctl --user stop openrazer-daemon"
                };
                match neuron::ipc::run(program, &argv, STOP_TIMEOUT) {
                    Ok(_) => {
                        lines.push(format!("stopped the openrazer daemon ({stop_command})"));
                    }
                    Err(why) => {
                        lines.push(format!(
                            "could not stop openrazer-daemon ({why}); stop it manually: {stop_command}"
                        ));
                    }
                }
            }
        }
    }
    let report = lines.join("\n");
    write_scan_log(&report);
    report
}

/// Write the same report to a log in the run root (the Windows scan's twin), so a headless run
/// leaves evidence behind. Best-effort: a failed write never fails the command.
pub fn write_scan_log(report: &str) {
    let path = neuron::runroot::run_root().join("neuron-conflict-scan.log");
    let _ = neuron::salvage::atomic_write(&path, report.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report is always well-formed, never panics on any machine, and says something honest.
    #[test]
    fn conflict_report_is_total_and_honest() {
        let report = conflict_report();
        assert_ne!(report.len(), 0);
        assert!(
            report.starts_with("found ") || report.starts_with("no Linux-side"),
            "report begins with a claim: {report}"
        );
    }
}
