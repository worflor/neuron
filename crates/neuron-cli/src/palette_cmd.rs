// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! `neuron palette`: the palette library from a terminal. Save a layer's spectrum, use one in a
//! layer, rename, reorder, delete, and list with provenance. The library and its rules are
//! `neuron::palettes`'; sharing one is `neuron share palette`.

use crate::{live, out};
use anyhow::{bail, Result};
use clap::Subcommand;
use neuron::palettes::{self, Added, Origin};
use serde_json::json;

#[derive(Subcommand)]
pub enum PaletteCmd {
    /// Every palette: the built-in ramps, then yours and the ones you kept, in your order
    List,
    /// A palette's spectrum as JSON (`--spectrum` takes it)
    Show { name: String },
    /// Save a layer's spectrum as a palette
    Save {
        /// a name for it
        name: String,
        /// the layer's index in the stack (`neuron lighting stack list`)
        #[arg(long)]
        layer: usize,
        #[command(flatten)]
        target: crate::light::TargetArgs,
    },
    /// Put a palette (or a built-in ramp) into a layer, as a copy
    Use {
        name: String,
        #[arg(long)]
        layer: usize,
        #[command(flatten)]
        target: crate::light::TargetArgs,
    },
    /// Rename a palette; a name another palette has is refused
    Rename { name: String, to: String },
    /// Move a palette to a position (0 = first)
    Mv { name: String, to: usize },
    /// Delete a palette; layers that used it keep their copy
    Rm {
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

fn origin_word(o: Origin) -> &'static str {
    match o {
        Origin::Mine => "yours",
        Origin::Imported => "imported",
    }
}

/// A library palette or a built-in ramp by name; the library wins a tie.
fn spectrum_named(name: &str) -> Result<neuron::spectrum::Spectrum> {
    if let Some(p) = palettes::get(name) {
        return Ok(p.spectrum);
    }
    palettes::built_in()
        .into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name.trim()))
        .map(|(_, s)| s)
        .ok_or_else(|| anyhow::anyhow!("no palette '{}' (`neuron palette list`)", name.trim()))
}

pub fn run(cmd: PaletteCmd) -> Result<()> {
    match cmd {
        PaletteCmd::List => {
            let built: Vec<_> = palettes::built_in().into_iter().map(|(n, _)| n).collect();
            let mine = palettes::list();
            out::emit(
                &json!({
                    "built_in": built,
                    "library": mine.iter().map(|p| json!({
                        "name": p.name, "origin": origin_word(p.origin), "credit": p.credit,
                        "frames": p.spectrum.seq.len(),
                    })).collect::<Vec<_>>(),
                }),
                || {
                    println!("built in: {}", built.join(", "));
                    if mine.is_empty() {
                        println!("no palettes of your own yet: `neuron palette save NAME --layer N --profile P`");
                    }
                    for (i, p) in mine.iter().enumerate() {
                        let from = p.credit.as_deref().map(|c| format!(", from {c}")).unwrap_or_default();
                        println!("{i:>3}  {}  ({}{from})", p.name, origin_word(p.origin));
                    }
                },
            )
        }
        PaletteCmd::Show { name } => {
            let s = spectrum_named(&name)?;
            out::emit(&json!({ "name": name.trim(), "spectrum": s }), || {
                println!("{}", serde_json::to_string(&s).unwrap_or_default());
            })
        }
        PaletteCmd::Save { name, layer, target } => {
            let t = target.target()?;
            let stack = t.load().map_err(anyhow::Error::msg)?;
            let Some(l) = stack.get(layer) else {
                bail!("{} has no layer {layer} ({} layers)", t.label(), stack.len());
            };
            match palettes::add(&name, &l.spectrum, Origin::Mine, None).map_err(anyhow::Error::msg)? {
                Added::Saved { index, name } => {
                    live::finish(json!({ "saved": name, "index": index }), format!("saved palette '{name}'"));
                }
                Added::AlreadyHave { name, .. } => {
                    out::done(json!({ "already_saved": name }), format!("already in your palettes, as '{name}'"));
                }
            }
            Ok(())
        }
        PaletteCmd::Use { name, layer, target } => {
            let spectrum = spectrum_named(&name)?;
            let t = target.target()?;
            let mut stack = t.load().map_err(anyhow::Error::msg)?;
            let Some(l) = stack.get_mut(layer) else {
                bail!("{} has no layer {layer} ({} layers)", t.label(), stack.len());
            };
            l.spectrum = spectrum;
            t.save(&stack).map_err(anyhow::Error::msg)?;
            live::finish(json!({ "layer": layer, "palette": name.trim() }), format!("layer {layer} now uses '{}'", name.trim()));
            Ok(())
        }
        PaletteCmd::Rename { name, to } => {
            let to = palettes::rename(&name, &to).map_err(anyhow::Error::msg)?;
            live::finish(json!({ "renamed": name.trim(), "to": to }), format!("renamed '{}' to '{to}'", name.trim()));
            Ok(())
        }
        PaletteCmd::Mv { name, to } => {
            let at = palettes::move_to(&name, to).map_err(anyhow::Error::msg)?;
            live::finish(json!({ "moved": name.trim(), "index": at }), format!("moved '{}' to {at}", name.trim()));
            Ok(())
        }
        PaletteCmd::Rm { name, yes } => {
            if !yes {
                let Some(p) = palettes::get(&name) else { bail!("no palette '{}'", name.trim()) };
                bail!("this deletes the palette '{}' ({}); layers that use it keep their copy. add --yes", p.name, origin_word(p.origin));
            }
            let gone = palettes::delete(&name).map_err(anyhow::Error::msg)?;
            live::finish(json!({ "deleted": gone.name }), format!("deleted palette '{}'", gone.name));
            Ok(())
        }
    }
}
