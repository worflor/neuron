// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Your looks, managed where they live: the palette shelf in the spectrum editor, the catalog
//! tiles' right-click actions, and trying or using a share that just arrived.
//!
//! - **Palettes.** The shelf is the built-in ramps, then [`neuron::palettes`] in your order. A chip's
//!   hairline is its provenance (built-in neutral, yours accent, kept from a share listen). Click
//!   puts it in the selected layer; right-click uses, shares, renames, moves or deletes it (a
//!   built-in one can be saved as a copy to edit); `+` keeps the selected layer's palette.
//! - **Tiles.** Right-click loads, layers above or below, copies a share code; a saved look can also
//!   be renamed in place or deleted.
//! - **A received share.** An effect can be tried: it goes on the board as an ordinary lighting
//!   edit, journaled for the status bar's undo, and `put back` restores what was there if nothing
//!   was changed since. A spectrum goes into the selected layer the same way.

use super::{
    edit_active_spectrum, flush_lighting_save, palette_strip_image, preset_layer, refresh_layers, AppWindow,
    ComponentHandle, Model, ModelRc, SharedRt, State, VecModel, RECEIVED_SHARE, USER_TILE_PREFIX,
};
use crate::ui::PaletteChip;
use neuron::palettes::{self, Added, Origin};
use std::cell::RefCell;

/// A chip on the shelf: built-ins first (their index is the gradient preset's), then the library.
enum Chip {
    BuiltIn(usize, String, neuron::spectrum::Spectrum),
    Library(palettes::Palette),
}

fn chips_with_library(lib: Vec<palettes::Palette>) -> Vec<Chip> {
    let mut out: Vec<Chip> = palettes::built_in()
        .into_iter()
        .enumerate()
        .map(|(i, (n, s))| Chip::BuiltIn(i, n, s))
        .collect();
    out.extend(lib.into_iter().map(Chip::Library));
    out
}

fn chips() -> Vec<Chip> {
    chips_with_library(palettes::list())
}

fn chip_at(i: i32) -> Option<Chip> {
    usize::try_from(i).ok().and_then(|i| chips().into_iter().nth(i))
}

/// The chip at row `i`, only if it is still the one the shelf shows there: the library may have
/// changed underneath (the CLI, another window), and an action must never land on its neighbour.
fn shown_chip(app: &AppWindow, i: i32) -> Option<Chip> {
    let shown = usize::try_from(i).ok().and_then(|i| app.global::<State>().get_palette_chips().row_data(i))?;
    let chip = chip_at(i)?;
    let name = match &chip {
        Chip::BuiltIn(_, n, _) => n.as_str(),
        Chip::Library(p) => p.name.as_str(),
    };
    if shown.name.as_str() == name {
        Some(chip)
    } else {
        refresh_palettes(app);
        status(app, "your palettes changed; here they are as they are now");
        None
    }
}

/// Rebuild the shelf's model in place, so rows keep their identity and hover.
pub(crate) fn refresh_palettes(app: &AppWindow) {
    refresh_palettes_with(app, palettes::list());
}

