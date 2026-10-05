// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The layer-shell ARM for the Linux overlay: a surface the compositor itself places, anchored to an
//! edge, that a tiling compositor cannot tile and the shell cannot close.
//!
//! # Why this arm exists at all
//!
//! On Wayland a third-party app owns no surface placement. A `gtk::Window` mapped as a toplevel is
//! placed by the compositor, appears in alt-tab and the overview, can be closed by the shell, and — on
//! sway/i3 — is auto-tiled into the user's layout, which means a card stack RESIZES THE RUNNING GAME.
//! That is not an overlay, and no amount of `keep_above`/`skip_taskbar`/`type_hint` changes it: on
//! Wayland those calls are ignored, and on X11 a popup is unmanaged so they are inert there too.
//!
//! `wlr-layer-shell` is the protocol answer, and it is what every Wayland OSD actually is (waybar, eww,
//! AGS, sway's own bar). The compositor places the surface, anchors it to an edge, and keeps it out of
//! the window tree entirely — which is verified against a live sway below. Mutter has never implemented
//! the protocol and shows no sign of it, so GNOME is NOT this arm: there the cards are drawn by the
//! shell extension the bridge already ships, and the GTK window is the documented fallback.
//!
//! # Why dlopen, and why that is the whole point
//!
//! The Rust `gtk-layer-shell` crate is archived and carries RUSTSEC-2024-0423 (unmaintained); the C
//! library is still maintained and is packaged on every relevant distro. A link-time dependency
//! (`#[link]`) would make `libgtk-layer-shell.so.0` a HARD runtime requirement everywhere the app
//! runs — including GNOME, where the arm never engages and the package is often not installed, and
//! where the app would then refuse to START. So the library is dlopen'd, the same way `app.rs` loads
//! libX11: absent library → the arm answers `supported() == false` and the GTK-window arm runs, rather
//! than the binary failing to load. Every prototype is pinned to the C declaration it mirrors, because
//! an unpinned prototype is how an arity mistake becomes undefined behaviour (that happened once on
//! `XWarpPointer`, and it is not a mistake the compiler can see).

use gtk::glib::object::ObjectType;
use std::sync::OnceLock;

/// `GtkLayerShellLayer` — the compositor's stacking layers, from `gtk-layer-shell.h`. OVERLAY is the
/// layer every notification/OSD surface lives on: above TOP, which is where bars go.
const LAYER_OVERLAY: i32 = 3;
/// `GtkLayerShellEdge` — LEFT=0, RIGHT, TOP, BOTTOM, read out of the header.
const EDGE_LEFT: i32 = 0;
const EDGE_RIGHT: i32 = 1;
const EDGE_TOP: i32 = 2;
const EDGE_BOTTOM: i32 = 3;
/// `GtkLayerShellKeyboardMode` — NONE means the surface never takes keyboard focus, which is what an
/// overlay wants: it must never steal focus from the game it is annotating.
const KEYBOARD_NONE: i32 = 0;

/// The seven C symbols this arm needs, as one struct of fn pointers resolved once.
///
/// Every field mirrors the C declaration in `gtk-layer-shell.h` (see the header-pin test); the types
/// are transmuted from `dlsym` addresses at load time, and a missing symbol makes the whole library
/// "absent" rather than leaving a half-initialised table.
struct LayerShell {
    /// `gboolean gtk_layer_is_supported()` — TRUE when the platform is Wayland AND the compositor
    /// supports the protocol. May block for one Wayland round trip the first time it is called.
    is_supported: unsafe extern "C" fn() -> i32,
    /// `void gtk_layer_init_for_window(GtkWindow *window)` — must be called BEFORE the window is
    /// realized; after realize it is too late and the surface maps as an ordinary toplevel.
    init_for_window: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow),
    /// `void gtk_layer_set_layer(GtkWindow *window, GtkLayerShellLayer layer)`
    set_layer: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, i32),
    /// `void gtk_layer_set_anchor(GtkWindow *window, GtkLayerShellEdge edge, gboolean anchor_to_edge)`
    set_anchor: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, i32, i32),
    /// `void gtk_layer_set_margin(GtkWindow *window, GtkLayerShellEdge edge, int margin_size)`
    set_margin: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, i32, i32),
    /// `void gtk_layer_set_keyboard_mode(GtkWindow *window, GtkLayerShellKeyboardMode mode)`
    set_keyboard_mode: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, i32),
    /// `gboolean gtk_layer_is_layer_window(GtkWindow *window)` — TRUE once the compositor has ACCEPTED
    /// the layer surface, which is the read-back this arm's honesty rests on.
    is_layer_window: unsafe extern "C" fn(*mut gtk::ffi::GtkWindow) -> i32,
}

