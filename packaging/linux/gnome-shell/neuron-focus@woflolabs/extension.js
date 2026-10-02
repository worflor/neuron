// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.
//
// The whole extension: one file. Every focus change (and a 3 s heartbeat) rewrites
// $XDG_RUNTIME_DIR/neuron/focus.json atomically with the focused window's pid and
// title, and disable() removes it — so Neuron can never mistake a dead extension
// for a live answer. This is the only supported way a third-party process can see
// focused *native Wayland* windows on GNOME; Neuron also reads X11/EWMH directly
// for XWayland windows, so this file is only consulted for Wayland-native focus.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';

const FOCUS_PATH = `${GLib.get_user_runtime_dir()}/neuron/focus.json`;
const FOCUS_TMP = `${FOCUS_PATH}.tmp`;

export default class NeuronFocusExtension {
    enable() {
        this._focusId = global.display.connect('notify::focus-window', () => this._refresh());
        this._workareaId = global.display.connect('workareas-changed', () => this._refresh());
        this._beat = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 3, () => {
            this._refresh();
            return GLib.SOURCE_CONTINUE;
        });
        this._refresh();
    }

    disable() {
        if (this._focusId) global.display.disconnect(this._focusId);
        if (this._workareaId) global.display.disconnect(this._workareaId);
        if (this._beat) GLib.source_remove(this._beat);
        this._focusId = this._workareaId = this._beat = null;
        try {
            Gio.File.new_for_path(FOCUS_PATH).delete(null);
        } catch (e) {
            // Absent file on disable is fine; anything else is not ours to act on.
        }
    }

    _refresh() {
        const win = global.display.focus_window;
        let doc = { pid: 0, title: '', at: Date.now() };
        if (win) {
            doc = {
                pid: win.get_pid(),
                title: win.get_title() ?? '',
                at: Date.now(),
            };
            if (doc.pid === 0) {
                // XWayland windows occasionally lack a pid; the app tracker still knows them.
                const app = Shell.WindowTracker.get_default().get_window_app(win);
                doc.app = app ? app.get_id() : '';
            }
        }
        try {
            GLib.mkdir_with_parents(`${GLib.get_user_runtime_dir()}/neuron`, 0o700);
            GLib.file_set_contents(FOCUS_TMP, JSON.stringify(doc));
            // Rename onto the target: one atomic step, so a reader never sees a torn file.
            Gio.File.new_for_path(FOCUS_TMP).move(
                Gio.File.new_for_path(FOCUS_PATH),
                Gio.FileCopyFlags.OVERWRITE, null, null);
        } catch (e) {
            log(`neuron-focus: ${e.message}`);
        }
    }
}