fn refresh_palettes_with(app: &AppWindow, lib: Vec<palettes::Palette>) {
    let rows: Vec<PaletteChip> = chips_with_library(lib)
        .into_iter()
        .map(|c| match c {
            Chip::BuiltIn(_, name, s) => PaletteChip {
                name: name.into(),
                kind: "built-in".into(),
                credit: "".into(),
                swatch: s.seq.first().map(|f| palette_strip_image(&f.palette)).unwrap_or_default(),
            },
            Chip::Library(p) => PaletteChip {
                name: p.name.clone().into(),
                kind: match p.origin {
                    Origin::Mine => "mine",
                    Origin::Imported => "imported",
                }
                .into(),
                credit: p.credit.clone().unwrap_or_default().into(),
                swatch: p.spectrum.seq.first().map(|f| palette_strip_image(&f.palette)).unwrap_or_default(),
            },
        })
        .collect();
    let st = app.global::<State>();
    let model = st.get_palette_chips();
    // a field open on a chip that is no longer the same palette closes rather than act on its neighbour
    let moved = |i: i32| {
        usize::try_from(i).ok().is_some_and(|i| model.row_data(i).map(|c| c.name) != rows.get(i).map(|r| r.name.clone()))
    };
    if moved(st.get_palette_renaming()) {
        st.set_palette_renaming(-1);
    }
    if moved(st.get_palette_noting()) {
        st.set_palette_noting(-1);
    }
    match model.as_any().downcast_ref::<VecModel<PaletteChip>>() {
        Some(m) => {
            // rows update in place and the tail grows or shrinks, so chips keep their hover
            for (i, r) in rows.iter().enumerate() {
                if i < m.row_count() {
                    m.set_row_data(i, r.clone());
                } else {
                    m.push(r.clone());
                }
            }
            while m.row_count() > rows.len() {
                m.remove(m.row_count() - 1);
            }
        }
        None => st.set_palette_chips(ModelRc::new(VecModel::from(rows))),
    }
}

fn status(app: &AppWindow, line: impl Into<String>) {
    app.global::<State>().set_status_line(line.into().into());
}

/// Put a whole spectrum into the selected layer: an ordinary lighting edit.
fn use_spectrum(app: &AppWindow, sh: &SharedRt, spectrum: neuron::spectrum::Spectrum) -> bool {
    if sh.borrow().light_layers.is_empty() {
        return false;
    }
    edit_active_spectrum(app, sh, |sp, _| *sp = spectrum);
    app.global::<State>().set_light_sel_stop(0);
    true
}

/// Copy a share for a chat: a link with the look's name in front (the page it opens shows the look
/// to anyone, with neuron or without), or the bare code. A chat's preview of the link can't show the
/// look (the code is in the fragment, which never reaches the page's server), so the name travels
/// in the message. True when it is on the clipboard.
pub(super) fn copy_share(app: &AppWindow, share: &neuron::share::Share, as_link: bool) -> bool {
    let name = share.creation.name().to_string();
    let made = if as_link {
        neuron::share::to_link(share).map(|link| format!("{name}, made in neuron: {link}"))
    } else {
        neuron::share::to_code(share)
    };
    let what = if as_link { "a link" } else { "a share code" };
    let with = if share.note.is_some() { ", with your note" } else { "" };
    match made {
        Ok(text) if neuron::pocket::copy_text(&text) => {
            super::mark_share_seen(share);
            if text.len() > neuron::share::CODE_COMFORT_CHARS {
                status(app, format!("copied {what} to '{name}'{with}: {} characters, long for a chat (`neuron share` can write a file)", text.len()));
            } else {
                status(app, format!("copied {what} to '{name}'{with}"));
            }
            true
        }
        Ok(_) => {
            status(app, "couldn't reach the clipboard");
            false
        }
        Err(e) => {
            status(app, format!("couldn't share: {e}"));
            false
        }
    }
}

/// The selected layer's palette name, for a palette kept from it.
fn current_name(sh: &SharedRt) -> String {
    let s = sh.borrow();
    s.light_layers
        .get(s.selected_layer)
        .and_then(|l| l.spectrum.seq.get(s.active_frame.min(l.spectrum.seq.len().saturating_sub(1))))
        .map_or_else(|| "palette".into(), |f| neuron::spectrum::palette_name(&f.palette).into_owned())
}

thread_local! {
    /// While a received effect is being tried: the stack it replaced, the stack revision the try
    /// left, so `put back` only restores over an unchanged board, and the device it is on.
    static TRYING: RefCell<Option<(Vec<neuron::pattern::LayerDef>, u64, u16)>> = const { RefCell::new(None) };
}

/// The stack to save for `pid` at revision `rev`: while an untouched try is on the board, the look
/// it replaced, so a quit or crash mid-try never leaves the tried look as the saved one.
pub(super) fn persisted_layers(pid: u16, rev: u64, layers: Vec<neuron::pattern::LayerDef>) -> Vec<neuron::pattern::LayerDef> {
    TRYING.with(|t| match t.borrow().as_ref() {
        Some((was, at, on)) if *at == rev && *on == pid => was.clone(),
        _ => layers,
    })
}

