//! Portable metadata backup for SteamTron-managed games.
//!
//! Backups contain Lua files, appmanifests, and fixes directories. They never
//! contain game content, prefixes, saves, Steam credentials, or depot payloads.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use steamtron_core::library::{
    game_layout, Artwork, Game, InstallMode, Installation, LaunchSettings, LaunchTarget, Library,
};
use steamtron_core::steam;

use crate::LibraryError;

#[derive(Debug, Serialize)]
pub struct GameExportSummary {
    pub title: String,
    pub path: String,
    pub lua: bool,
    pub manifests: usize,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct LibraryExportSummary {
    pub folder: String,
    pub games: usize,
    pub files: usize,
    pub bytes: u64,
    pub generated_lua: usize,
    pub missing_manifests: usize,
    pub exports: Vec<GameExportSummary>,
}

fn export_safe_name(title: &str) -> String {
    let mut value: String = title
        .chars()
        .map(|character| if matches!(character, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0') { '_' } else { character })
        .collect();
    value = value.trim().trim_matches('.').to_owned();
    if value.is_empty() { "Game".into() } else { value.chars().take(120).collect() }
}

fn lua_manifest_ids(lua: &str) -> Vec<(String, String)> {
    let mut depots = Vec::new();
    for line in lua.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("setManifestid(") else { continue };
        let mut parts = rest.splitn(2, ',');
        let depot = parts.next().unwrap_or("").trim().to_owned();
        let tail = parts.next().unwrap_or("").trim();
        let Some(start) = tail.find('"') else { continue };
        let Some(end) = tail[start + 1..].find('"') else { continue };
        let manifest = tail[start + 1..start + 1 + end].to_owned();
        if !depot.is_empty() && !manifest.is_empty() {
            depots.push((depot, manifest));
        }
    }
    depots
}

pub fn game_appmanifest(game: &steamtron_core::library::Game) -> serde_json::Value {
    game.appmanifest()
}

/// Absolute path of the appmanifest that belongs to `game`.
pub fn appmanifest_path(game: &Game) -> Result<PathBuf, LibraryError> {
    if !game.installation.manifest.as_os_str().is_empty() {
        let managed = game
            .installation
            .manifest
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("appmanifest_") && name.ends_with(".json"));
        if !managed {
            return Err(LibraryError::Invalid(
                "The game manifest is not a SteamTron appmanifest.".into(),
            ));
        }
        return Ok(game.installation.manifest.clone());
    }
    if game.installation.mode == InstallMode::Linked {
        return Err(LibraryError::Invalid(
            "A linked game has no managed appmanifest.".into(),
        ));
    }
    let base = game
        .installation
        .root
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| LibraryError::Invalid("The managed library folder is invalid.".into()))?;
    Ok(base.join(format!(
        "appmanifest_{}.json",
        game.metadata_app_id
            .map(|value| value.to_string())
            .unwrap_or_else(|| game.id.clone())
    )))
}

/// Live manifest fields merged over the existing file.
///
/// The generated fields own the launch target; fields the backup builder does
/// not own (details, integrity, quicklook) are preserved.
pub fn merged_game_appmanifest(game: &Game) -> Value {
    let generated = game_appmanifest(game);
    let mut payload = appmanifest_path(game)
        .ok()
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    if let (Some(target), Some(source)) = (payload.as_object_mut(), generated.as_object()) {
        // One canonical launcher key; remove the legacy duplicate.
        target.remove("launch_targets");
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    payload
}

/// Rewrite the game's appmanifest from the live library entry.
///
/// Every launcher change calls this so the on-disk manifest cannot keep a
/// stale target until the user presses "Generate app manifest".
pub fn write_game_appmanifest(game: &Game) -> Result<PathBuf, LibraryError> {
    let path = appmanifest_path(game)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| LibraryError::io(parent, error))?;
    }
    let data = serde_json::to_vec_pretty(&merged_game_appmanifest(game))
        .map_err(|error| LibraryError::Archive(error.to_string()))?;
    let temporary = path.with_extension("json.steamtron.tmp");
    fs::write(&temporary, data).map_err(|error| LibraryError::io(&temporary, error))?;
    fs::rename(&temporary, &path).map_err(|error| LibraryError::io(&path, error))?;
    Ok(path)
}

fn target_exists(target: &LaunchTarget, root: &Path) -> bool {
    let path = if target.executable.is_absolute() {
        target.executable.clone()
    } else {
        root.join(&target.executable)
    };
    path.is_file()
}

fn normalize_primary(targets: &mut [LaunchTarget]) {
    let mut claimed = false;
    for target in targets.iter_mut() {
        if target.primary && !claimed {
            claimed = true;
        } else {
            target.primary = false;
        }
    }
    if !claimed {
        if let Some(first) = targets.first_mut() {
            first.primary = true;
        }
    }
}

/// Pick the launch targets to keep after a restore.
///
/// Configured targets that still exist win over the backup snapshot: the
/// backup may predate a launcher change, and replacing a working target with
/// a stale one sends the game back to its original launcher. Backup targets
/// are fallback for a new or invalid entry; the caller auto-detects only when
/// neither list has a usable target.
pub fn restored_launch_targets(
    existing: &[LaunchTarget],
    backup: &[LaunchTarget],
    root: &Path,
) -> Vec<LaunchTarget> {
    let mut selected = existing
        .iter()
        .filter(|target| target_exists(target, root))
        .cloned()
        .collect::<Vec<_>>();
    if selected.is_empty() {
        selected = backup
            .iter()
            .filter(|target| target_exists(target, root))
            .cloned()
            .collect();
    }
    normalize_primary(&mut selected);
    selected
}

fn smd_lua_text(content: &str, app_id: u32) -> String {
    let mut output = String::with_capacity(content.len());
    let app = app_id.to_string();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with(&format!("addappid({app}")) && trimmed.contains(',') {
            let indent = &line[..line.len() - trimmed.len()];
            output.push_str(indent);
            output.push_str(&format!("addappid({app})\n"));
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

/// Export one folder per game using the per-game backup layout without
/// content.tar or a game-named fixes TAR: appmanifest JSON plus manifest-bundle.tar.
fn has_game_component(folder: &Path) -> bool {
    fs::read_dir(folder)
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".tar") && name != "manifest-bundle.tar"
            })
        })
        .unwrap_or(false)
}

