//! UMU launcher (`umu-run`) discovery and verified installation for Linux.
//!
//! SteamTron downloads the official `Open-Wine-Components/umu-launcher`
//! zipapp release into `tools/umu/umu-run` when no system `umu-run` is
//! present, giving Proton games the Steam Linux Runtime (`sniper`) container
//! and `umu-database` / `protonfixes` integration.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[cfg(not(target_os = "windows"))]
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "windows"))]
use sha2::{Digest, Sha256};
#[cfg(not(target_os = "windows"))]
use steamtron_core::process::hidden_command;
#[cfg(not(target_os = "windows"))]
use xz2::read::XzDecoder;

#[cfg(not(target_os = "windows"))]
const UMU_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Open-Wine-Components/umu-launcher/releases/latest";
#[cfg(not(target_os = "windows"))]
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(not(target_os = "windows"))]
const RECEIPT_NAME: &str = ".steamtron-umu.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UmuStatus {
    pub supported: bool,
    pub installed: bool,
    pub path: String,
    pub source: String,
    pub version: String,
    pub python_available: bool,
}

#[cfg(not(target_os = "windows"))]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UmuReceipt {
    tag: String,
    asset: String,
    sha256: String,
}

#[cfg(not(target_os = "windows"))]
fn install_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(target_os = "windows")]
pub fn status() -> UmuStatus {
    UmuStatus {
        supported: false,
        installed: false,
        path: String::new(),
        source: "unsupported".into(),
        version: String::new(),
        python_available: false,
    }
}

#[cfg(target_os = "windows")]
pub fn ensure_installed() -> Result<PathBuf, String> {
    Err("UMU launcher is only used on Linux.".into())
}

