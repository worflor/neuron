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

    // The daemon runs as the user (systemd user unit) or sometimes as a system service.
    let mut daemons = Vec::new();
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
                    daemons.push(format!("{comm} (pid {name})"));
                }
            }
        }
    }
    if !daemons.is_empty() {
        found.push(Conflict {
            what: "openrazer daemon",
            detail: daemons.join(", "),
            remedy: Some("stop it with: systemctl --user stop openrazer-daemon"),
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

/// One-line-per-conflict report for the UI and the scan log. Always succeeds: an empty machine
/// reports the honest truth.
pub fn conflict_report() -> String {
    let found = scan();
    if found.is_empty() {
        return "no Linux-side Razer owners conflict with neuron".into();
    }
    let mut out = String::new();
    for conflict in &found {
        out.push_str(&format!("found {}: {}", conflict.what, conflict.detail));
        if let Some(remedy) = conflict.remedy {
            out.push_str(&format!(" — {remedy}"));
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
    lines.push(format!("scan: {}", conflict_report()));

    let daemon_running = scan().iter().any(|c| c.what == "openrazer daemon");
    if daemon_running {
        let stopped = std::process::Command::new("systemctl")
            .args(["--user", "stop", "openrazer-daemon"])
            .status();
        match stopped {
            Ok(status) if status.success() => {
                lines.push("stopped the openrazer user daemon (systemctl --user stop openrazer-daemon)".into())
            }
            Ok(status) => lines.push(format!(
                "could not stop openrazer-daemon (exit {}); stop it manually: systemctl --user stop openrazer-daemon",
                status.code().unwrap_or(-1)
            )),
            Err(err) => lines.push(format!("could not run systemctl ({err}); stop the daemon manually")),
        }
    } else {
        lines.push("nothing to stop — no competing daemon is running".into());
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
        assert!(!report.is_empty());
        assert!(
            report.starts_with("found ") || report.starts_with("no Linux-side"),
            "report begins with a claim: {report}"
        );
    }
}