pub fn export_game_backups(
    destination: &Path,
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<LibraryExportSummary, LibraryError> {
    use steamtron_core::library::{managed_lua_path, Game};

    fs::create_dir_all(destination).map_err(|error| LibraryError::io(destination, error))?;
    let library = Library::load().map_err(|error| LibraryError::Archive(error.to_string()))?;
    let games: Vec<Game> = library.games().iter().filter(|game| game.metadata_app_id.is_some()).cloned().collect();
    if games.is_empty() {
        return Err(LibraryError::Archive("No managed games to export.".into()));
    }
    let total = games.len();
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut generated_lua = 0usize;
    let mut missing_manifests = 0usize;
    let mut summaries = Vec::new();

    for (index, game) in games.iter().enumerate() {
        let appid = game.metadata_app_id.map(|id| id.to_string()).unwrap_or_default();
        let manifests_dir = steamtron_core::paths::layout().manifests_for(&appid);
        fs::create_dir_all(&manifests_dir).map_err(|error| LibraryError::io(&manifests_dir, error))?;
        let title = export_safe_name(&game.title);
        progress(index, total, &format!("Exporting {} of {} · {}", index + 1, total, game.title))
            .map_err(LibraryError::Archive)?;
        let mut lua_path = managed_lua_path(game).filter(|path| path.is_file());
        if lua_path.is_none() {
            if let Ok(root) = steam::steam_root() {
                let candidate = root.join("config/stplug-in").join(format!("{appid}.lua"));
                if candidate.is_file() { lua_path = Some(candidate); }
            }
        }
        let lua = if let Some(path) = lua_path {
            fs::read_to_string(&path).map_err(|error| LibraryError::io(&path, error))?
        } else {
            let bundle = crate::download_bundle(&appid)?;
            generated_lua += 1;
            for (name, data) in &bundle.manifests {
                let safe = Path::new(name).file_name().and_then(|value| value.to_str()).unwrap_or("manifest");
                let _ = fs::write(manifests_dir.join(safe), data);
            }
            bundle.lua
        };
        let mut manifest_data = Vec::new();
        for (depot, manifest) in lua_manifest_ids(&lua) {
            let name = format!("{depot}_{manifest}.manifest");
            let cached = manifests_dir.join(&name);
            if let Ok(data) = fs::read(&cached) {
                manifest_data.push((name, data));
                continue;
            }
            let mut found = None;
            if let Some(path) = managed_lua_path(game).and_then(|path| path.parent().map(|parent| parent.to_path_buf())) {
                if let Ok(data) = fs::read(path.join(&name)) { found = Some(data); }
            }
            if found.is_none() {
                if let Ok(bundle) = crate::download_bundle(&appid) {
                    if let Some(data) = bundle.manifests.get(&name).cloned() {
                        found = Some(data);
                    }
                    for (bundle_name, data) in &bundle.manifests {
                        let safe = Path::new(bundle_name).file_name().and_then(|value| value.to_str()).unwrap_or("manifest");
                        let _ = fs::write(manifests_dir.join(safe), data);
                    }
                }
            }
            if let Some(data) = found {
                manifest_data.push((name, data));
            } else {
                missing_manifests += 1;
            }
        }

        let stale_folder = destination.join(&title);
        if stale_folder.is_dir()
            && stale_folder.join("manifest-bundle.tar").is_file()
            && !has_game_component(&stale_folder)
        {
            fs::remove_dir_all(&stale_folder).map_err(|error| LibraryError::io(&stale_folder, error))?;
        }
        let zip_path = destination.join(format!("{title}.zip"));
        let temporary = destination.join(format!(".{title}.zip.tmp"));
        // Build the manifest from the live library entry, not from a file that
        // may still describe an older launcher. Refresh the local file too so
        // the managed library and the backup agree.
        let appmanifest = serde_json::to_vec_pretty(&merged_game_appmanifest(game))
            .map_err(|error| LibraryError::Archive(error.to_string()))?;
        let _ = write_game_appmanifest(game);

        let mut tar_bytes = Vec::new();
        let manifest_count = manifest_data.len();
        {
            let mut archive = tar::Builder::new(&mut tar_bytes);
            let top = format!("manifests/{title}");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            archive.append_data(&mut header, &top, std::io::empty()).map_err(|error| LibraryError::Archive(error.to_string()))?;
            let mut append = |name: &str, data: &[u8]| -> Result<(), LibraryError> {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive.append_data(&mut header, format!("{top}/{name}"), data)
                    .map_err(|error| LibraryError::Archive(error.to_string()))?;
                Ok(())
            };
            append(&format!("{appid}.lua"), lua.as_bytes())?;
            if let Some(id) = game.metadata_app_id {
                append(&format!("{id}.smd.lua"), smd_lua_text(&lua, id).as_bytes())?;
            }
            for (name, data) in manifest_data {
                append(&name, &data)?;
            }
            archive.finish().map_err(|error| LibraryError::Archive(error.to_string()))?;
        }
        {
            let file = fs::File::create(&temporary).map_err(|error| LibraryError::io(&temporary, error))?;
            let mut zip = ZipWriter::new(file);
            let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file(format!("{title}/appmanifest_{appid}.json"), options).map_err(LibraryError::Zip)?;
            zip.write_all(&appmanifest).map_err(|error| LibraryError::io(&temporary, error))?;
            zip.start_file(format!("{title}/manifest-bundle.tar"), options).map_err(LibraryError::Zip)?;
            zip.write_all(&tar_bytes).map_err(|error| LibraryError::io(&temporary, error))?;
            files += 2;
            bytes = bytes.saturating_add(appmanifest.len() as u64 + tar_bytes.len() as u64);
            if let Ok(sidecar) = fs::read(game.installation.manifest.with_extension("cache.json")) {
                zip.start_file(format!("{title}/appmanifest_{appid}.cache.json"), options).map_err(LibraryError::Zip)?;
                zip.write_all(&sidecar).map_err(|error| LibraryError::io(&temporary, error))?;
                files += 1;
                bytes = bytes.saturating_add(sidecar.len() as u64);
            }
            let file = zip.finish().map_err(LibraryError::Zip)?;
            file.sync_data().map_err(|error| LibraryError::io(&temporary, error))?;
            fs::rename(&temporary, &zip_path).map_err(|error| LibraryError::io(&zip_path, error))?;
            summaries.push(GameExportSummary {
                title: game.title.clone(),
                path: zip_path.display().to_string(),
                lua: true,
                manifests: manifest_count,
                bytes: fs::metadata(&zip_path).map(|metadata| metadata.len()).unwrap_or(0),
            });
        }
    }
    progress(total, total, "Export complete").map_err(LibraryError::Archive)?;
    Ok(LibraryExportSummary {
        folder: destination.display().to_string(),
        games: total,
        files,
        bytes,
        generated_lua,
        missing_manifests,
        exports: summaries,
    })
}


#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub imported: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

#[derive(Default)]
struct ImportedGame {
    appmanifest: Vec<u8>,
    sidecar: Option<Vec<u8>>,
    lua: Option<String>,
    manifests: BTreeMap<String, Vec<u8>>,
    source: String,
}

fn parse_manifest_tar(data: &[u8], game: &mut ImportedGame) -> Result<(), LibraryError> {
    let mut archive = tar::Archive::new(Cursor::new(data));
    let entries = archive.entries().map_err(|error| LibraryError::Archive(error.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| LibraryError::Archive(error.to_string()))?;
        let path = entry.path().map_err(|error| LibraryError::Archive(error.to_string()))?;
        let Some(name) = path.file_name().and_then(|value| value.to_str()).map(str::to_owned) else { continue };
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).map_err(|error| LibraryError::Archive(error.to_string()))?;
        if name.ends_with(".lua") && !name.ends_with(".smd.lua") {
            game.lua = Some(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_owned());
        } else if name.ends_with(".manifest") {
            game.manifests.insert(name.to_owned(), bytes);
        }
    }
    Ok(())
}

/// Locate the game appmanifest in a backup folder.
///
/// A backup also carries `appmanifest_<id>.cache.json` next to the real
/// appmanifest. Both match a naive `appmanifest_*.json` test, and NTFS lists
/// the cache name first, so restore must exclude it explicitly.
pub fn backup_appmanifest(folder: &Path) -> Option<PathBuf> {
    fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("appmanifest_")
                        && name.ends_with(".json")
                        && !name.ends_with(".cache.json")
                })
        })
}

