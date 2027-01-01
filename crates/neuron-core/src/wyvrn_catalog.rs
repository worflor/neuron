// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Opt-in offline acquisition for Razer's public WYVRN `hapticFolders` catalog.
//!
//! Fetches `manifest.json` over HTTPS, downloads the referenced versioned ZIP only
//! when explicitly requested, verifies the SHA-256 digest before touching the archive,
//! and safely extracts into a versioned cache directory separate from user overlays.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Official Razer public CDN manifest URL for WYVRN `hapticFolders`.
pub const MANIFEST_URL: &str = "https://apps.razer.com/hapticfolders/manifest.json";

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_ZIP_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ARCHIVE_FILES: usize = 50_000;
const RECEIPT_FILE: &str = ".sha256";
const ACTIVE_POINTER_FILE: &str = "current.txt";

/// Manifest served by [`MANIFEST_URL`].
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct CatalogManifest {
    pub version: String,
    pub file: String,
    pub sha256: String,
}

/// Result of [`fetch_catalog_into`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedCatalog {
    pub version: String,
    pub dir: PathBuf,
    pub from_cache: bool,
}

/// Default per-user cache root (`%LOCALAPPDATA%\neuron\wyvrn-catalog` on Windows).
#[must_use]
pub fn cache_root() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("neuron").join("wyvrn-catalog"))
}

/// Validate a manifest version token (single path segment, ASCII `[A-Za-z0-9._-]`, no `..`).
pub fn is_valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && !v.contains("..")
        && !v.starts_with('.')
        && !v.ends_with('.')
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate manifest fields and return the lowercase SHA-256 hex digest.
pub fn validate_manifest(m: &CatalogManifest) -> Result<String> {
    if !is_valid_version(&m.version) {
        bail!("invalid catalog version: {:?}", m.version);
    }
    let file = m.file.trim();
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains(':')
        || file.contains("..")
        || file.contains('\0')
        || !file.to_ascii_lowercase().ends_with(".zip")
    {
        bail!("invalid catalog archive filename: {:?}", m.file);
    }
    let sha = m.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid catalog SHA-256 digest");
    }
    Ok(sha)
}

/// Build the HTTPS archive URL relative to `manifest_url`.
pub fn catalog_zip_url(manifest_url: &str, manifest: &CatalogManifest) -> Result<String> {
    validate_manifest(manifest)?;
    if !manifest_url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) {
        bail!("catalog manifest URL must use https://");
    }
    let (base, _) = manifest_url.split_once(['?', '#']).unwrap_or((manifest_url, ""));
    let slash = base.rfind('/').context("manifest URL missing directory separator")?;
    if slash < 8 {
        bail!("manifest URL missing path segment");
    }
    Ok(format!("{}/{}", &base[..slash], manifest.file.trim()))
}

/// Return the active verified cached catalog version token under `root`, if present.
#[must_use]
pub fn active_catalog_version(root: &Path) -> Option<String> {
    let raw = fs::read_to_string(root.join(ACTIVE_POINTER_FILE)).ok()?;
    let version = raw.trim();
    if !is_valid_version(version) {
        return None;
    }
    let dir = root.join(version);
    root_has_verified_receipt(&dir)?;
    Some(version.to_string())
}

/// Return the currently verified cached catalog directory under `root`, if present.
#[must_use]
pub fn active_catalog_dir(root: &Path) -> Option<PathBuf> {
    Some(root.join(active_catalog_version(root)?))
}