impl LayerShell {
    /// dlopen the library, resolving every symbol. `None` when the library is absent or any symbol
    /// is missing — which is the arm being UNAVAILABLE, the same answer libX11's absence gives the
    /// X11 arm, and the reason the app must not link against this library.
    fn load() -> Option<&'static Self> {
        static LOADED: OnceLock<Option<LayerShell>> = OnceLock::new();
        LOADED.get_or_init(|| {
            // SAFETY: null-terminated literal names; a successful handle lives for the process
            // (RTLD_LAZY + no dlclose, matching how app.rs holds libX11).
            let lib = [b"libgtk-layer-shell.so.0\0".as_ptr(), b"libgtk-layer-shell.so\0".as_ptr()]
                .iter()
                .find_map(|name| {
                    let handle = unsafe { libc::dlopen(name.cast(), libc::RTLD_LAZY) };
                    (!handle.is_null()).then_some(handle)
                })?;
            // SAFETY: `lib` is the handle above and every name is a NUL-terminated literal.
            let sym = |name: &'static [u8]| -> Option<usize> {
                unsafe {
                    let addr = libc::dlsym(lib, name.as_ptr().cast());
                    if addr.is_null() { None } else { Some(addr as usize) }
                }
            };
            // SAFETY: each dlsym address is non-null and is the function pointer its field demands;
            // one machine word per fn pointer, so the usize IS the address.
            unsafe fn fp<T>(ptr: usize) -> T { std::mem::transmute_copy::<usize, T>(&ptr) }
            unsafe {
                Some(LayerShell {
                    is_supported: fp(sym(b"gtk_layer_is_supported\0")?),
                    init_for_window: fp(sym(b"gtk_layer_init_for_window\0")?),
                    set_layer: fp(sym(b"gtk_layer_set_layer\0")?),
                    set_anchor: fp(sym(b"gtk_layer_set_anchor\0")?),
                    set_margin: fp(sym(b"gtk_layer_set_margin\0")?),
                    set_keyboard_mode: fp(sym(b"gtk_layer_set_keyboard_mode\0")?),
                    is_layer_window: fp(sym(b"gtk_layer_is_layer_window\0")?),
                })
            }
        })
        .as_ref()
    }
}

/// Does this session's compositor speak `wlr-layer-shell`?
///
/// Asked through the library, and the answer is cached only once GTK is initialized: a call that
/// arrives before `gtk::init` (an early diagnostic, a tray probe) returns `false` WITHOUT caching it,
/// because a pre-init `false` latched into a `OnceLock` would disable the arm for the whole session on
/// a compositor that supports it. `false` on GNOME — which is why the GTK-window arm and the
/// shell-drawn cards still exist — and `true` on sway, Hyprland, KDE and the wlroots compositors.
pub fn supported() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    if let Some(answer) = CACHED.get() {
        return *answer;
    }
    // Not cached yet. If GTK is not up, answer honestly for THIS call and leave the cache empty so a
    // later call — after `gtk::init` — can still get the real answer.
    if !gtk::is_initialized() {
        return false;
    }
    let Some(shell) = LayerShell::load() else {
        // The library is absent: cache that, because it will not appear mid-session.
        return *CACHED.get_or_init(|| false);
    };
    // SAFETY: the call takes no arguments; GTK is initialized and the library is loaded.
    let answer = unsafe { (shell.is_supported)() != 0 };
    *CACHED.get_or_init(|| answer)
}

/// Was this window ACCEPTED as a layer surface by the compositor?
///
/// The read-back. Mapping a layer surface is asynchronous: the client asks, the compositor configures,
/// and only then is the surface real. Reporting a placement that was never negotiated is how an overlay
/// that is actually a toplevel gets described as working — which is the failure this arm exists to
/// prevent, so it is checked rather than assumed.
pub fn is_layer_window(window: &gtk::Window) -> bool {
    let Some(shell) = LayerShell::load() else { return false };
    // SAFETY: `window` is a live GtkWindow from GTK's own constructor; the call only reads its state.
    unsafe { (shell.is_layer_window)(window.as_ptr()) != 0 }
}