/// Normalize a backup appmanifest before restore.
///
/// Older backups carry `"format": 1` and no `backup_format`; their content
/// archive, directory and optional fixes/manifest archives are the same shape
/// as v2. Newer backups may omit `components` even when the archives exist.
/// Fill those fields in memory so one restore path handles every backup.
pub fn normalize_backup_manifest(
    manifest: &mut Value,
    folder: &Path,
) -> Result<(), LibraryError> {
    let marker = manifest.get("backup_format").and_then(Value::as_u64);
    match marker {
        Some(2) => {}
        Some(1) | None => {
            if !folder.join("content.tar").is_file() {
                return Err(LibraryError::Archive(
                    "Unsupported SteamTron backup format.".into(),
                ));
            }
            manifest["backup_format"] = Value::from(2);
        }
        Some(_) => {
            return Err(LibraryError::Archive(
                "Unsupported SteamTron backup format.".into(),
            ));
        }
    }
    if !manifest.get("components").is_some_and(Value::is_object) {
        manifest["components"] = serde_json::json!({});
    }
    let content_name = manifest
        .pointer("/content_archive/name")
        .and_then(Value::as_str)
        .or_else(|| manifest.pointer("/components/content/name").and_then(Value::as_str))
        .unwrap_or("content.tar")
        .to_owned();
    if manifest.pointer("/components/content").is_none() {
        manifest["components"]["content"] = serde_json::json!({ "name": content_name });
    }
    if manifest.get("content_archive").is_none() {
        manifest["content_archive"] = serde_json::json!({ "name": content_name });
    }
    if manifest
        .get("content_directory")
        .and_then(Value::as_str)
        .map_or(true, |value| value.trim().is_empty())
    {
        if let Some(directory) = first_tar_directory(&folder.join(&content_name))? {
            manifest["content_directory"] = Value::from(directory);
        }
    }
    if manifest.pointer("/components/manifest_bundle").is_none()
        && folder.join("manifest-bundle.tar").is_file()
    {
        manifest["components"]["manifest_bundle"] =
            serde_json::json!({ "name": "manifest-bundle.tar" });
    }
    if manifest.pointer("/components/fixes").is_none() {
        let fixes_directory = manifest
            .get("fixes_directory")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !fixes_directory.is_empty() {
            let title_archive = manifest
                .get("title")
                .and_then(Value::as_str)
                .map(|title| format!("{title}.tar"));
            let candidates = [
                manifest
                    .pointer("/fixes_archive/name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                Some("fixes.tar".to_owned()),
                title_archive,
            ];
            if let Some(name) = candidates
                .into_iter()
                .flatten()
                .find(|name| folder.join(name).is_file())
            {
                manifest["components"]["fixes"] = serde_json::json!({ "name": name });
            }
        }
    }
    Ok(())
}

/// Read the first directory pair (`common/<folder>`) from a legacy content tar.
fn first_tar_directory(path: &Path) -> Result<Option<String>, LibraryError> {
    if !path.is_file() {
        return Ok(None);
    }
    let file = fs::File::open(path).map_err(|error| LibraryError::io(path, error))?;
    let mut archive = tar::Archive::new(file);
    let mut entries = archive
        .entries()
        .map_err(|error| LibraryError::Archive(error.to_string()))?;
    let Some(entry) = entries.next() else {
        return Ok(None);
    };
    let entry = entry.map_err(|error| LibraryError::Archive(error.to_string()))?;
    let entry_path = entry
        .path()
        .map_err(|error| LibraryError::Archive(error.to_string()))?;
    let mut components = entry_path.components();
    let first = components.next().and_then(|part| part.as_os_str().to_str());
    let second = components.next().and_then(|part| part.as_os_str().to_str());
    match (first, second) {
        (Some("common"), Some(folder)) => Ok(Some(format!("common/{folder}"))),
        _ => Ok(None),
    }
}

fn read_folder(path: &Path) -> Result<Option<ImportedGame>, LibraryError> {
    let mut appmanifest = None;
    let mut game = ImportedGame { source: path.display().to_string(), ..Default::default() };
    for entry in fs::read_dir(path).map_err(|error| LibraryError::io(path, error))?.flatten() {
        let entry_path = entry.path();
        if !entry_path.is_file() { continue; }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("appmanifest_") && name.ends_with(".cache.json") {
            game.sidecar = Some(fs::read(&entry_path).map_err(|error| LibraryError::io(&entry_path, error))?);
        } else if name.starts_with("appmanifest_") && name.ends_with(".json") {
            appmanifest = Some(fs::read(&entry_path).map_err(|error| LibraryError::io(&entry_path, error))?);
        } else if name == "manifest-bundle.tar" {
            let data = fs::read(&entry_path).map_err(|error| LibraryError::io(&entry_path, error))?;
            parse_manifest_tar(&data, &mut game)?;
        }
    }
    let lua_dir = path.join("lua");
    if let Ok(entries) = fs::read_dir(&lua_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".lua") && !name.ends_with(".smd.lua") {
                game.lua = Some(fs::read_to_string(entry.path()).map_err(|error| LibraryError::io(entry.path(), error))?);
            }
        }
    }
    let manifests_dir = path.join("manifests");
    if let Ok(entries) = fs::read_dir(&manifests_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".manifest") {
                game.manifests.insert(name, fs::read(entry.path()).map_err(|error| LibraryError::io(entry.path(), error))?);
            }
        }
    }
    let Some(appmanifest) = appmanifest else { return Ok(None) };
    game.appmanifest = appmanifest;
    Ok(Some(game))
}

fn read_zip(path: &Path) -> Result<Option<ImportedGame>, LibraryError> {
    let mut archive = ZipArchive::new(fs::File::open(path).map_err(|error| LibraryError::io(path, error))?)
        .map_err(|error| LibraryError::Archive(error.to_string()))?;
    let mut game = ImportedGame { source: path.display().to_string(), ..Default::default() };
    let mut legacy = false;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| LibraryError::Archive(error.to_string()))?;
        if entry.is_dir() { continue; }
        let name = entry.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or("").to_owned();
        if name == "steamtron-backup.json" { legacy = true; continue; }
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(|error| LibraryError::Archive(error.to_string()))?;
        if base.starts_with("appmanifest_") && base.ends_with(".cache.json") {
            game.sidecar = Some(data);
        } else if base.starts_with("appmanifest_") && base.ends_with(".json") {
            game.appmanifest = data;
        } else if base == "manifest-bundle.tar" {
            parse_manifest_tar(&data, &mut game)?;
        } else if base.ends_with(".lua") && !base.ends_with(".smd.lua") {
            game.lua = Some(String::from_utf8_lossy(&data).trim_start_matches('\u{feff}').to_owned());
        } else if base.ends_with(".manifest") {
            game.manifests.insert(base, data);
        }
    }
    if game.appmanifest.is_empty() {
        return Ok(None);
    }
    let _ = legacy;
    Ok(Some(game))
}

fn collect_imports(inputs: &[PathBuf], warnings: &mut Vec<String>) -> Vec<ImportedGame> {
    let mut games = Vec::new();
    for input in inputs {
        if input.is_dir() {
            if let Ok(Some(game)) = read_folder(input) {
                games.push(game);
                continue;
            }
            if let Ok(entries) = fs::read_dir(input) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        if let Ok(Some(game)) = read_folder(&path) { games.push(game); }
                    } else if path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("zip")) {
                        match read_zip(&path) {
                            Ok(Some(game)) => games.push(game),
                            Ok(None) => warnings.push(format!("Skipped {}: no appmanifest found.", path.display())),
                            Err(error) => warnings.push(format!("Skipped {}: {error}", path.display())),
                        }
                    }
                }
            }
        } else if input.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("zip")) {
            match read_zip(input) {
                Ok(Some(game)) => games.push(game),
                Ok(None) => warnings.push(format!("Skipped {}: no appmanifest found.", input.display())),
                Err(error) => warnings.push(format!("Skipped {}: {error}", input.display())),
            }
        } else if input.is_file() {
            if let Ok(Some(game)) = read_folder(input.parent().unwrap_or(input)) { games.push(game); }
        }
    }
    games
}

