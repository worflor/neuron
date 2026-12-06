// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Native file-open dialog for the Import wizard — replaces the type-the-path stub. We drive the
//! real Windows file-open dialog via PowerShell's `System.Windows.Forms.OpenFileDialog` (a genuine
//! native Win32 common dialog), which needs NO extra crate / no new windows-sys feature. The dialog
//! is modal in its own STA process, so we run it on a worker thread and post the chosen path back to
//! the UI thread (handlers are stashed by request id in UI-thread-local storage, so the cross-thread
//! `invoke_from_event_loop` closure stays `Send` — it carries only the id and plain path string).
//!
//! The alternative (raw `GetOpenFileNameW`) would need the `Win32_UI_Controls_Dialogs` windows-sys
//! feature; shelling the system dialog keeps the crate's dependency surface unchanged while still
//! presenting the standard OS file picker the user expects.

use crate::ui::AppWindow;
use slint::ComponentHandle;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

type PickHandler = Box<dyn FnOnce(String)>;

static NEXT_PICK_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static PICK_HANDLERS: std::cell::RefCell<HashMap<u64, PickHandler>> = std::cell::RefCell::new(HashMap::new());
}

/// Open a native file-open dialog filtered to Synapse exports, on a worker thread. Invokes `on_pick`
/// with the chosen path on the UI thread (empty string = cancelled / dialog unavailable).
pub fn pick_synapse_export(app: &AppWindow, on_pick: impl Fn(&AppWindow, String) + 'static) {
    pick(app, SYNAPSE, on_pick);
}

/// Pick a `.neuronshare` file (or a saved-effect TOML someone sent).
pub fn pick_share_file(app: &AppWindow, on_pick: impl Fn(&AppWindow, String) + 'static) {
    pick(app, SHARE, on_pick);
}

/// A dialog's title and WinForms filter.
type Spec = (&'static str, &'static str);
const SYNAPSE: Spec = ("Select a Synapse export", "Synapse exports (*.synapse3;*.ChromaEffects)|*.synapse3;*.ChromaEffects|All files (*.*)|*.*");
const SHARE: Spec = ("Open a look", "looks (*.neuronshare;*.toml;*.ChromaEffects;*.synapse3)|*.neuronshare;*.toml;*.ChromaEffects;*.synapse3|neuron shares (*.neuronshare;*.toml)|*.neuronshare;*.toml|Synapse exports (*.ChromaEffects;*.synapse3)|*.ChromaEffects;*.synapse3|All files (*.*)|*.*");

fn pick(app: &AppWindow, spec: Spec, on_pick: impl Fn(&AppWindow, String) + 'static) {
    let id = NEXT_PICK_ID.fetch_add(1, Ordering::Relaxed);
    let weak = app.as_weak();
    PICK_HANDLERS.with(|handlers| {
        handlers.borrow_mut().insert(
            id,
            Box::new(move |path| {
                if let Some(app) = weak.upgrade() {
                    on_pick(&app, path);
                }
            }),
        );
    });
    if !crate::worker::spawn_detached("neuron-file-dialog", move || {
        let path = open_dialog(spec);
        let _ = slint::invoke_from_event_loop(move || finish(id, path));
    }) {
        finish(id, String::new());
    }
}

/// Complete only the request whose dialog returned; callers run this on the UI thread.
fn finish(id: u64, path: String) {
    let handler = PICK_HANDLERS.with(|handlers| {
        let mut pending = handlers.borrow_mut();
        take_request(&mut pending, id)
    });
    if let Some(handler) = handler {
        handler(path);
    }
}

fn take_request<T>(pending: &mut HashMap<u64, T>, id: u64) -> Option<T> {
    pending.remove(&id)
}

/// Run the native `OpenFileDialog` (PowerShell/WinForms) and return the selected path, or "" if the
/// user cancelled or the dialog could not be shown.
#[cfg(windows)]
fn open_dialog((title, filter): Spec) -> String {
    // both strings are this file's constants, never user text, so the quoting is fixed
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms | Out-Null
$d = New-Object System.Windows.Forms.OpenFileDialog
$d.Title = '{title}'
$d.Filter = '{filter}'
$d.CheckFileExists = $true
if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8; [Console]::Out.Write($d.FileName) }}
"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .output(); // subprocess-exempt: the dialog waits for the USER to pick a file — a deadline here would cancel it
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

