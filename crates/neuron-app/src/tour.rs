// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! "show me": a release note walks to the thing it is about. A note names a target with
//! `<!-- show: <id> -->` in `CHANGELOG.md`; the target is a page and the anchor to scroll to on
//! it, and the element there wraps itself in a `TourMark` with the same id
//! (`ui/widgets/tour.slint`), which rings it while the walk is on it. The walk covers every note
//! in the release that has a target, in reading order, and only points: it never changes a
//! setting.

use crate::ui::{AppWindow, NoteRow, State};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;

pub(crate) struct Target {
    pub id: &'static str,
    /// `State.page`.
    pub page: i32,
    /// The SYSTEM group to scroll to (`SettingsPanel::anchor-y`), or "".
    pub jump: &'static str,
}

/// Every place a note can show. A new one also needs its `TourMark` in the UI; a test holds both
/// this list and the changelog to that.
pub(crate) const TARGETS: &[Target] = &[Target { id: "settings.typeface", page: 3, jump: "appearance" }];

pub(crate) fn target(id: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.id == id)
}

thread_local! {
    /// The walk: each stop's target and the lead of the note it belongs to.
    static WALK: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// The stops in a set of notes: every item with a known target, in order.
fn stops(rows: &slint::ModelRc<NoteRow>) -> Vec<(String, String)> {
    rows.iter()
        .filter(|r| target(&r.show).is_some())
        .map(|r| (r.show.to_string(), r.title.trim_end_matches('.').to_string()))
        .collect()
}

fn go(st: &State, step: usize) {
    let Some((id, title)) = WALK.with(|w| w.borrow().get(step).cloned()) else { return end(st) };
    let Some(t) = target(&id) else { return end(st) };
    st.set_update_notes_open(false);
    st.set_tour_page(t.page);
    st.set_page(t.page);
    if !t.jump.is_empty() {
        st.set_system_jump_target(t.jump.into());
    }
    st.set_tour_step(i32::try_from(step).unwrap_or(0));
    st.set_tour_steps(WALK.with(|w| i32::try_from(w.borrow().len()).unwrap_or(0)));
    st.set_tour_title(title.into());
    st.set_tour_at(id.into());
}

fn end(st: &State) {
    WALK.with(|w| w.borrow_mut().clear());
    st.set_tour_at("".into());
    st.set_tour_title("".into());
    st.set_tour_step(0);
    st.set_tour_steps(0);
}

pub fn install(app: &AppWindow) {
    let st = app.global::<State>();
    let w = app.as_weak();
    st.on_tour_show(move |id| {
        let Some(app) = w.upgrade() else { return };
        let st = app.global::<State>();
        // the drawer's notes when the note is there, else the installed version's in SYSTEM
        let walk = [st.get_update_notes(), st.get_installed_notes()]
            .iter()
            .map(stops)
            .find(|s| s.iter().any(|(t, _)| t == id.as_str()))
            .unwrap_or_default();
        let Some(step) = walk.iter().position(|(t, _)| t == id.as_str()) else { return };
        WALK.with(|w| *w.borrow_mut() = walk);
        go(&st, step);
    });
    let w = app.as_weak();
    st.on_tour_next(move || {
        if let Some(app) = w.upgrade() {
            let st = app.global::<State>();
            go(&st, usize::try_from(st.get_tour_step()).unwrap_or(0) + 1);
        }
    });
    let w = app.as_weak();
    st.on_tour_end(move || {
        if let Some(app) = w.upgrade() {
            end(&app.global::<State>());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `show:` and `control:` in the changelog, released or not, names something that exists,
    /// and every target is marked in the UI.
    #[test]
    fn every_show_and_control_in_the_changelog_lands() {
        let md = include_str!("../../../CHANGELOG.md");
        for (key, value) in neuron::update::notes::directives(md) {
            match key.as_str() {
                "show" => assert!(target(&value).is_some(), "CHANGELOG.md shows {value}, which tour::TARGETS does not have"),
                "control" => assert_eq!(value, "typeface", "CHANGELOG.md asks for a {value} control the notes cannot draw"),
                other => panic!("CHANGELOG.md has a `{other}:` directive the notes do not read"),
            }
        }
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let mut sources = String::new();
        let mut dirs = vec![ui];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "slint") {
                    sources.push_str(&std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        for t in TARGETS {
            assert!(sources.contains(&format!("target: \"{}\";", t.id)), "no TourMark marks {}", t.id);
            assert!(t.jump.is_empty() || t.page == 3, "{}: only SYSTEM has jump anchors", t.id);
        }
    }
}