fn import_one(library: &mut Library, drive: &Path, imported: &ImportedGame) -> Result<Game, LibraryError> {
    let manifest: Value = serde_json::from_slice(&imported.appmanifest)
        .map_err(|error| LibraryError::Archive(error.to_string()))?;
    let appid = manifest.get("steam_app_id").and_then(|value| value.as_u64()).map(|value| value as u32)
        .ok_or_else(|| LibraryError::Archive("Appmanifest has no Steam App ID.".into()))?;
    let title = manifest.get("title").and_then(|value| value.as_str()).unwrap_or("Steam Game").to_owned();
    let game_id = manifest.get("game_id").and_then(|value| value.as_str()).map(str::to_owned).unwrap_or_else(|| appid.to_string());
    let proton = manifest.get("proton").and_then(|value| value.as_str()).unwrap_or("").to_owned();
    let existing = library.game_by_app_id(appid).cloned().or_else(|| library.game(&game_id).cloned());
    let confirmed_before = existing.as_ref().is_some_and(|game| game.installation.confirmed);
    let setup_before = existing.as_ref().and_then(|game| game.setup_completed_at);
    let steam_before = existing.as_ref().and_then(|game| game.steam.clone());
    let artwork_before = existing.as_ref().map(|game| game.artwork.clone()).unwrap_or_default();
    let mut game = existing.unwrap_or_else(|| Game {
        id: game_id.clone(),
        title: title.clone(),
        metadata_app_id: Some(appid),
        metadata_source: None,
        installation: Installation {
            mode: InstallMode::Managed,
            root: PathBuf::new(),
            prefix: PathBuf::new(),
            proton: String::new(),
            manifest: PathBuf::new(),
            confirmed: false,
        },
        steam: None,
        launch: LaunchSettings::default(),
        launch_targets: Vec::new(),
        fixes_enabled: true,
        artwork: Artwork::default(),
        setup_completed_at: None,
    });
    game.title = title.clone();
    game.metadata_app_id = Some(appid);
    if game.installation.root.as_os_str().is_empty() {
        let layout = game_layout(drive, &game).map_err(|error| LibraryError::Archive(error.to_string()))?;
        game.installation.root = layout.content;
        game.installation.prefix = layout.prefix;
        game.installation.manifest = layout.manifest;
    }
    game.installation.proton = proton.clone();
    game.launch.proton = proton;
    if let Some(settings) = manifest.get("launch_settings") {
        if let Some(value) = settings.get("prefix_mode").and_then(|value| value.as_str()) {
            game.launch.prefix_mode = value.to_owned();
        }
        if let Some(value) = settings.get("requires_steam").and_then(|value| value.as_bool()) {
            game.launch.requires_steam = value;
        }
        if let Some(values) = settings.get("environment").and_then(|value| value.as_object()) {
            game.launch.environment = values.iter()
                .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
                .collect();
        }
    }
    if let Some(values) = manifest.get("launch_options").and_then(|value| value.as_array()) {
        game.launch.arguments = values.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect();
    }
    let entries = manifest.get("launch_targets").or_else(|| manifest.get("launcher_targets")).and_then(|value| value.as_array());
    let mut targets = Vec::new();
    if let Some(entries) = entries {
        for (index, entry) in entries.iter().enumerate() {
            let Some(executable) = entry.get("executable").and_then(|value| value.as_str()) else { continue };
            let path = if Path::new(executable).is_absolute() { PathBuf::from(executable) } else { game.installation.root.join(executable) };
            targets.push(LaunchTarget {
                id: entry.get("id").and_then(|value| value.as_str()).map(str::to_owned).unwrap_or_else(|| format!("t{}", index + 1)),
                name: entry.get("name").and_then(|value| value.as_str()).unwrap_or("").to_owned(),
                executable: path,
                arguments: entry.get("arguments").and_then(|value| value.as_array()).map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                primary: entry.get("primary").and_then(|value| value.as_bool()).unwrap_or(index == 0),
            });
        }
    }
    if targets.is_empty() {
        if let Some(relative) = manifest.get("launcher_relative_path").and_then(|value| value.as_str()).filter(|value| !value.is_empty()) {
            targets.push(LaunchTarget { id: "t1".into(), name: String::new(), executable: game.installation.root.join(relative), arguments: Vec::new(), primary: true });
        }
    }
    if !targets.is_empty() { game.launch_targets = targets; }
    if let Some(manifest_path) = Some(game.installation.manifest.clone()) {
        if let Some(parent) = manifest_path.parent() { fs::create_dir_all(parent).map_err(|error| LibraryError::io(parent, error))?; }
        fs::write(&manifest_path, &imported.appmanifest).map_err(|error| LibraryError::io(&manifest_path, error))?;
    }
    if let Some(sidecar) = &imported.sidecar {
        let path = game.installation.manifest.with_extension("cache.json");
        let newer = fs::read(&path).ok()
            .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
            .and_then(|value| value.get("dlc").and_then(|dlc| dlc.get("fetched_at")).and_then(|value| value.as_u64()))
            .unwrap_or(0)
            <= serde_json::from_slice::<serde_json::Value>(sidecar).ok()
                .and_then(|value| value.get("dlc").and_then(|dlc| dlc.get("fetched_at")).and_then(|value| value.as_u64()))
                .unwrap_or(0);
        if newer {
            fs::write(&path, sidecar).map_err(|error| LibraryError::io(&path, error))?;
        }
    }
    if let Some(lua) = &imported.lua {
        let app = appid.to_string();
        crate::write_persistent_bundle(&app, lua, &imported.manifests)?;
        crate::managed::write_managed_manifests(&app, &imported.manifests)?;
        if let Some(drive_base) = steamtron_core::library::steamtronapps_base_for(&game) {
            let _ = crate::discovery::write_drive_manifests(
                &drive_base,
                &app,
                Some(lua),
                &imported.manifests,
            );
        }
    }
    game.installation.confirmed = confirmed_before || game.installation.root.is_dir();
    game.setup_completed_at = setup_before.or_else(|| game.installation.confirmed.then_some(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64));
    game.steam = steam_before;
    game.artwork = artwork_before;
    library.upsert_game(game.clone()).map_err(|error| LibraryError::Archive(error.to_string()))?;
    Ok(game)
}

/// Build (or refresh) one library entry from a backup folder's appmanifest and
/// manifest bundle. The backup is self-contained, so this never touches the
/// network: restore must not download a manifest bundle it already has.
pub fn import_backup_entry(
    library: &mut Library,
    drive: &Path,
    folder: &Path,
) -> Result<Game, LibraryError> {
    let imported = read_folder(folder)?
        .ok_or_else(|| LibraryError::Archive("Backup has no appmanifest_*.json.".into()))?;
    import_one(library, drive, &imported)
}

/// Import metadata folders, one or more ZIPs, or a folder containing ZIPs.
pub fn import_game_metadata(inputs: &[PathBuf]) -> Result<ImportSummary, LibraryError> {
    import_game_metadata_with_progress(inputs, &mut |_, _, _| Ok(()))
}

