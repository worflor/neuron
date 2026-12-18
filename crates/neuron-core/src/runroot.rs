// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The RUN ROOT — the one directory Neuron's runtime config lives in.
//!
//! Two binaries (neuron-app, neuron-cli) share one run folder and one config universe
//! (bindings.toml, cast.toml, gestures.json, profiles/, devices/auto/, …). The process CWD is
//! the USER'S directory, not ours: the tray app can be autostarted from System32, and the CLI
//! runs from whatever shell the user stands in — resolving config against the CWD split the two
//! binaries into different (often stale or empty) config universes. Installed builds use the
//! per-user data directory; a packaged portable build carries a marker and uses its own directory.
//!
//! `NEURON_RUN_DIR` overrides the anchor explicitly (tests isolate into a temp dir; power users
//! can pin a config home), consistent with the app's other `NEURON_*` env switches.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{fs::{File, OpenOptions}, io};

/// Every config entry (file or directory) the run root owns — the ONE list, so the migration in
/// [`adopt_legacy_run_root`] can never drift out of sync with what the path helpers actually
/// write. Ordered roughly by how much a user would miss it.
///
/// Log files are deliberately ABSENT: they are per-run diagnostics, not user data, and copying a
/// stale crash log into a fresh home would misreport the new home's history.
pub const CONFIG_ENTRIES: &[&str] = &[
    "profiles",
    "macros",
    "gestures.json",
    "pockets",
    "strokes",
    "scripts",
    "devices",
    "effects",
    "options",
    "runtime",
    "backups",
    "layouts",
    "models",
    "chroma",
    "screenshots",
    "app.toml",
    "apps.toml",
    "badges.toml",
    "bindings.toml",
    "board.toml",
    "cast.toml",
    "emblems.toml",
    "feel.toml",
    "feel-intent.toml",
    "glance.toml",
    "palettes.toml",
    "twin.knbk",
];

/// Entries whose presence at a destination means a REAL config universe already lives there, so a
/// migration must stand down rather than merge two universes.
///
/// This is [`CONFIG_ENTRIES`] MINUS `runtime/`, and that exclusion is load-bearing. `runtime/` is
/// shared: the run root keeps `twin.knbk` and `pockets/` under it, but the bundled-CPython
/// extraction ([`crate::macros::pyruntime`]) independently materializes the interpreter into
/// `data_local_dir()/neuron/runtime` — which is the SAME directory the run root now resolves to.
/// So a machine that had ever warmed the Python sidecar already had a `runtime/` there, with no
/// config in it at all. Treating that as "already live" aborted the migration silently and started
/// the app on default settings while the user's real config sat untouched in the build tree.
///
/// The rule this encodes: a liveness marker must be something ONLY the config system creates.
const LIVE_MARKERS: &[&str] = &[
    "profiles",
    "macros",
    "gestures.json",
    "pockets",
    "strokes",
    "scripts",
    "devices",
    "effects",
    "options",
    "backups",
    "layouts",
    "models",
    "chroma",
    "screenshots",
    "app.toml",
    "apps.toml",
    "badges.toml",
    "bindings.toml",
    "board.toml",
    "cast.toml",
    "emblems.toml",
    "feel.toml",
    "feel-intent.toml",
    "glance.toml",
    "palettes.toml",
    "twin.knbk",
];

const MIGRATION_MARKER: &str = ".neuron-legacy-migration";
const MIGRATION_LOCK: &str = ".neuron-legacy-migration.lock";
const PORTABLE_MARKER: &str = "portable.flag";

/// The directory every runtime-config path is resolved against. User-supplied CLI path arguments
/// (imports/exports) deliberately do NOT go through here — those stay relative to the user's CWD.
///
/// Resolution order:
///   1. `NEURON_RUN_DIR` when set (read per call, so a test can retarget it).
///   2. The exe's own directory for a portable package carrying [`PORTABLE_MARKER`], or for a
///      sandboxed test binary. This keeps a portable app and CLI in one self-contained universe.
///   3. The per-user data dir (`%LOCALAPPDATA%\neuron` on Windows) for an installed build or a
///      direct run from a cargo build tree.
///
/// The CWD is never an anchor. It is the user's directory, not ours: the tray app can be
/// autostarted from System32 and the CLI runs from whatever shell the user stands in, so
/// resolving against it splits the two binaries into different (often empty) config universes —
/// the exact bug this module exists to prevent. Even the last-resort arm prefers the per-user
/// dir, which both binaries at least agree on.
pub fn run_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("NEURON_RUN_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(resolve_root).clone()
}

