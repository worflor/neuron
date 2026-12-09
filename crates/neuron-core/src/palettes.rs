// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Your palette library: named spectra you saved or were given, in the order you arranged them.
//!
//! A palette is a whole [`Spectrum`] (stops, interpolation, motion, sequence) with a name and where
//! it came from. Using one copies it into a layer; a layer never points back at the library, so
//! editing or deleting a palette changes no saved look (docs/briefs/PALETTES.md, decision 1: copy).
//!
//! The built-in ramps (`spectrum::GRADIENT_PRESETS`) are not in this file; they are shown beside it
//! and can be saved into it as a copy. Everything here is either [`Origin::Mine`] (saved here) or
//! [`Origin::Imported`] (kept from a share, with the sender's credit if they gave one).
//!
//! One file, `palettes.toml` in the run root, in display order. Every change is a whole-file
//! atomic write under one process lock. A malformed entry costs only itself: the file is kept
//! beside itself before the next write, and the other palettes load. Names are unique ignoring
//! case; nothing here ever replaces a palette by name.

use crate::spectrum::Spectrum;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Where a palette came from. Drives the border it wears in the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    /// Saved in this neuron.
    Mine,
    /// Kept from someone's share.
    Imported,
}

/// One saved palette.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub name: String,
    pub origin: Origin,
    /// Who sent it, as they wrote it; only on an imported palette, and never verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    pub spectrum: Spectrum,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "palette")]
    palettes: Vec<Palette>,
}

/// What [`add`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Added {
    /// Saved at this position under this name (a variant if the wanted name was taken).
    Saved { index: usize, name: String },
    /// The same spectrum is already in the library, under this name.
    AlreadyHave { index: usize, name: String },
}

/// The longest a palette's name may be.
pub const MAX_NAME_CHARS: usize = 64;
const MAX_PALETTES: usize = 512;

static LOCK: Mutex<()> = Mutex::new(());

fn path() -> std::path::PathBuf {
    crate::runroot::run_root().join("palettes.toml")
}

/// The library as stored, salvaging entry by entry. A file that isn't TOML at all is an error, so
/// no edit writes the one new palette over all the ones it couldn't read.
fn read() -> Result<Vec<Palette>, String> {
    let p = path();
    let Some(table) = crate::salvage::read_preserving(&p, |s| toml::from_str::<toml::Table>(s).ok()) else {
        return if p.exists() {
            Err(format!("{} couldn't be read (a copy is kept beside it); fix or remove it to change your palettes", p.display()))
        } else {
            Ok(Vec::new())
        };
    };
    let entries = table.get("palette").and_then(toml::Value::as_array).cloned().unwrap_or_default();
    let mut out = Vec::new();
    let mut lost = false;
    for e in entries {
        match e.try_into::<Palette>() {
            Ok(pal) if valid_name(&pal.name).is_ok() => out.push(pal),
            _ => lost = true,
        }
    }
    if lost {
        if let Ok(bytes) = std::fs::read(&p) {
            crate::salvage::backup_degraded_bytes(&p, &bytes);
        }
    }
    Ok(out)
}

fn write(palettes: &[Palette]) -> Result<(), String> {
    let body = toml::to_string_pretty(&File { palettes: palettes.to_vec() }).map_err(|e| e.to_string())?;
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    crate::salvage::atomic_write(&p, body.as_bytes()).map_err(|e| format!("{}: {e}", p.display()))
}

fn edit<T>(f: impl FnOnce(&mut Vec<Palette>) -> Result<T, String>) -> Result<T, String> {
    let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut all = read()?;
    let out = f(&mut all)?;
    write(&all)?;
    Ok(out)
}

/// The library, in display order.
#[must_use]
pub fn list() -> Vec<Palette> {
    let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    read().unwrap_or_default()
}

fn valid_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("a palette needs a name".into());
    }
    if n.chars().count() > MAX_NAME_CHARS {
        return Err(format!("a palette name is at most {MAX_NAME_CHARS} characters"));
    }
    if crate::share::holds_hidden(n, false) {
        return Err("a palette name can't hold hidden or control characters".into());
    }
    Ok(n.to_string())
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn position(all: &[Palette], name: &str) -> Result<usize, String> {
    all.iter().position(|p| same_name(&p.name, name)).ok_or_else(|| format!("no palette '{}'", name.trim()))
}

