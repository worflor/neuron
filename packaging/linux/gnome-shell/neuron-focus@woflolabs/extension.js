// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.
//
// The Neuron Desktop Bridge — the agent that runs INSIDE gnome-shell and republishes what the shell
// alone can read. See packaging/linux/gnome-shell/README.md for why each of these exists at all.
//
// Every method answers (ok, detail): one shape, on purpose. The Rust client parses exactly that, and
// a test asserts the two lists agree, because a third reply shape here is a client that reads every
// answer as a failure and reports a working bridge as absent.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const FOCUS_PATH = `${GLib.get_user_runtime_dir()}/neuron/focus.json`;
const FOCUS_TMP = `${FOCUS_PATH}.tmp`;

const BUS_NAME = 'org.neuron.Desktop';
const OBJECT_PATH = '/org/neuron/Desktop';

const DesktopIface = `
<node>
  <interface name="org.neuron.Desktop">
    <method name="Ping">
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="version" direction="out"/>
    </method>
    <method name="ApplyWindow">
      <arg type="s" name="id" direction="in"/>
      <arg type="s" name="ops_json" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="error" direction="out"/>
    </method>
    <method name="ToggleAbove">
      <arg type="s" name="id" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="now_above" direction="out"/>
    </method>
    <method name="WindowState">
      <arg type="s" name="id" direction="in"/>
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="state_json" direction="out"/>
    </method>
    <method name="PointerPosition">
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="xy" direction="out"/>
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
      <arg type="b" name="ok" direction="out"/>
      <arg type="s" name="json" direction="out"/>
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
        // All SIX arguments: `bus_own_name(busType, name, flags, onBusAcquired, onNameAcquired,
        // onNameLost)`. GJS reports a short call as `At least 6 arguments required`, and it did — which
        // put the extension in `State: ERROR` on the first enable, with every method unreachable and
        // nothing but a journal line to say why. The callbacks that matter say why the name was not
        // taken, so a second instance is visible instead of silent.
        this._nameId = Gio.bus_own_name(
            Gio.BusType.SESSION,
            BUS_NAME,
            Gio.BusNameOwnerFlags.REPLACE,
            null,
            () => console.log('[neuron-bridge] org.neuron.Desktop is answering on the session bus'),
            () => console.error('[neuron-bridge] lost org.neuron.Desktop — another instance may hold it'),
        );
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
        // The write path is tmp-then-rename, and a disable that lands between the two leaves the tmp
        // file behind — which the next `enable` would happily overwrite but which, until then, is a
        // stale half-focus next to the real one and looks exactly like a corrupted state file to
        // anyone poking at the runtime dir. The tmp is ours by construction (same base name), so it
        // goes with the endpoint.
        try {
            Gio.File.new_for_path(FOCUS_TMP).delete(null);
        } catch (e) {
            // Same rule: absent is fine, anything else is not ours.
        }
    }

