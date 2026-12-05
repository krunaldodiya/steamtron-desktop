//! Per-drive persistence of Lua/depot manifests and automatic game adoption.
//!
//! Storing `<App ID>.lua` and `<depot>_<gid>.manifest` alongside `common/`,
//! `fixes/`, `compatdata/`, and `appmanifest_<App ID>.json` under
//! `<drive>/SteamTronLibrary/steamtronapps/manifests/<App ID>/` lets users
//! reinstall or switch OSes, re-register the drive, and automatically restore
//! their library, launchers, fixes, prefixes, depot metadata, and Steam entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use steamtron_core::library::{
    Artwork, Game, InstallMode, Installation, LaunchMode, LaunchSettings, LaunchTarget, Library,
    MetadataSource, RegistrationState, SteamRegistration, detect_game_executable,
    manifest_target_items, mark_setup_completed, safe_folder, steamtronapps_base_for,
    steamtronapps_root, write_atomic,
};
use steamtron_core::runtime::resolve_executable;
use steamtron_register::{RegistrationBackend, RegistrationRequest};

use crate::{
    LibraryError, canonical_lua, normalize_appid, sanitize_title, title_for_appid,
    windows_only_lua,
};

#[derive(Clone, Debug, Serialize)]
pub struct AdoptedGameSummary {
    pub id: String,
    pub title: String,
    pub app_id: Option<u32>,
    pub source: String,
    pub registered: bool,
    pub launchers: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DriveAdoptReport {
    pub drive: String,
    pub adopted: Vec<AdoptedGameSummary>,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

fn sanitize_manifest_filename(name: &str) -> &str {
    Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("manifest")
}

/// Write Lua and depot `.manifest` files into `<drive_base>/manifests/<appid>/`.
pub fn write_drive_manifests(
    drive_base: &Path,
    appid: &str,
    lua: Option<&str>,
    manifests: &BTreeMap<String, Vec<u8>>,
) -> Result<(), LibraryError> {
    let has_lua = lua.is_some_and(|text| !text.trim().is_empty());
    if !has_lua && manifests.is_empty() {
        return Ok(());
    }
    let directory = drive_base.join("manifests").join(appid);
    fs::create_dir_all(&directory).map_err(|error| LibraryError::io(&directory, error))?;
    if let Some(text) = lua.filter(|text| !text.trim().is_empty()) {
        let lua_path = directory.join(format!("{appid}.lua"));
        let bytes = text.as_bytes();
        let unchanged = fs::read(&lua_path).ok().is_some_and(|cur| cur == bytes);
        if !unchanged {
            write_atomic(&lua_path, bytes)
                .map_err(|error| LibraryError::Invalid(error.to_string()))?;
        }
    }
    for (name, data) in manifests {
        let safe = sanitize_manifest_filename(name);
        let path = directory.join(safe);
        let unchanged = fs::read(&path).ok().is_some_and(|cur| cur == *data);
        if !unchanged {
            write_atomic(&path, data).map_err(|error| LibraryError::Invalid(error.to_string()))?;
        }
    }
    Ok(())
}

/// Read persisted `<appid>.lua` and `*.manifest` files from a drive library root.
pub fn read_drive_manifests(
    drive_base: &Path,
    appid: &str,
) -> (Option<String>, BTreeMap<String, Vec<u8>>) {
    let manifest_dir = drive_base.join("manifests").join(appid);
    let lua_candidates = [
        manifest_dir.join(format!("{appid}.lua")),
        drive_base.join("lua").join(format!("{appid}.lua")),
    ];
    let lua = lua_candidates
        .into_iter()
        .find(|path| path.is_file())
        .and_then(|path| fs::read_to_string(path).ok())
        .filter(|text| !text.trim().is_empty());

    let mut manifests = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(&manifest_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path.extension().and_then(|ext| ext.to_str()) == Some("manifest")
            {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if let Ok(bytes) = fs::read(&path) {
                        manifests.insert(name.to_owned(), bytes);
                    }
                }
            }
        }
    }
    (lua, manifests)
}

/// Mirror existing global Lua & depot manifest data onto every mounted drive.
pub fn backfill_drive_manifests() -> usize {
    backfill_drive_manifests_at(&Library::default_path())
}