pub fn import_game_metadata_with_progress(
    inputs: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<ImportSummary, LibraryError> {
    import_game_metadata_at_with_progress(inputs, &Library::default_path(), progress)
}

pub fn import_game_metadata_at(inputs: &[PathBuf], library_path: &Path) -> Result<ImportSummary, LibraryError> {
    import_game_metadata_at_with_progress(inputs, library_path, &mut |_, _, _| Ok(()))
}

pub fn import_game_metadata_at_with_progress(
    inputs: &[PathBuf],
    library_path: &Path,
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<ImportSummary, LibraryError> {
    let mut warnings = Vec::new();
    let games = collect_imports(inputs, &mut warnings);
    if games.is_empty() {
        return Err(LibraryError::Archive("No importable game metadata found.".into()));
    }
    let mut library = Library::open(library_path).map_err(|error| LibraryError::Archive(error.to_string()))?;
    let drive = library.drives().first().map(|drive| drive.root.clone())
        .ok_or_else(|| LibraryError::Archive("Add a library drive before importing.".into()))?;
    let total = games.len();
    let mut imported = 0;
    for (index, game) in games.iter().enumerate() {
        progress(index, total, &format!("Importing {} of {} · {}", index + 1, total, game.source))
            .map_err(LibraryError::Archive)?;
        match import_one(&mut library, &drive, game) {
            Ok(_) => imported += 1,
            Err(error) => warnings.push(format!("Skipped {}: {error}", game.source)),
        }
    }
    progress(total, total, "Import complete").map_err(LibraryError::Archive)?;
    // Keep the imported appmanifest bytes exact. It is the per-game config
    // file and is overlaid on the next open.
    library.save_index().map_err(|error| LibraryError::Archive(error.to_string()))?;
    Ok(ImportSummary { imported, skipped: total - imported, warnings })
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn imports_a_game_folder_and_writes_the_exact_appmanifest() {
        let temp = tempfile::tempdir().unwrap();
        let drive = temp.path().join("drive");
        fs::create_dir_all(&drive).unwrap();
        let library_path = temp.path().join("library.json");
        let mut library = Library::open(&library_path).unwrap();
        library.add_drive(&drive, "test", true).unwrap();
        library.save().unwrap();

        let folder = temp.path().join("Sample");
        fs::create_dir_all(&folder).unwrap();
        let appmanifest = br#"{"format":1,"game_id":"42","title":"Sample","steam_app_id":42,"content_directory":"common/Sample","launch_targets":[]}"#;
        fs::write(folder.join("appmanifest_42.json"), appmanifest).unwrap();

        let summary = import_game_metadata_at(&[folder], &library_path).unwrap();
        assert_eq!(summary.imported, 1);

        let library = Library::open(&library_path).unwrap();
        let game = library.game_by_app_id(42).expect("imported game");
        assert_eq!(game.title, "Sample");
        assert_eq!(fs::read(&game.installation.manifest).unwrap(), appmanifest);
    }

    #[test]
    fn imports_a_backup_entry_without_content_or_network() {
        let temp = tempfile::tempdir().unwrap();
        let drive = temp.path().join("drive");
        fs::create_dir_all(&drive).unwrap();
        let library_path = temp.path().join("library.json");
        let mut library = Library::open(&library_path).unwrap();
        library.add_drive(&drive, "test", true).unwrap();
        library.save().unwrap();

        let backup = temp.path().join("backup");
        fs::create_dir_all(&backup).unwrap();
        let appmanifest = br#"{"format":1,"game_id":"42","title":"Sample","steam_app_id":42,"content_directory":"common/Sample","launcher_targets":[{"executable":"game.exe","name":"Game","primary":true}]}"#;
        fs::write(backup.join("appmanifest_42.json"), appmanifest).unwrap();
        let mut manifests = BTreeMap::new();
        manifests.insert("42_1.manifest".to_owned(), vec![1, 2, 3]);
        write_manifest_tar(&backup, "Sample", "42", "addappid(42)\n", &manifests).unwrap();

        let game = import_backup_entry(&mut library, &drive, &backup).unwrap();
        assert_eq!(game.id, "42");
        assert_eq!(game.title, "Sample");
        assert_eq!(game.metadata_app_id, Some(42));
        assert!(!game.installation.root.exists(), "the backup entry must not create game content");
        assert!(game
            .launch_targets
            .iter()
            .any(|target| target.executable.ends_with("game.exe")));
    }

    #[test]
    fn backup_appmanifest_skips_the_cache_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("appmanifest_42.cache.json"), b"{}").unwrap();
        fs::write(temp.path().join("appmanifest_42.json"), b"{}").unwrap();
        let path = backup_appmanifest(temp.path()).expect("main appmanifest");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("appmanifest_42.json")
        );
    }

    #[test]
    fn normalizes_a_legacy_format_1_backup() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "common/Sample/file.txt", std::io::empty())
            .unwrap();
        fs::write(dir.join("content.tar"), builder.into_inner().unwrap()).unwrap();
        let mut manifests = BTreeMap::new();
        manifests.insert("42_1.manifest".to_owned(), vec![1, 2, 3]);
        write_manifest_tar(dir, "Sample", "42", "addappid(42)\n", &manifests).unwrap();

        let mut manifest = serde_json::json!({
            "format": 1,
            "game_id": "42",
            "title": "Sample",
            "steam_app_id": 42,
            "content_archive": {"name": "content.tar"}
        });
        normalize_backup_manifest(&mut manifest, dir).unwrap();
        assert_eq!(manifest.get("backup_format").and_then(Value::as_u64), Some(2));
        assert_eq!(
            manifest.pointer("/components/content/name").and_then(Value::as_str),
            Some("content.tar")
        );
        assert_eq!(
            manifest.pointer("/components/manifest_bundle/name").and_then(Value::as_str),
            Some("manifest-bundle.tar")
        );
        assert_eq!(
            manifest.get("content_directory").and_then(Value::as_str),
            Some("common/Sample")
        );
    }

    #[test]
    fn normalizes_legacy_fixes_and_rejects_unknown_formats() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("content.tar"), b"").unwrap();
        fs::write(dir.join("Sample.tar"), b"").unwrap();
        let mut manifest = serde_json::json!({
            "format": 1,
            "title": "Sample",
            "steam_app_id": 42,
            "fixes_directory": "fixes/Sample"
        });
        normalize_backup_manifest(&mut manifest, dir).unwrap();
        assert_eq!(
            manifest.pointer("/components/fixes/name").and_then(Value::as_str),
            Some("Sample.tar")
        );

        let mut unknown = serde_json::json!({ "backup_format": 3, "content_archive": {"name": "content.tar"} });
        assert!(normalize_backup_manifest(&mut unknown, dir).is_err());
    }

    #[test]
    fn fixes_tar_round_trips_files() {
        let temp = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        files.insert("steam_api64.dll".to_owned(), vec![1, 2, 3]);
        files.insert("steam_settings/steam_appid.txt".to_owned(), b"42".to_vec());
        let digest = write_fixes_tar(temp.path(), "Game", "Game.tar", &files).unwrap();
        assert_eq!(digest.len(), 64);
        let restored = read_fixes_tar(&temp.path().join("Game.tar"), "Game");
        assert_eq!(restored, files);
    }

    #[test]
    fn repaired_manifest_tar_contains_lua_and_manifests() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifests = BTreeMap::new();
        manifests.insert("42_1.manifest".to_owned(), vec![1, 2, 3]);
        write_manifest_tar(temp.path(), "Sample", "42", "addappid(42)\nsetManifestid(42,\"1\")\n", &manifests).unwrap();
        let (lua, restored) = read_manifest_tar(&temp.path().join("manifest-bundle.tar"));
        assert!(lua.unwrap().contains("addappid(42)"));
        assert_eq!(restored.get("42_1.manifest"), Some(&vec![1, 2, 3]));
    }

    #[test]
    fn repairs_a_missing_bundle_from_an_export_zip() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let temp = tempfile::tempdir().unwrap();
        let backup = temp.path().join("backups/Game");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("content.tar"), b"content").unwrap();
        let appmanifest = br#"{"steam_app_id":42,"title":"Game"}"#;
        fs::write(backup.join("appmanifest_42.json"), appmanifest).unwrap();

        let bundle_dir = temp.path().join("bundle");
        fs::create_dir_all(&bundle_dir).unwrap();
        let mut manifests = BTreeMap::new();
        manifests.insert("42_1.manifest".to_owned(), vec![1, 2, 3]);
        write_manifest_tar(&bundle_dir, "Game", "42", "addappid(42)\n", &manifests).unwrap();
        let bundle = fs::read(bundle_dir.join("manifest-bundle.tar")).unwrap();

        let zip_dir = temp.path().join("zips");
        fs::create_dir_all(&zip_dir).unwrap();
        let zip_file = fs::File::create(zip_dir.join("Game.zip")).unwrap();
        let mut zip = zip::ZipWriter::new(zip_file);
        let options = SimpleFileOptions::default();
        zip.start_file("Game/appmanifest_42.json", options).unwrap();
        zip.write_all(appmanifest).unwrap();
        zip.start_file("Game/manifest-bundle.tar", options).unwrap();
        zip.write_all(&bundle).unwrap();
        zip.finish().unwrap();

        let summary = repair_backup_manifests_with_zips(
            temp.path().join("backups").as_path(),
            Some(zip_dir.as_path()),
            &mut |_, _, _| Ok(()),
        ).unwrap();
        assert_eq!(summary.repaired, 1);
        let (lua, repaired) = read_manifest_tar(&backup.join("manifest-bundle.tar"));
        assert!(lua.unwrap().contains("addappid(42)"));
        assert!(repaired.contains_key("42_1.manifest"));
    }

    #[test]
    fn imports_an_exported_zip() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let temp = tempfile::tempdir().unwrap();
        let drive = temp.path().join("drive");
        fs::create_dir_all(&drive).unwrap();
        let library_path = temp.path().join("library.json");
        let mut library = Library::open(&library_path).unwrap();
        library.add_drive(&drive, "test", true).unwrap();
        library.save().unwrap();

        let zip_path = temp.path().join("Sample.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let appmanifest = br#"{"format":1,"game_id":"43","title":"Sample Zip","steam_app_id":43,"content_directory":"common/Sample Zip","launch_targets":[]}"#;
        zip.start_file("Sample Zip/appmanifest_43.json", SimpleFileOptions::default()).unwrap();
        zip.write_all(appmanifest).unwrap();
        zip.finish().unwrap();

        let summary = import_game_metadata_at(std::slice::from_ref(&zip_path), &library_path).unwrap();
        assert_eq!(summary.imported, 1);
        let library = Library::open(&library_path).unwrap();
        let game = library.game_by_app_id(43).expect("imported zip game");
        assert_eq!(game.title, "Sample Zip");
    }
}

