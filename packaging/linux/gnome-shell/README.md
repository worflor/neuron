# Neuron Desktop Bridge (`neuron-focus@woflolabs`)

A GNOME Shell extension with three jobs, all of which exist because **mutter deliberately shows
nothing to processes outside the shell**: naming the focused window, doing the things only a window
manager can do to another client's window, and reading the screen.

## What mutter withholds

On GNOME Wayland a third-party process cannot see another client's window list (there is no
foreign-toplevel protocol here), cannot activate another client's window, and cannot read the
screen. The two obvious screenshot routes are both closed as well:

| route | result on GNOME 45–50 |
|---|---|
| `org.gnome.Shell.Screenshot` D-Bus | `Access denied`. gnome-shell's `ScreenshotService` allowlists exactly two bus names — `org.gnome.SettingsDaemon.MediaKeys` and `org.freedesktop.impl.portal.desktop.gnome` (js/ui/screenshot.js). `gnome-screenshot` is allowlisted by neither and falls back to an X11 grab that captures nothing under Wayland. |
| xdg-desktop-portal `Screenshot` | the call is accepted and then a dialog appears, including with `interactive: false`. Not usable unattended. |
| X11 tools (`import`, `xwd`, `xdotool getmouselocation`) | only see XWayland's own surface, which is not the desktop. |

Anything running *inside* the shell can read all of it. That is the extension.

## Job one — the focus file (what Neuron itself needs)

Every focus change, plus a 3 s heartbeat, writes
`$XDG_RUNTIME_DIR/neuron/focus.json` atomically:

```json
{"pid": 4211, "title": "kitty — /home/fedora-box/Projects/neuron", "at": 1763000000000}
```

`disable()` deletes the file, so a dead extension can never be mistaken for a live answer.
Neuron reads it only for Wayland-native focus; XWayland windows are read directly from
EWMH, and the two providers are chained (file first, EWMH second).

## Job two — the desktop bridge (what automation needs)

`org.neuron.Desktop` on the session bus, at `/org/neuron/Desktop`.

**Every method answers one shape: `(b ok, s detail)`.** That is deliberate. A client that has to cope
with a different reply shape per method has a different way to be wrong for each, and the shape
nobody tests is the one that breaks: an earlier version answered `Ping` with a bare `u`, the client's
parser expected a pair, and `present()` was permanently false — which reads on a loaded session as
"the extension is not installed". Neuron's client pins this shape against this file's own XML in a
test, so a method added on one side and forgotten on the other is a failing test rather than a
runtime `UnknownMethod`.

| method | in | out | what it does |
|---|---|---|---|
| `Ping` | — | `b, s` | `(true, '2')` — the version, as the detail |
| `ListWindows` | — | `b, s` | JSON: screen geometry + every window with its id, pid, app id, geometry and state |
| `WindowState` | `s` id | `b, s` | one window's state as JSON — the read half of the act family, so a client can verify what it wrote |
| `ApplyWindow` | `s` id, `s` ops_json | `b, s` | `["activate"]`, `["minimize"]`, `["unminimize"]`, `["move", x, y]`, `["fullscreen"]`, applied in order and **read back** — a refused reply means the shell did not do it |
| `ToggleAbove` | `s` id | `b, s` | flip always-on-top and answer the **new** state, read from the window |
| `PointerPosition` | — | `b, s` | `"x,y"` in logical pixels |
| `TakeScreenshot` | `b` include_cursor, `s` path | `b, s` | the whole screen to `path` |
| `TakeWindowScreenshot` | `b` include_frame, `b` include_cursor, `s` path | `b, s` | the focused window to `path` |

Window ids are strings because they are `uint64` XIDs and JSON cannot hold one exactly.

`PointerPosition` exists because a Wayland compositor sends no "where is the pointer" request at all,
and the obvious client-side answer is worse than nothing: `gdk_device_get_position` returns
`(0, 0)` **with a valid screen** off an event (measured on GNOME 50 / GTK 4), so a caller cannot even
detect that it was not told. The shell receives every pointer event, so it knows. `global.get_pointer()`
is the shell's own accessor — the shipped window-list extension uses it the same way.