fn cleanup_stale_temps(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(".download-") || s.starts_with(".staging-") || s.starts_with(".old-") {
            let p = entry.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

fn prune_old_versions(root: &Path, keep_version: &str) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s == keep_version || s.starts_with('.') {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())
            && is_valid_version(&s)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn root_has_verified_receipt(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let receipt = fs::read_to_string(dir.join(RECEIPT_FILE)).ok()?;
    let hex = receipt.trim().to_ascii_lowercase();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let has_subdir = fs::read_dir(dir).ok()?.flatten().any(|e| {
        e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())
    });
    has_subdir.then_some(hex)
}

fn is_windows_reserved_name(comp: &str) -> bool {
    let trimmed = comp.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Normalize and validate an archive entry path, stripping an optional top-level `hapticFolders/`.
pub fn sanitize_archive_entry_path(raw_name: &str) -> Result<Option<PathBuf>> {
    if raw_name.contains('\0') {
        bail!("unsafe NUL in catalog archive path");
    }
    let normalized = raw_name.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        bail!("unsafe absolute path in catalog archive: {normalized}");
    }
    let stripped = if normalized
        .as_bytes()
        .get(..14)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"hapticfolders/"))
    {
        &normalized[14..]
    } else {
        normalized.as_str()
    };
    if stripped.is_empty() || stripped.ends_with('/') {
        return Ok(None);
    }
    let mut rel = PathBuf::new();
    for comp in stripped.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".."
            || comp.ends_with('.')
            || comp.ends_with(' ')
            || comp
                .chars()
                .any(|ch| ch.is_ascii_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_name(comp)
        {
            bail!("unsafe component in catalog archive: {normalized}");
        }
        rel.push(comp);
    }
    Ok((!rel.as_os_str().is_empty()).then_some(rel))
}

/// Verify SHA-256 of `zip_path` and safely extract into `target_dir` via a staging directory.
pub fn verify_and_extract_zip(
    zip_path: &Path,
    expected_sha256: &str,
    version: &str,
    root: &Path,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    verify_and_extract_zip_with_progress(zip_path, expected_sha256, version, root, cancel, &mut |_| {})
}