#[derive(Debug, Serialize)]
pub struct BackupRepairSummary {
    pub scanned: usize,
    pub repaired: usize,
    pub complete: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

fn parse_manifest_tar_bytes(data: &[u8]) -> (Option<String>, BTreeMap<String, Vec<u8>>) {
    let mut lua = None;
    let mut manifests = BTreeMap::new();
    let mut archive = tar::Archive::new(Cursor::new(data));
    let Ok(entries) = archive.entries() else { return (lua, manifests) };
    for entry in entries.flatten() {
        let Ok(path) = entry.path() else { continue };
        let Some(name) = path.file_name().and_then(|value| value.to_str()).map(str::to_owned) else { continue };
        let mut entry = entry;
        let mut data = Vec::new();
        if entry.read_to_end(&mut data).is_err() { continue; }
        if name.ends_with(".lua") && !name.ends_with(".smd.lua") {
            lua = Some(String::from_utf8_lossy(&data).trim_start_matches('\u{feff}').to_owned());
        } else if name.ends_with(".manifest") {
            manifests.insert(name, data);
        }
    }
    (lua, manifests)
}

fn read_manifest_tar(path: &Path) -> (Option<String>, BTreeMap<String, Vec<u8>>) {
    let Ok(data) = fs::read(path) else { return (None, BTreeMap::new()) };
    parse_manifest_tar_bytes(&data)
}

fn export_zip_index(directory: &Path) -> BTreeMap<String, PathBuf> {
    let mut index = BTreeMap::new();
    let Ok(entries) = fs::read_dir(directory) else { return index };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("zip")) {
            continue;
        }
        let Ok(archive) = ZipArchive::new(fs::File::open(&path).map_err(|error| LibraryError::io(&path, error)).unwrap_or_else(|_| panic!("unreachable"))) else { continue };
        for name in archive.file_names() {
            let base = name.rsplit('/').next().unwrap_or(name);
            if let Some(rest) = base.strip_prefix("appmanifest_") {
                if let Some(appid) = rest.strip_suffix(".json") {
                    index.insert(appid.to_owned(), path.clone());
                }
            }
        }
    }
    index
}

fn bundle_from_export_zip(path: &Path) -> Option<(String, BTreeMap<String, Vec<u8>>)> {
    let mut archive = ZipArchive::new(fs::File::open(path).ok()?).ok()?;
    let mut lua = None;
    let mut manifests = BTreeMap::new();
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else { continue };
        let name = entry.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or(&name).to_owned();
        if base == "manifest-bundle.tar" {
            let mut data = Vec::new();
            entry.read_to_end(&mut data).ok()?;
            let (lua, manifests) = parse_manifest_tar_bytes(&data);
            return lua.map(|lua| (lua, manifests));
        }
        if base.ends_with(".lua") && !base.ends_with(".smd.lua") {
            let mut data = String::new();
            entry.read_to_string(&mut data).ok()?;
            lua = Some(data.trim_start_matches('\u{feff}').to_owned());
        } else if base.ends_with(".manifest") {
            let mut data = Vec::new();
            entry.read_to_end(&mut data).ok()?;
            manifests.insert(base, data);
        }
    }
    lua.map(|lua| (lua, manifests))
}