/// The exe's directory, or `None` if the platform won't tell us.
fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(std::path::Path::to_path_buf)
}

fn resolve_root() -> PathBuf {
    let Some(dir) = exe_dir() else {
        return user_data_root().unwrap_or_else(|| PathBuf::from("."));
    };
    if portable_home_ok(&dir) {
        return dir;
    }
    // No per-user dir either (a stripped environment with no LOCALAPPDATA): the exe dir is the
    // honest last resort — possibly unwritable, but at least it is the SAME answer in both
    // binaries, which the CWD would not be.
    user_data_root().unwrap_or(dir)
}

/// Does `dir` ask to be the run root (a portable package) while failing the write probe?
fn portable_folder_unwritable(dir: &Path) -> bool {
    build_tree_role(dir).is_none() && dir.join(PORTABLE_MARKER).is_file() && !is_writable(dir)
}

/// Why settings live in the per-user folder though this is a portable copy: its own folder isn't
/// writable. `None` when the run root is where the copy asked for it.
#[must_use]
pub fn portable_fallback_reason() -> Option<&'static str> {
    if std::env::var_os("NEURON_RUN_DIR").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    portable_folder_unwritable(&exe_dir()?).then_some("this portable copy's folder isn't writable, so settings are kept in your user folder")
}

/// Where a build-tree binary sits, when the exe dir is inside a cargo `target/` directory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BuildTreeRole {
    /// `target/release`, `target/debug`, `target/<triple>/release`, … — a real run of the app
    /// straight out of a build tree. Config must NOT live here: it is one `cargo clean` from
    /// gone, and `target/` is gitignored, so nothing else would notice the loss.
    Deployed,
    /// `target/*/deps`, `target/*/examples`, … — a test harness or example binary. These are
    /// throwaway executables whose config must stay SANDBOXED next to them; sending them to the
    /// real per-user config dir would let `cargo test` scribble on the user's actual profiles.
    Sandbox,
}

/// Is `dir` a directory we may keep user config in?
fn portable_home_ok(dir: &Path) -> bool {
    match build_tree_role(dir) {
        Some(BuildTreeRole::Deployed) => false,
        Some(BuildTreeRole::Sandbox) => true,
        // A normal install uses the stable per-user data root even when its binary directory is
        // writable. Only the portable package opts into beside-the-exe state. This preserves
        // settings across installer upgrades and keeps an extracted portable copy self-contained.
        None => dir.join(PORTABLE_MARKER).is_file() && is_writable(dir),
    }
}

/// Classify `dir` against the cargo build layout. `None` when it is not inside a cargo `target/`
/// directory at all.
///
/// A `target` component only counts when its parent holds a `Cargo.toml`, which is the shape
/// cargo builds into — so a user directory that merely happens to be named "target" is not
/// matched and keeps its portable home.
fn build_tree_role(dir: &Path) -> Option<BuildTreeRole> {
    // Cargo keeps test/example/build executables in these conventional leaves even when
    // CARGO_TARGET_DIR points outside the repository. Recognize them before looking for a nearby
    // manifest so a test in an external build cache can never fall through to real user config.
    let leaf_is_scratch = dir
        .file_name()
        .is_some_and(|n| matches!(n.to_str(), Some("deps" | "examples" | "build" | "incremental")));
    if leaf_is_scratch {
        return Some(BuildTreeRole::Sandbox);
    }
    let in_build_tree = dir.ancestors().any(|a| {
        a.file_name().is_some_and(|n| n == "target")
            && a.parent()
                .is_some_and(|p| p.join("Cargo.toml").is_file())
    });
    if !in_build_tree {
        return None;
    }
    // The profile directory itself holds deployed binaries. Cross-compiled layouts
    // (`target/<triple>/release`) classify the same as native ones.
    Some(BuildTreeRole::Deployed)
}