/// A try that was kept: the look stays on the board, and there is nothing left to put back.
pub(super) fn settle_try(app: &AppWindow) {
    TRYING.with(|t| t.borrow_mut().take());
    app.global::<State>().set_share_received_trying(false);
}

/// End a try: put back what it replaced if the board still shows it. `None` when nothing was being
/// tried; `Some(true)` when the old look came back, `Some(false)` when the board had moved on.
pub(super) fn end_try(app: &AppWindow, sh: &SharedRt) -> Option<bool> {
    let (was, rev, _) = TRYING.with(|t| t.borrow_mut().take())?;
    app.global::<State>().set_share_received_trying(false);
    let (now, unchanged, pid, unit) = {
        let s = sh.borrow();
        (s.light_layers.clone(), s.layers_rev == rev, s.rt.selected_pid, s.rt.selected_unit.clone())
    };
    if !unchanged {
        status(app, "the look has changed since the try, so it stays as it is");
        return Some(false);
    }
    {
        let mut s = sh.borrow_mut();
        s.light_transition = neuron::pattern::TransitionHint::Switch;
        s.light_layers.clone_from(&was);
        s.selected_layer = s.light_layers.len().saturating_sub(1);
        s.layers_rev = s.layers_rev.wrapping_add(1);
    }
    refresh_layers(app, sh);
    flush_lighting_save();
    crate::undo::record_lighting(super::LightingCommit { pid, unit, before: now, after: was });
    Some(true)
}

/// The longest note the app lets a share carry: enough for a line to a friend, and it keeps a link
/// comfortable in a chat (the format itself allows 512).
const NOTE_CHARS: usize = 140;

/// A note as typed, trimmed and cut to [`NOTE_CHARS`]; None when there is nothing to send.
fn note_from(text: &str) -> Option<String> {
    let t: String = text.trim().chars().take(NOTE_CHARS).collect();
    (!t.trim().is_empty()).then(|| t.trim_end().to_string())
}

/// A palette chip as a share.
fn chip_share(chip: Chip, note: Option<String>) -> neuron::share::Share {
    let (name, spectrum) = match chip {
        Chip::BuiltIn(_, name, spectrum) => (name, spectrum),
        Chip::Library(p) => (p.name, p.spectrum),
    };
    neuron::share::Share { creation: neuron::share::Creation::Spectrum { name, spectrum }, credit: None, note }
}

/// A catalog tile as a share: a saved effect as it was saved, a built-in look as a one-layer effect
/// named for its tile.
fn tile_share(app: &AppWindow, slug: &str, note: Option<String>) -> Result<neuron::share::Share, String> {
    let effect = if let Some(saved) = slug.strip_prefix(USER_TILE_PREFIX) {
        neuron::user_effects::load(saved)?
    } else {
        let st = app.global::<State>();
        let name = st.get_light_tiles().iter()
            .chain(st.get_light_input_tiles().iter())
            .chain(st.get_light_data_tiles().iter())
            .find(|t| t.slug == slug)
            .map_or_else(|| slug.to_string(), |t| t.name.to_string());
        neuron::user_effects::UserEffect { name, tags: Vec::new(), layers: vec![preset_layer(slug)], origin: None, credit: None }
    };
    Ok(neuron::share::Share { creation: neuron::share::Creation::Effect(effect), credit: None, note })
}

