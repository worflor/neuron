// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.
//
// One extension, two jobs, one underlying fact: mutter gives no third-party process any view of
// other clients' windows on Wayland. There is no foreign-toplevel protocol, no wmctrl path, and
// the Screenshot D-Bus API is allowlisted to the portal backend (see
// DBusSenderChecker in gnome-shell js/ui/screenshot.js) — so from outside the shell, seeing a
// window, activating it, or capturing the screen is simply not available. Anything that needs
// that has to run inside the shell.
//
// Job one is the product's: every focus change (and a 3 s heartbeat) rewrites
// $XDG_RUNTIME_DIR/neuron/focus.json atomically with the focused window's pid and title, and
// disable() removes it, so Neuron can never mistake a dead extension for a live answer. Neuron
// also reads X11/EWMH directly for XWayland windows, so this file is only consulted for
// Wayland-native focus.
//
// Job two is the desktop bridge: a small local D-Bus API (org.neuron.Desktop) for the window
// facts and the screen capture the shell alone can read. It exists because automation on this
// desktop otherwise has no way to see what it is doing — see the README next to this file.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import St from 'gi://St';

const FOCUS_PATH = `${GLib.get_user_runtime_dir()}/neuron/focus.json`;
const FOCUS_TMP = `${FOCUS_PATH}.tmp`;

const BUS_NAME = 'org.neuron.Desktop';
const OBJECT_PATH = '/org/neuron/Desktop';

const DesktopIface = `
<node>
  <interface name="org.neuron.Desktop">
    <method name="Ping">
      <arg type="u" name="version" direction="out"/>
    </method>
    <method name="TakeScreenshot">
      <arg type="b" name="include_cursor" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="error" direction="out"/>
    </method>
    <method name="TakeWindowScreenshot">
      <arg type="b" name="include_frame" direction="in"/>
      <arg type="b" name="include_cursor" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="path_or_error" direction="out"/>
    </method>
    <method name="ListWindows">
      <arg type="s" name="json" direction="out"/>
    </method>
    <method name="ActivateWindow">
      <arg type="t" name="id" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="error" direction="out"/>
    </method>
  </interface>
</node>`;

export default class NeuronDesktopExtension {
    enable() {
        this._focusId = global.display.connect('notify::focus-window', () => this._refresh());
        this._workareaId = global.display.connect('workareas-changed', () => this._refresh());
        this._beat = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 3, () => {
            this._refresh();
            return GLib.SOURCE_CONTINUE;
        });
        this._refresh();

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DesktopIface, this);
        this._dbus.export(Gio.DBus.session, OBJECT_PATH);
        this._nameId = Gio.bus_own_name(Gio.BusType.SESSION, BUS_NAME,
            Gio.BusNameOwnerFlags.REPLACE, null, null);
    }

    disable() {
        if (this._focusId) global.display.disconnect(this._focusId);
        if (this._workareaId) global.display.disconnect(this._workareaId);
        if (this._beat) GLib.source_remove(this._beat);
        this._focusId = this._workareaId = this._beat = null;
        if (this._nameId) Gio.bus_unown_name(this._nameId);
        if (this._dbus) {
            this._dbus.unexport();
            this._dbus = null;
        }
        try {
            Gio.File.new_for_path(FOCUS_PATH).delete(null);
        } catch (e) {
            // Absent file on disable is fine; anything else is not ours to act on.
        }
    }

    // ── org.neuron.Desktop ───────────────────────────────────────────────

    PingAsync(params, invocation) {
        invocation.return_value(new GLib.Variant('(u)', [2]));
    }

    /**
     * Composite the whole screen to a PNG at `path`, cursor included or not. This is the
     * capture path GNOME gives nobody else: org.gnome.Shell.Screenshot refuses non-allowlisted
     * callers and the Screenshot portal always asks. Shell.Screenshot is a promise-returning
     * method in GNOME 45+ (screenshot(includeCursor, stream)), so the whole write is one await.
     */
    async TakeScreenshotAsync(params, invocation) {
        const [includeCursor, path] = params;
        try {
            const shooter = new Shell.Screenshot();
            const file = Gio.File.new_for_path(path);
            const stream = await file.replace(null, false, Gio.FileCreateFlags.NONE, null);
            try {
                await shooter.screenshot(includeCursor, stream);
            } finally {
                stream.close(null);
            }
            invocation.return_value(new GLib.Variant('(bs)', [true, path]));
        } catch (e) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `${e.message}`]));
        }
    }

    /**
     * Capture the FOCUSED window to a PNG. Shell.Screenshot.screenshot_window() takes no window
     * argument — mutter's implementation grabs `meta_display_get_focus_window` — so this method is
     * named for what it does rather than taking an id it cannot honor. A caller that wanted a
     * specific window must activate it first (ActivateWindow), which is exactly the ordering a
     * screenshot action already has.
     */
    async TakeWindowScreenshotAsync(params, invocation) {
        const [includeFrame, includeCursor, path] = params;
        try {
            const shooter = new Shell.Screenshot();
            const file = Gio.File.new_for_path(path);
            const stream = await file.replace(null, false, Gio.FileCreateFlags.NONE, null);
            try {
                await shooter.screenshot_window(includeFrame, includeCursor, stream);
            } finally {
                stream.close(null);
            }
            invocation.return_value(new GLib.Variant('(bs)', [true, path]));
        } catch (e) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `${e.message}`]));
        }
    }

    /**
     * Every window the shell knows about, as JSON: geometry in logical pixels so it can be fed
     * straight to a pointer tool, plus the app id and workspace. The screen block carries the
     * scale factor because a screenshot's pixel size is logical size times scale.
     */
    ListWindowsAsync(params, invocation) {
        const tracker = Shell.WindowTracker.get_default();
        const windows = [];
        for (const win of tracker.get_window_list()) {
            const app = tracker.get_window_app(win);
            const rect = win.get_frame_rect();
            windows.push({
                id: String(win.get_id()),
                pid: win.get_pid() ?? 0,
                title: win.get_title() ?? '',
                app: app ? app.get_id() : '',
                wm_class: win.get_wm_class() ?? '',
                workspace: win.get_workspace()?.index() ?? -1,
                minimized: win.minimized,
                focused: win === global.display.focus_window,
                skip_taskbar: win.is_skip_taskbar(),
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            });
        }
        const doc = {
            screen: {
                width: global.screen_width,
                height: global.screen_height,
                scale: St.ThemeContext.get_for_stage(global.stage).scale_factor,
                primary_monitor: global.primary_monitor?.index ?? -1,
            },
            windows,
        };
        invocation.return_value(new GLib.Variant('(s)', [JSON.stringify(doc)]));
    }

    /**
     * Raise and focus a window by its id, moving it to this workspace first if it lives on
     * another one. Returns the honest error rather than pretending when the id is stale —
     * callers pass ids they just listed, and a stale one means the user closed the window.
     */
    ActivateWindowAsync(params, invocation) {
        const [id] = params;
        const win = Shell.WindowTracker.get_default().get_window_list()
            .find(w => w.get_id() === id);
        if (!win) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `no window with id ${id}`]));
            return;
        }
        const workspace = win.get_workspace();
        if (workspace && workspace.index() !== global.workspace_manager.get_active_workspace_index()) {
            workspace.activate(global.get_current_time());
        }
        win.activate(global.get_current_time());
        invocation.return_value(new GLib.Variant('(bs)', [true, '']));
    }

    // ── focus file for Neuron's app-aware profiles ───────────────────────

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
            log(`neuron-desktop: ${e.message}`);
        }
    }
}