/// Translate a WinForms filter (`Label (*.a;*.b)|*.a;*.b|All files (*.*)|*.*`) into
/// `(label, space-joined patterns)` pairs for zenity/kdialog argv.
#[cfg(target_os = "linux")]
fn linux_filters(winforms: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = winforms.split('|').collect();
    let mut out = Vec::new();
    for pair in parts.chunks(2) {
        if pair.len() == 2 {
            let label = pair[0].split(" (").next().unwrap_or(pair[0]).trim().to_string();
            let patterns = pair[1].replace(';', " ");
            out.push((label, patterns));
        }
    }
    out
}

/// Run a native file-open dialog on Linux. GNOME's `zenity` and KDE's `kdialog` are the two
/// desktop-standard pickers; whichever is installed answers. If neither is present the honest
/// empty string is returned (the UI's type-the-path fallback remains usable).
///
/// # Why the fall-through is decided by WHICH error, not by stdout
///
/// zenity answers CANCEL with a nonzero exit and empty stdout, and answers NOT INSTALLED by
/// `spawn` failing outright. The fall-through to kdialog must happen only for the second: falling
/// through on cancel opens a second dialog on top of the user's Escape.
#[cfg(target_os = "linux")]
fn open_dialog((title, filter): Spec) -> String {
    let filters = linux_filters(filter);
    let mut zenity_args: Vec<String> = vec![
        "--file-selection".into(),
        format!("--title={title}"),
    ];
    for (label, patterns) in &filters {
        zenity_args.push(format!("--file-filter={label} | {patterns}"));
    }
    let zenity = std::process::Command::new("zenity")
        .args(&zenity_args)
        .output(); // subprocess-exempt: zenity waits for the USER to pick a file — a deadline here would cancel the dialog
    match zenity {
        // The user picked a file.
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        // zenity RAN and refused — that is the user cancelling (nonzero exit, empty stdout), or an
        // error zenity itself reported. Either way it answered: do not open a second dialog on top.
        Ok(_) => String::new(),
        // zenity could not even be spawned: absent (or unexecutable). This is the ONLY case where
        // trying kdialog is right.
        Err(_) => {
            let first = filters.first().map(|(label, patterns)| format!("{label} ({patterns})")).unwrap_or_default();
            let kdialog = std::process::Command::new("kdialog")
                .args(["--getopenfilename", ".", &first])
                .output(); // subprocess-exempt: kdialog waits for the USER to pick a file — a deadline here would cancel the dialog
            match kdialog {
                Ok(out) if out.status.success() => {
                    String::from_utf8_lossy(&out.stdout).trim().to_string()
                }
                _ => String::new(),
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open_dialog(_: Spec) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[cfg(target_os = "linux")]
    #[test]
    fn winforms_filters_translate_to_zenity_pairs() {
        assert_eq!(
            linux_filters(SYNAPSE.1),
            vec![
                ("Synapse exports".into(), "*.synapse3 *.ChromaEffects".into()),
                ("All files".into(), "*.*".into()),
            ]
        );
        let share = linux_filters(SHARE.1);
        assert_eq!(share.len(), 4);
        assert_eq!(share[0].0, "looks");
        assert_eq!(share[3], ("All files".into(), "*.*".into()));
    }

    #[test]
    fn overlapping_dialogs_deliver_paths_to_their_own_handlers() {
        let mut pending: HashMap<u64, PickHandler> = HashMap::new();
        let results = Arc::new(Mutex::new(Vec::new()));
        for id in [11, 22] {
            let results = results.clone();
            pending.insert(
                id,
                Box::new(move |path| results.lock().unwrap().push((id, path))),
            );
        }

        let second = take_request(&mut pending, 22).unwrap();
        second("second.synapse3".into());
        let first = take_request(&mut pending, 11).unwrap();
        first("first.synapse3".into());
        assert!(take_request(&mut pending, 11).is_none());
        assert_eq!(
            *results.lock().unwrap(),
            vec![
                (22, "second.synapse3".to_string()),
                (11, "first.synapse3".to_string()),
            ]
        );
        assert!(pending.is_empty());
    }
}