/// Can we create files in `dir`? Probed for real rather than inferred from metadata: on Windows a
/// directory's read-only bit says nothing about the ACL that actually decides, and `Program Files`
/// additionally virtualizes writes for some processes.
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".neuron-write-probe-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// `%LOCALAPPDATA%\neuron` (and the platform equivalents), created if absent.
fn user_data_root() -> Option<PathBuf> {
    let root = dirs::data_local_dir()?.join("neuron");
    std::fs::create_dir_all(&root).ok()?;
    Some(root)
}

/// ONE-TIME MIGRATION off a legacy beside-the-executable or build-tree run root.
///
/// Before v0.1.2, both the Windows installer and self-built binaries kept every config entry beside
/// the executable. The former now uses the per-user data root; the latter could live under
/// `target/release`, where `cargo clean` destroys it. This carries either known legacy layout into
/// the resolved run root the first time the new build starts.
///
/// COPIES rather than moves, deliberately: the old tree stays intact as a de-facto backup, and
/// `cargo clean` reclaims it later at no cost. Runs only when the destination has NO config of its
/// own, so it can never overwrite live data, and is a no-op once it has run (the destination now
/// has config). Call once at startup, BEFORE anything reads config.
///
/// Returns `Some((from, to))` when entries were carried over. An incomplete migration is an
/// error: callers must stop before loading or writing a partial destination.
pub fn adopt_legacy_run_root() -> io::Result<Option<(PathBuf, PathBuf)>> {
    if std::env::var_os("NEURON_RUN_DIR").is_some_and(|v| !v.is_empty()) {
        return Ok(None); // an explicit anchor is the user's choice — never second-guess it
    }
    let root = run_root();
    let Some(exe) = exe_dir() else { return Ok(None) };
    if exe == root {
        return Ok(None); // still a portable home — nothing moved
    }
    if matches!(build_tree_role(&exe), Some(BuildTreeRole::Sandbox)) {
        return Ok(None); // test/example binaries intentionally keep their isolated local state
    }
    let _lock = migration_lock(&root)?;
    let pending = root.join(MIGRATION_MARKER);
    let legacy = if pending.exists() {
        read_migration_source(&pending)?.ok_or_else(|| io::Error::new(
            io::ErrorKind::InvalidData, "legacy migration marker has no source"))?
    } else {
        if LIVE_MARKERS.iter().any(|e| root.join(e).exists()) {
            return Ok(None); // the destination is already live — never clobber it
        }
        let legacy = match build_tree_role(&exe) {
            Some(BuildTreeRole::Deployed) => richest_legacy_home(&exe),
            Some(BuildTreeRole::Sandbox) => None,
            None => legacy_executable_home(&exe),
        };
        let Some(legacy) = legacy else { return Ok(None) };
        legacy
    };
    let carried = migrate_legacy_entries_locked(&root, &legacy, copy_entry)?;
    Ok((carried > 0).then_some((legacy, root)))
}

fn legacy_executable_home(exe: &Path) -> Option<PathBuf> {
    LIVE_MARKERS
        .iter()
        .any(|entry| exe.join(entry).exists())
        .then(|| exe.to_path_buf())
}

fn migration_lock(root: &Path) -> io::Result<File> {
    std::fs::create_dir_all(root)?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(root.join(MIGRATION_LOCK))?;
    file.lock()?;
    Ok(file)
}

fn read_migration_source(marker: &Path) -> std::io::Result<Option<PathBuf>> {
    let value = std::fs::read_to_string(marker)?;
    let path = PathBuf::from(value.trim_end_matches(['\r', '\n']));
    Ok((!path.as_os_str().is_empty()).then_some(path))
}

/// Copy a legacy config tree while leaving a recoverable marker until every entry is complete.
/// An interrupted copy can then resume even though its own partial files make the destination look
/// live. Existing files are still never overwritten by `copy_entry`.
#[cfg(test)]
fn migrate_legacy_entries<F>(root: &Path, legacy: &Path, mut copy: F) -> std::io::Result<usize>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let _lock = migration_lock(root)?;
    migrate_legacy_entries_locked(root, legacy, &mut copy)
}