// ── org.neuron.Desktop ───────────────────────────────────────────────

    PingAsync(params, invocation) {
        invocation.return_value(new GLib.Variant('(bs)', [true, '2']));
    }

    /**
     * Apply a list of operations to one window, as JSON: `["activate"]`, `["minimize"]`,
     * `["unminimize"]`, `["move", x, y]`, `["fullscreen"]`. One method for the whole family, so
     * the client's dispatch surface stays one shape.
     *
     * Every operation is READ BACK after it runs — `focused`, `minimized`, `fullscreen`, and the
     * frame rect for a move — and the reply is refused if the shell did not actually do it: a queued
     * Meta call that a constraint vetoed must not read as a pin, a focus or a fullscreen. The id is a
     * string because it is a uint64 XID and JSON cannot hold one exactly.
     */
    ApplyWindowAsync(params, invocation) {
        const [id, opsJson] = params;
        const win = this._window(id);
        if (!win) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `no window with id ${id}`]));
            return;
        }
        let ops;
        try {
            ops = JSON.parse(opsJson);
        } catch (e) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `ops are not JSON: ${e.message}`]));
            return;
        }
        if (!Array.isArray(ops) || ops.length === 0) {
            invocation.return_value(new GLib.Variant('(bs)', [false, 'no operations given']));
            return;
        }
        for (const op of ops) {
            const [name, a, b] = op;
            const now = global.get_current_time();
            if (name === 'activate') {
                const workspace = win.get_workspace();
                if (workspace && workspace.index() !== global.workspace_manager.get_active_workspace_index()) {
                    workspace.activate(now);
                }
                win.activate(now);
                // READ BACK, like every other operation here. `activate` is the most-used verb this
                // extension has and the only one that used to report success on the strength of the
                // request: a window on another workspace, or one the shell's focus-stealing prevention
                // refuses, does not take, and "activated" would be a claim nobody checked.
                if (global.display.focus_window !== win) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not focus it']));
                    return;
                }
            } else if (name === 'minimize') {
                win.minimize();
                if (!win.minimized) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not minimise it']));
                    return;
                }
            } else if (name === 'unminimize') {
                win.unminimize();
                if (win.minimized) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not restore it']));
                    return;
                }
            } else if (name === 'move') {
                // Meta takes the window's top-left in a scale-invariant coordinate space; the
                // caller works in logical pixels, which is the same space on every scale.
                win.move_frame(false, Math.round(a), Math.round(b));
                const rect = win.get_frame_rect();
                if (Math.abs(rect.x - a) > 2 || Math.abs(rect.y - b) > 2) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not move it']));
                    return;
                }
            } else if (name === 'fullscreen') {
                win.make_fullscreen();
                if (!win.is_fullscreen()) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not fullscreen it']));
                    return;
                }
            } else if (name === 'unfullscreen') {
                win.unmake_fullscreen();
                if (win.is_fullscreen()) {
                    invocation.return_value(new GLib.Variant('(bs)', [false, 'the shell did not unfullscreen it']));
                    return;
                }
            } else {
                invocation.return_value(new GLib.Variant('(bs)', [false, `unknown operation ${name}`]));
                return;
            }
        }
        invocation.return_value(new GLib.Variant('(bs)', [true, this._state(win)]));
    }

    /**
     * Flip always-on-top and answer the NEW state, read back from the window. `above` is the
     * property Meta publishes for it; reading it back is what makes the client's "pinned on top"
     * claim true rather than requested.
     */
    ToggleAboveAsync(params, invocation) {
        const [id] = params;
        const win = this._window(id);
        if (!win) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `no window with id ${id}`]));
            return;
        }
        // The reply is (ok, now_above): ok is whether the TOGGLE succeeded, and now_above is the
        // state the window is in afterwards. This used to answer with the new state in the ok slot,
        // so unpinning a window — a successful toggle to "not above" — came back as (false, 'false'),
        // which the client reads as "the shell refused". Every unpin errored, and the pin preview
        // could never be taken down.
        const was = win.is_above();
        if (was)
            win.unmake_above();
        else
            win.make_above();
        const now = win.is_above();
        const ok = now != was;
        invocation.return_value(new GLib.Variant('(bs)', [ok, now ? 'true' : 'false']));
    }

    /**
     * One window's state as JSON: minimised, above, fullscreen, maximised, its frame rect and the
     * workspace. This is the read half of the act layer's read-back discipline — without it the
     * client can write state but never verify it, and a pin preview would be guessing.
     */
    WindowStateAsync(params, invocation) {
        const [id] = params;
        const win = this._window(id);
        if (!win) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `no window with id ${id}`]));
            return;
        }
        invocation.return_value(new GLib.Variant('(bs)', [true, JSON.stringify(this._state(win))]));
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
     * specific window must activate it first (ApplyWindow ["activate"]), which is exactly the
     * ordering a screenshot action already has.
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
     *
     * The act layer needs the numeric id (to address a window at all), the pid, the app id, the
     * geometry (to move a window's centre somewhere) and the state flags — so all of it is here,
     * and one call answers for the whole desktop rather than one round trip per window.
     */
    ListWindowsAsync(params, invocation) {
        const tracker = Shell.WindowTracker.get_default();
        const windows = [];
        // The enumeration is `Meta.Display.get_tab_list`, not a WindowTracker method. `Shell.WindowTracker`
        // exposes exactly get_default / get_app_from_pid / get_focus_app / get_startup_sequences /
        // get_window_app — there is no get_window_list on it, verified against the Shell 51 introspection
        // data (and against the C class, which is the same from 45 to 51). This is also the call GNOME's
        // own altTab and the window-calls extension use, so it is the established shape rather than a
        // novel one. `null` for the workspace is every window on the display, not this workspace's —
        // a remap that names a window on another workspace must still find it.
        for (const win of global.display.get_tab_list(Meta.TabList.NORMAL, null)) {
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
                above: win.is_above(),
                fullscreen: win.is_fullscreen(),
                maximized: win.is_maximized(),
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
                // The primary monitor lives on `Main.layoutManager`, not on `Shell.Global` — the
                // Shell.Global property list is session-mode / backend / context / display / compositor /
                // workspace-manager / screen-width / screen-height / stage / window-group /
                // top-window-group / window-manager / settings / datadir / userdatadir / focus-manager /
                // frame-timestamps / frame-finish-timestamp / switcheroo-control / force-animations /
                // automation-script, read out of shell-global.c. There is no primary_monitor on it, so
                // this call threw on every session and the screenshot block answered with a GJS error.
                // `Main.layoutManager.primaryMonitor` is a Meta.Monitor object, which has NO `index` property
                // (gi-docgen: Meta.Monitor exposes geometry/display-device, not an index) — so `?.index`
                // is always undefined and the field was always -1. The index is computed the only way the
                // shell itself orders monitors: position in `Main.layoutManager.monitors`.
                primary_monitor: Main.layoutManager.monitors.indexOf(Main.layoutManager.primaryMonitor),
            },
            windows,
        };
        invocation.return_value(new GLib.Variant('(bs)', [true, JSON.stringify(doc)]));
    }

    /**
     * Where the pointer is, as `"x,y"` in logical pixels.
     *
     * This is the reason the bridge exists for pointer work at all: a Wayland compositor sends no
     * "where is the pointer" request to a client, and GDK's own answer off an event is `(0, 0)` with
     * a valid screen — measured on GNOME 50, which is a plausible lie rather than an obvious failure.
     * The shell, on the other hand, receives every pointer event, so it knows.
     *
     * `global.get_pointer()` is the shell's own accessor (the window-list extension uses it the same
     * way, at `global.get_stage().get_actor_at_pos`), and it answers `[x, y, modifier_mask]`.
     */
    PointerPositionAsync(params, invocation) {
        try {
            const [x, y] = global.get_pointer();
            if (!Number.isFinite(x) || !Number.isFinite(y)) {
                invocation.return_value(new GLib.Variant('(bs)', [false, 'no pointer position']));
                return;
            }
            invocation.return_value(new GLib.Variant('(bs)', [true, `${Math.round(x)},${Math.round(y)}`]));
        } catch (e) {
            invocation.return_value(new GLib.Variant('(bs)', [false, `${e.message}`]));
        }
    }

    // ── internals ────────────────────────────────────────────────────────

    /** Find a window by the string id a caller holds. `None` when it is gone. */
    _window(id) {
        // See ListWindowsAsync: the enumeration is the display's tab list.
        return global.display.get_tab_list(Meta.TabList.NORMAL, null)
            .find(w => String(w.get_id()) === id);
    }

    /** One window's state, the shape both `WindowState` and a successful `ApplyWindow` answer with. */
    _state(win) {
        const rect = win.get_frame_rect();
        return JSON.stringify({
            id: String(win.get_id()),
            pid: win.get_pid() ?? 0,
            title: win.get_title() ?? '',
            minimized: win.minimized,
            above: win.is_above(),
            fullscreen: win.is_fullscreen(),
            maximized: win.is_maximized(),
            on_all_workspaces: win.is_on_all_workspaces(),
            workspace: win.get_workspace()?.index() ?? -1,
            focused: win === global.display.focus_window,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        });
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