fn free_name(all: &[Palette], wanted: &str, except: Option<usize>) -> String {
    let taken = |n: &str| all.iter().enumerate().any(|(i, p)| Some(i) != except && same_name(&p.name, n));
    if !taken(wanted) {
        return wanted.to_string();
    }
    // the numbered variant still has to be a valid name, so a long one gives up characters for it
    (2..10_000)
        .map(|i| {
            let suffix = format!(" {i}");
            let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
            let stem: String = wanted.chars().take(room).collect();
            format!("{}{suffix}", stem.trim_end())
        })
        .find(|n| !taken(n))
        .unwrap_or_else(|| wanted.to_string())
}

/// The behaviour of a spectrum, for recognising the same palette under another name.
fn identity(spectrum: &Spectrum) -> Vec<u8> {
    serde_json::to_vec(spectrum).unwrap_or_default()
}

/// Check a spectrum is one a layer can use, the way the stack would judge it.
fn validate(spectrum: &Spectrum) -> Result<(), String> {
    let layer = crate::pattern::LayerDef { pattern: "uniform".into(), spectrum: spectrum.clone(), ..Default::default() };
    let issues = crate::layers::check_stack(std::slice::from_ref(&layer));
    if crate::authoring::has_errors(&issues) {
        return Err(issues.iter().map(|i| i.message.as_str()).collect::<Vec<_>>().join("; "));
    }
    Ok(())
}

/// Add a palette at the end. The same spectrum already in the library is reported, not doubled;
/// a taken name gets the next free variant ("dusk 2").
pub fn add(name: &str, spectrum: &Spectrum, origin: Origin, credit: Option<&str>) -> Result<Added, String> {
    let name = valid_name(name)?;
    validate(spectrum)?;
    let credit = credit.map(str::trim).filter(|c| !c.is_empty()).map(|c| c.chars().take(128).collect::<String>());
    edit(|all| {
        let id = identity(spectrum);
        if let Some(i) = all.iter().position(|p| identity(&p.spectrum) == id) {
            return Ok(Added::AlreadyHave { index: i, name: all[i].name.clone() });
        }
        if all.len() >= MAX_PALETTES {
            return Err(format!("the library holds at most {MAX_PALETTES} palettes"));
        }
        let name = free_name(all, &name, None);
        all.push(Palette { name: name.clone(), origin, credit, spectrum: spectrum.clone() });
        Ok(Added::Saved { index: all.len() - 1, name })
    })
}

/// What [`add`] would do, without writing.
pub fn plan_add(name: &str, spectrum: &Spectrum) -> Result<Added, String> {
    let name = valid_name(name)?;
    validate(spectrum)?;
    let all = list();
    let id = identity(spectrum);
    if let Some(i) = all.iter().position(|p| identity(&p.spectrum) == id) {
        return Ok(Added::AlreadyHave { index: i, name: all[i].name.clone() });
    }
    if all.len() >= MAX_PALETTES {
        return Err(format!("the library holds at most {MAX_PALETTES} palettes"));
    }
    Ok(Added::Saved { index: all.len(), name: free_name(&all, &name, None) })
}

/// Rename a palette. A name another palette has is refused rather than taken over.
pub fn rename(name: &str, to: &str) -> Result<String, String> {
    let to = valid_name(to)?;
    edit(|all| {
        let i = position(all, name)?;
        if all.iter().enumerate().any(|(j, p)| j != i && same_name(&p.name, &to)) {
            return Err(format!("there's already a palette called '{to}'"));
        }
        all[i].name.clone_from(&to);
        Ok(to)
    })
}

/// Delete a palette. Layers that used it keep their copy.
pub fn delete(name: &str) -> Result<Palette, String> {
    edit(|all| {
        let i = position(all, name)?;
        Ok(all.remove(i))
    })
}

/// Move a palette to `to` (clamped to the ends). Returns where it landed.
pub fn move_to(name: &str, to: usize) -> Result<usize, String> {
    edit(|all| {
        let i = position(all, name)?;
        let p = all.remove(i);
        let at = to.min(all.len());
        all.insert(at, p);
        Ok(at)
    })
}

/// A palette by name.
#[must_use]
pub fn get(name: &str) -> Option<Palette> {
    list().into_iter().find(|p| same_name(&p.name, name))
}