fn migrate_legacy_entries_locked<F>(root: &Path, legacy: &Path, mut copy: F) -> io::Result<usize>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let marker = root.join(MIGRATION_MARKER);
    if marker.exists() {
        if read_migration_source(&marker)?.as_deref() != Some(legacy) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "a different legacy migration is already pending",
            ));
        }
    } else {
        if LIVE_MARKERS.iter().any(|e| root.join(e).exists()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination already contains live config",
            ));
        }
        std::fs::create_dir_all(root)?;
        let partial = root.join(format!("{MIGRATION_MARKER}.partial-{}", std::process::id()));
        let _ = std::fs::remove_file(&partial);
        std::fs::write(&partial, legacy.to_string_lossy().as_bytes())?;
        if install_without_overwrite(&partial, &marker)? {
            // This process installed the recovery record.
        } else {
            let _ = std::fs::remove_file(&partial);
            if read_migration_source(&marker)?.as_deref() != Some(legacy) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "a different legacy migration is already pending",
                ));
            }
        }
    }

    let mut carried = 0usize;
    for entry in CONFIG_ENTRIES {
        let src = legacy.join(entry);
        if src.exists() {
            copy(&src, &root.join(entry))?;
            carried += 1;
        }
    }
    std::fs::remove_file(marker)?;
    Ok(carried)
}

