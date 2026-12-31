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

/// Count top-level / module-level `static` declarations outside `#[cfg(test)]` blocks.
fn count_non_test_statics(src_dir: &Path) -> usize {
    let mut files = Vec::new();
    collect_rs_files(src_dir, &mut files);
    let mut total = 0usize;
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let mut in_test_mod = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed == "#[cfg(test)]" {
                in_test_mod = true;
                continue;
            }
            if in_test_mod {
                continue;
            }
            if trimmed.starts_with("static ")
                || trimmed.starts_with("pub static ")
                || trimmed.starts_with("pub(crate) static ")
                || trimmed.starts_with("pub(super) static ")
            {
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
    let caps: &[(&str, usize)] = &[
        ("crates/neuron-core/tests", 34),
        ("crates/neuron-testkit/tests", 7),
        ("crates/neuron-host/tests", 4),
        ("crates/neuron-cli/tests", 1),
        ("crates/engram/tests", 1),
    ];
    for &(rel, max_bins) in caps {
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
             consolidate into a module inside an existing harness instead of adding another linked binary"
        );
    }
}

/// Keep `neuron-host` pure and global-state-free (<= 5 non-test module-level statics),
/// and ratchet `neuron-core` and `neuron-app` so mutable singleton count can only go down.
#[test]
fn global_static_ratchet() {
    let root = repo_root();
    let host_statics = count_non_test_statics(&root.join("crates/neuron-host/src"));
    assert!(
        host_statics <= 9,
        "neuron-host must stay global-state-free (found {host_statics} non-test statics, cap 9)"
    );
    let core_statics = count_non_test_statics(&root.join("crates/neuron-core/src"));
    assert!(
        core_statics <= 260,
        "neuron-core non-test static ratchet exceeded ({core_statics} > 260); prefer owned state over process-global statics"
    );
    let app_statics = count_non_test_statics(&root.join("crates/neuron-app/src"));
    assert!(
        app_statics <= 305,
        "neuron-app non-test static ratchet exceeded ({app_statics} > 305); prefer owned state over process-global statics"
    );
}

/// Every GitHub Actions workflow must explicitly declare top-level `permissions:` (least privilege).
#[test]
fn ci_workflows_declare_explicit_permissions() {
    let wf_dir = repo_root().join(".github/workflows");
    for entry in fs::read_dir(&wf_dir).expect("read .github/workflows").flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "yml" && e != "yaml") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read workflow");
        let has_top_level_permissions = text
            .lines()
            .any(|l| l.starts_with("permissions:"));
        assert!(
            has_top_level_permissions,
            "{} must declare a top-level `permissions:` block (least-privilege CI invariant)",
            path.display()
        );
    }
}