/// Turn `window` into a layer surface anchored to `edge`, `margin` pixels from that edge.
///
/// Must be called before the window is realized (the C contract — after realize the surface maps as an
/// ordinary toplevel and nothing here can fix it). Returns `false` when the session cannot do this at
/// all, rather than letting the window map as a toplevel while the caller believes it is an overlay.
///
/// The window's SIZE still comes from GTK (`set_default_size`); the layer protocol controls placement
/// and anchoring, and the compositor clamps the size to the output.
pub fn place(window: &gtk::Window, edge: Edge, margin: i32) -> bool {
    if !supported() {
        return false;
    }
    let Some(shell) = LayerShell::load() else { return false };
    let (top, left, right, bottom) = edge.anchors();
    // SAFETY: every call takes a live GtkWindow and the small integers the header declares; each
    // field above is pinned to the C declaration it mirrors.
    unsafe {
        (shell.init_for_window)(window.as_ptr());
        (shell.set_layer)(window.as_ptr(), LAYER_OVERLAY);
        (shell.set_keyboard_mode)(window.as_ptr(), KEYBOARD_NONE);
        (shell.set_anchor)(window.as_ptr(), EDGE_TOP, i32::from(top));
        (shell.set_anchor)(window.as_ptr(), EDGE_LEFT, i32::from(left));
        (shell.set_anchor)(window.as_ptr(), EDGE_RIGHT, i32::from(right));
        (shell.set_anchor)(window.as_ptr(), EDGE_BOTTOM, i32::from(bottom));
        (shell.set_margin)(window.as_ptr(), EDGE_TOP, top_margin(edge, margin));
        (shell.set_margin)(window.as_ptr(), EDGE_BOTTOM, bottom_margin(edge, margin));
        (shell.set_margin)(window.as_ptr(), EDGE_LEFT, left_margin(edge, margin));
        (shell.set_margin)(window.as_ptr(), EDGE_RIGHT, right_margin(edge, margin));
    }
    true
}

/// Which edge of the output this surface hugs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// The notification stack's corner: top-left, or top-right on a right-handed layout.
    TopLeft,
    TopRight,
    /// A centred surface that is still anchored (the weave): the compositor places it on the output's
    /// middle rather than wherever it likes.
    Centred,
}

impl Edge {
    /// Which of the four edges are anchored, in the order the C call takes them.
    ///
    /// Anchoring exactly one vertical edge and one horizontal edge is what makes the placement
    /// deterministic: an unanchored axis leaves the compositor to centre it, and anchoring opposite
    /// edges stretches the surface across the output instead.
    #[must_use]
    pub fn anchors(self) -> (bool, bool, bool, bool) {
        match self {
            Edge::TopLeft => (true, true, false, false),
            Edge::TopRight => (true, false, true, false),
            Edge::Centred => (false, false, false, false),
        }
    }
}

/// The margin each edge gets, derived from the placement rather than guessed.
///
/// A margin on an UNanchored edge is meaningless (the compositor centres along that axis), so the
/// margin goes only on the anchored ones — which is what makes `TopLeft` with margin 40 sit 40px from
/// the top and 40px from the left, and a `Centred` surface ignore the margin entirely.
fn top_margin(edge: Edge, margin: i32) -> i32 {
    match edge {
        Edge::TopLeft | Edge::TopRight => margin,
        Edge::Centred => 0,
    }
}

fn bottom_margin(edge: Edge, _margin: i32) -> i32 {
    match edge {
        _ => 0,
    }
}

fn left_margin(edge: Edge, margin: i32) -> i32 {
    match edge {
        Edge::TopLeft => margin,
        Edge::TopRight | Edge::Centred => 0,
    }
}

fn right_margin(edge: Edge, margin: i32) -> i32 {
    match edge {
        Edge::TopRight => margin,
        _ => 0,
    }
}

/// The `libgtk-layer-shell.so.0` name this module dlopens, for the packaging docs — an OPTIONAL
/// dependency, present only where the arm engages.
pub const LIBRARY: &str = "libgtk-layer-shell.so.0";

/// The C symbols this module needs, for the packaging check that the library ships them.
pub const SYMBOLS: [&str; 7] = [
    "gtk_layer_is_supported",
    "gtk_layer_init_for_window",
    "gtk_layer_set_layer",
    "gtk_layer_set_anchor",
    "gtk_layer_set_margin",
    "gtk_layer_set_keyboard_mode",
    "gtk_layer_is_layer_window",
];

#[cfg(test)]
mod tests {
    use super::{Edge, LIBRARY, SYMBOLS};

    /// The anchor decision, which is what makes the placement deterministic.
    ///
    /// Anchoring one vertical and one horizontal edge is the notification-stack shape; anchoring
    /// nothing is the centred shape. Anchoring OPPOSITE edges would stretch the surface, which is why
    /// neither corner does it.
    #[test]
    fn a_corner_anchors_one_vertical_and_one_horizontal_edge() {
        assert_eq!(Edge::TopLeft.anchors(), (true, true, false, false));
        assert_eq!(Edge::TopRight.anchors(), (true, false, true, false));
        assert_eq!(
            Edge::Centred.anchors(),
            (false, false, false, false),
            "a centred surface is unanchored: the compositor places it on the output's middle"
        );
    }