/// Publish a complete temporary file without replacing a destination another process may have
/// created. A hard link is an atomic no-clobber install on supported filesystems, including NTFS.
/// The temp and destination are siblings, so they share a filesystem. If linking is unsupported,
/// fail the migration rather than risk overwriting a concurrent install.
fn install_without_overwrite(tmp: &Path, dest: &Path) -> std::io::Result<bool> {
    let result = std::fs::hard_link(tmp, dest);

    match result {
        Ok(()) => {
            std::fs::remove_file(tmp)?;
            Ok(true)
        }
        Err(_e) if dest.exists() => {
            let _ = std::fs::remove_file(tmp);
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Which build-tree directory holds the config universe worth carrying forward.
///
/// A repo has TWO of them — `target/release` (the daily-driver install) and `target/debug` (a
/// `cargo run`) — and either binary can be the first to start after an upgrade. Migrating from
/// whichever one happened to run first would be a coin flip that can strand the real config: the
/// destination is only migrated ONCE, so a debug tree getting there first permanently shadows the
/// release tree's profiles.
///
/// So: score every candidate by how much config it actually holds and take the richest, with the
/// running exe's own directory winning ties (it is the one the user just launched).
fn richest_legacy_home(exe: &Path) -> Option<PathBuf> {
    let score = |d: &Path| CONFIG_ENTRIES.iter().filter(|e| d.join(e).exists()).count();
    let mut best = (score(exe), exe.to_path_buf());
    if let Some(target) = exe.parent() {
        for sibling in ["release", "debug"] {
            let dir = target.join(sibling);
            if dir == exe || !dir.is_dir() {
                continue;
            }
            let s = score(&dir);
            if s > best.0 {
                best = (s, dir);
            }
        }
    }
    (best.0 > 0).then_some(best.1)
}

/// Recursive copy of one config entry (file or directory tree), NEVER overwriting.
///
/// The never-overwrite rule matters for the one shared entry, `runtime/`: the destination may
/// already hold the bundled-CPython extraction (see [`LIVE_MARKERS`]), and merging the legacy
/// tree's `runtime/` into it must add the config-owned children (`twin.knbk`, `pockets/`) without
/// stomping an interpreter that is already correct — or anything else that got there first.
fn copy_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_entry(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        if dst.exists() {
            return Ok(()); // something is already there; the migration never clobbers
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut temp_name = std::ffi::OsString::from(".neuron-migrate-");
        temp_name.push(std::process::id().to_string());
        temp_name.push("-");
        temp_name.push(dst.file_name().unwrap_or_default());
        let temp = dst.with_file_name(temp_name);
        let _ = std::fs::remove_file(&temp);
        std::fs::copy(src, &temp)?;
        install_without_overwrite(&temp, dst).map(|_| ())
    }
}

/// RAII pin for `NEURON_RUN_DIR`: sets it to `dir`, restores the PREVIOUS value (or absence)
/// on drop — so a caller-provided run root survives any test that isolates into a temp dir,
/// and early exits/panics restore it too. Env is process-global: unit tests inside this crate
/// must hold `ENV_LOCK` around the pin; single-scenario integration binaries are naturally
/// serialized.
pub struct RunDirPin {
    prev: Option<std::ffi::OsString>,
}

impl RunDirPin {
    #[must_use]
    pub fn to(dir: &std::path::Path) -> Self {
        let prev = std::env::var_os("NEURON_RUN_DIR");
        std::env::set_var("NEURON_RUN_DIR", dir);
        RunDirPin { prev }
    }
}

impl Drop for RunDirPin {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var("NEURON_RUN_DIR", v),
            None => std::env::remove_var("NEURON_RUN_DIR"),
        }
    }
}

/// Env vars are process-global: every test in this crate that mutates `NEURON_RUN_DIR` must hold
/// this lock so parallel tests can't observe each other's override.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// The run-root contract: with `NEURON_RUN_DIR` set, every path resolves under it; without,
    /// under the directory containing the current executable.
    #[test]
    fn run_root_honors_env_override_and_falls_back_to_exe_dir() {
        let _g = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os("NEURON_RUN_DIR");

        let tmp = std::env::temp_dir().join(format!("neuron_runroot_{}", std::process::id()));
        std::env::set_var("NEURON_RUN_DIR", &tmp);
        assert_eq!(run_root(), tmp, "NEURON_RUN_DIR must win when set");
        assert!(
            crate::cast::CastConfig::path().starts_with(&tmp),
            "a config path helper must resolve under the override"
        );

        std::env::remove_var("NEURON_RUN_DIR");
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        assert_eq!(
            run_root(),
            exe_dir,
            "a TEST binary lives in target/*/deps — a sandbox role, so its run root stays beside \
             it and `cargo test` can never reach the user's real config dir"
        );

        match prev {
            Some(v) => std::env::set_var("NEURON_RUN_DIR", v),
            None => std::env::remove_var("NEURON_RUN_DIR"),
        }
    }

    /// A scratch cargo tree: `<root>/Cargo.toml` + `<root>/target/...`, so `build_tree_role`'s
    /// manifest check has something real to find.
    fn cargo_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "neuron_runroot_tree_{}_{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        root
    }

    /// The classification that decides whether config may live beside the exe. The profile dir is
    /// a DEPLOYED run (config must relocate — `cargo clean` would eat it); its `deps`/`examples`
    /// subdirs are throwaway test binaries (config stays sandboxed beside them).
    #[test]
    fn build_tree_role_separates_deployed_runs_from_test_sandboxes() {
        let root = cargo_tree("role");
        let target = root.join("target");

        for profile in ["release", "debug"] {
            assert_eq!(
                build_tree_role(&target.join(profile)),
                Some(BuildTreeRole::Deployed),
                "target/{profile} is a real run of the app — config must not stay there"
            );
        }
        // Cross-compiled layouts classify by the LEAF name, so they read the same as native ones.
        assert_eq!(
            build_tree_role(&target.join("x86_64-pc-windows-msvc").join("release")),
            Some(BuildTreeRole::Deployed),
            "a cross-compiled profile dir is still a deployed run"
        );
        for scratch in ["deps", "examples", "build", "incremental"] {
            assert_eq!(
                build_tree_role(&target.join("debug").join(scratch)),
                Some(BuildTreeRole::Sandbox),
                "target/debug/{scratch} holds throwaway binaries — they keep a local sandbox"
            );
            assert_eq!(
                build_tree_role(&root.with_file_name("external-cargo-cache").join("debug").join(scratch)),
                Some(BuildTreeRole::Sandbox),
                "an external CARGO_TARGET_DIR still keeps its {scratch} binaries sandboxed"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A directory merely NAMED `target` is not a cargo build tree: with no `Cargo.toml` above it
    /// there is nothing to `cargo clean`, so it keeps its portable home.
    #[test]
    fn a_target_named_dir_without_a_manifest_is_not_a_build_tree() {
        let root = std::env::temp_dir().join(format!("neuron_runroot_named_{}", std::process::id()));
        let dir = root.join("target").join("release");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            build_tree_role(&dir),
            None,
            "no manifest above `target` → not cargo's build output"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A normal writable directory is still an installed-style home. The package marker is the
    /// explicit portable contract, and the marked directory must also be writable.
    #[test]
    fn portable_home_needs_the_package_marker_and_a_writable_dir() {
        let dir = std::env::temp_dir().join(format!("neuron_runroot_w_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!portable_home_ok(&dir), "an installed build uses the per-user data root");
        std::fs::write(dir.join(PORTABLE_MARKER), "portable\n").unwrap();
        assert!(portable_home_ok(&dir), "the packaged marker opts into beside-the-exe state");
        assert!(
            !portable_home_ok(&dir.join("does-not-exist")),
            "a directory we cannot create files in is never a home"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_portable_copy_that_can_be_written_or_isnt_portable_is_not_a_fallback() {
        let dir = std::env::temp_dir().join(format!("neuron_runroot_fb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!portable_folder_unwritable(&dir), "no marker: an ordinary install");
        std::fs::write(dir.join(PORTABLE_MARKER), "portable\n").unwrap();
        assert!(!portable_folder_unwritable(&dir), "marked and writable: the copy is its own home");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v011_installer_directory_is_a_legacy_config_home() {
        let base = std::env::temp_dir().join(format!(
            "neuron_runroot_v011_install_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("profiles")).unwrap();
        std::fs::create_dir_all(base.join("macros").join("scripts")).unwrap();
        std::fs::write(base.join("app.toml"), "profile = 'main'\n").unwrap();
        std::fs::write(base.join("profiles").join("main.toml"), "name = 'main'\n").unwrap();
        std::fs::write(
            base.join("macros").join("scripts").join("daily.py"),
            "def macro(ctx):\n    return 1\n",
        )
        .unwrap();

        assert_eq!(legacy_executable_home(&base), Some(base.clone()));
        let dest = base.with_file_name(format!(
            "neuron_runroot_v012_data_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dest);
        assert!(migrate_legacy_entries(&dest, &base, copy_entry).unwrap() >= 3);
        assert_eq!(
            std::fs::read_to_string(dest.join("app.toml")).unwrap(),
            "profile = 'main'\n"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("profiles").join("main.toml")).unwrap(),
            "name = 'main'\n"
        );
        assert!(dest.join("macros").join("scripts").join("daily.py").is_file());
        assert!(!base.join(PORTABLE_MARKER).exists(), "v0.1.1 had no portable marker");

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&dest);
    }

    /// The migration carries a nested config tree across, and is a NO-OP once the destination has
    /// config of its own — it must never overwrite live data.
    #[test]
    fn legacy_adoption_copies_once_and_never_clobbers() {
        let legacy = cargo_tree("adopt").join("target").join("release");
        std::fs::create_dir_all(legacy.join("profiles")).unwrap();
        std::fs::write(legacy.join("app.toml"), "old = true\n").unwrap();
        std::fs::write(legacy.join("profiles").join("gui.rules.toml"), "rules = []\n").unwrap();

        let dest = std::env::temp_dir().join(format!("neuron_runroot_dest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();

        // The pure half of the migration, driven directly so the test needs no exe relocation.
        let carried = CONFIG_ENTRIES
            .iter()
            .filter(|e| legacy.join(e).exists())
            .filter(|e| copy_entry(&legacy.join(e), &dest.join(e)).is_ok())
            .count();
        assert_eq!(carried, 2, "app.toml + the profiles/ tree");
        assert_eq!(
            std::fs::read_to_string(dest.join("profiles").join("gui.rules.toml")).unwrap(),
            "rules = []\n",
            "a nested config file must survive the copy"
        );

        // The guard the real entry point applies: a destination that already has config is live.
        assert!(
            CONFIG_ENTRIES.iter().any(|e| dest.join(e).exists()),
            "the populated destination must now read as live, so adoption stands down"
        );

        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn interrupted_migration_resumes_without_overwriting_live_destination_files() {
        let base = std::env::temp_dir().join(format!("neuron_runroot_resume_{}", std::process::id()));
        let legacy = base.join("target").join("release");
        let dest = base.join("user-home");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(legacy.join("profiles")).unwrap();
        std::fs::write(legacy.join("profiles").join("main.toml"), "legacy profile").unwrap();
        std::fs::write(legacy.join("app.toml"), "legacy app").unwrap();

        let mut attempts = 0;
        let failed = migrate_legacy_entries(&dest, &legacy, |src, dst| {
            attempts += 1;
            if attempts == 2 {
                return Err(std::io::Error::other("injected copy failure"));
            }
            copy_entry(src, dst)
        });
        assert!(failed.is_err());
        assert!(dest.join(MIGRATION_MARKER).is_file());
        assert_eq!(
            std::fs::read_to_string(dest.join("profiles").join("main.toml")).unwrap(),
            "legacy profile"
        );

        // Independent config can appear before retry; it remains authoritative and is not replaced.
        std::fs::write(dest.join("app.toml"), "independent live app").unwrap();
        let carried = migrate_legacy_entries(&dest, &legacy, copy_entry).unwrap();
        assert!(carried > 0);
        assert!(!dest.join(MIGRATION_MARKER).exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("app.toml")).unwrap(),
            "independent live app"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("profiles").join("main.toml")).unwrap(),
            "legacy profile"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn concurrent_migrators_wait_for_the_marker_owner_to_finish() {
        let base = std::env::temp_dir().join(format!("neuron_runroot_serial_{}", std::process::id()));
        let legacy = base.join("target").join("release");
        let dest = base.join("user-home");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(legacy.join("profiles")).unwrap();
        std::fs::write(legacy.join("profiles").join("main.toml"), "legacy profile").unwrap();
        std::fs::write(legacy.join("app.toml"), "legacy app").unwrap();

        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let a_root = dest.clone();
        let a_legacy = legacy.clone();
        let first = std::thread::spawn(move || {
            migrate_legacy_entries(&a_root, &a_legacy, |_, _| {
                inside_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Err(io::Error::other("first migrator failed"))
            })
        });
        inside_rx.recv().unwrap();
        assert!(dest.join(MIGRATION_MARKER).is_file());

        let (copy_tx, copy_rx) = std::sync::mpsc::channel();
        // `dest` is borrowed again below after both threads join, while the spawned worker needs
        // its own copy — the clone is load-bearing, not redundant.
        #[allow(clippy::redundant_clone)]
        let b_root = dest.clone();
        let b_legacy = legacy;
        let second = std::thread::spawn(move || {
            migrate_legacy_entries(&b_root, &b_legacy, |src, dst| {
                copy_tx.send(()).unwrap();
                copy_entry(src, dst)
            })
        });
        assert!(copy_rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "a second migrator must not copy while the first owns the transaction");
        release_tx.send(()).unwrap();
        assert!(first.join().unwrap().is_err());
        assert!(second.join().unwrap().is_ok());
        assert!(!dest.join(MIGRATION_MARKER).exists());
        assert_eq!(std::fs::read_to_string(dest.join("app.toml")).unwrap(), "legacy app");
        assert_eq!(std::fs::read_to_string(dest.join("profiles/main.toml")).unwrap(), "legacy profile");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn independent_live_config_blocks_migration_before_marker_creation() {
        let base = std::env::temp_dir().join(format!("neuron_runroot_live_{}", std::process::id()));
        let legacy = base.join("target").join("release");
        let dest = base.join("user-home");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(legacy.join("app.toml"), "legacy").unwrap();
        std::fs::write(dest.join("app.toml"), "live").unwrap();

        assert!(migrate_legacy_entries(&dest, &legacy, copy_entry).is_err());
        assert!(!dest.join(MIGRATION_MARKER).exists());
        assert_eq!(std::fs::read_to_string(dest.join("app.toml")).unwrap(), "live");
        let _ = std::fs::remove_dir_all(base);
    }

    /// THE BUG THIS SHIPPED WITH, ONCE. `runtime/` is shared between the run root (which keeps
    /// `twin.knbk` and `pockets/` there) and the bundled-CPython extraction, which materializes
    /// the interpreter into `data_local_dir()/neuron/runtime` — the SAME directory the run root
    /// resolves to on a source build. Any machine that had ever warmed the Python sidecar already
    /// had a `runtime/` at the destination, containing no config whatsoever. With `runtime` acting
    /// as a liveness marker, that aborted the migration silently and the app came up on DEFAULT
    /// settings while the real config sat untouched in the build tree.
    #[test]
    fn a_pre_existing_python_runtime_does_not_read_as_live_config() {
        let dest = std::env::temp_dir().join(format!("neuron_runroot_pyrt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        // Exactly what a warmed sidecar leaves behind: runtime/, and nothing else.
        std::fs::create_dir_all(dest.join("runtime").join("py-3.12.13-x86_64-pc-windows-msvc"))
            .unwrap();

        assert!(
            !LIVE_MARKERS.iter().any(|e| dest.join(e).exists()),
            "an extracted interpreter is not a config universe — migration must still run"
        );
        assert!(
            CONFIG_ENTRIES.contains(&"runtime"),
            "runtime still MIGRATES (it holds twin.knbk + pockets); it just cannot mark liveness"
        );
        assert!(
            !LIVE_MARKERS.contains(&"runtime"),
            "runtime must never be a liveness marker — it has a second, unrelated owner"
        );

        // And once real config IS there, the guard does trip.
        std::fs::write(dest.join("app.toml"), "").unwrap();
        assert!(LIVE_MARKERS.iter().any(|e| dest.join(e).exists()));

        let _ = std::fs::remove_dir_all(&dest);
    }

    /// The migration must never stomp what is already at the destination — the shared `runtime/`
    /// makes this reachable in practice, since a correct interpreter can already be sitting there.
    #[test]
    fn copying_never_overwrites_an_existing_file() {
        let base = std::env::temp_dir().join(format!("neuron_runroot_noclob_{}", std::process::id()));
        let (src, dst) = (base.join("src"), base.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("f.toml"), "from the old tree").unwrap();
        std::fs::write(dst.join("f.toml"), "already here").unwrap();

        copy_entry(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("f.toml")).unwrap(),
            "already here",
            "the destination's own file wins; a migration adds, it does not replace"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn simultaneous_file_commits_cannot_replace_each_other() {
        let base = std::env::temp_dir().join(format!("neuron_runroot_race_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dest = base.join("config.toml");
        let a = base.join("a.partial");
        let b = base.join("b.partial");
        std::fs::write(&a, "first source").unwrap();
        std::fs::write(&b, "second source").unwrap();

        let gate = std::sync::Arc::new(std::sync::Barrier::new(3));
        // The Vec is load-bearing: both workers must SPAWN before the main thread reaches the
        // barrier below, so the spawn iterator has to be collected first, not chained into the join.
        #[allow(clippy::needless_collect)]
        let workers: Vec<_> = [a, b]
            .into_iter()
            .map(|tmp| {
                let gate = gate.clone();
                let dest = dest.clone();
                std::thread::spawn(move || {
                    gate.wait();
                    install_without_overwrite(&tmp, &dest).unwrap()
                })
            })
            .collect();
        gate.wait();
        let installed = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|&won| won)
            .count();
        assert_eq!(installed, 1, "exactly one complete file may win the commit");
        let final_value = std::fs::read_to_string(dest).unwrap();
        assert!(final_value == "first source" || final_value == "second source");
        let _ = std::fs::remove_dir_all(base);
    }

    /// A repo holds both `target/release` and `target/debug`, and either binary can start first
    /// after an upgrade. The migration runs ONCE, so picking the wrong tree strands the real
    /// config behind a destination that now reads as live — pick the one with the most config.
    #[test]
    fn legacy_source_is_the_richest_tree_not_whichever_ran_first() {
        let target = cargo_tree("richest").join("target");
        let release = target.join("release");
        let debug = target.join("debug");
        std::fs::create_dir_all(release.join("profiles")).unwrap();
        std::fs::create_dir_all(&debug).unwrap();
        std::fs::write(release.join("app.toml"), "").unwrap();
        std::fs::write(release.join("cast.toml"), "").unwrap();
        std::fs::write(debug.join("app.toml"), "").unwrap();

        // A debug-tree binary starting first must still carry the RELEASE tree's config forward.
        assert_eq!(
            richest_legacy_home(&debug).unwrap(),
            release,
            "the richer sibling wins, whichever binary happened to start"
        );
        // And the running exe's own tree wins when it is at least as rich.
        assert_eq!(
            richest_legacy_home(&release).unwrap(),
            release,
            "ties go to the directory the user actually launched from"
        );

        // Nothing to carry is not a migration.
        let empty = target.join("x86_64-unknown-none").join("release");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            richest_legacy_home(&empty).is_none(),
            "a build tree with no config at all yields no source"
        );

        let _ = std::fs::remove_dir_all(target.parent().unwrap());
    }
}
