// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! `neuron share`: make a share code from a saved effect or a layer's spectrum, read one without
//! keeping anything, and keep a shared effect as a new saved effect. The codec, validation and the
//! never-replace rule are `neuron::share`'s; this is its command line.

use crate::{live, out};
use anyhow::{bail, Result};
use clap::Subcommand;
use neuron::share::{self, Creation, Kept, Plan, Share};
use serde_json::json;

#[derive(Subcommand)]
pub enum ShareCmd {
    /// Make a share code or link from a saved effect
    Effect {
        /// the effect's slug or name (`neuron lighting saved list`)
        slug: String,
        /// who made it, as it should read on the other end (optional)
        #[arg(long)]
        credit: Option<String>,
        /// a line to send with it (optional)
        #[arg(long)]
        note: Option<String>,
        /// also write it as a .neuronshare file
        #[arg(long)]
        file: Option<String>,
        /// print a link (opens in a browser, with or without neuron) instead of the bare code
        #[arg(long)]
        link: bool,
    },
    /// Make a share code from a palette (yours, one you kept, or a built-in ramp)
    Palette {
        /// the palette's name (`neuron palette list`)
        name: String,
        #[arg(long)]
        credit: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        link: bool,
    },
    /// Make a share code from one layer's spectrum
    Spectrum {
        /// the layer's index in the stack (`neuron lighting stack list`)
        index: usize,
        #[command(flatten)]
        target: crate::light::TargetArgs,
        /// a name for it (default: the layer's pattern)
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        credit: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        link: bool,
    },
    /// Read a share and say what it holds and needs; keeps nothing
    Inspect {
        /// a share code or link, `@file` (a .neuronshare or saved-effect file) or `-` for stdin
        input: String,
    },
    /// Keep a share: an effect as a new saved effect, a spectrum as a palette; never replaces one
    Keep {
        /// a share code or link, `@file` or `-`
        input: String,
        /// save it under this name instead of the one it came with
        #[arg(long)]
        name: Option<String>,
        /// say what keeping would do, and write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

/// Read the input argument, bounded: a share is at most a few MiB of text in any carrier.
fn read_input(arg: &str) -> Result<String> {
    use std::io::Read as _;
    const LIMIT: u64 = 4 << 20;
    let mut text = String::new();
    if arg == "-" {
        std::io::stdin().take(LIMIT + 1).read_to_string(&mut text)?;
    } else if let Some(path) = arg.strip_prefix('@') {
        std::fs::File::open(path)
            .map_err(|e| anyhow::anyhow!("reading {path}: {e}"))?
            .take(LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(|e| anyhow::anyhow!("reading {path}: {e}"))?;
    } else {
        text = arg.to_string();
    }
    if text.len() as u64 > LIMIT {
        bail!("that's more than a share can be");
    }
    Ok(text)
}

fn emit_share(share: &Share, file: Option<&str>, as_link: bool) -> Result<()> {
    let code = share::to_code(share).map_err(anyhow::Error::msg)?;
    let link = format!("{}{code}", share::LINK_BASE);
    if let Some(path) = file {
        let text = share::to_file_text(share).map_err(anyhow::Error::msg)?;
        std::fs::write(path, text.as_bytes()).map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    }
    let fits = code.len() <= share::CODE_COMFORT_CHARS;
    out::emit(
        &json!({
            "kind": share.creation.kind(), "name": share.creation.name(), "code": code, "link": link,
            "characters": code.len(), "fits_a_message": fits, "file": file,
            "content": share::content_id(&share.creation),
        }),
        || {
            println!("{}", if as_link { &link } else { &code });
            if !fits {
                eprintln!("{} characters: long for a chat message; send the file (--file) instead", code.len());
            }
            if let Some(path) = file {
                eprintln!("also written to {path}");
            }
        },
    )
}

pub fn run(cmd: ShareCmd) -> Result<()> {
    match cmd {
        ShareCmd::Effect { slug, credit, note, file, link } => {
            let slug = neuron::user_effects::slug_for(&slug);
            let effect = neuron::user_effects::load(&slug).map_err(anyhow::Error::msg)?;
            emit_share(&Share { creation: Creation::Effect(effect), credit, note }, file.as_deref(), link)
        }
        ShareCmd::Palette { name, credit, note, file, link } => {
            let (name, spectrum) = match neuron::palettes::get(&name) {
                Some(p) => (p.name, p.spectrum),
                None => neuron::palettes::built_in()
                    .into_iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name.trim()))
                    .ok_or_else(|| anyhow::anyhow!("no palette '{}' (`neuron palette list`)", name.trim()))?,
            };
            emit_share(&Share { creation: Creation::Spectrum { name, spectrum }, credit, note }, file.as_deref(), link)
        }
        ShareCmd::Spectrum { index, target, name, credit, note, file, link } => {
            let t = target.target()?;
            let stack = t.load().map_err(anyhow::Error::msg)?;
            let Some(layer) = stack.get(index) else {
                bail!("{} has no layer {index} ({} layers)", t.label(), stack.len());
            };
            let name = name.unwrap_or_else(|| layer.pattern.clone());
            let creation = Creation::Spectrum { name, spectrum: layer.spectrum.clone() };
            emit_share(&Share { creation, credit, note }, file.as_deref(), link)
        }
        ShareCmd::Inspect { input } => {
            let share = share::decode(&read_input(&input)?).map_err(anyhow::Error::msg)?;
            let needs = share::needs(&share);
            let plan = Some(share::plan(&share, None).map_err(anyhow::Error::msg)?);
            let plan_json = match &plan {
                Some(Plan::AlreadySaved { slug }) => json!({ "already_saved": slug }),
                Some(Plan::Save { name, renamed }) => json!({ "would_save_as": name, "renamed": renamed }),
                None => serde_json::Value::Null,
            };
            out::emit(
                &json!({
                    "kind": share.creation.kind(), "name": share.creation.name(),
                    "summary": share::summary(&share), "needs": needs,
                    "credit": share.credit, "note": share.note,
                    "content": share::content_id(&share.creation), "keep": plan_json,
                }),
                || {
                    println!("{}", share::summary(&share));
                    if let Some(c) = &share.credit {
                        println!("  from {c}");
                    }
                    if let Some(n) = &share.note {
                        println!("  \"{n}\"");
                    }
                    for n in &needs {
                        println!("  {n}");
                    }
                    let shelf = match &share.creation {
                        Creation::Effect(_) => "your effects",
                        Creation::Spectrum { .. } => "your palettes",
                    };
                    match &plan {
                        Some(Plan::AlreadySaved { slug }) => println!("  already in {shelf}, as {slug}"),
                        Some(Plan::Save { name, renamed: true }) => println!("  `share keep` adds it to {shelf} as '{name}' (the name is taken)"),
                        Some(Plan::Save { name, .. }) => println!("  `share keep` adds it to {shelf} as '{name}'"),
                        None => {}
                    }
                },
            )
        }
        ShareCmd::Keep { input, name, dry_run } => {
            let share = share::decode(&read_input(&input)?).map_err(anyhow::Error::msg)?;
            if dry_run {
                let plan = share::plan(&share, name.as_deref()).map_err(anyhow::Error::msg)?;
                let (doc, line) = match plan {
                    Plan::AlreadySaved { slug } => (json!({ "already_saved": slug, "dry_run": true }), format!("already saved, as {slug}")),
                    Plan::Save { name, renamed } => (
                        json!({ "would_save_as": name, "renamed": renamed, "dry_run": true }),
                        format!("would save '{name}'"),
                    ),
                };
                out::done(doc, line);
                return Ok(());
            }
            match share::keep(&share, name.as_deref()).map_err(anyhow::Error::msg)? {
                Kept::AlreadySaved { slug } => {
                    out::done(json!({ "already_saved": slug }), format!("already saved, as {slug}"));
                }
                Kept::Saved { slug, name } => {
                    live::finish(json!({ "saved": slug, "name": name }), format!("kept '{name}' as {slug}"));
                }
            }
            Ok(())
        }
    }
}