pub(super) fn install(app: &AppWindow, sh: &SharedRt) {
    refresh_palettes(app);
    let st = app.global::<State>();

    {
        let (w, sh) = (app.as_weak(), sh.clone());
        st.on_use_palette(move |i| {
            let Some(app) = w.upgrade() else { return };
            match shown_chip(&app, i) {
                // a built-in ramp keeps the existing gradient behaviour: its stops, motion kept
                Some(Chip::BuiltIn(idx, ..)) => app.global::<State>().invoke_apply_gradient(idx as i32),
                Some(Chip::Library(p)) => {
                    if use_spectrum(&app, &sh, p.spectrum) {
                        status(&app, format!("this layer now uses '{}'", p.name));
                    }
                }
                None => {}
            }
        });
    }
    {
        let (w, sh) = (app.as_weak(), sh.clone());
        st.on_save_palette(move || {
            let Some(app) = w.upgrade() else { return };
            let spectrum = {
                let s = sh.borrow();
                s.light_layers.get(s.selected_layer).map(|l| l.spectrum.clone())
            };
            let Some(spectrum) = spectrum else { return };
            let name = current_name(&sh);
            let w2 = w.clone();
            if let Err(e) = crate::light_metadata::submit(
                move || {
                    let res = palettes::add(&name, &spectrum, Origin::Mine, None);
                    (res, palettes::list())
                },
                move |res| {
                    let Some(app) = w2.upgrade() else { return };
                    let (res, lib) = res;
                    match res {
                        Ok(Added::Saved { name, .. }) => {
                            status(&app, format!("kept '{name}' in your palettes"));
                        }
                        Ok(Added::AlreadyHave { name, .. }) => {
                            status(&app, format!("already in your palettes, as '{name}'"));
                        }
                        Err(e) => status(&app, e),
                    }
                    refresh_palettes_with(&app, lib);
                },
            ) {
                status(&app, format!("palette save not accepted: {e}"));
            }
        });
    }
    {
        let (w, sh) = (app.as_weak(), sh.clone());
        st.on_palette_action(move |i, key| {
            let Some(app) = w.upgrade() else { return };
            let Some(chip) = shown_chip(&app, i) else { return };
            let st = app.global::<State>();
            match (chip, key.as_str()) {
                (Chip::BuiltIn(idx, ..), "use") => st.invoke_apply_gradient(idx as i32),
                (Chip::Library(p), "use") => {
                    if use_spectrum(&app, &sh, p.spectrum) {
                        status(&app, format!("this layer now uses '{}'", p.name));
                    }
                }
                (chip, how @ ("share" | "code")) => {
                    copy_share(&app, &chip_share(chip, None), how == "share");
                }
                (_, "note") => st.set_palette_noting(i),
                (Chip::BuiltIn(_, name, spectrum), "copy") => {
                    let w2 = w.clone();
                    if let Err(e) = crate::light_metadata::submit(
                        move || {
                            let res = palettes::add(&format!("my {name}"), &spectrum, Origin::Mine, None);
                            (res, palettes::list())
                        },
                        move |res| {
                            let Some(app) = w2.upgrade() else { return };
                            let (res, lib) = res;
                            match res {
                                Ok(Added::Saved { name, .. }) => {
                                    status(&app, format!("saved '{name}': right-click it to rename"));
                                }
                                Ok(Added::AlreadyHave { name, .. }) => {
                                    status(&app, format!("already in your palettes, as '{name}'"));
                                }
                                Err(e) => status(&app, e),
                            }
                            refresh_palettes_with(&app, lib);
                        },
                    ) {
                        status(&app, format!("palette copy not accepted: {e}"));
                    }
                    return;
                }
                (Chip::Library(_), "rename") => st.set_palette_renaming(i),
                (Chip::Library(p), dir @ ("earlier" | "later" | "first")) => {
                    let dir = dir.to_string();
                    let name = p.name;
                    let w2 = w.clone();
                    if let Err(e) = crate::light_metadata::submit(
                        move || {
                            let lib = palettes::list();
                            let at = lib.iter().position(|q| q.name == name).unwrap_or(0);
                            let to = match dir.as_str() {
                                "earlier" => at.saturating_sub(1),
                                "later" => at + 1,
                                _ => 0,
                            };
                            let res = palettes::move_to(&name, to);
                            (res, palettes::list())
                        },
                        move |res| {
                            let Some(app) = w2.upgrade() else { return };
                            let (res, lib) = res;
                            if let Err(e) = res {
                                status(&app, e);
                            }
                            refresh_palettes_with(&app, lib);
                        },
                    ) {
                        status(&app, format!("palette move not accepted: {e}"));
                    }
                    return;
                }
                (Chip::Library(p), "delete") => {
                    let name = p.name;
                    let w2 = w.clone();
                    if let Err(e) = crate::light_metadata::submit(
                        move || {
                            let res = palettes::delete(&name);
                            (res, palettes::list())
                        },
                        move |res| {
                            let Some(app) = w2.upgrade() else { return };
                            let (res, lib) = res;
                            match res {
                                Ok(gone) => {
                                    status(
                                        &app,
                                        format!("deleted '{}'; layers that used it keep their copy", gone.name),
                                    );
                                }
                                Err(e) => status(&app, e),
                            }
                            refresh_palettes_with(&app, lib);
                        },
                    ) {
                        status(&app, format!("palette delete not accepted: {e}"));
                    }
                    return;
                }
                _ => {}
            }
            refresh_palettes(&app);
        });
    }
    {
        let w = app.as_weak();
        st.on_share_tile_with_note(move |slug, text| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            st.set_share_noting("".into());
            match tile_share(&app, &slug, note_from(&text)) {
                Ok(share) => {
                    if copy_share(&app, &share, true) {
                        st.set_share_copied(slug);
                    }
                }
                Err(e) => status(&app, format!("couldn't share: {e}")),
            }
        });
    }
    {
        let w = app.as_weak();
        st.on_share_palette_with_note(move |i, text| {
            let Some(app) = w.upgrade() else { return };
            app.global::<State>().set_palette_noting(-1);
            if let Some(chip) = shown_chip(&app, i) {
                copy_share(&app, &chip_share(chip, note_from(&text)), true);
            }
        });
    }
    {
        let w = app.as_weak();
        st.on_rename_palette(move |i, to| {
            let Some(app) = w.upgrade() else { return };
            app.global::<State>().set_palette_renaming(-1);
            let Some(Chip::Library(p)) = shown_chip(&app, i) else {
                refresh_palettes(&app);
                return;
            };
            if to.trim() == p.name {
                refresh_palettes(&app);
                return;
            }
            let from = p.name;
            let to = to.to_string();
            let w2 = w.clone();
            if let Err(e) = crate::light_metadata::submit(
                move || {
                    let res = palettes::rename(&from, &to);
                    (res, palettes::list())
                },
                move |res| {
                    let Some(app) = w2.upgrade() else { return };
                    let (res, lib) = res;
                    match res {
                        Ok(name) => status(&app, format!("renamed to '{name}'")),
                        Err(e) => status(&app, e),
                    }
                    refresh_palettes_with(&app, lib);
                },
            ) {
                status(&app, format!("palette rename not accepted: {e}"));
            }
        });
    }
    {
        let w = app.as_weak();
        st.on_tile_action(move |slug, key| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let saved = slug.strip_prefix(USER_TILE_PREFIX).map(str::to_string);
            match key.as_str() {
                "load" => st.invoke_pick_tile(slug),
                "above" => st.invoke_stack_tile(slug, true),
                "below" => st.invoke_stack_tile(slug, false),
                how @ ("share" | "code") => match tile_share(&app, &slug, None) {
                    Ok(share) => {
                        if copy_share(&app, &share, how == "share") {
                            st.set_share_copied(slug.clone());
                        }
                    }
                    Err(e) => status(&app, format!("couldn't share: {e}")),
                },
                "note" => st.set_share_noting(slug),
                "rename" if saved.is_some() => st.set_effect_renaming(slug),
                "delete" if saved.is_some() => st.invoke_delete_user_effect(slug),
                _ => {}
            }
        });
    }
    {
        let w = app.as_weak();
        st.on_rename_user_effect(move |slug, to| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            st.set_effect_renaming("".into());
            let Some(old) = slug.strip_prefix(USER_TILE_PREFIX).map(str::to_string) else { return };
            let to = to.trim().to_string();
            if to.is_empty() {
                return;
            }
            let weak = app.as_weak();
            let renaming = old.clone();
            let accepted = crate::light_metadata::submit(
                move || neuron::user_effects::rename(&renaming, &to)
                    .map(|new_slug| (new_slug, to, crate::light_metadata::catalog_fresh())),
                move |result| {
                    let Some(app) = weak.upgrade() else { return };
                    let st = app.global::<State>();
                    match result {
                        Ok((new_slug, name, catalog)) => {
                            super::install_saved_catalog(&app, catalog);
                            if st.get_light_user_effect().as_str() == old {
                                st.set_light_user_effect(new_slug.into());
                                st.set_light_effect_name(name.clone().into());
                            }
                            st.set_status_line(format!("renamed to '{name}'").into());
                        }
                        Err(e) => st.set_status_line(format!("rename failed: {e}").into()),
                    }
                },
            );
            if let Err(e) = accepted {
                st.set_status_line(format!("rename not accepted: {e}").into());
            }
        });
    }
    {
        let (w, sh) = (app.as_weak(), sh.clone());
        st.on_try_received_share(move || {
            let Some(app) = w.upgrade() else { return };
            match end_try(&app, &sh) {
                Some(true) => return status(&app, "put back what was there"),
                Some(false) => return,
                None => {}
            }
            let Some(neuron::share::Share { creation: neuron::share::Creation::Effect(effect), .. }) =
                RECEIVED_SHARE.with(|r| r.borrow().as_ref().map(|s| s.share.clone()))
            else {
                return;
            };
            let (was, pid, unit) = {
                let s = sh.borrow();
                (s.light_layers.clone(), s.rt.selected_pid, s.rt.selected_unit.clone())
            };
            let next = match neuron::layers::instantiate(&was, &effect.layers) {
                Ok(layers) => layers,
                Err(e) => return status(&app, e),
            };
            let rev = {
                let mut s = sh.borrow_mut();
                // the board dissolves into the look, as a picked tile does
                s.light_transition = neuron::pattern::TransitionHint::Switch;
                s.light_layers.clone_from(&next);
                s.selected_layer = s.light_layers.len().saturating_sub(1);
                s.active_frame = 0;
                s.layers_rev = s.layers_rev.wrapping_add(1);
                s.layers_rev
            };
            TRYING.with(|t| *t.borrow_mut() = Some((was.clone(), rev, pid)));
            refresh_layers(&app, &sh);
            flush_lighting_save();
            crate::undo::record_lighting(super::LightingCommit { pid, unit, before: was, after: next });
            app.global::<State>().set_share_received_trying(true);
            status(&app, format!("trying '{}'", effect.name));
        });
    }
    {
        let (w, sh) = (app.as_weak(), sh.clone());
        st.on_use_received_share(move || {
            let Some(app) = w.upgrade() else { return };
            if let Some(neuron::share::Share { creation: neuron::share::Creation::Spectrum { name, spectrum }, .. }) =
                RECEIVED_SHARE.with(|r| r.borrow().as_ref().map(|s| s.share.clone()))
            {
                if use_spectrum(&app, &sh, spectrum) {
                    status(&app, format!("this layer now uses '{name}'"));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_untouched_try_is_never_the_saved_look() {
        let mine = vec![neuron::pattern::preset_layer("static").unwrap()];
        let theirs = vec![neuron::pattern::preset_layer("fire").unwrap()];
        TRYING.with(|t| *t.borrow_mut() = Some((mine.clone(), 7, 0x0226)));
        assert_eq!(persisted_layers(0x0226, 7, theirs.clone()), mine, "mid-try, the replaced look is saved");
        assert_eq!(persisted_layers(0x0226, 8, theirs.clone()), theirs, "an edit after the try is saved as is");
        assert_eq!(persisted_layers(0x0084, 7, theirs.clone()), theirs, "another device is unaffected");
        TRYING.with(|t| t.borrow_mut().take());
        assert_eq!(persisted_layers(0x0226, 7, theirs.clone()), theirs, "once kept, the tried look is saved");
    }
}
