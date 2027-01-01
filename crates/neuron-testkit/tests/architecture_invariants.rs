// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Executable Architectural Invariants (Matklad / IronRDP style).
//!
//! These tests encode structural ratchets so Neuron's testability, link-time budget,
//! global-state discipline, and CI least-privilege guarantees cannot silently regress as the
//! workspace grows 2x-5x.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("neuron-testkit lives at crates/neuron-testkit")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Count module-level mutable / interior-mutable `static` singletons outside `#[cfg(test)]`.
/// Read-only `static` lookup tables and function-local statics are excluded so legitimate
/// static data tables never trigger false-positive CI failures.
fn count_non_test_mutable_statics(src_dir: &Path) -> usize {
    const MUT_TOKENS: &[&str] = &[
        "static mut ",
        "Mutex",
        "RwLock",
        "OnceLock",
        "LazyLock",
        "Atomic",
        "Once<",
        "Condvar",
    ];
    let mut files = Vec::new();
    collect_rs_files(src_dir, &mut files);
    let mut total = 0usize;
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let mut pending_cfg_test = false;
        let mut test_brace_depth: usize = 0;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if test_brace_depth > 0 {
                let opens = trimmed.bytes().filter(|&b| b == b'{').count();
                let closes = trimmed.bytes().filter(|&b| b == b'}').count();
                test_brace_depth = test_brace_depth.saturating_add(opens).saturating_sub(closes);
                continue;
            }
            if trimmed.starts_with("#[cfg(test)]") {
                pending_cfg_test = true;
                continue;
            }
            if pending_cfg_test {
                if trimmed.is_empty() || trimmed.starts_with("#[") {
                    continue;
                }
                let opens = trimmed.bytes().filter(|&b| b == b'{').count();
                let closes = trimmed.bytes().filter(|&b| b == b'}').count();
                if opens > 0 {
                    test_brace_depth = opens.saturating_sub(closes);
                    pending_cfg_test = false;
                } else if trimmed.ends_with(';') {
                    // Single-statement `#[cfg(test)]` item (e.g. `static`, `use`, `mod foo;`).
                    pending_cfg_test = false;
                }
                continue;
            }
            let is_module_static = line.starts_with("static ")
                || line.starts_with("pub static ")
                || line.starts_with("pub(crate) static ")
                || line.starts_with("pub(super) static ");
            if is_module_static && MUT_TOKENS.iter().any(|tok| line.contains(tok)) {
                total += 1;
            }
        }
    }
    total
}

/// Ratchet the number of standalone `crates/*/tests/*.rs` integration-test binaries.
/// Each root `.rs` file under `tests/` triggers a separate `rustc` + linker invocation
/// (Matklad's single-integration-test-binary rule). New integration tests should be added as
/// modules inside an existing harness rather than spawning new binaries.
#[test]
fn integration_test_binary_budget_ratchet() {
    let root = repo_root();
    let caps: &[(&str, usize, &str)] = &[
        ("crates/neuron-core/tests", 34, "headless_contracts.rs"),
        ("crates/neuron-testkit/tests", 7, "compat_adoption.rs"),
        ("crates/neuron-host/tests", 4, "full_path.rs"),
        ("crates/neuron-cli/tests", 1, "cli.rs"),
        ("crates/engram/tests", 1, "integration.rs"),
    ];
    for &(rel, max_bins, target_harness) in caps {
        let dir = root.join(rel);
        let count = fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("read {rel}: {e}"))
            .flatten()
            .filter(|e| {
                let p = e.path();
                p.is_file() && p.extension().is_some_and(|ext| ext == "rs")
            })
            .count();
        assert!(
            count <= max_bins,
            "{rel} has {count} standalone integration test binaries (ratchet cap: {max_bins}); \
             add a test module inside `{rel}/{target_harness}` instead of spawning another linked binary"
        );
    }
}

/// Keep `neuron-host` minimal in mutable global state (<= 2 non-test mutable statics),
/// and ratchet `neuron-core` and `neuron-app` so mutable singleton count stays bounded.
#[test]
fn global_static_ratchet() {
    let root = repo_root();
    let host_statics = count_non_test_mutable_statics(&root.join("crates/neuron-host/src"));
    assert!(
        host_statics <= 2,
        "neuron-host mutable global static ratchet exceeded ({host_statics} > 2); prefer owned state over process-global singletons"
    );
    let core_statics = count_non_test_mutable_statics(&root.join("crates/neuron-core/src"));
    assert!(
        core_statics <= 140,
        "neuron-core mutable global static ratchet exceeded ({core_statics} > 140); prefer owned state over process-global singletons"
    );
    let app_statics = count_non_test_mutable_statics(&root.join("crates/neuron-app/src"));
    assert!(
        app_statics <= 135,
        "neuron-app mutable global static ratchet exceeded ({app_statics} > 135); prefer owned state over process-global singletons"
    );
}

/// Every GitHub Actions workflow must explicitly declare a least-privilege top-level `permissions:`
/// block (rejecting `write-all` or top-level `write` scopes; jobs needing elevated scopes must
/// declare them narrowly on that job).
#[test]
fn ci_workflows_declare_explicit_permissions() {
    let wf_dir = repo_root().join(".github/workflows");
    for entry in fs::read_dir(&wf_dir).expect("read .github/workflows").flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "yml" && e != "yaml") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read workflow");
        let lines: Vec<&str> = text.lines().collect();
        let perm_idx = lines.iter().position(|l| l.starts_with("permissions:"));
        let Some(idx) = perm_idx else {
            panic!(
                "{} must declare a top-level `permissions:` block (least-privilege CI invariant)",
                path.display()
            );
        };
        let header_val = lines[idx]["permissions:".len()..].trim();
        assert!(
            !header_val.contains("write-all"),
            "{} must not grant top-level `permissions: write-all`",
            path.display()
        );
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if header_val.is_empty() && matches!(file_name, "ci.yml" | "nightly.yml") {
            for &sub in &lines[idx + 1..] {
                if !sub.starts_with(' ') && !sub.trim().is_empty() && !sub.trim_start().starts_with('#') {
                    break;
                }
                let trimmed = sub.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((_, val)) = trimmed.split_once(':') {
                    let v = val.split('#').next().unwrap_or("").trim();
                    assert!(
                        matches!(v, "read" | "none"),
                        "{} top-level permissions must be read/none (found `{trimmed}`)",
                        path.display()
                    );
                }
            }
        }
    }
}