/// The built-in ramps as whole spectra, by name, in their shelf order.
#[must_use]
pub fn built_in() -> Vec<(String, Spectrum)> {
    (0..crate::spectrum::GRADIENT_PRESETS.len())
        .filter_map(|i| {
            let pal = crate::spectrum::gradient_preset(i)?;
            Some((crate::spectrum::GRADIENT_PRESETS[i].0.to_string(), Spectrum::from_palette(pal)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(seed: u8) -> Spectrum {
        Spectrum::gradient(vec![
            crate::lighting::Rgb::new(seed, 0, 0),
            crate::lighting::Rgb::new(0, seed, 255),
        ])
    }

    #[test]
    fn a_library_keeps_names_order_and_provenance() {
        let _root = crate::authoring::test_run_root();
        assert!(list().is_empty());
        assert_eq!(add("Dusk", &ramp(10), Origin::Mine, None).unwrap(), Added::Saved { index: 0, name: "Dusk".into() });
        assert_eq!(add("dusk", &ramp(20), Origin::Imported, Some("Mira")).unwrap(), Added::Saved { index: 1, name: "dusk 2".into() });
        assert_eq!(add("anything", &ramp(10), Origin::Mine, None).unwrap(), Added::AlreadyHave { index: 0, name: "Dusk".into() });
        add("Sea", &ramp(30), Origin::Mine, None).unwrap();
        let names: Vec<String> = list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Dusk", "dusk 2", "Sea"]);
        assert_eq!(get("DUSK 2").unwrap().origin, Origin::Imported);
        assert_eq!(get("dusk 2").unwrap().credit.as_deref(), Some("Mira"));

        assert_eq!(move_to("Sea", 0).unwrap(), 0);
        assert_eq!(move_to("dusk", 99).unwrap(), 2);
        let names: Vec<String> = list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Sea", "dusk 2", "Dusk"]);

        assert!(rename("Sea", "DUSK").is_err(), "a rename never takes another palette's name");
        assert_eq!(rename("Sea", "  Shallows ").unwrap(), "Shallows");
        assert_eq!(delete("dusk 2").unwrap().origin, Origin::Imported);
        let names: Vec<String> = list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Shallows", "Dusk"]);
        assert!(delete("nope").is_err());

        // a taken name at the length limit still gets a numbered variant that fits
        let long = "z".repeat(MAX_NAME_CHARS);
        add(&long, &ramp(40), Origin::Mine, None).unwrap();
        let Added::Saved { name, .. } = add(&long, &ramp(41), Origin::Imported, None).unwrap() else { panic!("a second look keeps") };
        assert!(name.ends_with(" 2") && name.chars().count() <= MAX_NAME_CHARS, "{name}");
        assert!(list().iter().any(|p| p.name == name), "the variant is still in the library when read back");
    }

    #[test]
    fn one_bad_entry_costs_only_itself() {
        let _root = crate::authoring::test_run_root();
        add("Dusk", &ramp(10), Origin::Mine, None).unwrap();
        let mut text = std::fs::read_to_string(path()).unwrap();
        text.push_str("\n[[palette]]\nname = \"broken\"\norigin = \"from-the-future\"\n");
        std::fs::write(path(), &text).unwrap();
        assert_eq!(list().len(), 1);
        add("Sea", &ramp(30), Origin::Mine, None).unwrap();
        let backups = std::fs::read_dir(path().parent().unwrap()).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("palettes.toml.")).count();
        assert!(backups >= 1, "the damaged file was kept before the next write");
    }

    #[test]
    fn a_file_that_isnt_toml_is_never_written_over() {
        let _root = crate::authoring::test_run_root();
        add("Dusk", &ramp(10), Origin::Mine, None).unwrap();
        add("Sea", &ramp(30), Origin::Mine, None).unwrap();
        let mut text = std::fs::read_to_string(path()).unwrap();
        text.insert_str(0, "[[palette\n");
        std::fs::write(path(), &text).unwrap();
        assert!(list().is_empty());
        assert!(add("Moss", &ramp(50), Origin::Mine, None).is_err(), "an edit over an unreadable library");
        assert!(rename("Dusk", "Dawn").is_err() && delete("Sea").is_err());
        assert_eq!(std::fs::read_to_string(path()).unwrap(), text, "the user's palettes are still there to fix");
    }

    #[test]
    fn built_ins_are_whole_spectra_with_names() {
        let b = built_in();
        assert_eq!(b.len(), crate::spectrum::GRADIENT_PRESETS.len());
        assert_eq!(b[1].0, "fire");
        assert!(validate(&b[0].1).is_ok());
    }
}