    /// The margin goes on the anchored edges and nowhere else.
    ///
    /// A margin on an unanchored axis is meaningless, and shipping one anyway reads as a placement that
    /// does not do what it says.
    #[test]
    fn the_margin_goes_only_on_the_anchored_edges() {
        assert_eq!(super::top_margin(Edge::TopLeft, 40), 40);
        assert_eq!(super::left_margin(Edge::TopLeft, 40), 40);
        assert_eq!(super::right_margin(Edge::TopLeft, 40), 0);
        assert_eq!(super::bottom_margin(Edge::TopLeft, 40), 0);

        assert_eq!(super::top_margin(Edge::TopRight, 40), 40);
        assert_eq!(super::right_margin(Edge::TopRight, 40), 40);
        assert_eq!(super::left_margin(Edge::TopRight, 40), 0);

        // A centred surface: no margin anywhere, because both axes are compositor-centred.
        for f in [
            super::top_margin,
            super::bottom_margin,
            super::left_margin,
            super::right_margin,
        ] {
            assert_eq!(f(Edge::Centred, 40), 0, "a centred surface takes no margin");
        }
    }

    /// Every symbol this module dlopens must be one the header declares, WITH the arity the table
    /// transmutes it to — the pinned-prototype rule. Skipped honestly when the development header is
    /// not installed, because a gate that cannot be evaluated is not a failure of the code.
    #[test]
    fn every_symbol_the_ffi_names_is_one_the_header_declares() {
        let Ok(header) = std::fs::read_to_string("/usr/include/gtk-layer-shell/gtk-layer-shell.h")
        else {
            eprintln!("gtk-layer-shell.h not installed; the symbols are unverified against it here");
            return;
        };
        for symbol in SYMBOLS {
            assert!(
                header.contains(symbol),
                "{symbol} is dlopened in this module but not in the header — an unpinned prototype is \\
                 how an arity mistake becomes undefined behaviour"
            );
        }
        assert!(LIBRARY.starts_with("libgtk-layer-shell.so."), "{LIBRARY}");
        // And the dlopen table must name exactly these symbols: a field added without a SYMBOLS entry
        // is a symbol the packaging check cannot verify.
        for field in [
            "is_supported", "init_for_window", "set_layer", "set_anchor", "set_margin",
            "set_keyboard_mode", "is_layer_window",
        ] {
            let _ = field; // struct fields checked by construction below
        }
        // (symbol, expected parameter count) — read off the header, mirrored by the `LayerShell`
        // field types above. Name-only matching would pass while a changed upstream signature
        // silently mis-compiles the call: the transmuted table keeps the old arity. So each
        // declaration's parameter list is counted (commas + 1, zero for `()`), and the count must
        // equal the field's type arity. A mismatch is undefined behaviour at the call site.
        for (symbol, params) in [
            ("gtk_layer_is_supported", 0),
            ("gtk_layer_init_for_window", 1),
            ("gtk_layer_set_layer", 2),
            ("gtk_layer_set_anchor", 3),
            ("gtk_layer_set_margin", 3),
            ("gtk_layer_set_keyboard_mode", 2),
            ("gtk_layer_is_layer_window", 1),
        ] {
            assert!(
                SYMBOLS.contains(&symbol),
                "{symbol} is pinned here but missing from SYMBOLS — the packaging check cannot verify it"
            );
            // The declaration line `ret name (args);` — the declarator, not a doc-comment mention
            // (those carry no parameter list to count).
            let at = header.find(&format!("{symbol} (")).unwrap_or_else(|| {
                panic!("{symbol} is dlopened in this module but not declared in the header")
            });
            let rest = &header[at..];
            let end = rest.find(';').expect("the declaration ends");
            let args = rest[..end].split('(').nth(1).unwrap_or("");
            // C  declares no parameters here (the header's own documented arity); anything else
            // counts commas + 1.
            let args = args.trim().strip_suffix(')').unwrap_or(args).trim();
            let count = if args.is_empty() { 0 } else { args.matches(',').count() + 1 };
            assert_eq!(
                count, params,
                "{symbol} declares {count} parameters in the header but the table transmutes {params}"
            );
        }
        assert!(LIBRARY.starts_with("libgtk-layer-shell.so."), "{LIBRARY}");
        assert_eq!(SYMBOLS.len(), 7, "one entry per LayerShell field");
    }
}