#[cfg(target_os = "windows")]
pub fn install_latest() -> Result<UmuStatus, String> {
    Err("UMU launcher is only supported on Linux.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn status() -> UmuStatus {
    let python = python_available();
    let Some(path) = steamtron_core::runtime::find_umu_run() else {
        return UmuStatus {
            supported: true,
            installed: false,
            path: String::new(),
            source: "missing".into(),
            version: String::new(),
            python_available: python,
        };
    };
    let source = detect_source(&path).to_owned();
    let version = read_version(&path, &source);
    UmuStatus {
        supported: true,
        installed: true,
        path: path.display().to_string(),
        source,
        version,
        python_available: python,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn ensure_installed() -> Result<PathBuf, String> {
    let _guard = install_lock()
        .lock()
        .map_err(|_| "UMU install lock failed.".to_string())?;
    if let Some(existing) = steamtron_core::runtime::find_umu_run() {
        return Ok(existing);
    }
    install_latest_unlocked()?;
    steamtron_core::runtime::find_umu_run()
        .ok_or_else(|| "umu-run installation did not produce an executable".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn install_latest() -> Result<UmuStatus, String> {
    let _guard = install_lock()
        .lock()
        .map_err(|_| "UMU install lock failed.".to_string())?;
    install_latest_unlocked()?;
    Ok(status())
}

#[cfg(not(target_os = "windows"))]
fn detect_source(path: &Path) -> &'static str {
    if std::env::var_os("STEAMTRON_UMU_RUN").as_deref() == Some(path.as_os_str()) {
        "custom"
    } else if path == steamtron_core::paths::layout().umu_run() {
        "steamtron"
    } else {
        "system"
    }
}

#[cfg(not(target_os = "windows"))]
fn python_available() -> bool {
    hidden_command("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(not(target_os = "windows"))]
fn read_version(path: &Path, source: &str) -> String {
    if source == "steamtron" {
        if let Some(parent) = path.parent() {
            if let Ok(bytes) = fs::read(parent.join(RECEIPT_NAME)) {
                if let Ok(receipt) = serde_json::from_slice::<UmuReceipt>(&bytes) {
                    if !receipt.tag.is_empty() {
                        return receipt.tag;
                    }
                }
            }
        }
    }
    hidden_command(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default()
}

#[cfg(not(target_os = "windows"))]
fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| error.to_string())
}

#[cfg(not(target_os = "windows"))]
fn install_latest_unlocked() -> Result<(), String> {
    if !python_available() {
        return Err("Python 3 (`python3`) is required to run `umu-run`.".into());
    }
    let http = client()?;
    let payload: serde_json::Value = http
        .get(UMU_LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "steamtron-desktop")
        .send()
        .map_err(|error| format!("Could not fetch UMU release metadata: {error}"))?
        .error_for_status()
        .map_err(|error| format!("UMU release query failed: {error}"))?
        .json()
        .map_err(|error| format!("Invalid UMU release metadata: {error}"))?;

    let tag = payload
        .get("tag_name")
        .and_then(|value| value.as_str())
        .unwrap_or("latest")
        .to_owned();
    let assets = payload
        .get("assets")
        .and_then(|value| value.as_array())
        .ok_or_else(|| "UMU release contains no downloadable assets.".to_string())?;
    let (asset, asset_name, url) = select_release_asset(assets)
        .ok_or_else(|| "No umu-launcher zipapp release asset was found.".to_string())?;

    let layout = steamtron_core::paths::layout();
    let umu_dir = layout.umu_dir();
    fs::create_dir_all(&umu_dir).map_err(|error| error.to_string())?;
    let staging = umu_dir.join(format!(".staging-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|error| error.to_string())?;

    let result = (|| -> Result<(), String> {
        let archive = staging.join(asset_name);
        let sha256 = download_file(&http, url, &archive, MAX_ARCHIVE_BYTES)?;
        verify_asset_digest(&http, &sha256, asset, assets)?;

        let unpack = staging.join("unpack");
        fs::create_dir_all(&unpack).map_err(|error| error.to_string())?;
        unpack_zipapp_archive(&archive, &unpack)?;

        let binary = find_umu_in_dir(&unpack, 0)
            .ok_or_else(|| "The umu-launcher archive did not contain `umu-run`.".to_string())?;
        set_executable(&binary)?;
        if !hidden_command(&binary)
            .arg("--help")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return Err("Downloaded `umu-run` failed to execute with `python3`.".into());
        }

        let target = layout.umu_run();
        let staged_target = umu_dir.join(format!(".umu-run.tmp.{}", std::process::id()));
        fs::copy(&binary, &staged_target).map_err(|error| error.to_string())?;
        set_executable(&staged_target)?;
        fs::rename(&staged_target, &target).map_err(|error| error.to_string())?;

        let receipt = UmuReceipt {
            tag: tag.clone(),
            asset: asset_name.to_owned(),
            sha256,
        };
        if let Ok(json) = serde_json::to_vec_pretty(&receipt) {
            let _ = fs::write(umu_dir.join(RECEIPT_NAME), json);
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&staging);
    result
}

#[cfg(not(target_os = "windows"))]
fn select_release_asset<'a>(
    assets: &'a [serde_json::Value],
) -> Option<(&'a serde_json::Value, &'a str, &'a str)> {
    let mut ranked: Vec<(u8, &'a serde_json::Value, &'a str, &'a str)> = Vec::new();
    for asset in assets {
        let Some(name) = asset.get("name").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".sha256")
            || lower.ends_with(".sha256sum")
            || lower.ends_with(".sha512")
            || lower.ends_with(".sha512sum")
            || lower.ends_with(".asc")
            || lower.ends_with(".sig")
        {
            continue;
        }
        let rank = if lower.contains("zipapp") && lower.ends_with(".tar") {
            0
        } else if lower.contains("zipapp")
            && (lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar.xz"))
        {
            1
        } else if lower == "umu-run" {
            2
        } else {
            continue;
        };
        ranked.push((rank, asset, name, url));
    }
    ranked.sort_by_key(|entry| entry.0);
    ranked
        .into_iter()
        .next()
        .map(|(_, asset, name, url)| (asset, name, url))
}

#[cfg(not(target_os = "windows"))]
fn download_file(
    http: &reqwest::blocking::Client,
    url: &str,
    path: &Path,
    limit: u64,
) -> Result<String, String> {
    let mut response = http
        .get(url)
        .header("User-Agent", "steamtron-desktop")
        .send()
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("UMU download returned HTTP {}", response.status()));
    }
    let mut file = File::create(path).map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = response.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > limit {
            return Err("UMU release archive exceeds the maximum allowed size.".into());
        }
        digest.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|error| error.to_string())?;
    }
    file.sync_all().map_err(|error| error.to_string())?;
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(not(target_os = "windows"))]
fn verify_asset_digest(
    http: &reqwest::blocking::Client,
    actual_sha256: &str,
    asset: &serde_json::Value,
    assets: &[serde_json::Value],
) -> Result<(), String> {
    if let Some(expected) = asset
        .get("digest")
        .and_then(|value| value.as_str())
        .and_then(|value| value.strip_prefix("sha256:"))
    {
        if !actual_sha256.eq_ignore_ascii_case(expected.trim()) {
            return Err("UMU archive SHA-256 does not match the published GitHub digest.".into());
        }
        return Ok(());
    }
    let asset_name = asset
        .get("name")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let checksum_url = assets.iter().find_map(|candidate| {
        let name = candidate.get("name").and_then(|value| value.as_str())?;
        if name == format!("{asset_name}.sha256")
            || name == format!("{asset_name}.sha256sum")
            || name == "sha256sum.txt"
        {
            candidate
                .get("browser_download_url")
                .and_then(|value| value.as_str())
        } else {
            None
        }
    });
    if let Some(url) = checksum_url {
        let text = http
            .get(url)
            .header("User-Agent", "steamtron-desktop")
            .send()
            .map_err(|error| error.to_string())?
            .error_for_status()
            .map_err(|error| error.to_string())?
            .text()
            .map_err(|error| error.to_string())?;
        let expected = text
            .lines()
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let hash = parts.next()?;
                let file = parts.next();
                if file.is_none() || file == Some(asset_name) || line.contains(asset_name) {
                    Some(hash.to_ascii_lowercase())
                } else {
                    None
                }
            })
            .ok_or_else(|| "UMU checksum file did not list the downloaded asset.".to_string())?;
        if actual_sha256 != expected {
            return Err("UMU archive SHA-256 does not match its checksum file.".into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn unpack_zipapp_archive(archive: &Path, dest_dir: &Path) -> Result<(), String> {
    let mut header = [0u8; 6];
    {
        let mut probe = File::open(archive).map_err(|error| error.to_string())?;
        let _ = probe.read(&mut header).map_err(|error| error.to_string())?;
    }
    // Raw zipapp or Python script starts with `#!` or zip header `PK\x03\x04`.
    if header.starts_with(b"#!") || header.starts_with(b"PK\x03\x04") {
        fs::copy(archive, dest_dir.join("umu-run")).map_err(|error| error.to_string())?;
        return Ok(());
    }
    let file = File::open(archive).map_err(|error| error.to_string())?;
    if header.starts_with(&[0x1f, 0x8b]) {
        tar::Archive::new(GzDecoder::new(file))
            .unpack(dest_dir)
            .map_err(|error| format!("Invalid UMU gzip tarball: {error}"))?;
    } else if header == [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00] {
        tar::Archive::new(XzDecoder::new(file))
            .unpack(dest_dir)
            .map_err(|error| format!("Invalid UMU xz tarball: {error}"))?;
    } else {
        tar::Archive::new(file)
            .unpack(dest_dir)
            .map_err(|error| format!("Invalid UMU tarball: {error}"))?;
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn find_umu_in_dir(root: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }
    let candidate = root.join("umu-run");
    if candidate.is_file() {
        return Some(candidate);
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_umu_in_dir(&path, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;

    #[test]
    fn unpacks_plain_and_gzipped_zipapp_tarballs() {
        for compressed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let archive = temp.path().join("umu.tar");
            let payload = b"#!/usr/bin/env python3\nprint('umu')\n";
            {
                let file = File::create(&archive).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_size(payload.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                if compressed {
                    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
                    let mut builder = tar::Builder::new(encoder);
                    builder.append_data(&mut header, "umu/umu-run", &payload[..]).unwrap();
                    builder.into_inner().unwrap().finish().unwrap();
                } else {
                    let mut builder = tar::Builder::new(file);
                    builder.append_data(&mut header, "umu-run", &payload[..]).unwrap();
                    builder.finish().unwrap();
                }
            }
            let out = temp.path().join("out");
            fs::create_dir_all(&out).unwrap();
            unpack_zipapp_archive(&archive, &out).unwrap();
            let found = find_umu_in_dir(&out, 0).expect("umu-run extracted");
            assert_eq!(fs::read(found).unwrap(), payload);
        }
    }

    #[test]
    fn selects_zipapp_tar_asset_over_other_files() {
        let assets = vec![
            serde_json::json!({
                "name": "umu-launcher-1.4.4-zipapp.tar.sha512sum",
                "browser_download_url": "https://example.test/sha512"
            }),
            serde_json::json!({
                "name": "umu-launcher-1.4.4-zipapp.tar",
                "browser_download_url": "https://example.test/zipapp.tar"
            }),
            serde_json::json!({
                "name": "umu-launcher-1.4.4.tar.gz",
                "browser_download_url": "https://example.test/source.tar.gz"
            }),
        ];
        let (_asset, name, url) = select_release_asset(&assets).unwrap();
        assert_eq!(name, "umu-launcher-1.4.4-zipapp.tar");
        assert_eq!(url, "https://example.test/zipapp.tar");
    }
}