fn write_manifest_tar(
    folder: &Path,
    title: &str,
    appid: &str,
    lua: &str,
    manifests: &BTreeMap<String, Vec<u8>>,
) -> Result<(), LibraryError> {
    let path = folder.join("manifest-bundle.tar");
    let temporary = folder.join(format!(".manifest-bundle.tar.repair-{}", std::process::id()));
    let file = fs::File::create(&temporary).map_err(|error| LibraryError::io(&temporary, error))?;
    let mut archive = tar::Builder::new(file);
    // The wrapper folder is decorative: restore maps it to the installed game
    // folder. Sanitize it here so a title with `:` or `?` can never produce an
    // archive whose entries Windows cannot create.
    let bundle_folder = steamtron_core::library::safe_folder(title)
        .unwrap_or_else(|_| export_safe_name(title));
    let top = format!("manifests/{bundle_folder}");
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    archive.append_data(&mut header, &top, std::io::empty()).map_err(|error| LibraryError::Archive(error.to_string()))?;
    let mut append = |name: &str, data: &[u8]| -> Result<(), LibraryError> {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, format!("{top}/{name}"), data)
            .map_err(|error| LibraryError::Archive(error.to_string()))
    };
    append(&format!("{appid}.lua"), lua.as_bytes())?;
    if let Ok(id) = appid.parse::<u32>() {
        append(&format!("{id}.smd.lua"), smd_lua_text(lua, id).as_bytes())?;
    }
    for (name, data) in manifests {
        append(name, data)?;
    }
    let file = archive.into_inner().map_err(|error| LibraryError::Archive(error.to_string()))?;
    file.sync_data().map_err(|error| LibraryError::io(&temporary, error))?;
    fs::rename(&temporary, &path).map_err(|error| LibraryError::io(&path, error))
}

pub fn repair_backup_manifests(
    root: &Path,
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<BackupRepairSummary, LibraryError> {
    repair_backup_manifests_with_zips(root, None, progress)
}

pub fn repair_backup_manifests_with_zips(
    root: &Path,
    export_zips: Option<&Path>,
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<BackupRepairSummary, LibraryError> {
    let mut folders = Vec::new();
    if root.is_dir() {
        for entry in fs::read_dir(root).map_err(|error| LibraryError::io(root, error))?.flatten() {
            if entry.path().is_dir() && entry.path().join("content.tar").is_file() {
                folders.push(entry.path());
            }
        }
    }
    if folders.is_empty() && root.join("content.tar").is_file() {
        folders.push(root.to_path_buf());
    }
    if folders.is_empty() {
        return Err(LibraryError::Archive("No SteamTron backup folders found.".into()));
    }
    let total = folders.len();
    let zip_index = export_zips.map(export_zip_index).unwrap_or_default();
    let mut repaired = 0;
    let mut complete = 0;
    let mut skipped = 0;
    let mut warnings = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        let manifest_path = fs::read_dir(folder).ok().into_iter().flatten().flatten()
            .map(|entry| entry.path())
            .find(|path| path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("appmanifest_") && name.ends_with(".json")));
        let Some(manifest_path) = manifest_path else {
            skipped += 1;
            warnings.push(format!("Skipped {}: no appmanifest.", folder.display()));
            continue;
        };
        let manifest: Value = match fs::read(&manifest_path).ok().and_then(|data| serde_json::from_slice(&data).ok()) {
            Some(value) => value,
            None => {
                skipped += 1;
                warnings.push(format!("Skipped {}: invalid appmanifest.", folder.display()));
                continue;
            }
        };
        let appid = manifest.get("steam_app_id").and_then(|value| value.as_u64()).map(|value| value.to_string());
        let Some(appid) = appid else {
            skipped += 1;
            warnings.push(format!("Skipped {}: no Steam App ID.", folder.display()));
            continue;
        };
        let title = manifest.get("title").and_then(|value| value.as_str()).unwrap_or("Game");
        // Prefer the folder the backup already records for its content; it is
        // the name restore expects and is safe on every platform.
        let bundle_folder = manifest
            .get("content_directory")
            .and_then(|value| value.as_str())
            .and_then(|value| value.rsplit('/').next())
            .filter(|value| !value.is_empty())
            .unwrap_or(title)
            .to_owned();
        let tar = folder.join("manifest-bundle.tar");
        let (existing_lua, existing_manifests) = read_manifest_tar(&tar);
        if existing_lua.is_some() && !existing_manifests.is_empty() {
            complete += 1;
            continue;
        }
        let from_zip = zip_index.get(&appid).and_then(|path| bundle_from_export_zip(path));
        let source = if let Some((lua, manifests)) = from_zip {
            Some((lua, manifests))
        } else {
            crate::persistent_bundle(&appid)
                .or_else(|| crate::download_bundle(&appid).ok())
                .or_else(|| crate::managed::download_steamml(&appid).ok())
                .map(|bundle| (bundle.lua, bundle.manifests))
        };
        let Some((lua, bundle_manifests)) = source.filter(|(lua, _)| !lua.trim().is_empty()) else {
            skipped += 1;
            warnings.push(format!("Skipped {}: no Lua/manifest bundle available.", title));
            continue;
        };
        let mut manifests = bundle_manifests;
        for (name, data) in existing_manifests {
            manifests.entry(name).or_insert(data);
        }
        progress(index, total, &format!("Repairing {} of {} · {}", index + 1, total, title))
            .map_err(LibraryError::Archive)?;
        match write_manifest_tar(folder, &bundle_folder, &appid, &lua, &manifests) {
            Ok(()) => repaired += 1,
            Err(error) => {
                skipped += 1;
                warnings.push(format!("Skipped {}: {error}", title));
            }
        }
    }
    progress(total, total, "Backup metadata repair complete").map_err(LibraryError::Archive)?;
    Ok(BackupRepairSummary { scanned: total, repaired, complete, skipped, warnings })
}

#[derive(Debug, Serialize)]
pub struct FixesRepairSummary {
    pub scanned: usize,
    pub updated: usize,
    pub complete: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

fn collect_fix_files(root: &Path, base: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), LibraryError> {
    let entries = fs::read_dir(root).map_err(|error| LibraryError::io(root, error))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_fix_files(&path, base, files)?;
        } else if path.is_file() {
            let relative = path.strip_prefix(base).map_err(|error| LibraryError::Archive(error.to_string()))?;
            let key = relative.to_string_lossy().replace('\\', "/");
            let data = fs::read(&path).map_err(|error| LibraryError::io(&path, error))?;
            files.insert(key, data);
        }
    }
    Ok(())
}

fn read_fixes_tar(path: &Path, folder: &str) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let Ok(file) = fs::File::open(path) else { return files };
    let mut archive = tar::Archive::new(file);
    let Ok(entries) = archive.entries() else { return files };
    for entry in entries.flatten() {
        if entry.header().entry_type().is_dir() { continue; }
        let Ok(path) = entry.path() else { continue };
        let text = path.to_string_lossy().replace('\\', "/");
        let prefix = format!("fixes/{folder}/");
        let Some(relative) = text.strip_prefix(&prefix) else { continue };
        let mut entry = entry;
        let mut data = Vec::new();
        if entry.read_to_end(&mut data).is_ok() {
            files.insert(relative.to_owned(), data);
        }
    }
    files
}