/// Same as [`verify_and_extract_zip`], reporting periodic extraction progress via `progress`.
pub fn verify_and_extract_zip_with_progress(
    zip_path: &Path,
    expected_sha256: &str,
    version: &str,
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str),
) -> Result<PathBuf> {
    if !is_valid_version(version) {
        bail!("invalid catalog version: {version:?}");
    }
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid expected SHA-256 digest");
    }
    let mut file = File::open(zip_path).context("open catalog archive")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut zip_bytes = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("catalog fetch cancelled");
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        zip_bytes += n as u64;
        if zip_bytes > MAX_ZIP_BYTES {
            bail!("catalog archive exceeded {MAX_ZIP_BYTES} bytes");
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!("catalog SHA-256 mismatch (expected {expected}, got {actual})");
    }

    fs::create_dir_all(root).context("create catalog cache root")?;
    let staging = root.join(format!(".staging-{version}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).context("create catalog staging directory")?;

    let extract = (|| -> Result<()> {
        let zfile = File::open(zip_path).context("reopen verified archive")?;
        let mut archive = zip::ZipArchive::new(zfile).context("open catalog ZIP")?;
        if archive.len() > MAX_ARCHIVE_FILES {
            bail!("catalog archive contains {} entries (max {MAX_ARCHIVE_FILES})", archive.len());
        }
        let total_entries = archive.len();
        let mut total_written = 0u64;
        for i in 0..total_entries {
            if cancel.load(Ordering::Relaxed) {
                bail!("catalog fetch cancelled");
            }
            if i == 0 || (i + 1).is_multiple_of(500) || i + 1 == total_entries {
                progress(&format!("extracting {version} ({} / {total_entries} files)…", i + 1));
            }
            let mut entry = archive.by_index(i).context("read catalog ZIP entry")?;
            if entry.is_symlink() || entry.is_dir() {
                continue;
            }
            let Some(rel) = sanitize_archive_entry_path(&entry.name().context("read catalog ZIP entry name")?)? else {
                continue;
            };
            if entry.size() > MAX_FILE_BYTES {
                bail!("catalog entry exceeds {MAX_FILE_BYTES} bytes: {}", rel.display());
            }
            let dest = staging.join(&rel);
            if !dest.starts_with(&staging) {
                bail!("catalog entry escaped staging directory: {}", rel.display());
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).context("create catalog subdirectory")?;
            }
            let mut out = File::create(&dest).context("create extracted catalog file")?;
            let mut written_entry = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    bail!("catalog fetch cancelled");
                }
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                written_entry += n as u64;
                total_written += n as u64;
                if written_entry > MAX_FILE_BYTES {
                    bail!("catalog entry expanded past {MAX_FILE_BYTES} bytes: {}", rel.display());
                }
                if total_written > MAX_EXTRACTED_BYTES {
                    bail!("catalog expanded past {MAX_EXTRACTED_BYTES} bytes");
                }
                out.write_all(&buf[..n])?;
            }
        }
        let has_game_dir = fs::read_dir(&staging)?.flatten().any(|e| {
            e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())
        });
        if !has_game_dir {
            bail!("catalog archive contained no game directories");
        }
        crate::salvage::atomic_write(&staging.join(RECEIPT_FILE), expected.as_bytes())?;
        Ok(())
    })();

    if let Err(err) = extract {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let final_dir = root.join(version);
    let backup = root.join(format!(".old-{version}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&backup);
    let had_old = final_dir.exists();
    if had_old {
        fs::rename(&final_dir, &backup).context("stage previous catalog aside")?;
    }
    if let Err(err) = fs::rename(&staging, &final_dir) {
        if had_old {
            let _ = fs::rename(&backup, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(err).context("commit extracted catalog");
    }
    if had_old {
        let _ = fs::remove_dir_all(&backup);
    }
    crate::salvage::atomic_write(&root.join(ACTIVE_POINTER_FILE), version.as_bytes())?;
    prune_old_versions(root, version);
    Ok(final_dir)
}

fn catalog_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(300)))
        .user_agent(concat!("neuron-wyvrn-catalog/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn get_https_strict(agent: &ureq::Agent, url: &str) -> Result<ureq::http::Response<ureq::Body>> {
    if !url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) {
        bail!("refusing non-HTTPS catalog URL: {url}");
    }
    let mut target = url.to_string();
    for _ in 0..6 {
        let resp = agent.get(&target).call().context("catalog HTTPS request failed")?;
        if resp.status().is_redirection() {
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                bail!("redirect missing Location header");
            };
            target = crate::update::client::resolve_https_redirect(&target, loc)
                .context("refusing non-HTTPS or malformed catalog redirect")?;
            continue;
        }
        let code = resp.status().as_u16();
        if code != 200 {
            bail!("catalog server returned HTTP {code}");
        }
        return Ok(resp);
    }
    bail!("too many redirects fetching catalog")
}

/// Fetch `manifest_url`, verify SHA-256, and extract the catalog into `root/<version>`.
///
/// Only call in response to an explicit user action; never called automatically at startup.
pub fn fetch_catalog_into(
    manifest_url: &str,
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str),
) -> Result<FetchedCatalog> {
    let agent = catalog_agent();
    progress("checking Razer hapticFolders manifest…");
    let mut m_resp = get_https_strict(&agent, manifest_url)?;
    let m_bytes = m_resp
        .body_mut()
        .with_config()
        .limit(MAX_MANIFEST_BYTES)
        .read_to_vec()
        .context("read catalog manifest")?;
    let manifest: CatalogManifest =
        serde_json::from_slice(&m_bytes).context("parse catalog manifest JSON")?;
    let expected_sha = validate_manifest(&manifest)?;

    let target = root.join(&manifest.version);
    if root_has_verified_receipt(&target).as_deref() == Some(expected_sha.as_str()) {
        fs::create_dir_all(root).context("create catalog cache root")?;
        cleanup_stale_temps(root);
        crate::salvage::atomic_write(&root.join(ACTIVE_POINTER_FILE), manifest.version.as_bytes())?;
        prune_old_versions(root, &manifest.version);
        return Ok(FetchedCatalog {
            version: manifest.version,
            dir: target,
            from_cache: true,
        });
    }

    let zip_url = catalog_zip_url(manifest_url, &manifest)?;
    fs::create_dir_all(root).context("create catalog cache root")?;
    cleanup_stale_temps(root);
    let part = root.join(format!(".download-{}.zip.part", std::process::id()));
    let _ = fs::remove_file(&part);

    struct RemoveOnDrop<'a>(&'a Path);
    impl Drop for RemoveOnDrop<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0);
        }
    }
    let _cleanup = RemoveOnDrop(&part);

    let mut resp = get_https_strict(&agent, &zip_url)?;
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    if total.is_some_and(|len| len > MAX_ZIP_BYTES) {
        bail!("catalog archive exceeds {MAX_ZIP_BYTES} bytes");
    }

    let mut reader = resp.body_mut().with_config().limit(MAX_ZIP_BYTES + 1).reader();
    let mut out = File::create(&part).context("create temporary catalog download")?;
    let mut buf = [0u8; 64 * 1024];
    let mut done = 0u64;
    let mut last_pct = 101u64;
    let mut last_mb = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("catalog fetch cancelled");
        }
        let n = reader.read(&mut buf).context("read catalog archive stream")?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > MAX_ZIP_BYTES {
            bail!("catalog archive exceeded {MAX_ZIP_BYTES} bytes");
        }
        out.write_all(&buf[..n]).context("write temporary catalog download")?;
        if let Some(len) = total.filter(|&l| l > 0) {
            let pct = (done.saturating_mul(100) / len).min(100);
            if pct != last_pct && (pct == 100 || pct >= last_pct.wrapping_add(5) || last_pct == 101) {
                last_pct = pct;
                progress(&format!(
                    "downloading {} ({:.1} / {:.1} MB, {}%)…",
                    manifest.version,
                    done as f64 / (1024.0 * 1024.0),
                    len as f64 / (1024.0 * 1024.0),
                    pct
                ));
            }
        } else {
            let mb = done / (1024 * 1024);
            if mb >= last_mb + 5 {
                last_mb = mb;
                progress(&format!("downloading {} ({mb} MB)…", manifest.version));
            }
        }
    }
    out.sync_all().context("flush temporary catalog download")?;
    drop(out);
    if let Some(len) = total.filter(|&l| l > 0) {
        if done != len {
            bail!("catalog download truncated ({done} of {len} bytes)");
        }
    }

    progress(&format!("verifying {}…", manifest.version));
    let dir = verify_and_extract_zip_with_progress(
        &part,
        &expected_sha,
        &manifest.version,
        root,
        cancel,
        progress,
    )?;
    Ok(FetchedCatalog {
        version: manifest.version,
        dir,
        from_cache: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_zip(entries: &[(&str, &[u8])]) -> (Vec<u8>, String) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            for &(name, bytes) in entries {
                zw.start_file(name, opts).unwrap();
                zw.write_all(bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        let data = cursor.into_inner();
        let sha = format!("{:x}", Sha256::digest(&data));
        (data, sha)
    }

    #[test]
    fn manifest_and_url_validation_rejects_traversal_and_http() {
        let good = CatalogManifest {
            version: "0.0.1.105".into(),
            file: "hapticFolders-v0.0.1.105.zip".into(),
            sha256: "a".repeat(64),
        };
        assert_eq!(
            catalog_zip_url(MANIFEST_URL, &good).unwrap(),
            "https://apps.razer.com/hapticfolders/hapticFolders-v0.0.1.105.zip"
        );
        assert!(catalog_zip_url("http://apps.razer.com/hapticfolders/manifest.json", &good).is_err());

        for bad_ver in ["", "..", "../x", ".hidden", "a/b", "a\\b", "1.0."] {
            let mut m = good.clone();
            m.version = bad_ver.into();
            assert!(validate_manifest(&m).is_err(), "expected reject for version {bad_ver:?}");
        }
        for bad_file in ["", "../a.zip", "sub/a.zip", "a.exe", "C:a.zip", "a\\b.zip"] {
            let mut m = good.clone();
            m.file = bad_file.into();
            assert!(validate_manifest(&m).is_err(), "expected reject for file {bad_file:?}");
        }
        let mut bad_sha = good;
        bad_sha.sha256 = "not-hex".into();
        assert!(validate_manifest(&bad_sha).is_err());
    }

    #[test]
    fn sanitize_strips_wrapper_and_blocks_escapes_and_reserved_names() {
        assert_eq!(
            sanitize_archive_entry_path(r"hapticFolders\Marvel Rivals\WYVRN.config").unwrap(),
            Some(PathBuf::from("Marvel Rivals").join("WYVRN.config"))
        );
        assert_eq!(sanitize_archive_entry_path("hapticFolders/").unwrap(), None);
        for bad in [
            "../evil",
            "hapticFolders/../../evil",
            "/etc/passwd",
            r"C:\Windows\foo",
            "game/CON.txt",
            "game/aux",
            "game/file.",
            "game/a:stream",
        ] {
            assert!(sanitize_archive_entry_path(bad).is_err(), "expected reject for {bad:?}");
        }
    }

    #[test]
    fn verify_and_extract_rejects_bad_hash_and_commits_good_archive() {
        let tmp = std::env::temp_dir().join(format!("neuron-wyvrn-cat-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let (bytes, sha) = make_zip(&[
            (r"hapticFolders\Marvel Rivals\WYVRN.config", b"<root/>"),
            ("hapticFolders/Marvel Rivals/test.haps", b"{}"),
        ]);
        let zip_path = tmp.join("cat.zip");
        fs::write(&zip_path, &bytes).unwrap();
        let cancel = AtomicBool::new(false);

        let bad_root = tmp.join("bad-cache");
        assert!(verify_and_extract_zip(&zip_path, &"0".repeat(64), "0.0.1.1", &bad_root, &cancel).is_err());
        assert!(active_catalog_dir(&bad_root).is_none());

        let good_root = tmp.join("good-cache");
        let mut ticks = Vec::new();
        let dir = verify_and_extract_zip_with_progress(&zip_path, &sha, "0.0.1.105", &good_root, &cancel, &mut |m| {
            ticks.push(m.to_string());
        })
        .unwrap();
        assert!(ticks.iter().any(|t| t.contains("extracting 0.0.1.105")), "expected extraction progress ticks");
        assert_eq!(active_catalog_dir(&good_root), Some(dir.clone()));
        assert_eq!(active_catalog_version(&good_root).as_deref(), Some("0.0.1.105"));
        assert!(dir.join("Marvel Rivals").join("WYVRN.config").is_file());
        assert!(dir.join("Marvel Rivals").join("test.haps").is_file());
        assert_eq!(root_has_verified_receipt(&dir).as_deref(), Some(sha.as_str()));

        // Empty (0-game) valid ZIP must be rejected without clobbering active cache.
        let (empty_bytes, empty_sha) = make_zip(&[("hapticFolders/README.txt", b"hi")]);
        let empty_zip = tmp.join("empty.zip");
        fs::write(&empty_zip, &empty_bytes).unwrap();
        assert!(verify_and_extract_zip(&empty_zip, &empty_sha, "0.0.1.106", &good_root, &cancel).is_err());
        assert_eq!(active_catalog_version(&good_root).as_deref(), Some("0.0.1.105"));

        // Installing a newer version prunes the superseded version directory and stale temp files.
        fs::write(good_root.join(".download-stale.zip.part"), b"partial").unwrap();
        cleanup_stale_temps(&good_root);
        assert!(!good_root.join(".download-stale.zip.part").exists());
        let dir_new = verify_and_extract_zip(&zip_path, &sha, "0.0.1.107", &good_root, &cancel).unwrap();
        assert_eq!(active_catalog_dir(&good_root), Some(dir_new));
        assert!(!dir.exists(), "superseded catalog version should be pruned");

        let _ = fs::remove_dir_all(&tmp);
    }
}