Every window verb that mutates something reads the result back before replying, because a Meta call
that a window-manager constraint vetoes still returns. That is what makes an `(ok, detail)` reply
worth having.

`TakeWindowScreenshot` takes no window id because mutter's own `screenshot_window` grabs
`meta_display_get_focus_window` — it cannot capture any other window. Neuron's screenshot action
therefore resolves the window at capture time; the CLI's `--window` flag means "whatever is focused
now".

`neuron-desktop` in this directory is the command-line front end:

```bash
neuron-desktop ping
neuron-desktop windows
neuron-desktop shot /tmp/screen.png --cursor
neuron-desktop shot /tmp/window.png --window
neuron-desktop activate 31415926
```

`windows` prints JSON with one record per window — `id`, `pid`, `title`, `app` (the
`.desktop` app id), `wm_class`, `workspace`, `minimized`, `focused`, and frame geometry in
logical pixels — under a `screen` block carrying width, height, and scale factor. A
screenshot's pixel dimensions are the logical size times `scale`.

The bridge does nothing else: no network, no recording, no history. Flatpak apps cannot
reach it — the sandbox denies arbitrary session-bus names by default — which is the
correct posture and matches every other local D-Bus service on the bus.

**Honesty note:** any non-Flatpak process on the session bus can call `TakeScreenshot`,
`TakeWindowScreenshot`, `ListWindows`, and `PointerPosition` without a sender check —
the same capabilities GNOME removed from `org.gnome.Shell.Screenshot` (allowlisted to two
bus names). `wrapJSObject` auto-dispatch forecloses a sender check without switching to a
manual `method_call` handler. Ecosystem precedent (`window-calls`, `wdotool`'s extension)
makes the same tradeoff; the arm gate on the portal path does not yet gate the bridge's
capture family. This is a documented gap, not a secret.

## Install

```bash
cp -r neuron-focus@woflolabs ~/.local/share/gnome-shell/extensions/
gnome-extensions enable neuron-focus@woflolabs
```

**Then log out and back in.** GNOME Shell only loads extensions at startup; there is no
runtime reload, and nothing can fake that: until the next login, `neuron seams` reports the bridge
as absent, because it is.

Enabling is the one step that does not need you, and Neuron does it: on every start it checks
whether the extension's directory is on disk and calls `EnableExtension` if it is not — for this
extension only, never touching another one, never disabling anything, and never asking. It reports
*enabled*, never *loaded*: those are different states and only the re-login moves between them.

## One caveat about the XWayland fallback

Running a Wayland app with `env -u WAYLAND_DISPLAY` forces the X11 backend, and on GNOME 50 that
path delivers pointer *motion* but not button events to the window (motion and keyboard arrive;
`down`/`up` do not). Controls therefore read as hover-only in an XWayland-rendered app — measured
with a throwaway `pointer-event` probe, on the same session where the same uinput click activates a
GTK window. Verify GUI behaviour on the native Wayland path; use the XWayland run only to look at
pixels.

## Pointing the pointer (the other half of automation)

Screenshots are only half of it; clicking still needs a real pointer. On this desktop:

- `XWarpPointer` (`xdotool mousemove`) moves only XWayland's fake pointer. It does **not**
  move the Wayland cursor, and `getmouselocation` will keep reporting XWayland's frozen
  position.
- A `uinput` pointer is the only thing that moves the real cursor. Neuron emits relative
  motion, and the compositor applies **pointer acceleration** on top — with GNOME's default
  `adaptive` profile a steady two-count step lands about four pixels along. Positioning is
  approximate until the profile is flat:

  ```bash
  gsettings set org.gnome.desktop.peripherals.mouse accel-profile 'flat'
  ```

  With it flat, relative steps are 1:1 and a corner-clamped walk lands on the pixel asked
  for. (Wayland's absolute-pointer path is not usable: an ABS pair with `BTN_TOUCH` is read
  as a tablet and remapped through the compositor's tablet scale, which is where the
  surprising coordinates come from.)