fn write_fixes_tar(folder: &Path, content_folder: &str, file_name: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<String, LibraryError> {
    use sha2::Digest;
    let path = folder.join(file_name);
    let temporary = folder.join(format!(".{file_name}.repair-{}", std::process::id()));
    let file = fs::File::create(&temporary).map_err(|error| LibraryError::io(&temporary, error))?;
    let mut archive = tar::Builder::new(file);
    let top = format!("fixes/{content_folder}");
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    archive.append_data(&mut header, &top, std::io::empty()).map_err(|error| LibraryError::Archive(error.to_string()))?;
    for (relative, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, format!("{top}/{relative}"), data.as_slice())
            .map_err(|error| LibraryError::Archive(error.to_string()))?;
    }
    let file = archive.into_inner().map_err(|error| LibraryError::Archive(error.to_string()))?;
    file.sync_data().map_err(|error| LibraryError::io(&temporary, error))?;
    fs::rename(&temporary, &path).map_err(|error| LibraryError::io(&path, error))?;
    let bytes = fs::read(&path).map_err(|error| LibraryError::io(&path, error))?;
    let digest = sha2::Sha256::digest(&bytes);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn repair_backup_fixes(
    root: &Path,
    progress: &mut dyn FnMut(usize, usize, &str) -> Result<(), String>,
) -> Result<FixesRepairSummary, LibraryError> {
    let library = Library::load().map_err(|error| LibraryError::Archive(error.to_string()))?;
    let mut folders = Vec::new();
    for entry in fs::read_dir(root).map_err(|error| LibraryError::io(root, error))?.flatten() {
        if entry.path().is_dir() && entry.path().join("content.tar").is_file() {
            folders.push(entry.path());
        }
    }
    let total = folders.len();
    let mut updated = 0;
    let mut complete = 0;
    let mut skipped = 0;
    let mut warnings = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        let manifest_path = fs::read_dir(folder).ok().into_iter().flatten().flatten()
            .map(|entry| entry.path())
            .find(|path| path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("appmanifest_") && name.ends_with(".json")));
        let Some(manifest_path) = manifest_path else { skipped += 1; continue };
        let mut manifest: Value = match fs::read(&manifest_path).ok().and_then(|data| serde_json::from_slice(&data).ok()) {
            Some(value) => value,
            None => { skipped += 1; continue; }
        };
        let Some(appid) = manifest.get("steam_app_id").and_then(|value| value.as_u64()).map(|value| value as u32) else { skipped += 1; continue };
        let Some(game) = library.game_by_app_id(appid) else { skipped += 1; continue };
        let drive = steamtron_core::library::drive_root_for(&game.installation.root);
        let Some(layout) = drive.and_then(|drive| steamtron_core::library::game_layout(&drive, game).ok()) else { skipped += 1; continue };
        if !layout.fixes.is_dir() { skipped += 1; continue; }
        let content_folder = game.installation.root.file_name().and_then(|name| name.to_str()).unwrap_or("Game");
        let fixes_name = format!(
            "{}.tar",
            steamtron_core::library::safe_folder(&game.title).unwrap_or_else(|_| content_folder.to_owned())
        );
        let existing_name = manifest
            .get("components")
            .and_then(|value| value.get("fixes"))
            .and_then(|value| value.get("name"))
            .and_then(|value| value.as_str())
            .and_then(|value| Path::new(value).file_name().and_then(|name| name.to_str()))
            .unwrap_or("fixes.tar")
            .to_owned();
        let existing = read_fixes_tar(&folder.join(&existing_name), content_folder);
        let mut installed = BTreeMap::new();
        collect_fix_files(&layout.fixes, &layout.fixes, &mut installed)?;
        if installed.is_empty() { skipped += 1; continue; }
        let needs_update = !folder.join(&fixes_name).is_file() || installed.keys().any(|name| !existing.contains_key(name));
        if !needs_update { complete += 1; continue; }
        let mut merged = existing;
        for (name, data) in installed { merged.insert(name, data); }
        progress(index, total, &format!("Repairing fixes {} of {} · {}", index + 1, total, game.title))
            .map_err(LibraryError::Archive)?;
        let digest = match write_fixes_tar(folder, content_folder, &fixes_name, &merged) {
            Ok(digest) => digest,
            Err(error) => { skipped += 1; warnings.push(format!("Skipped {}: {error}", game.title)); continue; }
        };
        if existing_name != fixes_name {
            let _ = fs::remove_file(folder.join(existing_name));
        }
        manifest["fixes_directory"] = Value::String(format!("fixes/{content_folder}"));
        manifest["components"]["fixes"] = serde_json::json!({"name": fixes_name, "sha256":digest});
        let temporary = manifest_path.with_extension("json.steamtron.tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(&manifest).map_err(|error| LibraryError::Archive(error.to_string()))?)
            .map_err(|error| LibraryError::io(&temporary, error))?;
        fs::rename(&temporary, &manifest_path).map_err(|error| LibraryError::io(&manifest_path, error))?;
        updated += 1;
    }
    progress(total, total, "Backup fixes repair complete").map_err(LibraryError::Archive)?;
    Ok(FixesRepairSummary { scanned: total, updated, complete, skipped, warnings })
}

#[cfg(test)]
mod launch_target_tests {
    use super::*;

    fn sample_game(root: &Path, manifest: &Path, targets: Vec<LaunchTarget>) -> Game {
        Game {
            id: "42".into(),
            title: "Sample".into(),
            metadata_app_id: Some(42),
            metadata_source: None,
            installation: Installation {
                mode: InstallMode::Managed,
                root: root.to_path_buf(),
                prefix: PathBuf::new(),
                proton: String::new(),
                manifest: manifest.to_path_buf(),
                confirmed: true,
            },
            steam: None,
            launch: LaunchSettings::default(),
            launch_targets: targets,
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: None,
        }
    }

    fn target(name: &str, executable: PathBuf, primary: bool) -> LaunchTarget {
        LaunchTarget {
            id: name.to_lowercase(),
            name: name.into(),
            executable,
            arguments: Vec::new(),
            primary,
        }
    }

    #[test]
    fn write_appmanifest_records_the_live_target_and_keeps_extra_fields() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("common").join("Sample");
        fs::create_dir_all(&root).unwrap();
        let play = root.join("Play.exe");
        fs::write(&play, b"MZ").unwrap();
        let manifest = temp.path().join("appmanifest_42.json");
        fs::write(
            &manifest,
            br#"{"detail":"keep","launcher_targets":[{"id":"old","name":"Old","executable":"Sample/Old.exe","primary":true}]}"#,
        )
        .unwrap();
        let game = sample_game(&root, &manifest, vec![target("Play", play, true)]);

        let written = write_game_appmanifest(&game).unwrap();
        assert_eq!(written, manifest);
        let data: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(data["detail"], "keep");
        assert_eq!(data["launcher_relative_path"], "Play.exe");
        assert_eq!(data["launcher_targets"].as_array().unwrap().len(), 1);
        assert_eq!(data["launcher_targets"][0]["name"], "Play");
        assert!(data.get("launch_targets").is_none());
    }

    #[test]
    fn restore_keeps_a_working_configured_target_over_the_backup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Sample");
        fs::create_dir_all(&root).unwrap();
        let play = root.join("Play.exe");
        fs::write(&play, b"MZ").unwrap();
        let existing = vec![target("Play", play.clone(), true)];
        let backup = vec![target("Old", root.join("Old.exe"), true)];

        let selected = restored_launch_targets(&existing, &backup, &root);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].executable, play);
        assert!(selected[0].primary);
    }

    #[test]
    fn restore_uses_backup_targets_when_the_configured_one_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Sample");
        fs::create_dir_all(&root).unwrap();
        let game = root.join("game.exe");
        fs::write(&game, b"MZ").unwrap();
        let existing = vec![target("Play", root.join("Play.exe"), true)];
        let backup = vec![target("Game", game.clone(), true)];

        let selected = restored_launch_targets(&existing, &backup, &root);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].executable, game);
        assert!(selected[0].primary);
    }

    #[test]
    fn restore_returns_empty_when_no_target_exists() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Sample");
        fs::create_dir_all(&root).unwrap();
        let existing = vec![target("Play", root.join("Play.exe"), true)];
        let backup = vec![target("Game", root.join("game.exe"), true)];

        assert!(restored_launch_targets(&existing, &backup, &root).is_empty());
    }
}