pub fn backfill_drive_manifests_at(library_path: &Path) -> usize {
    let Ok(library) = Library::open(library_path) else {
        return 0;
    };
    let mut synced = 0usize;
    let layout = steamtron_core::paths::layout();
    for game in library.games() {
        let Some(app_id) = game.metadata_app_id else {
            continue;
        };
        let Some(base) = steamtronapps_base_for(game) else {
            continue;
        };
        if !base.is_dir() && !base.parent().is_some_and(Path::is_dir) {
            continue;
        }
        let appid = app_id.to_string();
        let (drive_lua, drive_manifests) = read_drive_manifests(&base, &appid);
        let bundle = crate::persistent_bundle(&appid);

        let lua = drive_lua
            .clone()
            .or_else(|| {
                steamtron_core::steam::steam_root()
                    .ok()
                    .map(|root| root.join("config/stplug-in").join(format!("{appid}.lua")))
                    .filter(|path| path.is_file())
                    .and_then(|path| fs::read_to_string(path).ok())
            })
            .or_else(|| bundle.as_ref().map(|item| item.lua.clone()));

        let mut manifests = BTreeMap::new();
        let global_dir = layout.manifests_for(&appid);
        for dir in [global_dir, layout.manifests()] {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && path.extension().and_then(|ext| ext.to_str()) == Some("manifest")
                    {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            if !manifests.contains_key(name) {
                                if let Ok(bytes) = fs::read(&path) {
                                    manifests.insert(name.to_owned(), bytes);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(bundle) = bundle.as_ref() {
            for (name, bytes) in &bundle.manifests {
                manifests
                    .entry(sanitize_manifest_filename(name).to_owned())
                    .or_insert_with(|| bytes.clone());
            }
        }

        let needs_lua = lua.is_some() && drive_lua.is_none();
        let needs_manifests = manifests.keys().any(|name| !drive_manifests.contains_key(name));
        if (needs_lua || needs_manifests)
            && write_drive_manifests(&base, &appid, lua.as_deref(), &manifests).is_ok()
        {
            synced += 1;
        }
    }
    synced
}

fn normalized_root_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn is_appmanifest_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("appmanifest_")
                && name.ends_with(".json")
                && !name.ends_with(".cache.json")
        })
}

fn scan_steam_appid_in_dir(root: &Path, depth: usize) -> Option<u32> {
    if depth > 4 || !root.is_dir() {
        return None;
    }
    let candidate = root.join("steam_appid.txt");
    if candidate.is_file() {
        if let Ok(text) = fs::read_to_string(&candidate) {
            let trimmed = text.trim();
            if let Some(valid) = normalize_appid(trimmed) {
                if let Ok(parsed) = valid.parse::<u32>() {
                    return Some(parsed);
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir(root) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if let Some(found) = scan_steam_appid_in_dir(&path, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

fn restore_manifest_and_register(
    drive_base: &Path,
    appid: u32,
    title: &str,
    backend: Option<&dyn RegistrationBackend>,
    warnings: &mut Vec<String>,
) -> Option<SteamRegistration> {
    let appid_str = appid.to_string();
    let (mut lua, mut manifests) = read_drive_manifests(drive_base, &appid_str);

    if lua.is_none() || manifests.is_empty() {
        if let Some(bundle) = crate::persistent_bundle(&appid_str) {
            if lua.is_none() && !bundle.lua.trim().is_empty() {
                lua = Some(bundle.lua.clone());
            }
            for (name, bytes) in bundle.manifests {
                manifests
                    .entry(sanitize_manifest_filename(&name).to_owned())
                    .or_insert(bytes);
            }
        }
    }
    let global_dir = steamtron_core::paths::layout().manifests_for(&appid_str);
    if let Ok(entries) = fs::read_dir(&global_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path.extension().and_then(|ext| ext.to_str()) == Some("manifest")
            {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if !manifests.contains_key(name) {
                        if let Ok(bytes) = fs::read(&path) {
                            manifests.insert(name.to_owned(), bytes);
                        }
                    }
                }
            }
        }
    }

    if !manifests.is_empty() {
        let _ = crate::managed::write_managed_manifests(&appid_str, &manifests);
    }
    if let Some(lua_text) = lua.as_deref() {
        let _ = crate::write_persistent_bundle(&appid_str, lua_text, &manifests);
        let _ = write_drive_manifests(drive_base, &appid_str, Some(lua_text), &manifests);
    }

    let backend = backend.filter(|b| b.status().map(|s| s.ready).unwrap_or(false))?;
    if backend
        .verify(&appid_str)
        .map(|state| state.registered)
        .unwrap_or(false)
    {
        return Some(SteamRegistration {
            app_id: appid,
            registered: true,
            backend: backend.id().to_owned(),
            state: RegistrationState::Registered,
            registered_at: now_secs(),
            launch_mode: LaunchMode::Emulator,
        });
    }
    let lua_text = lua?;
    let filtered = windows_only_lua(&appid_str, &lua_text)
        .unwrap_or_else(|_| canonical_lua(&lua_text));
    match backend.register(&RegistrationRequest {
        app_id: &appid_str,
        title,
        lua: &filtered,
        manifests: &manifests,
    }) {
        Ok(reg) => Some(SteamRegistration {
            app_id: appid,
            registered: true,
            backend: reg.backend,
            state: RegistrationState::PendingRestart,
            registered_at: now_secs(),
            launch_mode: LaunchMode::Emulator,
        }),
        Err(error) => {
            warnings.push(format!("Could not re-register {title} ({appid}): {error}"));
            None
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn resolve_manifest_targets(
    manifest: &serde_json::Value,
    content_root: &Path,
) -> Vec<LaunchTarget> {
    let mut targets = Vec::new();
    if let Some(items) = manifest_target_items(manifest) {
        for (index, item) in items.iter().enumerate() {
            let Some(raw_exec) = item
                .get("executable")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let normalized = raw_exec.replace('\\', "/");
            let candidate = Path::new(&normalized);
            let Some(executable) = resolve_executable(content_root, candidate) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    executable
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Game")
                        .to_owned()
                });
            let arguments = item
                .get("arguments")
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            targets.push(LaunchTarget {
                id: item
                    .get("id")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("t{}", index + 1)),
                name,
                executable,
                arguments,
                primary: item
                    .get("primary")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(index == 0),
            });
        }
    } else if let Some(relative) = manifest
        .get("launcher_relative_path")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        let normalized = relative.replace('\\', "/");
        if let Some(executable) = resolve_executable(content_root, Path::new(&normalized)) {
            let name = executable
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Game")
                .to_owned();
            targets.push(LaunchTarget {
                id: "t1".into(),
                name,
                executable,
                arguments: Vec::new(),
                primary: true,
            });
        }
    }
    if targets.is_empty() && content_root.is_dir() {
        if let Some((executable, name)) = detect_game_executable(content_root) {
            targets.push(LaunchTarget {
                id: "t1".into(),
                name,
                executable,
                arguments: Vec::new(),
                primary: true,
            });
        }
    }
    let mut claimed = false;
    for target in &mut targets {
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
    targets
}

fn sanitize_cross_os_launch_fields(game: &mut Game) {
    #[cfg(target_os = "windows")]
    {
        game.launch.proton.clear();
        game.installation.proton.clear();
    }
    #[cfg(not(target_os = "windows"))]
    {
        for field in [&mut game.launch.proton, &mut game.installation.proton] {
            if field.is_empty() {
                continue;
            }
            if let Some(resolved) = steamtron_core::runtime::resolve_proton_spec(field) {
                *field = resolved.display().to_string();
            } else if !Path::new(field.as_str()).exists() {
                field.clear();
            }
        }
    }
    if !game.launch.prelaunch.is_empty() && !Path::new(&game.launch.prelaunch).is_file() {
        game.launch.prelaunch.clear();
        game.launch.prelaunch_sha256.clear();
    }
}

/// Scan `<drive_root>/SteamTronLibrary/steamtronapps` for existing games
/// (`appmanifest_*.json` and orphan `common/<Game>` folders) and adopt any
/// missing entries into `library_path`.
pub fn adopt_drive_games_at(
    library_path: &Path,
    drive_root: &Path,
    backend: Option<&dyn RegistrationBackend>,
) -> Result<DriveAdoptReport, LibraryError> {
    let mut library = Library::open(library_path)
        .map_err(|error| LibraryError::Invalid(error.to_string()))?;
    let base = steamtronapps_root(drive_root);
    let mut report = DriveAdoptReport {
        drive: drive_root.display().to_string(),
        adopted: Vec::new(),
        skipped: 0,
        warnings: Vec::new(),
    };
    if !base.is_dir() {
        return Ok(report);
    }

    let mut known_ids: BTreeSet<String> = library
        .games()
        .iter()
        .map(|game| game.id.to_ascii_lowercase())
        .collect();
    let mut known_app_ids: BTreeSet<u32> = library
        .games()
        .iter()
        .filter_map(|game| game.metadata_app_id)
        .collect();
    let mut known_roots: BTreeSet<String> = library
        .games()
        .iter()
        .map(|game| normalized_root_key(&game.installation.root))
        .filter(|value| !value.is_empty())
        .collect();

    // Pass 1: Adopt games described by `appmanifest_*.json` on the drive.
    let mut manifest_files: Vec<PathBuf> = fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_appmanifest_file(path))
        .collect();
    manifest_files.sort();
    let mut relocated = false;

    for manifest_path in manifest_files {
        let Ok(bytes) = fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            report.warnings.push(format!(
                "Skipped unreadable manifest {}",
                manifest_path.display()
            ));
            continue;
        };
        let app_id = manifest
            .get("steam_app_id")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value as u32);
        let raw_title = manifest
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| app_id.and_then(|id| title_for_appid(&id.to_string())))
            .unwrap_or_else(|| "Steam Game".to_owned());
        let title = sanitize_title(&raw_title);
        let id = manifest
            .get("game_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| app_id.map(|value| value.to_string()))
            .unwrap_or_else(|| safe_folder(&title).unwrap_or_else(|_| "game".into()));

        let content_dir_rel = manifest
            .get("content_directory")
            .and_then(serde_json::Value::as_str)
            .map(|value| value.replace('\\', "/"))
            .unwrap_or_default();
        let candidate_root = if !content_dir_rel.is_empty() && base.join(&content_dir_rel).is_dir() {
            base.join(&content_dir_rel)
        } else {
            let folder = safe_folder(&title).unwrap_or_else(|_| id.clone());
            base.join("common").join(folder)
        };
        let root_key = normalized_root_key(&candidate_root);
        let relocated_existing = if known_ids.contains(&id.to_ascii_lowercase())
            || app_id.is_some_and(|aid| known_app_ids.contains(&aid))
        {
            library
                .games()
                .iter()
                .find(|game| {
                    game.id.eq_ignore_ascii_case(&id)
                        || app_id.is_some_and(|aid| game.metadata_app_id == Some(aid))
                })
                .filter(|existing| {
                    (existing.installation.mode == InstallMode::Managed
                        || steamtron_core::library::drive_root_for(&existing.installation.root)
                            .is_some())
                        && !existing.installation.root.is_dir()
                        && candidate_root.is_dir()
                })
                .cloned()
        } else {
            None
        };
        if let Some(mut existing) = relocated_existing {
            existing.installation.mode = InstallMode::Managed;
            existing.installation.root = candidate_root.clone();
            existing.installation.manifest = manifest_path.clone();
            existing.installation.confirmed = true;
            existing.apply_appmanifest_settings_at(&manifest, &base);
            existing.launch_targets = resolve_manifest_targets(&manifest, &candidate_root);
            #[cfg(not(target_os = "windows"))]
            steamtron_core::library::normalize_linux_umu_prefix(&mut existing);
            sanitize_cross_os_launch_fields(&mut existing);
            if !existing.launch_targets.is_empty() {
                mark_setup_completed(&mut existing);
            }
            if library.upsert_game(existing).is_ok() {
                relocated = true;
                known_roots.insert(root_key);
                report.adopted.push(AdoptedGameSummary {
                    id,
                    title,
                    app_id,
                    source: "relocated".into(),
                    registered: false,
                    launchers: 0,
                });
                continue;
            }
        }
        if known_ids.contains(&id.to_ascii_lowercase())
            || app_id.is_some_and(|aid| known_app_ids.contains(&aid))
            || known_roots.contains(&root_key)
        {
            report.skipped += 1;
            continue;
        }

        let has_drive_lua = app_id.is_some_and(|aid| {
            let (lua, _) = read_drive_manifests(&base, &aid.to_string());
            lua.is_some()
        });
        if !candidate_root.is_dir() && !has_drive_lua {
            report.skipped += 1;
            continue;
        }

        let folder_name = candidate_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| safe_folder(&title).ok())
            .unwrap_or_else(|| id.clone());
        let manifest_prefix_mode = manifest
            .get("launch_settings")
            .and_then(|s| s.get("prefix_mode"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("umu");
        let prefix = manifest
            .get("compatdata_directory")
            .and_then(serde_json::Value::as_str)
            .map(|value| value.replace('\\', "/"))
            .filter(|value| !value.trim().is_empty())
            .map(|value| {
                #[cfg(target_os = "windows")]
                {
                    let _ = manifest_prefix_mode;
                    base.join(value)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    if manifest_prefix_mode == "steam" {
                        base.join(value)
                    } else {
                        let name = Path::new(&value)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|n| !n.is_empty() && *n != "pfx")
                            .unwrap_or(&folder_name);
                        steamtron_core::library::managed_prefix_for(&base, name)
                    }
                }
            })
            .unwrap_or_else(|| steamtron_core::library::managed_prefix_for(&base, &folder_name));

        let mut game = Game {
            id: id.clone(),
            title: title.clone(),
            metadata_app_id: app_id,
            metadata_source: app_id.map(|aid| MetadataSource {
                provider: "steam".into(),
                id: aid,
            }),
            installation: Installation {
                mode: InstallMode::Managed,
                root: candidate_root.clone(),
                prefix,
                proton: String::new(),
                manifest: manifest_path.clone(),
                confirmed: candidate_root.is_dir(),
            },
            steam: None,
            launch: LaunchSettings {
                prefix_mode: library.settings().default_prefix_mode.clone(),
                ..LaunchSettings::default()
            },
            launch_targets: Vec::new(),
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: None,
        };
        game.apply_appmanifest_settings_at(&manifest, &base);
        game.installation.root = candidate_root.clone();
        game.installation.mode = InstallMode::Managed;
        game.installation.manifest = manifest_path;
        game.installation.confirmed = candidate_root.is_dir();
        game.launch_targets = resolve_manifest_targets(&manifest, &candidate_root);
        sanitize_cross_os_launch_fields(&mut game);
        if game.installation.confirmed && !game.launch_targets.is_empty() {
            mark_setup_completed(&mut game);
        }
        if let Some(aid) = app_id {
            game.steam = restore_manifest_and_register(
                &base,
                aid,
                &game.title,
                backend,
                &mut report.warnings,
            );
        }
        let registered = game.steam.as_ref().is_some_and(|reg| reg.registered);
        let launchers = game.launch_targets.len();
        let summary = AdoptedGameSummary {
            id: game.id.clone(),
            title: game.title.clone(),
            app_id: game.metadata_app_id,
            source: "appmanifest".into(),
            registered,
            launchers,
        };
        if let Err(error) = library.upsert_game(game) {
            report
                .warnings
                .push(format!("Could not add {}: {error}", summary.title));
            continue;
        }
        known_ids.insert(id.to_ascii_lowercase());
        if let Some(aid) = app_id {
            known_app_ids.insert(aid);
        }
        known_roots.insert(root_key);
        report.adopted.push(summary);
    }

    // Pass 2: Adopt orphan `common/<Folder>` folders lacking an `appmanifest_*.json`.
    let common_root = base.join("common");
    let mut folders: Vec<PathBuf> = fs::read_dir(&common_root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
        })
        .collect();
    folders.sort();

    for folder_path in folders {
        let root_key = normalized_root_key(&folder_path);
        if known_roots.contains(&root_key) {
            continue;
        }
        let Some(folder_name) = folder_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let fixes_folder = base.join("fixes").join(folder_name);
        let app_id = scan_steam_appid_in_dir(&folder_path, 0)
            .or_else(|| scan_steam_appid_in_dir(&fixes_folder, 0));
        if app_id.is_some_and(|aid| known_app_ids.contains(&aid)) {
            report.skipped += 1;
            continue;
        }
        let detected = detect_game_executable(&folder_path);
        if detected.is_none() && app_id.is_none() {
            continue;
        }

        let title = app_id
            .and_then(|aid| title_for_appid(&aid.to_string()))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| folder_name.to_owned());
        let base_id = app_id
            .map(|aid| aid.to_string())
            .unwrap_or_else(|| {
                let slug: String = folder_name
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '-' })
                    .collect();
                slug.trim_matches('-').to_owned()
            });
        let mut id = if base_id.is_empty() { "game".to_owned() } else { base_id.clone() };
        let mut suffix = 2usize;
        while known_ids.contains(&id.to_ascii_lowercase()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        let manifest_name = format!(
            "appmanifest_{}.json",
            app_id.map(|aid| aid.to_string()).unwrap_or_else(|| id.clone())
        );
        let launch_targets = detected
            .into_iter()
            .map(|(executable, name)| LaunchTarget {
                id: "t1".into(),
                name,
                executable,
                arguments: Vec::new(),
                primary: true,
            })
            .collect::<Vec<_>>();

        let mut game = Game {
            id: id.clone(),
            title: title.clone(),
            metadata_app_id: app_id,
            metadata_source: app_id.map(|aid| MetadataSource {
                provider: "steam".into(),
                id: aid,
            }),
            installation: Installation {
                mode: InstallMode::Managed,
                root: folder_path.clone(),
                prefix: steamtron_core::library::managed_prefix_for(&base, &folder_name),
                proton: String::new(),
                manifest: base.join(manifest_name),
                confirmed: true,
            },
            steam: None,
            launch: LaunchSettings {
                prefix_mode: library.settings().default_prefix_mode.clone(),
                ..LaunchSettings::default()
            },
            launch_targets,
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: None,
        };
        if !game.launch_targets.is_empty() {
            mark_setup_completed(&mut game);
        }
        if let Some(aid) = app_id {
            game.steam = restore_manifest_and_register(
                &base,
                aid,
                &game.title,
                backend,
                &mut report.warnings,
            );
        }
        let registered = game.steam.as_ref().is_some_and(|reg| reg.registered);
        let launchers = game.launch_targets.len();
        let summary = AdoptedGameSummary {
            id: game.id.clone(),
            title: game.title.clone(),
            app_id: game.metadata_app_id,
            source: "common".into(),
            registered,
            launchers,
        };
        if let Err(error) = library.upsert_game(game) {
            report
                .warnings
                .push(format!("Could not add {}: {error}", summary.title));
            continue;
        }
        known_ids.insert(id.to_ascii_lowercase());
        if let Some(aid) = app_id {
            known_app_ids.insert(aid);
        }
        known_roots.insert(root_key);
        report.adopted.push(summary);
    }

    if !report.adopted.is_empty() || relocated {
        library
            .save()
            .map_err(|error| LibraryError::Invalid(error.to_string()))?;
    }
    let _ = steamtron_core::library::normalize_drive_appmanifests(&base);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamtron_register::{
        BackendStatus, Registration, RegistrationError, RegistrationState as BackendRegistrationState,
    };

    struct MemoryBackend {
        root: PathBuf,
    }

    impl RegistrationBackend for MemoryBackend {
        fn id(&self) -> &'static str {
            "memory"
        }
        fn status(&self) -> Result<BackendStatus, RegistrationError> {
            Ok(BackendStatus {
                platform: "test",
                backend: self.id(),
                installed: true,
                ready: true,
                steam_root: self.root.display().to_string(),
                lua_dir: self.root.display().to_string(),
                details: String::new(),
            })
        }
        fn register(
            &self,
            request: &RegistrationRequest<'_>,
        ) -> Result<Registration, RegistrationError> {
            fs::create_dir_all(&self.root).unwrap();
            let lua_path = self.root.join(format!("{}.lua", request.app_id));
            fs::write(&lua_path, request.lua).unwrap();
            Ok(Registration {
                app_id: request.app_id.to_owned(),
                title: request.title.to_owned(),
                backend: self.id().to_owned(),
                lua_path,
                manifests: Vec::new(),
            })
        }
        fn verify(&self, app_id: &str) -> Result<BackendRegistrationState, RegistrationError> {
            let lua_path = self.root.join(format!("{app_id}.lua"));
            Ok(BackendRegistrationState {
                app_id: app_id.to_owned(),
                backend: self.id().to_owned(),
                registered: lua_path.is_file(),
                lua_path: lua_path.display().to_string(),
            })
        }
        fn unregister(&self, app_id: &str) -> Result<(), RegistrationError> {
            let lua_path = self.root.join(format!("{app_id}.lua"));
            if lua_path.exists() {
                fs::remove_file(lua_path).unwrap();
            }
            Ok(())
        }
    }

    #[test]
    fn adopts_games_from_appmanifest_and_drive_manifests_after_reinstall() {
        let temp = tempfile::tempdir().unwrap();
        let drive = temp.path().join("nvme1tb");
        let base = steamtronapps_root(&drive);
        let common = base.join("common/Sample Game/bin");
        let fixes = base.join("fixes/Sample Game");
        let compat = base.join("compatdata/Sample Game/pfx");
        fs::create_dir_all(&common).unwrap();
        fs::create_dir_all(&fixes).unwrap();
        fs::create_dir_all(&compat).unwrap();
        fs::write(common.join("Game.exe"), b"MZ").unwrap();

        let appmanifest = serde_json::json!({
            "format": 1,
            "game_id": "42",
            "title": "Sample Game",
            "steam_app_id": 42,
            "content_directory": "common/Sample Game",
            "compatdata_directory": "compatdata/Sample Game",
            "fixes_directory": "fixes/Sample Game",
            "fixes_enabled": true,
            "launch_options": ["-windowed"],
            "launch_settings": {
                "environment": { "PROTON_DISABLE_LSTEAMCLIENT": "1" },
                "prefix_mode": "umu",
                "requires_steam": false
            },
            "launcher_targets": [
                { "id": "t1", "name": "Game", "executable": "bin/Game.exe", "arguments": [], "primary": true }
            ]
        });
        fs::write(
            base.join("appmanifest_42.json"),
            serde_json::to_vec_pretty(&appmanifest).unwrap(),
        )
        .unwrap();

        let mut manifests = BTreeMap::new();
        manifests.insert("43_999.manifest".into(), b"manifest-bytes".to_vec());
        write_drive_manifests(
            &base,
            "42",
            Some("addappid(42)\naddappid(43, 1, \"key\")\nsetManifestid(43, \"999\", 0)\n"),
            &manifests,
        )
        .unwrap();

        // Simulate a fresh OS data directory and empty library.json.
        let library_path = temp.path().join("os-ssd/library.json");
        let backend = MemoryBackend {
            root: temp.path().join("os-ssd/steam"),
        };
        let report = adopt_drive_games_at(&library_path, &drive, Some(&backend)).unwrap();
        assert_eq!(report.adopted.len(), 1);
        assert_eq!(report.adopted[0].source, "appmanifest");
        assert!(report.adopted[0].registered);
        assert_eq!(report.adopted[0].launchers, 1);

        let library = Library::open(&library_path).unwrap();
        let game = library.game("42").unwrap();
        assert_eq!(game.title, "Sample Game");
        assert!(game.installation.confirmed);
        assert_eq!(game.installation.root, base.join("common/Sample Game"));
        assert_eq!(game.launch_targets[0].executable, common.join("Game.exe"));
        assert_eq!(game.launch.arguments, vec!["-windowed".to_owned()]);
        assert_eq!(
            game.launch.environment.get("PROTON_DISABLE_LSTEAMCLIENT").map(String::as_str),
            Some("1")
        );
        assert!(backend.verify("42").unwrap().registered);
        assert_eq!(
            steamtron_core::library::managed_manifests_dir(game),
            Some(base.join("manifests/42"))
        );
        assert_eq!(
            steamtron_core::library::managed_lua_path(game),
            Some(base.join("manifests/42/42.lua"))
        );

        // Idempotent: a second scan skips the already-adopted game.
        let second = adopt_drive_games_at(&library_path, &drive, Some(&backend)).unwrap();
        assert!(second.adopted.is_empty());
        assert_eq!(second.skipped, 1);
    }

    #[test]
    fn write_and_read_drive_manifests_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let base = steamtronapps_root(temp.path());
        let mut manifests = BTreeMap::new();
        manifests.insert("10_20.manifest".into(), b"depot-bytes".to_vec());
        write_drive_manifests(&base, "99", Some("addappid(99)\n"), &manifests).unwrap();
        let (lua, loaded) = read_drive_manifests(&base, "99");
        assert_eq!(lua.as_deref(), Some("addappid(99)\n"));
        assert_eq!(loaded.get("10_20.manifest").map(Vec::as_slice), Some(b"depot-bytes".as_slice()));
    }

    #[test]
    fn adopts_orphan_common_folder_with_steam_appid() {
        let temp = tempfile::tempdir().unwrap();
        let drive = temp.path().join("nvme1tb");
        let base = steamtronapps_root(&drive);
        let common = base.join("common/Orphan Title/bin");
        fs::create_dir_all(&common).unwrap();
        fs::write(common.join("Orphan.exe"), b"MZlongbinary").unwrap();
        fs::write(common.join("steam_appid.txt"), b"777\n").unwrap();

        let library_path = temp.path().join("os-ssd/library.json");
        let report = adopt_drive_games_at(&library_path, &drive, None).unwrap();
        assert_eq!(report.adopted.len(), 1);
        assert_eq!(report.adopted[0].source, "common");
        assert_eq!(report.adopted[0].app_id, Some(777));

        let library = Library::open(&library_path).unwrap();
        let game = library.game_by_app_id(777).unwrap();
        assert_eq!(game.launch_targets[0].executable, common.join("Orphan.exe"));
        assert!(game.installation.confirmed);
    }

    #[test]
    fn relocates_moved_library_drive_without_duplicating() {
        let temp = tempfile::tempdir().unwrap();
        let old_drive = temp.path().join("old_disk");
        let new_drive = temp.path().join("new_disk");
        let new_base = steamtronapps_root(&new_drive);
        let new_common = new_base.join("common/Sample Game");
        fs::create_dir_all(&new_common).unwrap();
        fs::write(new_common.join("Game.exe"), b"MZ").unwrap();
        fs::write(
            new_base.join("appmanifest_42.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "format": 1,
                "game_id": "42",
                "title": "Sample Game",
                "steam_app_id": 42,
                "content_directory": "common/Sample Game",
                "launcher_targets": [
                    { "id": "t1", "name": "Game", "executable": "Game.exe", "primary": true }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let library_path = temp.path().join("os-ssd/library.json");
        let old_base = steamtronapps_root(&old_drive);
        let mut library = Library::open(&library_path).unwrap();
        let game = Game {
            id: "42".into(),
            title: "Sample Game".into(),
            metadata_app_id: Some(42),
            metadata_source: Some(MetadataSource {
                provider: "steam".into(),
                id: 42,
            }),
            installation: Installation {
                mode: InstallMode::Managed,
                root: old_base.join("common/Sample Game"),
                prefix: old_base.join("compatdata/Sample Game"),
                proton: String::new(),
                manifest: old_base.join("appmanifest_42.json"),
                confirmed: true,
            },
            steam: None,
            launch: LaunchSettings::default(),
            launch_targets: Vec::new(),
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: None,
        };
        library.upsert_game(game).unwrap();
        library.save_index().unwrap();

        let report = adopt_drive_games_at(&library_path, &new_drive, None).unwrap();
        assert_eq!(report.adopted.len(), 1);
        assert_eq!(report.adopted[0].source, "relocated");

        let reloaded = Library::open(&library_path).unwrap();
        assert_eq!(reloaded.games().len(), 1);
        let migrated = reloaded.game("42").unwrap();
        assert_eq!(migrated.installation.root, new_common);
        assert_eq!(migrated.launch_targets[0].executable, new_common.join("Game.exe"));
    }
}
