#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

mod artwork;
mod catalog;
mod dlc;
mod download;
mod fix_tools;
mod igdb;
#[cfg(target_os = "linux")]
mod linux_desktop;
#[cfg(target_os = "windows")]
mod process_tree;
mod proton_sources;
#[cfg(target_os = "windows")]
mod runtimes;
mod umu;

use serde::Serialize;
use tauri::Manager;
use tauri::Emitter;
mod security;
use steamtron_core::config::Config;
use steamtron_core::launch::{clear_managed_launch_option, has_launch_option_value, launch_option_value_with_target, set_launch_option};
use steamtron_core::fixes::{export_name, export_tar, export_tar_with_progress, install_tar, install_tar_with_progress};
use steamtron_core::steam;
use steamtron_register::{platform_backend, RegistrationBackend};
use steamtron_doctor::{run as run_doctor, launch_unlock_installer};
use steamtron_auth::{login as auth_login, logout as auth_logout, status as auth_status, AuthState};
use steamtron_library::updates::{available_updates, clear_pin, pin_update, Updates};
use steamtron_library::{add_bundle, backup, bundle_from_file, download_bundle, normalize_appid, remove_game as remove_library_game, repair_missing_appmanifests, search as steam_search, title_for_appid, AddedGame, RemovedGame, RepairedGame, SearchResult};
use steamtron_core::process::hidden_command;

#[derive(Serialize)]
struct GameView {
    appid: String,
    name: String,
    cover: String,
    hero: String,
    build_id: String,
    installed: bool,
    version: Option<String>,
    pinned: Option<String>,
    latest: Option<String>,
    common: String,
    manifest: String,
    managed: bool,
}

#[derive(Serialize)]
struct GameArtwork {
    cover: String,
    hero: String,
}

#[derive(Serialize)]
struct FixView {
    appid: String,
    fixes: String,
    enabled: bool,
    launch_option_set: bool,
    launch_option_error: Option<String>,
    launch_target: Option<String>,
    launch_targets: Vec<steamtron_core::config::LaunchTarget>,
    launch_only: bool,
}

fn fix_view(entry: &steamtron_core::config::GameEntry) -> FixView {
    FixView {
        appid: entry.appid.clone(),
        fixes: entry.fixes.display().to_string(),
        enabled: entry.enabled,
        launch_option_set: launch_option_matches_entry(entry),
        launch_option_error: None,
        launch_target: entry
            .launch_targets
            .first()
            .map(|target| target.executable.display().to_string())
            .or_else(|| entry.launch_target.as_ref().map(|path| path.display().to_string())),
        launch_targets: entry.launch_targets.clone(),
        launch_only: entry.launch_only,
    }
}

#[cfg(unix)]
fn overlay_pids(appid: &str) -> Vec<u32> {
    let needle = format!("/{appid}-");
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return result;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let cwd = std::fs::read_link(entry.path().join("cwd"))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cmdline = std::fs::read(entry.path().join("cmdline"))
            .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
            .unwrap_or_default();
        let environ = std::fs::read(entry.path().join("environ"))
            .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', "\n"))
            .unwrap_or_default();
        let belongs_to_overlay = (cwd.contains("steamtron-") && cwd.contains(&needle))
            || (cmdline.contains("steamtron-") && cmdline.contains(&needle) && cmdline.contains("merged"))
            || (cmdline.contains("--steamtron-overlay") && cmdline.contains(&format!("--appid {appid}")))
            || (environ.contains(&format!("SteamAppId={appid}"))
                || environ.contains(&format!("SteamGameId={appid}")));
        if belongs_to_overlay {
            result.push(pid);
        }
    }
    result
}

#[cfg(unix)]
fn stop_overlay_processes(appid: &str) -> Result<(), String> {
    use std::time::{Duration, Instant};

    let pids = overlay_pids(appid);
    for pid in &pids {
        let _ = hidden_command("kill").args(["-TERM", &pid.to_string()]).status();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while !overlay_pids(appid).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    for pid in overlay_pids(appid) {
        let _ = hidden_command("kill").args(["-KILL", &pid.to_string()]).status();
    }
    // Drop the FUSE mount if its process was killed rather than asked to exit.
    let mount = std::env::temp_dir().join("steamtron-");
    if let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") {
        for line in mountinfo.lines() {
            let Some(fields) = line.split(" - ").next() else { continue };
            let Some(path) = fields.split_whitespace().nth(4) else { continue };
            let mount_text = mount.to_string_lossy();
            if path.starts_with(mount_text.as_ref()) && path.contains(&format!("/{appid}-")) && path.ends_with("/merged") {
                let _ = hidden_command("fusermount3").args(["-u", "-z", path]).status();
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn game_process_running(appid: &str) -> bool {
    !overlay_pids(appid).is_empty()
}

#[cfg(windows)]
fn game_process_running(_appid: &str) -> bool {
    false
}

static RUNNING_GAMES: OnceLock<Mutex<HashMap<String, std::process::Child>>> = OnceLock::new();

fn running_games() -> &'static Mutex<HashMap<String, std::process::Child>> {
    RUNNING_GAMES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone)]
struct ManagedRun {
    pid: u32,
    #[cfg(windows)]
    tree: Option<std::sync::Arc<process_tree::ProcessTree>>,
}

fn managed_runs() -> &'static Mutex<HashMap<String, ManagedRun>> {
    static RUNS: OnceLock<Mutex<HashMap<String, ManagedRun>>> = OnceLock::new();
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn artwork_for_appid(appid: &str) -> (String, String) {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(value) = cache.lock().ok().and_then(|cache| cache.get(appid).cloned()) {
        return value;
    }
    let artwork = steam_search(appid)
        .ok()
        .and_then(|mut results| results.drain(..).next())
        .map(|result| (result.image, result.hero))
        .unwrap_or_default();
    if let Ok(mut cache) = cache.lock() {
        cache.insert(appid.to_owned(), artwork.clone());
    }
    artwork
}

fn require_auth() -> Result<(), String> {
    if auth_status().authenticated {
        Ok(())
    } else {
        Err("Sign in to SteamTron before using the desktop app.".into())
    }
}

fn steamtron_executable() -> Result<std::path::PathBuf, String> {
    let exe = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .ok_or_else(|| "Could not resolve the SteamTron executable path.".to_string())?;
    Ok(std::path::PathBuf::from(
        exe.display()
            .to_string()
            .strip_suffix(" (deleted)")
            .unwrap_or(&exe.display().to_string()),
    ))
}

fn expected_launch_option(
    entry: &steamtron_core::config::GameEntry,
    game: &steam::SteamGame,
) -> Result<String, String> {
    let exe = steamtron_executable()?;
    let fixes = (!entry.fixes.as_os_str().is_empty()).then_some(entry.fixes.as_path());
    let target = entry.launch_targets.first();
    Ok(launch_option_value_with_target(
        &exe,
        &entry.appid,
        &game.common,
        fixes,
        target.map(|target| target.id.as_str()),
    ))
}

fn launch_option_matches_entry(entry: &steamtron_core::config::GameEntry) -> bool {
    steam::games()
        .ok()
        .and_then(|games| games.into_iter().find(|game| game.appid == entry.appid))
        .and_then(|game| expected_launch_option(entry, &game).ok())
        .is_some_and(|expected| has_launch_option_value(&entry.appid, &expected))
}

fn configure_launch_option(appid: &str, enabled: bool) -> Result<bool, String> {
    if !enabled {
        clear_managed_launch_option(appid).map_err(|error| error.to_string())?;
        return Ok(false);
    }
    let mut config = Config::load().map_err(|error| error.to_string())?;
    let Some(mut entry) = config.entry(appid).cloned() else {
        return Err("No fixes configured for this game.".into());
    };
    if entry.launch_only && entry.fixes.as_os_str().is_empty() {
        let fixes = steamtron_core::fixes::fixes_path(appid)
            .map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&fixes)
            .map_err(|error| format!("Could not create launch fixes directory: {error}"))?;
        config.set_fixes_path(appid, fixes.clone()).map_err(|error| error.to_string())?;
        entry.fixes = fixes;
    }
    let game = steam::games()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|game| game.appid == appid)
        .ok_or_else(|| "This game is not installed in a Steam library.".to_string())?;
    let value = expected_launch_option(&entry, &game)?;
    set_launch_option(appid, Some(&value)).map_err(|error| error.to_string())?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn require_steam_stopped() -> Result<(), String> {
    if steam_process_running() {
        Err("Steam is running. Exit Steam completely, then retry this action.".into())
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
fn require_steam_stopped() -> Result<(), String> {
    if steam_process_running() {
        Err("Steam is running. Exit Steam completely, then retry this action.".into())
    } else {
        Ok(())
    }
}

#[tauri::command]
fn profile_status() -> AuthState {
    auth_status()
}

#[tauri::command]
async fn profile_login() -> Result<AuthState, String> {
    tauri::async_runtime::spawn_blocking(auth_login)
        .await
        .map_err(|error| format!("Sign-in task failed: {error}"))?
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn profile_logout() -> AuthState {
    auth_logout()
}

#[tauri::command]
fn doctor_report() -> Result<steamtron_doctor::DoctorReport, String> {
    require_auth()?;
    Ok(run_doctor())
}

#[tauri::command]
async fn repair_steam_library() -> Result<String, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(|| {
        if steam::steam_root().is_err() {
            return Err("Steam is not installed. Install Steam and start it once, then retry. SteamTron does not install Steam.".into());
        }
        let state_dir = steamtron_core::paths::layout().home();
        let marker = state_dir.join("installer.exit");
        let log = marker.with_file_name("installer.log");
        let _ = std::fs::remove_file(&marker);
        require_steam_stopped()?;
        let backend_name = if cfg!(target_os = "windows") {
            "BetterSteamTools"
        } else {
            "SLSsteam Moon"
        };
        let repair_result = (|| -> Result<String, String> {
            launch_unlock_installer()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
            loop {
                if let Ok(code) = std::fs::read_to_string(&marker) {
                    let code = code.trim();
                    if !code.is_empty() {
                        if code != "0" {
                            let tail = std::fs::read_to_string(&log)
                                .ok()
                                .and_then(|text| {
                                    let mut lines: Vec<_> = text.lines().rev().take(12).collect();
                                    lines.reverse();
                                    Some(lines.join("\n"))
                                })
                                .filter(|text| !text.trim().is_empty());
                            return Err(match tail {
                                Some(tail) => format!(
                                    "{backend_name} repair failed with exit code {code}.\n{tail}"
                                ),
                                None => format!(
                                    "{backend_name} repair failed with exit code {code}. Check {}.",
                                    log.display()
                                ),
                            });
                        }
                        break;
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "{backend_name} repair did not finish within 10 minutes. Check {}.",
                        log.display()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }

            let backend = platform_backend().map_err(|error| error.to_string())?;
            let status = backend.status().map_err(|error| error.to_string())?;
            if !status.ready {
                return Err(format!(
                    "{backend_name} repair completed but the backend is still not ready: {}",
                    status.details
                ));
            }
            let registration = steamtron_library::managed::register_missing_managed_games(
                &backend as &dyn RegistrationBackend,
            )
            .map_err(|error| error.to_string())?;
            let repaired = repair_missing_appmanifests().unwrap_or_default();
            if !registration.failed.is_empty() {
                return Err(format!(
                    "SLSsteam Moon is installed, but {} managed game registration(s) failed: {}",
                    registration.failed.len(),
                    registration.failed.join("; ")
                ));
            }
            Ok(format!(
                "{backend_name} is installed. Re-registered {} game{} with Steam ({} already registered). Recreated {} appmanifest{}. Start Steam manually.",
                registration.registered,
                if registration.registered == 1 { "" } else { "s" },
                registration.already_registered,
                repaired.len(),
                if repaired.len() == 1 { "" } else { "s" }
            ))
        })();
        repair_result
    })
    .await
    .map_err(|error| format!("Repair task failed: {error}"))?
}

#[tauri::command]
async fn sync_steam_library() -> Result<String, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(|| {
        if steam::steam_root().is_err() {
            return Err("Steam is not installed. Install Steam and start it once, then retry.".into());
        }
        let backend = platform_backend().map_err(|error| error.to_string())?;
        let status = backend.status().map_err(|error| error.to_string())?;
        if !status.ready {
            return Err(format!(
                "Steam library support is not ready: {}",
                status.details
            ));
        }
        let report = steamtron_library::managed::register_missing_managed_games(
            &backend as &dyn RegistrationBackend,
        )
        .map_err(|error| error.to_string())?;
        let repaired = repair_missing_appmanifests().unwrap_or_default();
        if !report.failed.is_empty() {
            return Err(format!(
                "Synced {} game(s), but {} registration(s) failed: {}",
                report.registered,
                report.failed.len(),
                report.failed.join("; ")
            ));
        }
        let backend_name = if cfg!(target_os = "windows") {
            "BetterSteamTools"
        } else {
            "SLSsteam Moon"
        };
        Ok(format!(
            "Synced {} game{} to Steam through {backend_name}. {} already registered; recreated {} appmanifest{}. Start Steam manually.",
            report.registered,
            if report.registered == 1 { "" } else { "s" },
            report.already_registered,
            repaired.len(),
            if repaired.len() == 1 { "" } else { "s" }
        ))
    })
    .await
    .map_err(|error| format!("Sync task failed: {error}"))?
}

fn unlock_backend() -> Result<impl RegistrationBackend, String> {
    let backend = platform_backend().map_err(|error| error.to_string())?;
    let status = backend.status().map_err(|error| error.to_string())?;
    if !status.ready {
        return Err("Steam library support is not ready. Open Settings → Doctor.".into());
    }
    Ok(backend)
}

#[tauri::command]
async fn search_games(query: String) -> Result<Vec<SearchResult>, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut results = steam_search(&query).map_err(|error| error.to_string())?;
        let installed: std::collections::BTreeSet<String> = steam::installed_appids()
            .map_err(|error| error.to_string())?
            .into_iter()
            .chain(
                steam::managed_appids()
                    .map_err(|error| error.to_string())?
                    .into_iter(),
            )
            .collect();
        for result in &mut results {
            result.installed = installed.contains(&result.appid);
        }
        Ok(results)
    })
    .await
    .map_err(|error| format!("Search task failed: {error}"))?
}

#[tauri::command]
fn remove_game(appid: String) -> Result<RemovedGame, String> {
    require_auth()?;
    let backend = platform_backend().map_err(|error| error.to_string())?;
    remove_library_game(&appid, &backend).map_err(|error| error.to_string())
}

#[tauri::command]
fn update_versions(appid: String, refresh: Option<bool>) -> Result<Updates, String> {
    require_auth()?;
    if refresh.unwrap_or(false) {
        steamtron_library::updates::available_updates_refresh(&appid).map_err(|error| error.to_string())
    } else {
        available_updates(&appid).map_err(|error| error.to_string())
    }
}

#[tauri::command]
fn update_pin(appid: String, date: String) -> Result<Updates, String> {
    require_auth()?;
    pin_update(&appid, &date).map_err(|error| error.to_string())
}

#[tauri::command]
fn clear_update_pin(appid: String) -> Result<Updates, String> {
    require_auth()?;
    clear_pin(&appid).map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn install_desktop_entry() -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;

    require_auth()?;
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from).map(|home| home.join(".local/share")))
        .ok_or_else(|| "Could not resolve the user data directory.".to_string())?;
    let applications = data_home.join("applications");
    let icons = data_home.join("icons/hicolor/256x256/apps");
    std::fs::create_dir_all(&applications).map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&icons).map_err(|error| error.to_string())?;
    let icon = icons.join("steamtron.png");
    std::fs::write(&icon, include_bytes!("../icons/256x256.png")).map_err(|error| error.to_string())?;
    let exe = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .ok_or_else(|| "Could not resolve the SteamTron executable.".to_string())?;
    let quote = |value: &str| format!("\"{}\"", value.replace('\\', "\\\\").replace('\"', "\\\""));
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=SteamTron\nComment=Steam library, fixes, and updates manager\nExec={}\nIcon={}\nTerminal=false\nCategories=Utility;\nStartupNotify=true\nStartupWMClass=steamtron-desktop\n",
        quote(&exe.display().to_string()),
        icon.display()
    );
    let path = applications.join("steamtron.desktop");
    let temporary = applications.join("steamtron.desktop.steamtron.tmp");
    std::fs::write(&temporary, desktop).map_err(|error| error.to_string())?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644)).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
    let _ = hidden_command("update-desktop-database").arg(&applications).status();
    Ok(path.display().to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn install_desktop_entry() -> Result<String, String> {
    Err("Desktop entries are only implemented on Linux.".into())
}

#[tauri::command]
fn repair_launch_options() -> Result<Vec<String>, String> {
    require_auth()?;
    if steam_process_running() {
        return Ok(Vec::new());
    }
    let config = Config::load().map_err(|error| error.to_string())?;
    let mut repaired = Vec::new();
    let mut errors = Vec::new();
    for entry in config.entries().filter(|entry| (entry.enabled || entry.launch_only) && !entry.launch_option_disabled) {
        if launch_option_matches_entry(entry) {
            continue;
        }
        match configure_launch_option(&entry.appid, true) {
            Ok(true) => repaired.push(entry.appid.clone()),
            Ok(false) => {}
            Err(error) => errors.push(format!("{}: {error}", entry.appid)),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(repaired)
}

#[tauri::command]
fn repair_library_entries() -> Result<Vec<RepairedGame>, String> {
    require_auth()?;
    repair_missing_appmanifests().map_err(|error| error.to_string())
}

#[tauri::command]
fn steam_running() -> bool {
    steam_process_running()
}

#[tauri::command]
fn ensure_steam_running() -> Result<(), String> {
    require_auth()?;
    if steam_process_running() {
        Ok(())
    } else {
        Err("Steam is not running. Start Steam, then try Play again.".into())
    }
}

#[tauri::command]
async fn restart_steam() -> Result<String, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(restart_steam_impl)
        .await
        .map_err(|error| format!("Steam restart task failed: {error}"))?
}

#[cfg(target_os = "linux")]
fn steam_process_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline
            .split(|byte| *byte == 0)
            .any(|arg| arg == b"steam" || arg.ends_with(b"/steam"))
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn steam_process_running() -> bool {
    hidden_command("tasklist")
        .args(["/FI", "IMAGENAME eq steam.exe", "/NH"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).to_ascii_lowercase().contains("steam.exe"))
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn stop_steam() -> Result<(), String> {
    use std::time::{Duration, Instant};

    if !steam_process_running() {
        return Ok(());
    }
    let output = hidden_command("taskkill")
        .args(["/IM", "steam.exe", "/F"])
        .output()
        .map_err(|error| format!("Could not stop Steam: {error}"))?;
    if !output.status.success() && steam_process_running() {
        return Err(format!(
            "Steam shutdown failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while steam_process_running() {
        if Instant::now() >= deadline {
            return Err("Steam did not exit within 60 seconds.".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn start_steam() -> Result<(), String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let root = steam::steam_root().map_err(|error| error.to_string())?;
    let executable = root.join("steam.exe");
    hidden_command(&executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start Steam: {error}"))?;
    let startup_deadline = Instant::now() + Duration::from_secs(20);
    while !steam_process_running() {
        if Instant::now() >= startup_deadline {
            return Err("Steam did not start within 20 seconds.".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn restart_steam_impl() -> Result<String, String> {
    stop_steam()?;
    start_steam()?;
    Ok("Steam restarted.".into())
}

#[cfg(target_os = "linux")]
fn stop_steam() -> Result<(), String> {
    use std::time::{Duration, Instant};

    if !steam_process_running() {
        return Ok(());
    }
    let output = hidden_command("steam")
        .arg("-shutdown")
        .output()
        .map_err(|error| format!("Steam executable not found: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Steam shutdown failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while steam_process_running() {
        if Instant::now() >= deadline {
            return Err("Steam did not exit within 60 seconds.".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn start_steam() -> Result<(), String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    hidden_command("setsid")
        .arg("steam")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start Steam: {error}"))?;
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    while !steam_process_running() {
        if Instant::now() >= startup_deadline {
            return Err("Steam did not start within 10 seconds.".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !steamtron_doctor::steam_injected() {
        return Err("Steam started without SLSsteam injection. Start Steam through the SLSsteam wrapper.".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn restart_steam_impl() -> Result<String, String> {
    stop_steam()?;
    start_steam()?;
    Ok("Steam restarted.".into())
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn restart_steam_impl() -> Result<String, String> {
    Err("Steam restart is not implemented on this platform.".into())
}

#[tauri::command]
async fn add_game(appid_or_url: String, title: String) -> Result<AddedGame, String> {
    require_auth()?;
    let appid = normalize_appid(&appid_or_url)
        .ok_or_else(|| "Enter a numeric App ID or Steam store URL.".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let backend = unlock_backend()?;
        let bundle = download_bundle(&appid).map_err(|error| error.to_string())?;
        add_bundle(&appid, &title, bundle, &backend).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Add task failed: {error}"))?
}

#[tauri::command]
fn import_game_file(appid_or_url: String, title: String) -> Result<Option<AddedGame>, String> {
    require_auth()?;
    let appid = normalize_appid(&appid_or_url).ok_or_else(|| "Enter a numeric App ID or Steam store URL.".to_string())?;
    let Some(path) = rfd::FileDialog::new()
        .add_filter("Lua manifest or ZIP", &["lua", "zip"])
        .pick_file()
    else {
        return Ok(None);
    };
    let backend = unlock_backend()?;
    let bundle = bundle_from_file(&path).map_err(|error| error.to_string())?;
    add_bundle(&appid, &title, bundle, &backend)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn backend_status() -> Result<steamtron_register::BackendStatus, String> {
    require_auth()?;
    platform_backend()
        .and_then(|backend| backend.status())
        .map_err(|error| error.to_string())
}

fn notification_summary(operation: &str, success: bool) -> (&'static str, &'static str) {
    match (operation, success) {
        ("backup", true) => ("Backup complete", "complete"),
        ("backup", false) => ("Backup failed", "failed"),
        ("restore", true) => ("Restore complete", "complete"),
        ("restore", false) => ("Restore failed", "failed"),
        ("verify", true) => ("Verification complete", "complete"),
        ("verify", false) => ("Verification failed", "failed"),
        ("download", true) => ("Download complete", "complete"),
        ("download", false) => ("Download failed", "failed"),
        ("library-export", true) => ("Export complete", "complete"),
        ("library-export", false) => ("Export failed", "failed"),
        ("library-import", true) => ("Import complete", "complete"),
        ("library-import", false) => ("Import failed", "failed"),
        (_, true) => ("Task complete", "complete"),
        (_, false) => ("Task failed", "failed"),
    }
}

fn truncate_notification(text: &str, max: usize) -> String {
    let mut value: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        value.push('…');
    }
    value
}

#[tauri::command]
fn notify_task_result(app: tauri::AppHandle, operation: String, game_id: String, success: bool, message: String) {
    let focused = app
        .get_webview_window("main")
        .and_then(|window| window.is_focused().ok())
        .unwrap_or(false);
    if focused {
        return;
    }
    let game_title = if game_id.is_empty() {
        String::new()
    } else {
        steamtron_core::library::Library::load()
            .ok()
            .and_then(|library| library.game(&game_id).map(|game| game.title.clone()))
            .unwrap_or_default()
    };
    let (summary, _) = notification_summary(&operation, success);
    let detail = if message.trim().is_empty() {
        summary.to_owned()
    } else {
        truncate_notification(message.trim(), 220)
    };
    let body = if game_title.is_empty() {
        detail
    } else {
        format!("{game_title}: {detail}")
    };
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new()
            .appname("SteamTron")
            .summary(summary)
            .body(&body)
            .urgency(notify_rust::Urgency::Critical)
            .timeout(notify_rust::Timeout::Milliseconds(15000))
            .show();
    });
}

#[tauri::command]
fn pick_import_paths(mode: Option<String>) -> Vec<String> {
    if mode.as_deref() == Some("folder") {
        rfd::FileDialog::new()
            .set_title("Choose a folder of SteamTron backups")
            .pick_folder()
            .into_iter()
            .map(|path| path.display().to_string())
            .collect()
    } else {
        rfd::FileDialog::new()
            .set_title("Choose SteamTron backup ZIP files")
            .add_filter("SteamTron backup", &["zip"])
            .pick_files()
            .unwrap_or_default()
            .into_iter()
            .map(|path| path.display().to_string())
            .collect()
    }
}

#[tauri::command]
async fn import_game_metadata(app: tauri::AppHandle, paths: Vec<String>) -> Result<serde_json::Value, String> {
    require_auth()?;
    let paths: Vec<std::path::PathBuf> = paths.into_iter().map(std::path::PathBuf::from).collect();
    let control = register_operation("library-import", "");
    let emit_app = app.clone();
    let emit_control = control.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        backup::import_game_metadata_with_progress(&paths, &mut |done, total, message| {
            operation_check(&emit_control)?;
            let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
            emit_operation_at(&emit_app, "library-import", "", "import", "running", message, percent);
            Ok(())
        })
        .map_err(|error| error.to_string())
    })
    .await;
    unregister_operation("library-import", "");
    let summary = summary.map_err(|error| format!("Import task failed: {error}"))??;
    emit_operation_at(&app, "library-import", "", "done", "done", "Import complete", 100.0);
    serde_json::to_value(summary).map_err(|error| error.to_string())
}

#[tauri::command]
async fn export_game_backups(app: tauri::AppHandle, destination: Option<String>) -> Result<Option<serde_json::Value>, String> {
    require_auth()?;
    let folder = if let Some(destination) = destination {
        std::path::PathBuf::from(destination)
    } else {
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose a folder for per-game backups")
            .pick_folder()
        else {
            return Ok(None);
        };
        folder
    };
    let control = register_operation("library-export", "");
    let emit_app = app.clone();
    let emit_control = control.clone();
    let emit_folder = folder.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        backup::export_game_backups(&emit_folder, &mut |done, total, message| {
            operation_check(&emit_control)?;
            let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
            emit_operation_at(&emit_app, "library-export", "", "export", "running", message, percent);
            Ok(())
        })
        .map_err(|error| error.to_string())
    })
    .await;
    unregister_operation("library-export", "");
    let summary = summary.map_err(|error| format!("export task failed: {error}"))??;
    emit_operation_at(&app, "library-export", "", "done", "done", "Export complete", 100.0);
    serde_json::to_value(summary)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn game_artwork(appids: Vec<String>) -> Result<HashMap<String, GameArtwork>, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut artwork = HashMap::new();
        std::thread::scope(|scope| {
            let handles: Vec<_> = appids
                .into_iter()
                .map(|appid| {
                    scope.spawn({
                        let appid = appid.clone();
                        move || (appid.clone(), artwork_for_appid(&appid))
                    })
                })
                .collect();
            for handle in handles {
                if let Ok((appid, (cover, hero))) = handle.join() {
                    artwork.insert(appid, GameArtwork { cover, hero });
                }
            }
        });
        Ok(artwork)
    })
    .await
    .map_err(|error| format!("Artwork task failed: {error}"))?
}

#[tauri::command]
async fn list_games() -> Result<Vec<GameView>, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(list_games_impl)
        .await
        .map_err(|error| format!("Library scan failed: {error}"))?
}

fn list_games_impl() -> Result<Vec<GameView>, String> {
    let managed = steam::managed_appids().map_err(|error| error.to_string())?;
    let games = steam::games().map_err(|error| error.to_string())?;
    let mut views: Vec<GameView> = games
        .into_iter()
        .map(|game| {
            let updates = available_updates(&game.appid).ok();
            let version = if game.build_id == "0" {
                updates
                    .as_ref()
                    .map(|updates| updates.latest.clone())
                    .filter(|latest| !latest.is_empty())
            } else {
                None
            };
            let pinned = updates
                .as_ref()
                .map(|updates| updates.pinned.clone())
                .filter(|pinned| !pinned.is_empty());
            let latest = updates
                .as_ref()
                .map(|updates| updates.latest.clone())
                .filter(|latest| !latest.is_empty());
            GameView {
                managed: managed.contains(&game.appid),
                cover: String::new(),
                hero: String::new(),
                appid: game.appid,
                name: game.name,
                build_id: game.build_id.clone(),
                installed: game.state_flags & 4 != 0 && game.size_on_disk > 0 && game.build_id != "0",
                version,
                pinned,
                latest,
                common: game.common.display().to_string(),
                manifest: game.manifest.display().to_string(),
            }
        })
        .collect();
    let libraries = steam::libraries().unwrap_or_default();
    let library = libraries.first();
    for appid in managed {
        if views.iter().any(|view| view.appid == appid) {
            continue;
        }
        let title = title_for_appid(&appid).unwrap_or_else(|| format!("Steam App {appid}"));
        let updates = available_updates(&appid).ok();
        let version = updates
            .as_ref()
            .map(|updates| updates.latest.clone())
            .filter(|latest| !latest.is_empty());
        let pinned = updates
            .as_ref()
            .map(|updates| updates.pinned.clone())
            .filter(|pinned| !pinned.is_empty());
        views.push(GameView {
            managed: true,
            cover: String::new(),
            hero: String::new(),
            appid: appid.clone(),
            name: title.clone(),
            build_id: "0".to_owned(),
            installed: false,
            version: version.clone(),
            pinned,
            latest: version,
            common: library
                .map(|path| path.join("common").join(&title).display().to_string())
                .unwrap_or_default(),
            manifest: String::new(),
        });
    }
    views.sort_by(|left, right| left.name.to_ascii_lowercase().cmp(&right.name.to_ascii_lowercase()));
    Ok(views)
}

#[tauri::command]
fn list_fixes() -> Result<Vec<FixView>, String> {
    require_auth()?;
    let config = Config::load().map_err(|error| error.to_string())?;
    Ok(config
        .entries()
        .map(fix_view)
        .collect())
}

fn single_fix_executable(root: &std::path::Path) -> Option<std::path::PathBuf> {
    fn walk(root: &std::path::Path, current: &std::path::Path, found: &mut Vec<std::path::PathBuf>, depth: usize) {
        if depth > 6 || found.len() > 1 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else { return; };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, found, depth + 1);
            } else if path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("exe")) {
                if let Ok(relative) = path.strip_prefix(root) {
                    found.push(relative.to_path_buf());
                }
            }
            if found.len() > 1 { return; }
        }
    }
    let mut found = Vec::new();
    walk(root, root, &mut found, 0);
    (found.len() == 1).then(|| found.remove(0))
}

#[tauri::command]
fn auto_launch_targets() -> Result<Vec<String>, String> {
    require_auth()?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    let games = steam::games().map_err(|error| error.to_string())?;
    let entries: Vec<_> = config.entries().cloned().collect();
    let mut added = Vec::new();
    for entry in entries {
        if !entry.enabled || entry.fixes.as_os_str().is_empty() || !entry.fixes.is_dir() || !entry.launch_targets.is_empty() {
            continue;
        }
        let Some(relative) = single_fix_executable(&entry.fixes) else { continue; };
        let Some(game) = games.iter().find(|game| game.appid == entry.appid) else { continue; };
        let target = game.common.join(relative);
        if !target.is_file() {
            continue;
        }
        if config
            .add_launch_target(&entry.appid, target, String::new(), Vec::new())
            .is_ok()
        {
            let _ = configure_launch_option(&entry.appid, true);
            added.push(entry.appid);
        }
    }
    Ok(added)
}

#[tauri::command]
fn reconcile_managed_installs() -> Result<usize, String> {
    use steamtron_core::library::Library;

    let mut library = Library::load().map_err(|error| error.to_string())?;
    let games: Vec<_> = library.games().to_vec();
    let mut changed = 0usize;
    for mut game in games {
        let root = game.installation.root.clone();
        if !root.is_dir() {
            continue;
        }
        // An unlinked external game keeps its folder and library entry but has
        // no launchers. Do not auto-confirm or re-detect it; only an explicit
        // link may do that.
        if game.installation.mode == steamtron_core::library::InstallMode::Linked
            && game.launch_targets.is_empty()
        {
            continue;
        }
        // A download that outlived the app can leave smd's
        // "<AppID> - <Game>" folder inside the managed root. Promote its
        // contents before detecting a launcher.
        if let Some(appid) = game.metadata_app_id {
            let prefix = format!("{appid} - ");
            let entries: Vec<_> = std::fs::read_dir(&root)
                .map(|entries| entries.flatten().collect())
                .unwrap_or_default();
            let has_files = entries.iter().any(|entry| entry.path().is_file());
            if !has_files {
                for entry in &entries {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !path.is_dir() || !name.starts_with(&prefix) {
                        continue;
                    }
                    if let Ok(children) = std::fs::read_dir(&path) {
                        for child in children.flatten() {
                            let target = root.join(child.file_name());
                            if !target.exists() {
                                let _ = std::fs::rename(child.path(), target);
                            }
                        }
                    }
                    let _ = std::fs::remove_dir(&path);
                    changed += 1;
                    break;
                }
            }
        }
        let malformed = game.launch_targets.iter().find(|target| target.primary).or_else(|| game.launch_targets.first()).is_some_and(|target| {
            let first = std::fs::read(&target.executable).ok().map(|bytes| bytes.get(..2).map(|head| head == b"MZ").unwrap_or(false));
            first == Some(false)
                && std::fs::read_dir(&root).map(|entries| entries.flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".smd-depot-"))).unwrap_or(false)
        });
        if malformed {
            let _ = std::fs::remove_dir_all(&root);
            game.launch_targets.clear();
            game.installation.confirmed = false;
            changed += 1;
            let _ = library.upsert_game(game);
            continue;
        }
        let installed = root.is_dir()
            && std::fs::read_dir(&root)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
        if installed {
            if !game.installation.confirmed {
                game.installation.confirmed = true;
                changed += 1;
            }
            if game.launch_targets.is_empty() {
                if let Some((executable, name)) = download::detect_launch_target(&root) {
                    game.launch_targets = vec![steamtron_core::library::LaunchTarget {
                        id: "t1".into(),
                        name,
                        executable,
                        arguments: Vec::new(),
                        primary: true,
                    }];
                    changed += 1;
                }
            }
            steamtron_core::library::mark_setup_completed(&mut game);
        }
        if changed > 0 {
            let _ = library.upsert_game(game);
        }
    }
    if changed > 0 {
        library.save().map_err(|error| error.to_string())?;
    }
    Ok(changed)
}

#[tauri::command]
fn auto_pin_installed() -> Result<Vec<String>, String> {
    require_auth()?;
    let managed = steam::managed_appids().map_err(|error| error.to_string())?;
    let mut pinned = Vec::new();
    for appid in managed {
        if steamtron_library::updates::has_existing_pin(&appid) {
            let _ = steamtron_library::updates::ensure_pin_lock(&appid);
            continue;
        }
        match steamtron_library::updates::pin_installed(&appid) {
            Ok(Some(updates)) if !updates.installed.is_empty() => pinned.push(appid),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    Ok(pinned)
}

#[tauri::command]
fn windows_security_supported() -> bool {
    security::supported()
}

#[tauri::command]
fn windows_security_status(appid: String) -> Result<security::SecurityStatus, String> {
    require_auth()?;
    security::status(&appid)
}

#[tauri::command]
fn windows_security_apply(
    appid: String,
    include_game: Option<bool>,
) -> Result<security::SecurityStatus, String> {
    require_auth()?;
    security::apply(&appid, include_game.unwrap_or(true))
}

#[tauri::command]
fn windows_security_remove(appid: String) -> Result<security::SecurityStatus, String> {
    require_auth()?;
    security::remove(&appid)
}

#[tauri::command]
fn windows_security_repair(appid: String) -> Result<security::SecurityStatus, String> {
    require_auth()?;
    security::repair(&appid)
}

/// Add the scoped Windows Security exclusions automatically before anything
/// writes or runs fixes. Defender resolves SteamTron's WinFsp overlay drive to a
/// volume device path, so the process exclusions are as important as the folder
/// ones; without them every Play of a fixed game fails with os error 225.
#[cfg(target_os = "windows")]
fn ensure_fixes_security(appid: &str) -> Result<(), String> {
    security::ensure(appid, true)
}

#[cfg(not(target_os = "windows"))]
fn ensure_fixes_security(_appid: &str) -> Result<(), String> {
    Ok(())
}

fn installed_game(appid: &str) -> Result<steam::SteamGame, String> {
    steam::games()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|game| game.appid == appid)
        .ok_or_else(|| "This game is not installed in a Steam library.".to_string())
}

fn fix_launch_folder(appid: &str) -> Option<std::path::PathBuf> {
    if let Ok(config) = Config::load() {
        if let Some(entry) = config.entry(appid) {
            if !entry.fixes.as_os_str().is_empty() {
                return Some(entry.fixes.clone());
            }
        }
    }
    steamtron_core::fixes::fixes_path(appid).ok()
}

fn validate_launch_executable(
    game: &steam::SteamGame,
    fixes: Option<&Path>,
    value: &str,
) -> Result<std::path::PathBuf, String> {
    let path = std::path::PathBuf::from(value)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !path.is_file() {
        return Err("Launch target is not a file.".into());
    }
    let inside_game = steamtron_core::paths::path_within(&path, &game.common);
    let inside_fixes = fixes.is_some_and(|fixes| steamtron_core::paths::path_within(&path, fixes));
    if !inside_game && !inside_fixes {
        return Err("Launch target must be inside the game directory or its fixes folder.".into());
    }
    Ok(path)
}

#[tauri::command]
fn pick_launch_executable(appid: String) -> Result<Option<String>, String> {
    require_auth()?;
    let game = installed_game(&appid)?;
    let fixes = fix_launch_folder(&appid);
    // One dialog, starting in the game folder. The user can browse to the
    // fixes folder from here; validation below and in add_launch_target
    // accepts either location.
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose launch executable")
        .set_directory(&game.common)
        .add_filter("Windows executable", &["exe"])
        .add_filter("All files", &["*"])
        .pick_file()
    else {
        return Ok(None);
    };
    let path = validate_launch_executable(&game, fixes.as_deref(), &path.display().to_string())?;
    Ok(Some(path.display().to_string()))
}

fn ensure_launch_only_fixes(
    config: &mut Config,
    appid: &str,
) -> Result<(), String> {
    let Some(entry) = config.entry(appid) else { return Ok(()); };
    if !entry.launch_only || !entry.fixes.as_os_str().is_empty() {
        return Ok(());
    }
    let fixes = steamtron_core::fixes::fixes_path(appid)
        .map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&fixes).map_err(|error| format!("Could not create launch fixes directory: {error}"))?;
    config.set_fixes_path(appid, fixes).map_err(|error| error.to_string())
}

#[tauri::command]
fn add_launch_target(
    appid: String,
    executable: String,
    name: Option<String>,
    arguments: Option<Vec<String>>,
) -> Result<FixView, String> {
    require_auth()?;
    let game = installed_game(&appid)?;
    let fixes = fix_launch_folder(&appid);
    let path = validate_launch_executable(&game, fixes.as_deref(), &executable)?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config
        .add_launch_target(
            &appid,
            path,
            name.unwrap_or_default(),
            arguments.unwrap_or_default(),
        )
        .map_err(|error| error.to_string())?;
    ensure_launch_only_fixes(&mut config, &appid)?;
    let entry = config
        .entry(&appid)
        .ok_or_else(|| "Fixes entry disappeared.".to_string())?;
    let launch = configure_launch_option(&appid, true);
    let mut view = fix_view(entry);
    view.launch_option_error = launch.err();
    Ok(view)
}

#[tauri::command]
fn update_launch_target(
    appid: String,
    id: String,
    name: Option<String>,
    arguments: Option<Vec<String>>,
) -> Result<FixView, String> {
    require_auth()?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config
        .update_launch_target(
            &appid,
            &id,
            name.unwrap_or_default(),
            arguments.unwrap_or_default(),
            None,
        )
        .map_err(|error| error.to_string())?;
    ensure_launch_only_fixes(&mut config, &appid)?;
    let entry = config
        .entry(&appid)
        .ok_or_else(|| "Fixes entry disappeared.".to_string())?;
    let launch = configure_launch_option(&appid, true);
    let mut view = fix_view(entry);
    view.launch_option_error = launch.err();
    Ok(view)
}

#[tauri::command]
fn remove_launch_target(appid: String, id: String) -> Result<FixView, String> {
    require_auth()?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config
        .remove_launch_target(&appid, &id)
        .map_err(|error| error.to_string())?;
    ensure_launch_only_fixes(&mut config, &appid)?;
    let entry = config
        .entry(&appid)
        .ok_or_else(|| "Fixes entry disappeared.".to_string())?;
    let launch = if entry.launch_only && entry.launch_targets.is_empty() {
        clear_managed_launch_option(&appid).map(|_| false).map_err(|error| error.to_string())
    } else {
        configure_launch_option(&appid, true)
    };
    let mut view = fix_view(entry);
    view.launch_option_error = launch.err();
    Ok(view)
}

fn play_target_without_overlay(
    appid: &str,
    game: &steam::SteamGame,
    target: &std::path::Path,
    arguments: &[String],
) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let (proton, compat) = proton_launcher(appid)
            .ok_or("could not resolve the Steam Proton runtime")?;
        let mut command = hidden_command(proton);
        command
            .arg("waitforexitandrun")
            .arg(target)
            .args(arguments)
            .env("STEAM_COMPAT_DATA_PATH", compat)
            .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", steam::steam_root().map_err(|error| error.to_string())?)
            .env("SteamAppId", appid)
            .env("SteamGameId", appid)
            .current_dir(&game.common)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command
            .spawn()
            .map_err(|error| format!("Could not start the game: {error}"))?;
        running_games()
            .lock()
            .map_err(|_| "Game state lock failed.".to_string())?
            .insert(appid.to_owned(), child);
        return Ok(());
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let child = hidden_command(target)
            .args(arguments)
            .current_dir(&game.common)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("Could not start the game: {error}"))?;
        running_games()
            .lock()
            .map_err(|_| "Game state lock failed.".to_string())?
            .insert(appid.to_owned(), child);
        Ok(())
    }
}

#[tauri::command]
fn play_game(appid: String, target_id: Option<String>) -> Result<(), String> {
    require_auth()?;
    let config = Config::load().map_err(|error| error.to_string())?;
    let entry = config
        .entry(&appid)
        .ok_or_else(|| "Install fixes and choose a launch target first.".to_string())?;
    // Games without fixes cannot use the overlay path. Let Steam run its
    // native launcher and launch configuration instead of guessing an exe,
    // especially for launchers such as The Witcher 3's REDprelauncher.exe.
    if entry.launch_only {
        return launch_steam_app(&appid, false);
    }
    let selected = target_id
        .as_deref()
        .and_then(|id| entry.launch_targets.iter().find(|target| target.id == id))
        .or_else(|| entry.launch_targets.iter().find(|target| target.primary))
        .or_else(|| entry.launch_targets.first());
    let target = selected
        .map(|target| target.executable.clone())
        .or_else(|| entry.launch_target.clone());
    let game = steam::games()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|game| game.appid == appid)
        .ok_or_else(|| "This game is not installed in a Steam library.".to_string())?;
    let Some(target) = target else {
        if entry.launch_only || !entry.enabled {
            return play_steam_game(appid);
        }
        return launch_steam_app(&appid, false);
    };
    if !steamtron_core::paths::path_within(&target, &game.common)
        && !(!entry.fixes.as_os_str().is_empty()
            && steamtron_core::paths::path_within(&target, &entry.fixes))
    {
        return Err("Launch target is outside the game directory and its fixes folder.".into());
    }
    let target_from_fixes = !entry.fixes.as_os_str().is_empty()
        && steamtron_core::paths::path_within(&target, &entry.fixes);
    if entry.launch_only || !entry.enabled {
        if target_from_fixes {
            return Err(
                "This launcher comes from the fixes folder and needs the fixes overlay. Enable fixes first."
                    .into(),
            );
        }
        let arguments = selected
            .map(|target| target.arguments.clone())
            .unwrap_or_default();
        if game_process_running(&appid) {
            return Err("This game is already running through SteamTron.".into());
        }
        return play_target_without_overlay(&appid, &game, &target, &arguments);
    }
    #[cfg(target_os = "linux")]
    steamtron_overlay::check_platform_support().map_err(|error| error.to_string())?;
    let exe = steamtron_executable()?;
    let mut args = vec![
        "--steamtron-overlay".to_owned(),
        "--appid".to_owned(),
        appid.clone(),
        "--common".to_owned(),
        game.common.display().to_string(),
        "--fixes".to_owned(),
        entry.fixes.display().to_string(),
    ];
    let selected_id = selected.map(|target| target.id.clone());
    if let Some(id) = selected_id.as_deref().or(target_id.as_deref()) {
        args.push("--target-id".to_owned());
        args.push(id.to_owned());
    }
    #[cfg(target_os = "linux")]
    args.push("--proton".to_owned());
    args.push("--".to_owned());
    args.push(target.display().to_string());

    if game_process_running(&appid) {
        return Err("This game is already running through SteamTron.".into());
    }
    let mut games = running_games().lock().map_err(|_| "Game state lock failed.")?;
    if games.contains_key(&appid) {
        return Err("This game is already running through SteamTron.".into());
    }
    let mut command = if cfg!(unix) {
        let mut command = hidden_command("setsid");
        command.arg(exe).args(args);
        command
    } else {
        let mut command = hidden_command(exe);
        command.args(args);
        command
    };
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start the game: {error}"))?;
    games.insert(appid, child);
    Ok(())
}

fn launch_steam_app(appid: &str, clear_stale_launch_option: bool) -> Result<(), String> {
    let _game = installed_game(appid)?;
    // A previous SteamTron/UmuLibrary wrapper may still be attached to this
    // app. Steam would run that wrapper instead of the plain game and fail if
    // its old fixes directory no longer exists. A fixes-enabled game without a
    // launch target must keep its managed launch option.
    if clear_stale_launch_option {
        clear_managed_launch_option(appid).map_err(|error| error.to_string())?;
    }
    let steam_root = steam::steam_root().map_err(|error| error.to_string())?;
    let mut steam = if steam_root.join("steam.sh").is_file() {
        steam_root.join("steam.sh")
    } else if steam_root.join("steam").is_file() {
        steam_root.join("steam")
    } else {
        std::path::PathBuf::from("steam")
    };
    if !steam.is_absolute() {
        steam = std::path::PathBuf::from("steam");
    }
    let mut command = if cfg!(unix) {
        let mut command = hidden_command("setsid");
        command.arg(steam).args(["-applaunch", appid]);
        command
    } else {
        let mut command = hidden_command(steam);
        command.args(["-applaunch", appid]);
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start the game through Steam: {error}"))?;
    Ok(())
}

#[tauri::command]
fn play_steam_game(appid: String) -> Result<(), String> {
    require_auth()?;
    launch_steam_app(&appid, true)
}

#[tauri::command]
async fn stop_game(appid: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || stop_game_blocking(appid))
        .await
        .map_err(|error| format!("stop task failed: {error}"))?
}

fn stop_game_blocking(appid: String) -> Result<(), String> {
    require_auth()?;
    let mut games = running_games().lock().map_err(|_| "Game state lock failed.")?;
    let tracked = games.remove(&appid);
    if let Some(mut child) = tracked {
        let _ = child.kill();
    }
    drop(games);
    #[cfg(unix)]
    {
        stop_overlay_processes(&appid)?;
    }
    #[cfg(windows)]
    {
        // The Windows wrapper is tracked by its direct child process; the
        // tracked process was killed above. No Proton process tree is involved.
    }
    Ok(())
}

#[tauri::command]
fn game_running(appid: String) -> Result<bool, String> {
    if game_process_running(&appid) {
        return Ok(true);
    }
    let mut games = running_games().lock().map_err(|_| "Game state lock failed.")?;
    let Some(child) = games.get_mut(&appid) else {
        return Ok(false);
    };
    match child.try_wait().map_err(|error| error.to_string())? {
        Some(_) => {
            games.remove(&appid);
            Ok(false)
        }
        None => Ok(true),
    }
}

#[tauri::command]
async fn install_fixes(app: tauri::AppHandle, appid: String) -> Result<Option<FixView>, String> {
    require_auth()?;
    require_steam_stopped()?;
    ensure_fixes_security(&appid)?;
    let Some(path) = rfd::FileDialog::new()
        .add_filter("Fixes TAR", &["tar"])
        .pick_file()
    else {
        return Ok(None);
    };
    let operation = "fixes-import";
    let control = register_operation(operation, &appid);
    let worker_control = control.clone();
    let emit_app = app.clone();
    let emit_game = appid.clone();
    let started = std::time::Instant::now();
    let worker_appid = appid.clone();
    emit_operation_stats(&app, operation, &appid, "extract", "Importing fixes archive…", 0.0, 0, 0, started);
    let extracted = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit = std::time::Instant::now() - std::time::Duration::from_millis(250);
        install_tar_with_progress(&worker_appid, &path, &mut |done, total| {
            operation_check(&worker_control)?;
            if last_emit.elapsed() >= std::time::Duration::from_millis(120) || done >= total {
                let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
                emit_operation_stats(&emit_app, operation, &emit_game, "extract", "Importing fixes archive…", percent, done, total, started);
                last_emit = std::time::Instant::now();
            }
            Ok(())
        })
    })
    .await
    .map_err(|error| format!("Import task failed: {error}"))?;
    unregister_operation(operation, &appid);
    let target = match extracted {
        Ok(target) => target,
        Err(error) => {
            if control.cancelled.load(Ordering::SeqCst) {
                emit_operation_at(&app, operation, &appid, "done", "cancelled", "Import cancelled", 0.0);
            } else {
                emit_operation_at(&app, operation, &appid, "done", "error", &error.to_string(), 0.0);
            }
            return Err(error.to_string());
        }
    };
    let mut config = Config::load().map_err(|error| error.to_string())?;
    let entry = config
        .upsert(&appid, target, true)
        .map_err(|error| error.to_string())?;
    config
        .set_launch_option_disabled(&entry.appid, false)
        .map_err(|error| error.to_string())?;
    let launch = configure_launch_option(&entry.appid, true);
    let mut view = fix_view(&entry);
    view.launch_option_error = launch.err();
    emit_operation_at(&app, operation, &appid, "done", "done", "Import complete", 100.0);
    Ok(Some(view))
}

#[tauri::command]
fn use_fixes_folder(appid: String) -> Result<Option<FixView>, String> {
    require_auth()?;
    require_steam_stopped()?;
    ensure_fixes_security(&appid)?;
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose fixes folder")
        .pick_folder()
    else {
        return Ok(None);
    };
    let mut config = Config::load().map_err(|error| error.to_string())?;
    let entry = config
        .upsert(&appid, &path, true)
        .map_err(|error| error.to_string())?;
    config
        .set_launch_option_disabled(&entry.appid, false)
        .map_err(|error| error.to_string())?;
    let launch = configure_launch_option(&entry.appid, true);
    let mut view = fix_view(&entry);
    view.launch_option_error = launch.err();
    Ok(Some(view))
}

#[tauri::command]
fn open_fixes_folder(appid: String) -> Result<(), String> {
    require_auth()?;
    let config = Config::load().map_err(|error| error.to_string())?;
    let entry = config
        .entry(&appid)
        .ok_or_else(|| "No fixes configured for this game.".to_string())?;
    if !entry.fixes.is_dir() {
        return Err(format!(
            "Fixes directory does not exist: {}",
            entry.fixes.display()
        ));
    }
    #[cfg(target_os = "linux")]
    {
        hidden_command("xdg-open")
            .arg(&entry.fixes)
            .spawn()
            .map_err(|error| format!("Could not open the fixes folder: {error}"))?;
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("Opening the fixes folder is only implemented on Linux.".into())
    }
}

#[tauri::command]
async fn export_fixes(
    app: tauri::AppHandle,
    appid: String,
    title: Option<String>,
) -> Result<Option<String>, String> {
    require_auth()?;
    require_steam_stopped()?;
    let config = Config::load().map_err(|error| error.to_string())?;
    let Some(entry) = config.entry(&appid) else {
        return Err("No fixes configured for this game.".into());
    };
    let game_title = title
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            steam::games()
                .ok()
                .and_then(|games| games.into_iter().find(|game| game.appid == appid).map(|game| game.name))
        })
        .unwrap_or_else(|| format!("Steam App {appid}"));
    let name = export_name(&game_title);
    let Some(path) = rfd::FileDialog::new()
        .set_file_name(&name)
        .add_filter("Fixes TAR", &["tar"])
        .save_file()
    else {
        return Ok(None);
    };
    let operation = "fixes-export";
    let control = register_operation(operation, &appid);
    let worker_control = control.clone();
    let emit_app = app.clone();
    let emit_game = appid.clone();
    let started = std::time::Instant::now();
    let folder = entry.fixes.clone();
    // The TAR wrapper follows the fixes folder itself. Using the raw title here
    // wrote names Windows cannot create (for example `Game: Deluxe`).
    let archive_folder = folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&game_title)
        .to_owned();
    let path_display = path.display().to_string();
    let worker_path = path.clone();
    let worker_appid = appid.clone();
    emit_operation_stats(&app, operation, &appid, "write", "Writing fixes TAR…", 0.0, 0, 0, started);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit = std::time::Instant::now() - std::time::Duration::from_millis(250);
        export_tar_with_progress(
            &folder,
            &worker_path,
            &archive_folder,
            &worker_appid,
            &mut |done, total| {
                operation_check(&worker_control)?;
                if last_emit.elapsed() >= std::time::Duration::from_millis(120) || done >= total {
                    let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
                    emit_operation_stats(&emit_app, operation, &emit_game, "write", "Writing fixes TAR…", percent, done, total, started);
                    last_emit = std::time::Instant::now();
                }
                Ok(())
            },
        )
    })
    .await
    .map_err(|error| format!("Export task failed: {error}"))?;
    unregister_operation(operation, &appid);
    match result {
        Ok(_) => {
            emit_operation_at(&app, operation, &appid, "done", "done", "Export complete", 100.0);
            Ok(Some(path_display))
        }
        Err(error) => {
            if control.cancelled.load(Ordering::SeqCst) {
                emit_operation_at(&app, operation, &appid, "done", "cancelled", "Export cancelled", 0.0);
            } else {
                emit_operation_at(&app, operation, &appid, "done", "error", &error.to_string(), 0.0);
            }
            Err(error.to_string())
        }
    }
}

#[tauri::command]
fn apply_launch_option(appid: String, enabled: bool) -> Result<String, String> {
    require_auth()?;
    require_steam_stopped()?;
    configure_launch_option(&appid, enabled)?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config
        .set_launch_option_disabled(&appid, !enabled)
        .map_err(|error| error.to_string())?;
    Ok(if enabled {
        "Steam launch option set. Start Steam manually.".into()
    } else {
        "Steam launch option cleared. Start Steam manually.".into()
    })
}

#[tauri::command]
fn remove_fixes(appid: String) -> Result<(), String> {
    require_auth()?;
    require_steam_stopped()?;
    let mut config = Config::load().map_err(|error| error.to_string())?;
    let fixes = config.entry(&appid).map(|entry| entry.fixes.clone());
    config.remove(&appid).map_err(|error| error.to_string())?;
    clear_managed_launch_option(&appid).map_err(|error| error.to_string())?;

    // Removing the entry removes its fixes folder as well. This is deliberate:
    // the folder belongs to that fixes entry, including a folder selected
    // through "Change fixes folder".
    if let Some(fixes) = fixes {
        let fixes = fixes.canonicalize().unwrap_or(fixes);
        if fixes.is_dir() {
            std::fs::remove_dir_all(&fixes)
                .map_err(|error| format!("Could not remove fixes folder {}: {error}", fixes.display()))?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn proton_launcher(appid: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    use std::fs;

    let root = steam::steam_root().ok()?;
    let libraries = steam::libraries().ok()?;
    let mut tool = String::new();
    if let Ok(config) = fs::read_to_string(root.join("config/config.vdf")) {
        if let Some(start) = config.find("\"CompatToolMapping\"") {
            let tail = &config[start..];
            let marker = format!("\"{appid}\"");
            if let Some(index) = tail.find(&marker) {
                let block = &tail[index..];
                if let Some(name) = block.find("\"name\"") {
                    let after = &block[name + 6..];
                    if let Some(open) = after.find('"') {
                        if let Some(close) = after[open + 1..].find('"') {
                            tool = after[open + 1..open + 1 + close].to_owned();
                        }
                    }
                }
            }
        }
    }
    let want = match tool.as_str() {
        "proton_experimental" => "experimental",
        "proton_9" => "proton 9",
        "proton_8" => "proton 8",
        "proton_7" => "proton 7",
        _ => "",
    };
    let mut candidates = Vec::new();
    for library in &libraries {
        let common = library.join("common");
        if let Ok(entries) = fs::read_dir(&common) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with("proton") && path.join("proton").is_file() {
                    candidates.push((name, path));
                }
            }
        }
    }
    candidates.sort_by_key(|(name, _)| {
        if !want.is_empty() && name.contains(want) { 0 } else if name.contains("experimental") { 1 } else { 2 }
    });
    let (_, proton_dir) = candidates.into_iter().next()?;
    let proton = proton_dir.join("proton");
    let compat = libraries
        .iter()
        .map(|library| library.join("compatdata").join(appid))
        .find(|path| path.exists())
        .or_else(|| libraries.first().map(|library| library.join("compatdata").join(appid)))?;
    Some((proton, compat))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
static OVERLAY_LOG: OnceLock<PathBuf> = OnceLock::new();

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn overlay_log(message: impl AsRef<str>) {
    // Play redirects this process's stderr to the per-game diagnostic log, so
    // wrapper progress is visible in Game Settings -> Debug. An elevated
    // relaunch cannot inherit those handles, so it also appends to --log.
    let line = format!("SteamTron overlay: {}", message.as_ref());
    eprintln!("{line}");
    if let Some(path) = OVERLAY_LOG.get() {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

#[cfg(target_os = "linux")]
fn has_overlay_users(merged: &std::path::Path) -> bool {
    let canonical = std::fs::canonicalize(merged).ok();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        for link in ["exe", "cwd"] {
            if let Ok(target) = std::fs::read_link(entry.path().join(link)) {
                if target.starts_with(merged)
                    || canonical.as_ref().is_some_and(|root| target.starts_with(root))
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn sanitize_linux_child_env(command: &mut std::process::Command) {
    let Some(appdir) = std::env::var_os("APPDIR") else {
        return;
    };
    let appdir_path = PathBuf::from(&appdir);
    if let Some(ld_path) = std::env::var_os("LD_LIBRARY_PATH") {
        let kept: Vec<PathBuf> = std::env::split_paths(&ld_path)
            .filter(|entry| !entry.starts_with(&appdir_path))
            .collect();
        if kept.is_empty() {
            command.env_remove("LD_LIBRARY_PATH");
        } else if let Ok(joined) = std::env::join_paths(kept) {
            command.env("LD_LIBRARY_PATH", joined);
        }
    }
    for var in [
        "PYTHONHOME",
        "PYTHONPATH",
        "GIO_EXTRA_MODULES",
        "GTK_PATH",
        "GDK_PIXBUF_MODULE_FILE",
        "QT_PLUGIN_PATH",
    ] {
        if let Some(value) = std::env::var_os(var) {
            if Path::new(&value).starts_with(&appdir_path) {
                command.env_remove(var);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn collect_fixes_dlls(root: &Path, depth: usize, names: &mut std::collections::BTreeSet<String>) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            let dir_name = entry.file_name();
            if dir_name.to_string_lossy().starts_with(".steamtron-") {
                continue;
            }
            collect_fixes_dlls(&path, depth + 1, names);
        } else if metadata.is_file() {
            let Some(ext) = path.extension().and_then(|value| value.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("dll") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if !stem.is_empty() && !stem.eq_ignore_ascii_case("lsteamclient") {
                names.insert(stem.to_owned());
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn merge_dll_overrides(
    dlls: std::collections::BTreeSet<String>,
    existing: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let mut parts: Vec<String> = existing
        .map(|value| {
            value
                .to_string_lossy()
                .split(';')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut seen: std::collections::BTreeSet<String> = parts
        .iter()
        .filter_map(|part| part.split('=').next())
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    let mut added = false;
    for stem in dlls {
        if seen.insert(stem.to_ascii_lowercase()) {
            parts.push(format!("{stem}=n,b"));
            added = true;
        }
    }
    if !added && existing.is_none() {
        return None;
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

#[cfg(target_os = "linux")]
fn fixes_dll_overrides(
    fixes: &Path,
    existing: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let mut dlls = std::collections::BTreeSet::new();
    collect_fixes_dlls(fixes, 0, &mut dlls);
    merge_dll_overrides(dlls, existing)
}

#[cfg(target_os = "linux")]
fn scan_common_emulator(
    root: &Path,
    depth: usize,
    has_emulator: &mut bool,
    dlls: &mut std::collections::BTreeSet<String>,
) {
    const KNOWN_EMULATOR_DLLS: &[&str] = &[
        "steam_api64",
        "steam_api",
        "steamclient64",
        "steamclient",
        "codex64",
        "codex",
        "rune64",
        "onlinefix64",
        "uplay_r1_loader64",
        "uplay_r1_loader",
        "uplay_r2_loader64",
        "uplay_r2_loader",
        "upc_r1_loader64",
        "upc_r2_loader64",
        "dbdata",
        "version",
        "winmm",
    ];
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if entry.file_name().to_string_lossy().starts_with(".steamtron-") {
                continue;
            }
            scan_common_emulator(&path, depth + 1, has_emulator, dlls);
        } else if metadata.is_file() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let in_steam_settings = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("steam_settings"));
            if matches!(
                name.as_str(),
                "steamclient.dll"
                    | "steamclient64.dll"
                    | "codex64.dll"
                    | "codex.dll"
                    | "rune64.dll"
                    | "onlinefix64.dll"
                    | "steam_emu.ini"
                    | "cream_api.ini"
                    | "coldclientloader.ini"
                    | "smartsteamemu.ini"
            ) || (name == "steam_appid.txt" && in_steam_settings)
            {
                *has_emulator = true;
            }
            if let Some(stem) = path
                .extension()
                .and_then(|ext| ext.to_str())
                .filter(|ext| ext.eq_ignore_ascii_case("dll"))
                .and_then(|_| path.file_stem().and_then(|value| value.to_str()))
            {
                if KNOWN_EMULATOR_DLLS
                    .iter()
                    .any(|known| stem.eq_ignore_ascii_case(known))
                {
                    dlls.insert(stem.to_owned());
                }
            }
        }
    }
}

/// Detect a Steam emulator shipped directly inside `common/<Game>` (for games
/// with no `fixes/` overlay) and return the `WINEDLLOVERRIDES` string needed
/// so Proton loads it instead of builtin `lsteamclient`.
#[cfg(target_os = "linux")]
fn common_emulator_overrides(
    root: &Path,
    existing: Option<&std::ffi::OsStr>,
) -> Option<Option<String>> {
    let mut has_emulator = false;
    let mut dlls = std::collections::BTreeSet::new();
    scan_common_emulator(root, 0, &mut has_emulator, &mut dlls);
    if !has_emulator {
        return None;
    }
    Some(merge_dll_overrides(dlls, existing))
}

#[cfg(windows)]
fn ps_quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quote one argument using the Windows CommandLineToArgvW rules so
/// Start-Process receives the same arguments as a direct spawn.
#[cfg(windows)]
fn windows_quote_argument(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|ch| ch == ' ' || ch == '\t' || ch == '"') {
        return value.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for ch in value.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    if backslashes > 0 {
        quoted.push_str(&"\\".repeat(backslashes));
    }
    quoted.push('"');
    quoted
}

#[cfg(windows)]
fn elevated_game_command(
    program: &Path,
    arguments: &[String],
    cwd: &Path,
    template: &std::process::Command,
) -> Result<std::process::Command, String> {
    let arguments = arguments
        .iter()
        .map(|value| windows_quote_argument(value))
        .collect::<Vec<_>>()
        .join(" ");
    let argument_option = if arguments.is_empty() {
        String::new()
    } else {
        format!(" -ArgumentList {}", ps_quote_literal(&arguments))
    };
    let script = format!(
        "$p = Start-Process -FilePath {} -WorkingDirectory {} -Verb RunAs -Wait -PassThru{}; exit $p.ExitCode",
        ps_quote_literal(&program.display().to_string()),
        ps_quote_literal(&cwd.display().to_string()),
        argument_option,
    );
    let mut command = hidden_command("powershell");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null());
    for (key, value) in template.get_envs() {
        match value {
            Some(value) => {
                command.env(key, value);
            }
            None => {
                command.env_remove(key);
            }
        }
    }
    Ok(command)
}

#[cfg(windows)]
fn spawn_game(
    command: &mut std::process::Command,
    program: &Path,
    arguments: &[String],
    cwd: &Path,
) -> Result<std::process::Child, String> {
    match command.spawn() {
        Ok(child) => Ok(child),
        Err(error) if error.raw_os_error() == Some(740) => {
            eprintln!("SteamTron: game requires elevation; waiting for the UAC prompt");
            elevated_game_command(program, arguments, cwd, command)?
                .spawn()
                .map_err(|error| format!("could not launch the elevated game: {error}"))
        }
        Err(error) => Err(format!("could not launch game: {error}")),
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn try_overlay_wrapper() -> Option<i32> {
    use steamtron_overlay::{OverlayGame, PlatformOverlay};

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("--steamtron-overlay") {
        return None;
    }
    let mut appid = None;
    let mut common = None;
    let mut fixes = None;
    let mut prefix_only = false;
    let mut command = Vec::new();
    let mut use_proton = false;
    let mut target_id = None;
    let mut proton_path = None;
    let mut umu_run = None;
    let mut compat = None;
    let mut managed_cwd = None;
    let mut managed_steam_root = None;
    let mut managed = false;
    let mut mountpoint = None;
    let mut junction = None;
    let mut base = None;
    let mut log = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--appid" => { appid = args.get(index + 1).cloned(); index += 2; }
            "--common" => { common = args.get(index + 1).cloned(); index += 2; }
            "--fixes" => { fixes = args.get(index + 1).cloned(); index += 2; }
            "--prefix-only" => { prefix_only = true; index += 1; }
            "--proton" => { use_proton = true; index += 1; }
            "--target-id" => { target_id = args.get(index + 1).cloned(); index += 2; }
            "--proton-path" => { proton_path = args.get(index + 1).cloned(); managed = true; index += 2; }
            "--umu-run" => { umu_run = args.get(index + 1).cloned(); index += 2; }
            "--compat" => { compat = args.get(index + 1).cloned(); index += 2; }
            "--cwd" => { managed_cwd = args.get(index + 1).cloned(); managed = true; index += 2; }
            "--steam-root" => { managed_steam_root = args.get(index + 1).cloned(); index += 2; }
            "--mountpoint" => { mountpoint = args.get(index + 1).cloned(); index += 2; }
            "--junction" => { junction = args.get(index + 1).cloned(); index += 2; }
            "--base" => { base = args.get(index + 1).cloned(); index += 2; }
            "--log" => { log = args.get(index + 1).cloned(); index += 2; }
            "--" => { command.extend_from_slice(&args[index + 1..]); break; }
            value => { command.push(value.to_owned()); index += 1; }
        }
    }
    if let Some(path) = log {
        let _ = OVERLAY_LOG.set(PathBuf::from(path));
    }
    let result = (|| -> Result<i32, String> {
        let appid = appid.ok_or("missing --appid")?;
        if command.is_empty() {
            return Err("missing game command after --".into());
        }
        #[cfg(any(windows, target_os = "linux"))]
        let mut real_path_guard: Option<JunctionGuard> = None;
        #[cfg(any(windows, target_os = "linux"))]
        let mut real_mount: Option<(PathBuf, PathBuf)> = None;
        #[cfg(windows)]
        let mut junction_guard: Option<JunctionGuard> = None;
        let mut active_overlay: Option<PlatformOverlay> = None;
        let mut merged_root: Option<PathBuf> = None;

        if !prefix_only {
            let common = common.ok_or("missing --common")?;
            let fixes = fixes.ok_or("missing --fixes")?;
            overlay_log(format!("start appid={appid} common={common} fixes={fixes}"));
            let game = OverlayGame::new(common.clone(), fixes, Some(appid.clone()))
                .map_err(|error| error.to_string())?;
            #[cfg(any(windows, target_os = "linux"))]
            {
                real_mount = match (junction.as_deref(), base.as_deref()) {
                    (Some(link), Some(base)) if Path::new(base).is_dir() => {
                        Some((PathBuf::from(link), PathBuf::from(base)))
                    }
                    _ => None,
                };
                real_path_guard = real_mount
                    .as_ref()
                    .map(|(link, base)| {
                        clear_mountpoint(link)?;
                        Ok::<_, String>(JunctionGuard {
                            link: link.clone(),
                            base: base.clone(),
                            active: true,
                        })
                    })
                    .transpose()?;
            }
            #[cfg(any(windows, target_os = "linux"))]
            let mut overlay = {
                let overlay = PlatformOverlay::new(game);
                let selected = real_mount
                    .as_ref()
                    .map(|(link, _)| link.clone())
                    .or_else(|| mountpoint.as_deref().map(PathBuf::from));
                if let Some(path) = selected {
                    overlay.with_mount_point(path)
                } else {
                    overlay
                }
            };
            #[cfg(not(any(windows, target_os = "linux")))]
            let mut overlay = PlatformOverlay::new(game);
            #[cfg(not(any(windows, target_os = "linux")))]
            let _ = (&mountpoint, &junction, &base);
            let merged = match overlay.mount() {
                Ok(path) => path.to_path_buf(),
                Err(error) => {
                    #[cfg(any(windows, target_os = "linux"))]
                    if let Some(mut guard) = real_path_guard.take() {
                        let _ = guard.restore();
                    }
                    return Err(error.to_string());
                }
            };
            overlay_log(format!("merged={}", merged.display()));
            #[cfg(any(windows, target_os = "linux"))]
            if real_mount.is_some() {
                overlay_log(format!("mounted_at={}", merged.display()));
            }
            #[cfg(windows)]
            overlay_log(format!(
                "mount_mode={}",
                if overlay.used_mount_manager() {
                    "mount-manager"
                } else {
                    "legacy"
                }
            ));
            #[cfg(target_os = "linux")]
            overlay_log("mount_mode=fuse-overlayfs");
            #[cfg(windows)]
            {
                junction_guard = if real_mount.is_some() {
                    None
                } else {
                    match (junction.as_deref(), base.as_deref()) {
                        (Some(link), Some(base)) => {
                            retarget_junction(Path::new(link), &merged)?;
                            overlay_log(format!("junction={link} -> {}", merged.display()));
                            Some(JunctionGuard {
                                link: PathBuf::from(link),
                                base: PathBuf::from(base),
                                active: true,
                            })
                        }
                        _ => None,
                    }
                };
            }
            merged_root = Some(merged);
            active_overlay = Some(overlay);
        } else {
            overlay_log(format!("start appid={appid} mode=prefix-only"));
        }

        // Only PlayTron launches pass --target-id. Steam launches must keep
        // using the command Steam prepared; otherwise a configured launcher
        // target silently overrides %command% for Steam Play.
        let selected_target = if managed || prefix_only {
            None
        } else {
            Config::load().ok().and_then(|config| {
                let entry = config.entry(&appid)?;
                target_id
                    .as_deref()
                    .and_then(|id| entry.launch_targets.iter().find(|target| target.id == id))
                    .cloned()
            })
        };
        let mut source_command = command.clone();
        if let (Some(target), Some(overlay)) = (selected_target.as_ref(), active_overlay.as_ref()) {
            let common_path = overlay.game().common();
            let target_path = target.executable.display().to_string();
            let replace = command.iter().rposition(|value| {
                let lower = value.to_ascii_lowercase();
                lower.ends_with(".exe")
                    && (std::path::Path::new(value).starts_with(common_path)
                        || value.contains("merged"))
            }).or_else(|| command.iter().rposition(|value| value.to_ascii_lowercase().ends_with(".exe")));
            if let Some(index) = replace {
                source_command[index] = target_path;
                source_command.splice(index + 1..index + 1, target.arguments.iter().cloned());
            } else {
                source_command = vec![target.executable.display().to_string()];
                source_command.extend(target.arguments.iter().cloned());
                source_command.extend(command);
            }
        }
        let rewritten: Vec<String> = match (active_overlay.as_ref(), merged_root.as_ref()) {
            (Some(overlay), Some(merged)) => source_command
                .iter()
                .map(|value| overlay.game().rewrite_arg(value, merged))
                .collect(),
            _ => source_command,
        };
        #[cfg(target_os = "linux")]
        let mut prefix_overlay: Option<steamtron_overlay::LinuxPrefixOverlay> = None;
        let mut process = if let Some(proton) = proton_path.as_deref() {
            let compat = compat
                .as_deref()
                .ok_or("missing --compat for a managed Proton launch")?;
            let compat = steamtron_core::runtime::compat_data_path(Path::new(compat));
            #[cfg(target_os = "linux")]
            {
                if steamtron_overlay::is_mounted(&compat) && !has_overlay_users(&compat) {
                    steamtron_overlay::unmount_if_mounted(&compat)
                        .map_err(|error| error.to_string())?;
                }
                if steamtron_core::runtime::prefix_needs_overlay(&compat)
                    .map_err(|error| error.to_string())?
                {
                    let mut layer = steamtron_overlay::LinuxPrefixOverlay::new(&compat, Some(&appid));
                    layer.mount().map_err(|error| error.to_string())?;
                    overlay_log(format!(
                        "prefix_overlay=fuse-overlayfs compat={} upper={}",
                        compat.display(),
                        layer.upper().display()
                    ));
                    prefix_overlay = Some(layer);
                }
            }
            let client = match managed_steam_root.as_deref() {
                Some(path) => std::path::PathBuf::from(path),
                None => steam::steam_root().map_err(|e| e.to_string())?,
            };
            #[cfg(not(target_os = "windows"))]
            if let Some(umu) = umu_run.as_deref() {
                let wine_prefix = std::env::var_os("WINEPREFIX")
                    .map(std::path::PathBuf::from)
                    .filter(|value| !value.as_os_str().is_empty())
                    .map(|value| steamtron_core::runtime::wine_prefix_path(&value))
                    .unwrap_or_else(|| steamtron_core::runtime::wine_prefix_path(&compat));
                steamtron_core::runtime::prepare_umu_prefix(&wine_prefix)
                    .map_err(|error| error.to_string())?;
                let proton_dir = steamtron_core::runtime::proton_dir(Path::new(proton));
                let mut process = hidden_command(umu);
                #[cfg(target_os = "linux")]
                sanitize_linux_child_env(&mut process);
                let existing_rw = std::env::var("PRESSURE_VESSEL_FILESYSTEMS_RW").ok();
                let mut rw_list: Vec<&Path> = Vec::new();
                if let (Some(overlay), Some(merged)) = (active_overlay.as_ref(), merged_root.as_ref()) {
                    rw_list.push(merged.as_path());
                    rw_list.push(overlay.game().common());
                    rw_list.push(overlay.game().fixes());
                }
                #[cfg(target_os = "linux")]
                if prefix_overlay.is_some() {
                    rw_list.push(compat.as_path());
                }
                if let Some(merged_rw) = steamtron_core::runtime::merge_pressure_vessel_rw(
                    existing_rw.as_deref(),
                    &rw_list,
                ) {
                    process.env("PRESSURE_VESSEL_FILESYSTEMS_RW", merged_rw);
                }
                overlay_log(format!(
                    "runtime=umu-run umu={umu} proton={} wineprefix={}",
                    proton_dir.display(),
                    wine_prefix.display()
                ));
                process
                    .arg(&rewritten[0])
                    .env("PROTONPATH", proton_dir)
                    .env("WINEPREFIX", wine_prefix)
                    .env("STEAM_COMPAT_DATA_PATH", &compat)
                    .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", client)
                    .env("PROTON_VERB", "waitforexitandrun")
                    .env("SteamAppId", &appid)
                    .env("SteamGameId", &appid);
                process
            } else {
                let mut process = hidden_command(proton);
                #[cfg(target_os = "linux")]
                sanitize_linux_child_env(&mut process);
                process
                    .arg("waitforexitandrun")
                    .arg(&rewritten[0])
                    .env("STEAM_COMPAT_DATA_PATH", &compat)
                    .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", client)
                    .env("SteamAppId", &appid)
                    .env("SteamGameId", &appid);
                process
            }
            #[cfg(target_os = "windows")]
            {
                let _ = &umu_run;
                let mut process = hidden_command(proton);
                process
                    .arg("waitforexitandrun")
                    .arg(&rewritten[0])
                    .env("STEAM_COMPAT_DATA_PATH", &compat)
                    .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", client)
                    .env("SteamAppId", &appid)
                    .env("SteamGameId", &appid);
                process
            }
        } else if use_proton {
            let (proton, compat) = proton_launcher(&appid)
                .ok_or("could not resolve the Steam Proton runtime")?;
            let mut process = hidden_command(proton);
            #[cfg(target_os = "linux")]
            sanitize_linux_child_env(&mut process);
            process
                .arg("waitforexitandrun")
                .arg(&rewritten[0])
                .env("STEAM_COMPAT_DATA_PATH", compat)
                .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", steam::steam_root().map_err(|e| e.to_string())?)
                .env("SteamAppId", &appid)
                .env("SteamGameId", &appid);
            process
        } else {
            let mut process = hidden_command(&rewritten[0]);
            #[cfg(target_os = "linux")]
            sanitize_linux_child_env(&mut process);
            process
        };
        // Use the launcher's own directory. Steam's native launch usually
        // runs a nested executable from its own directory (e.g. Max Payne 3's
        // PlayMaxPayne3.exe); running it from the game root changes its
        // relative-path configuration and can terminate it immediately.
        let workdir = match (active_overlay.as_ref(), merged_root.as_ref()) {
            (Some(overlay), Some(merged)) => {
                if let Some(cwd) = managed_cwd.as_deref() {
                    std::path::PathBuf::from(overlay.game().rewrite_arg(cwd, merged))
                } else {
                    selected_target
                        .as_ref()
                        .map(|target| overlay.game().rewrite_arg(
                            &target.executable.display().to_string(),
                            merged,
                        ))
                        .and_then(|path| std::path::Path::new(&path).parent().map(std::path::Path::to_path_buf))
                        .or_else(|| {
                            let candidate = std::path::Path::new(&rewritten[0]).parent()?;
                            candidate.starts_with(merged).then(|| candidate.to_path_buf())
                        })
                        .unwrap_or_else(|| merged.clone())
                }
            }
            _ => managed_cwd
                .as_deref()
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::path::Path::new(&rewritten[0])
                        .parent()
                        .map(std::path::Path::to_path_buf)
                })
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))),
        };
        overlay_log(format!("cwd={}", workdir.display()));
        process.args(&rewritten[1..]).current_dir(&workdir);
        #[cfg(target_os = "linux")]
        if let Some(log_path) = OVERLAY_LOG.get() {
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
            {
                if let Ok(err_file) = file.try_clone() {
                    process
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::from(file))
                        .stderr(std::process::Stdio::from(err_file));
                }
            }
        }
        if let Some(overlay) = active_overlay.as_ref() {
            if let Some(appid) = overlay.game().appid() {
                process.env("SteamAppId", appid);
                process.env("SteamGameId", appid);
            }
        }
        overlay_log(format!("exec={}", rewritten.join(" ")));
        // A fix that ships a DLL (steam_api64, uplay_r1_loader64, version, etc.)
        // must win over Wine's builtin/prefix copy. On Windows this happens
        // automatically from the merged folder; on Linux/Proton Wine needs
        // WINEDLLOVERRIDES=<name>=n,b.
        #[cfg(target_os = "linux")]
        if let Some(overlay) = active_overlay.as_ref() {
            if let Some(value) = fixes_dll_overrides(
                overlay.game().fixes(),
                std::env::var_os("WINEDLLOVERRIDES").as_deref(),
            ) {
                process.env("WINEDLLOVERRIDES", value);
            }
        }
        #[cfg(not(target_os = "linux"))]
        if let Some(overlay) = active_overlay.as_ref() {
            let mut overrides: Vec<String> = ["uplay_r1_loader64", "uplay_r1_loader", "dbdata"]
                .into_iter()
                .filter(|name| overlay.game().fixes().join(format!("{name}.dll")).is_file())
                .map(|name| format!("{name}=n,b"))
                .collect();
            if !overrides.is_empty() {
                if let Some(existing) = std::env::var_os("WINEDLLOVERRIDES") {
                    overrides.extend(
                        existing
                            .to_string_lossy()
                            .split(';')
                            .filter(|part| !part.trim().is_empty())
                            .map(str::to_owned),
                    );
                }
                process.env("WINEDLLOVERRIDES", overrides.join(";"));
            }
        }
        // A fixes launcher may start the real game and exit immediately
        // (RDR2's Razor1911 Launcher.exe does this). Keep the union mounted
        // until the whole tree is gone, otherwise the game loses the merged
        // drive halfway through loading and looks like it crashed.
        #[allow(unused_mut)]
        #[cfg(windows)]
        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(error) if error.raw_os_error() == Some(740) => {
                if std::env::var_os("STEAMTRON_OVERLAY_ELEVATED").is_some() {
                    return Err(
                        "the game still requires elevation after the elevated relaunch".into(),
                    );
                }
                // Start-Process cannot elevate a child whose working directory
                // is on the WinFsp union. Relaunch the whole wrapper elevated:
                // it mounts in the elevated session and then starts the game
                // directly, with the correct cwd and no second mount.
                overlay_log("game requires elevation; relaunching the overlay elevated");
                #[cfg(windows)]
                if let Some(mut overlay) = active_overlay.take() {
                    if real_mount.is_some() {
                        overlay.unmount().map_err(|error| error.to_string())?;
                        if let Some(mut guard) = real_path_guard.take() {
                            guard.restore()?;
                        }
                    } else {
                        if let Some(mut guard) = junction_guard.take() {
                            guard.restore()?;
                        }
                        overlay.unmount().map_err(|error| error.to_string())?;
                    }
                }
                let exe = std::env::current_exe().map_err(|error| {
                    format!("could not resolve the overlay executable: {error}")
                })?;
                let cwd = exe
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
                let mut template = hidden_command("cmd");
                template.env("STEAMTRON_OVERLAY_ELEVATED", "1");
                let mut elevated = elevated_game_command(&exe, &args, &cwd, &template)?;
                elevated
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                let mut elevated_child = elevated.spawn().map_err(|error| {
                    format!("could not start the elevated overlay: {error}")
                })?;
                let status = elevated_child.wait().map_err(|error| {
                    format!("elevated overlay wait failed: {error}")
                })?;
                let code = status.code().unwrap_or(1);
                overlay_log(format!("elevated wrapper exit={code}"));
                return Ok(code);
            }
            Err(error) => return Err(format!("could not launch game: {error}")),
        };
        #[cfg(not(windows))]
        let mut child = process
            .spawn()
            .map_err(|error| format!("could not launch game: {error}"))?;
        #[cfg(windows)]
        let tree = {
            let mut tree = process_tree::ProcessTree::new();
            if let Some(tree) = tree.as_mut() {
                if !tree.assign(&child) {
                    overlay_log("process tree tracking unavailable; waiting for the launcher only");
                }
            }
            tree
        };
        let status = child
            .wait()
            .map_err(|error| format!("could not launch game: {error}"))?;
        let code = status.code().unwrap_or(1);
        overlay_log(format!("exit={code}"));
        #[cfg(windows)]
        if let Some(tree) = tree.as_ref() {
            if tree.active() > 0 {
                overlay_log("launcher exited; keeping the overlay mounted for child processes");
                let mut last_total = tree.total();
                let mut spawned = 0u32;
                let mut window = std::time::Instant::now();
                while tree.active() > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let total = tree.total();
                    if total > last_total {
                        spawned = spawned.saturating_add(total - last_total);
                        last_total = total;
                    }
                    if window.elapsed() >= std::time::Duration::from_secs(15) {
                        if spawned >= 60 {
                            overlay_log(format!(
                                "launcher restart loop detected ({spawned} processes in 15s); stopping"
                            ));
                            let _ = tree.terminate();
                            if let Some(mut overlay) = active_overlay.take() {
                                if real_mount.is_some() {
                                    let _ = overlay.unmount();
                                    if let Some(mut guard) = real_path_guard.take() {
                                        let _ = guard.restore();
                                    }
                                } else {
                                    if let Some(mut guard) = junction_guard.take() {
                                        let _ = guard.restore();
                                    }
                                    let _ = overlay.unmount();
                                }
                            }
                            return Err(
                                "The launcher is restarting repeatedly; the game-specific patch is incompatible."
                                    .into(),
                            );
                        }
                        spawned = 0;
                        window = std::time::Instant::now();
                    }
                }
                overlay_log("child processes finished");
            }
        }
        #[cfg(target_os = "linux")]
        {
            let watching_merged = merged_root
                .as_ref()
                .is_some_and(|path| has_overlay_users(path));
            let watching_prefix = prefix_overlay
                .as_ref()
                .is_some_and(|layer| has_overlay_users(layer.compat()));
            if watching_merged || watching_prefix {
                overlay_log("launcher exited; keeping the overlay mounted for child processes");
                while merged_root.as_ref().is_some_and(|path| has_overlay_users(path))
                    || prefix_overlay
                        .as_ref()
                        .is_some_and(|layer| has_overlay_users(layer.compat()))
                {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                overlay_log("child processes finished");
            }
            if let Some(mut layer) = prefix_overlay.take() {
                if let Err(error) = layer.unmount() {
                    overlay_log(format!("prefix overlay unmount failed: {error}"));
                }
            }
        }
        if let Some(mut overlay) = active_overlay.take() {
            #[cfg(any(windows, target_os = "linux"))]
            if real_mount.is_some() {
                overlay.unmount().map_err(|error| error.to_string())?;
                if let Some(mut guard) = real_path_guard.take() {
                    if let Err(error) = guard.restore() {
                        overlay_log(format!("launch root restore failed: {error}"));
                    }
                }
                return Ok(code);
            }
            #[cfg(windows)]
            if let Some(mut guard) = junction_guard.take() {
                if let Err(error) = guard.restore() {
                    overlay_log(format!("junction restore failed: {error}"));
                }
            }
            overlay.unmount().map_err(|error| error.to_string())?;
        }
        Ok(code)
    })();
    Some(match result {
        Ok(code) => code,
        Err(error) => {
            overlay_log(format!("error={error}"));
            eprintln!("SteamTron overlay wrapper: {error}");
            1
        }
    })
}



#[cfg(windows)]
fn remove_junction(link: &Path) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(link)
        .map_err(|error| format!("could not inspect {}: {error}", link.display()))?;
    // Junctions carry FILE_ATTRIBUTE_REPARSE_POINT but Rust's
    // FileType::is_symlink is false for the mount-point reparse tag.
    if metadata.file_attributes() & 0x0000_0400 == 0 {
        return Err(format!("{} is not a junction", link.display()));
    }
    let status = hidden_command("cmd")
        .arg("/c")
        .arg("rmdir")
        .arg(link.as_os_str())
        .status()
        .map_err(|error| format!("could not remove the junction: {error}"))?;
    if !status.success() {
        return Err(format!("could not remove the junction: {}", link.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn retarget_junction(link: &Path, target: &Path) -> Result<(), String> {
    if !target.is_dir() {
        return Err(format!(
            "junction target is not a directory: {}",
            target.display()
        ));
    }
    if std::fs::symlink_metadata(link).is_ok() {
        clear_mountpoint(link)?;
    }
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let status = hidden_command("cmd")
        .arg("/c")
        .arg("mklink")
        .arg("/J")
        .arg(link.as_os_str())
        .arg(target.as_os_str())
        .status()
        .map_err(|error| format!("could not create the junction: {error}"))?;
    if !status.success() {
        return Err(format!(
            "could not point {} at {}",
            link.display(),
            target.display()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn restore_real_path_layout(game_id: &str) -> Result<serde_json::Value, String> {
    use std::os::windows::fs::MetadataExt;

    let Some(record) = read_layout_record(game_id) else {
        return Ok(serde_json::json!({ "restored": false }));
    };
    match record {
        LayoutRecord::Current(layout) => {
            // Content already lives in the public folder in this layout. Only
            // the hidden launch junction and the overlay record are removed.
            clear_mountpoint(&layout.launch)?;
            remove_real_path_record(game_id)?;
            remove_empty_launch_root(&layout.launch);
            layout_log(format!(
                "detached game={game_id} content={} launch={}",
                layout.content.display(),
                layout.launch.display()
            ));
            Ok(serde_json::json!({
                "restored": true,
                "content": layout.content.display().to_string(),
                "launch": layout.launch.display().to_string(),
            }))
        }
        LayoutRecord::Legacy(layout) => {
            if layout.base.is_dir() {
                if let Ok(metadata) = std::fs::symlink_metadata(&layout.real) {
                    if metadata.file_attributes() & 0x0000_0400 == 0 {
                        return Err(format!(
                            "{} is no longer a real-path junction; refusing to move the game folder",
                            layout.real.display()
                        ));
                    }
                    remove_junction(&layout.real)?;
                }
                std::fs::rename(&layout.base, &layout.real).map_err(|error| {
                    format!(
                        "could not move the game back to {}: {error}",
                        layout.real.display()
                    )
                })?;
            } else if let Ok(metadata) = std::fs::symlink_metadata(&layout.real) {
                // The base is already gone; remove a dangling public junction
                // instead of leaving a broken game path behind.
                if is_reparse_point(&metadata) {
                    remove_junction(&layout.real)?;
                }
            }
            let _ = std::fs::remove_dir(&layout.mount);
            if let Some(parent) = layout.mount.parent() {
                let _ = std::fs::remove_dir(parent);
            }
            if let Some(parent) = layout.base.parent() {
                let _ = std::fs::remove_dir(parent);
            }
            remove_real_path_record(game_id)?;
            layout_log(format!(
                "restored legacy game={game_id} content={}",
                layout.real.display()
            ));
            Ok(serde_json::json!({
                "restored": true,
                "content": layout.real.display().to_string(),
            }))
        }
    }
}

#[cfg(windows)]
struct JunctionGuard {
    link: PathBuf,
    base: PathBuf,
    active: bool,
}

#[cfg(windows)]
impl JunctionGuard {
    fn restore(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        retarget_junction(&self.link, &self.base)?;
        self.active = false;
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for JunctionGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = retarget_junction(&self.link, &self.base);
        }
    }
}

#[cfg(windows)]
#[derive(serde::Deserialize, serde::Serialize)]
struct RealPathLayout {
    content: PathBuf,
    launch: PathBuf,
}

/// Sidecar written by 0.1.77 and earlier.
///
/// `real` was the public junction, `base` the hidden pristine content and
/// `mount` the now-obsolete `.steamtron-mount` path.
#[cfg(windows)]
#[derive(serde::Deserialize)]
struct LegacyRealPathLayout {
    real: PathBuf,
    base: PathBuf,
    mount: PathBuf,
}

#[cfg(windows)]
enum LayoutRecord {
    Current(RealPathLayout),
    Legacy(LegacyRealPathLayout),
}

#[cfg(windows)]
fn real_path_record_path(game_id: &str) -> PathBuf {
    steamtron_core::paths::layout()
        .home()
        .join("overlays")
        .join(format!("{game_id}.json"))
}

#[cfg(windows)]
fn read_layout_record(game_id: &str) -> Option<LayoutRecord> {
    let bytes = std::fs::read(real_path_record_path(game_id)).ok()?;
    if let Ok(layout) = serde_json::from_slice::<RealPathLayout>(&bytes) {
        return Some(LayoutRecord::Current(layout));
    }
    serde_json::from_slice::<LegacyRealPathLayout>(&bytes)
        .ok()
        .map(LayoutRecord::Legacy)
}

/// Read-only view of a prepared layout.
///
/// A legacy record is mapped to its current paths in memory but is not
/// migrated here: Play and startup call [`ensure_real_path`], which owns the
/// on-disk migration. Read paths must never rename a game folder.
#[cfg(windows)]
fn real_path_layout(game_id: &str) -> Option<RealPathLayout> {
    match read_layout_record(game_id)? {
        LayoutRecord::Current(layout) => layout.content.is_dir().then_some(layout),
        LayoutRecord::Legacy(layout) => layout.base.is_dir().then(|| RealPathLayout {
            content: layout.base,
            launch: layout.real,
        }),
    }
}

#[cfg(windows)]
fn launch_root_for(content: &Path) -> Option<PathBuf> {
    steamtron_core::library::launch_root(content)
}

#[cfg(windows)]
fn remove_empty_launch_root(launch: &Path) {
    if let Some(parent) = launch.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    metadata.file_attributes() & 0x0000_0400 != 0
}

/// Remove an idle junction or a leftover empty mount directory.
///
/// A WinFsp mount that was killed can leave an empty plain directory instead
/// of a reparse point. `rmdir` only removes the junction, so the empty
/// directory needs its own cleanup before the next mount/restore.
#[cfg(windows)]
fn clear_mountpoint(path: &Path) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect mountpoint {}: {error}",
                path.display()
            ))
        }
    };
    if is_reparse_point(&metadata) {
        return remove_junction(path);
    }
    if metadata.is_dir() {
        let empty = std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty {
            return std::fs::remove_dir(path)
                .map_err(|error| format!("could not remove {}: {error}", path.display()));
        }
        return Err(format!(
            "{} is a live mount or a non-empty folder; stop the game first",
            path.display()
        ));
    }
    Err(format!(
        "{} is not a junction or directory",
        path.display()
    ))
}

#[cfg(windows)]
fn layout_log(message: String) {
    use std::io::Write;

    let target = steamtron_core::paths::layout()
        .diagnostics()
        .join("overlay-layout.log");
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
    {
        let _ = writeln!(file, "{stamp} {message}");
    }
}

#[cfg(windows)]
fn retarget_junction_with_retry(
    link: &Path,
    target: &Path,
    attempts: usize,
    delay: std::time::Duration,
) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 0..attempts {
        match retarget_junction(link, target) {
            Ok(()) => {
                if attempt > 0 {
                    layout_log(format!(
                        "junction recovered after {} attempts link={} target={}",
                        attempt + 1,
                        link.display(),
                        target.display()
                    ));
                }
                return Ok(());
            }
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error.unwrap_or_else(|| format!("could not create junction {}", link.display())))
}

/// Point `link` at `target`, leaving an already-correct junction untouched.
#[cfg(windows)]
fn ensure_junction(link: &Path, target: &Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(link) {
        if is_reparse_point(&metadata) {
            let correct = std::fs::read_link(link)
                .ok()
                .is_some_and(|existing| paths_equivalent(&existing, target));
            if correct && link.is_dir() {
                return Ok(());
            }
        } else if link.is_dir() {
            let empty = std::fs::read_dir(link)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if !empty {
                // A live WinFsp mount or a plain folder must never be deleted
                // by the idle-layout repair.
                return Err(format!(
                    "{} is not an idle junction; stop the game before repairing the overlay",
                    link.display()
                ));
            }
        }
    }
    retarget_junction(link, target)
}

#[cfg(windows)]
fn ensure_junction_with_retry(
    link: &Path,
    target: &Path,
    attempts: usize,
    delay: std::time::Duration,
) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 0..attempts {
        match ensure_junction(link, target) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error.unwrap_or_else(|| format!("could not create junction {}", link.display())))
}

/// Rewrite a command argument from the content root to the launch root.
///
/// The overlay wrapper also rewrites arguments it can canonicalize, but the
/// launch path must already be correct before the mount exists (and for
/// content roots that are themselves junctions). Case-insensitive because
/// Windows paths are.
#[cfg(windows)]
fn launch_arg(value: &str, layout: &RealPathLayout) -> String {
    let text = value.strip_prefix(r"\\?\").unwrap_or(value);
    let content = normalized_windows_path(&layout.content)
        .to_string_lossy()
        .to_string();
    let launch = normalized_windows_path(&layout.launch)
        .to_string_lossy()
        .to_string();
    if text.eq_ignore_ascii_case(&content) {
        return launch;
    }
    let prefix = format!("{content}\\");
    if text.len() > prefix.len()
        && text
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        return format!("{launch}\\{}", &text[prefix.len()..]);
    }
    value.to_owned()
}

/// Convert the 0.1.77 `common/<Game> -> .steamtron-base/<Game>` layout into
/// the two-root layout: real content in `common/<Game>` and a hidden launch
/// junction at `.steamtron-junction/<Game>`.
///
/// Every step is a same-volume rename or junction operation. The content is
/// never copied, and an interrupted migration is safe to retry: if the base is
/// already gone and the public folder is real, only the launch junction and
/// sidecar are written.
#[cfg(windows)]
fn migrate_legacy_layout(
    game_id: &str,
    layout: &LegacyRealPathLayout,
) -> Result<RealPathLayout, String> {
    let real = normalized_windows_path(&layout.real);
    let base = normalized_windows_path(&layout.base);
    let mount = normalized_windows_path(&layout.mount);
    let name = real
        .file_name()
        .ok_or_else(|| format!("game folder has no name: {}", real.display()))?;
    if base.file_name() != Some(name)
        || base.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new(".steamtron-base"))
    {
        return Err(format!(
            "legacy base path does not match the game folder: {} (base {})",
            real.display(),
            base.display()
        ));
    }
    if base.is_dir() {
        if let Ok(metadata) = std::fs::symlink_metadata(&real) {
            if is_reparse_point(&metadata) {
                let target = std::fs::read_link(&real).ok();
                if target.as_deref() == Some(mount.as_path()) {
                    layout_log(format!(
                        "migrating a stale mount path game={game_id} real={}",
                        real.display()
                    ));
                }
                remove_junction(&real)?;
            } else if real.is_dir() {
                let empty = std::fs::read_dir(&real)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if !empty {
                    return Err(format!(
                        "both the public game folder and the legacy base exist: {}",
                        real.display()
                    ));
                }
                std::fs::remove_dir(&real).map_err(|error| {
                    format!("could not remove stale mount path {}: {error}", real.display())
                })?;
            }
        } else if real.exists() {
            return Err(format!(
                "the public game path is not a directory: {}",
                real.display()
            ));
        }
        if let Some(parent) = real.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        std::fs::rename(&base, &real).map_err(|error| {
            format!(
                "could not move the legacy base to {}: {error}",
                real.display()
            )
        })?;
    } else if !real.is_dir() {
        return Err(format!(
            "both the legacy base and the public game folder are missing: {}",
            real.display()
        ));
    }
    let launch = launch_root_for(&real)
        .ok_or_else(|| format!("could not derive the launch root for {}", real.display()))?;
    ensure_junction_with_retry(&launch, &real, 40, std::time::Duration::from_millis(250))?;
    let current = RealPathLayout {
        content: real.clone(),
        launch: launch.clone(),
    };
    save_real_path_layout(game_id, &current)?;
    let _ = std::fs::remove_dir(&mount);
    if let Some(parent) = mount.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    if let Some(parent) = base.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    layout_log(format!(
        "migrated game={game_id} content={} launch={}",
        real.display(),
        launch.display()
    ));
    Ok(current)
}

#[cfg(windows)]
fn remove_real_path_record(game_id: &str) -> Result<(), String> {
    let path = real_path_record_path(game_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", path.display())),
    }
}

#[cfg(windows)]
fn real_path_status(game: &steamtron_core::library::Game) -> serde_json::Value {
    match read_layout_record(&game.id) {
        Some(LayoutRecord::Current(layout)) => serde_json::json!({
            "supported": true,
            "prepared": layout.content.is_dir(),
            "content": layout.content.display().to_string(),
            "launch": layout.launch.display().to_string(),
            // Compatibility aliases for older UI snapshots.
            "real": layout.launch.display().to_string(),
            "base": layout.content.display().to_string(),
            "mount": layout.launch.display().to_string(),
        }),
        Some(LayoutRecord::Legacy(layout)) => serde_json::json!({
            "supported": true,
            "prepared": layout.base.is_dir(),
            "legacy": true,
            "content": layout.base.display().to_string(),
            "launch": layout.real.display().to_string(),
            "real": layout.real.display().to_string(),
            "base": layout.base.display().to_string(),
            "mount": layout.mount.display().to_string(),
        }),
        None => serde_json::json!({ "supported": true, "prepared": false }),
    }
}

/// Append a path-state line that survives elevation and stderr redirection.
fn path_diagnostic(label: &str, path: &Path, extra: &str) {
    use std::io::Write;

    let target = steamtron_core::paths::layout()
        .diagnostics()
        .join("path-check.log");
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let metadata = std::fs::symlink_metadata(path)
        .map(|metadata| format!("{:?}", metadata.file_type()))
        .unwrap_or_else(|error| format!("error:{error}"));
    let link = std::fs::read_link(path)
        .map(|target| target.display().to_string())
        .unwrap_or_else(|error| format!("error:{error}"));
    let line = format!(
        "{label} path={:?} is_dir={} exists={} metadata={metadata} link={link} {extra}",
        path,
        path.is_dir(),
        path.exists()
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
    {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(windows)]
fn normalized_windows_path(path: &Path) -> PathBuf {
    let text = path.display().to_string();
    let text = text
        .strip_prefix(r"\\?\")
        .unwrap_or(&text)
        .replace('/', r"\");
    PathBuf::from(text)
}

/// Compare paths across the `\\?\D:\...` and `D:\...` representations.
fn paths_equivalent(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        normalized_windows_path(left)
            .to_string_lossy()
            .eq_ignore_ascii_case(&normalized_windows_path(right).to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Normalize separators without dropping an existing `\\?\` prefix.
#[cfg(windows)]
fn normalize_verbatim_path(path: &Path) -> PathBuf {
    PathBuf::from(path.display().to_string().replace('/', r"\"))
}

/// A legacy manifest overlay could leave `/` inside a `\\?\` path. Normalize
/// every stored game path before planning or touching the real-path junction.
#[cfg(windows)]
fn normalize_game_paths(game: &mut steamtron_core::library::Game) {
    game.installation.root = normalize_verbatim_path(&game.installation.root);
    game.installation.prefix = normalize_verbatim_path(&game.installation.prefix);
    game.installation.manifest = normalize_verbatim_path(&game.installation.manifest);
    for target in &mut game.launch_targets {
        target.executable = normalize_verbatim_path(&target.executable);
    }
}

/// Put a missing or broken game root back on its pristine base folder.
///
/// This is the last safety net before launch planning: the record may be
/// absent after an interrupted overlay, but the `.steamtron-base` sibling is
/// still the canonical content.
#[cfg(windows)]
fn repair_game_root(root: &Path) -> Result<bool, String> {
    let real = normalized_windows_path(root);
    if real.is_dir() {
        return Ok(true);
    }
    let Some(parent) = real.parent() else {
        return Ok(false);
    };
    let Some(name) = real.file_name() else {
        return Ok(false);
    };
    let base = parent.join(".steamtron-base").join(name);
    if !base.is_dir() {
        return Ok(false);
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&real) {
        if is_reparse_point(&metadata) {
            remove_junction(&real)?;
        } else {
            return Err(format!(
                "the public game path is not a directory: {}",
                real.display()
            ));
        }
    }
    std::fs::rename(&base, &real).map_err(|error| {
        format!(
            "could not move the game content back to {}: {error}",
            real.display()
        )
    })?;
    if let Some(base_parent) = base.parent() {
        let _ = std::fs::remove_dir(base_parent);
    }
    Ok(real.is_dir())
}

#[cfg(any(windows, target_os = "linux"))]
fn fixes_have_launcher(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let launcher_tokens = [
        "uplay_r1_loader",
        "uplay_r2_loader",
        "ubisoftconnect",
        "ubisoftgame",
        "upc_",
        "socialclub",
        "launcher.dll",
        "launc.dll",
        "gsrld",
        "originclient",
        "originsdk",
        "eacore",
        "eaapp",
        "eadesktop",
    ];
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if fixes_have_launcher(&path) {
                return true;
            }
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if launcher_tokens.iter().any(|token| name.contains(token)) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn needs_real_path(game: &steamtron_core::library::Game) -> bool {
    if managed_fixes_dir(game).is_some_and(|fixes| fixes_have_launcher(&fixes)) {
        return true;
    }
    if let Some(target) = steamtron_core::runtime::primary_target(game) {
        if let Ok(bytes) = std::fs::read(&target.executable) {
            if bytes.windows(6).any(|window| window == b".rkstr".as_slice())
                || bytes.windows(4).any(|window| window == b".tbm".as_slice())
            {
                return true;
            }
        }
    }
    false
}

#[cfg(not(any(windows, target_os = "linux")))]
fn real_path_status(_game: &steamtron_core::library::Game) -> serde_json::Value {
    serde_json::json!({ "supported": false, "prepared": false })
}

#[cfg(windows)]
fn real_path_has_content(game_id: &str) -> bool {
    real_path_layout(game_id).is_some_and(|layout| {
        std::fs::read_dir(&layout.content)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn real_path_has_content(_game_id: &str) -> bool {
    false
}

/// Make the installed path safe to rename during a backup restore.
///
/// The two-root layout keeps content at the installed path, so the hidden
/// launch junction must be removed before the content folder is renamed and
/// recreated once the restore commits. A legacy record is converted first:
/// its content is still in `.steamtron-base` and must move back before the
/// restore can replace the public folder.
#[cfg(windows)]
fn prepare_target_for_restore(game_id: &str, root: &Path) -> Result<(), String> {
    match read_layout_record(game_id) {
        Some(LayoutRecord::Legacy(_)) => {
            restore_real_path_layout(game_id)?;
            return Ok(());
        }
        Some(LayoutRecord::Current(layout)) => {
            if paths_equivalent(&layout.content, root) {
                // Removes an idle junction or a stale empty mount directory;
                // refuses a live/non-empty mount instead of renaming content
                // underneath a running game.
                clear_mountpoint(&layout.launch)?;
                return Ok(());
            }
            // A stale record for another folder must not block the restore.
            if let Ok(metadata) = std::fs::symlink_metadata(&layout.launch) {
                if is_reparse_point(&metadata) {
                    let _ = remove_junction(&layout.launch);
                }
            }
            remove_real_path_record(game_id)?;
        }
        None => {}
    }
    if let Ok(metadata) = std::fs::symlink_metadata(root) {
        if is_reparse_point(&metadata) {
            remove_junction(root)?;
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn prepare_target_for_restore(_game_id: &str, _root: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn repair_real_path_junction(game_id: &str) {
    let running = managed_runs()
        .lock()
        .map(|runs| runs.contains_key(game_id))
        .unwrap_or(true);
    if running {
        return;
    }
    match read_layout_record(game_id) {
        Some(LayoutRecord::Current(layout)) => {
            if !layout.content.is_dir() {
                return;
            }
            match std::fs::symlink_metadata(&layout.launch) {
                Err(_) => {
                    let _ = ensure_junction_with_retry(
                        &layout.launch,
                        &layout.content,
                        4,
                        std::time::Duration::from_millis(100),
                    );
                }
                Ok(metadata) if is_reparse_point(&metadata) => {
                    let correct = std::fs::read_link(&layout.launch)
                        .ok()
                        .is_some_and(|existing| paths_equivalent(&existing, &layout.content));
                    if !correct || !layout.launch.is_dir() {
                        let _ = retarget_junction_with_retry(
                            &layout.launch,
                            &layout.content,
                            4,
                            std::time::Duration::from_millis(100),
                        );
                    }
                }
                Ok(_) => {
                    // A live WinFsp mount or a plain folder. Do not delete it.
                }
            }
        }
        Some(LayoutRecord::Legacy(_)) => {
            // 0.1.77 records are migrated by ensure_real_path at startup or
            // Play. Repairing the old junction here would race that migration.
        }
        None => {}
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn repair_real_path_junction(_game_id: &str) {}

#[cfg(windows)]
fn save_real_path_layout(game_id: &str, layout: &RealPathLayout) -> Result<(), String> {
    let path = real_path_record_path(game_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    // New records store only `content`/`launch`. An older build cannot parse
    // this shape, so it rebuilds its own `.steamtron-base` layout on startup
    // instead of misreading the hidden launch path as the game folder.
    let content = layout.content.display().to_string();
    let launch = layout.launch.display().to_string();
    let payload = serde_json::json!({
        "content": content,
        "launch": launch,
    });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|error| error.to_string())?;
    std::fs::write(&path, bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

#[cfg(windows)]
fn ensure_real_path(
    game: &steamtron_core::library::Game,
    force: bool,
) -> Result<Option<RealPathLayout>, String> {
    if game.installation.mode != steamtron_core::library::InstallMode::Managed {
        return Ok(None);
    }
    match read_layout_record(&game.id) {
        Some(LayoutRecord::Current(layout)) => {
            if !layout.content.is_dir() {
                // A sidecar can be written just before an interrupted move.
                // If the legacy base still holds the content, move it back
                // instead of reporting the game as missing.
                let recovered = layout
                    .content
                    .file_name()
                    .and_then(|name| {
                        layout
                            .content
                            .parent()
                            .map(|parent| parent.join(".steamtron-base").join(name))
                    })
                    .filter(|base| base.is_dir());
                if let Some(base) = recovered {
                    if let Ok(metadata) = std::fs::symlink_metadata(&layout.content) {
                        if is_reparse_point(&metadata) {
                            remove_junction(&layout.content)?;
                        }
                    }
                    std::fs::rename(&base, &layout.content).map_err(|error| {
                        format!(
                            "could not recover the game content to {}: {error}",
                            layout.content.display()
                        )
                    })?;
                    if let Some(parent) = base.parent() {
                        let _ = std::fs::remove_dir(parent);
                    }
                    layout_log(format!(
                        "recovered content game={} path={}",
                        game.id,
                        layout.content.display()
                    ));
                } else {
                    return Err(format!(
                        "the game content folder is missing: {}",
                        layout.content.display()
                    ));
                }
            }
            ensure_junction_with_retry(
                &layout.launch,
                &layout.content,
                40,
                std::time::Duration::from_millis(250),
            )
            .map_err(|error| {
                format!(
                    "could not prepare the launch junction {} -> {}: {error}",
                    layout.launch.display(),
                    layout.content.display()
                )
            })?;
            return Ok(Some(layout));
        }
        Some(LayoutRecord::Legacy(layout)) => {
            return migrate_legacy_layout(&game.id, &layout).map(Some);
        }
        None => {}
    }
    if !force && !needs_real_path(game) {
        return Ok(None);
    }
    let content = normalized_windows_path(&game.installation.root);
    if !content.is_dir() {
        return Ok(None);
    }
    let name = content
        .file_name()
        .ok_or_else(|| format!("game folder has no name: {}", content.display()))?;
    // A public junction without a sidecar is the 0.1.77 layout after a lost
    // record. Migrate it instead of burying the junction target again.
    if let Ok(metadata) = std::fs::symlink_metadata(&content) {
        if is_reparse_point(&metadata) {
            let target = std::fs::read_link(&content).map_err(|error| {
                format!("could not read junction {}: {error}", content.display())
            })?;
            let legacy_base = content
                .parent()
                .map(|parent| parent.join(".steamtron-base").join(name));
            if legacy_base
                .as_ref()
                .is_some_and(|base| paths_equivalent(base, &target))
                && target.is_dir()
            {
                let mount = content
                    .parent()
                    .map(|parent| parent.join(".steamtron-mount").join(name))
                    .unwrap_or_default();
                let legacy = LegacyRealPathLayout {
                    real: content,
                    base: target,
                    mount,
                };
                return migrate_legacy_layout(&game.id, &legacy).map(Some);
            }
        }
    }
    let launch = launch_root_for(&content)
        .ok_or_else(|| format!("could not derive the launch root for {}", content.display()))?;
    ensure_junction_with_retry(&launch, &content, 40, std::time::Duration::from_millis(250))?;
    let layout = RealPathLayout {
        content: content.clone(),
        launch: launch.clone(),
    };
    save_real_path_layout(&game.id, &layout)?;
    layout_log(format!(
        "prepared game={} content={} launch={}",
        game.id,
        content.display(),
        launch.display()
    ));
    Ok(Some(layout))
}

/// Give every managed game the same two-root layout.
///
/// Content stays in `common/<Game>`; the hidden launch root is created at
/// `common/.steamtron-junction/<Game>`. This runs at startup and is
/// idempotent: a legacy 0.1.77 layout is migrated once, an existing junction
/// is left untouched, linked games are ignored, and a failure is logged so
/// Play can fall back to the drive-letter overlay for that game.
#[cfg(windows)]
fn ensure_all_real_path_layouts() {
    let Ok(library) = steamtron_core::library::Library::load() else {
        return;
    };
    let mut migrated = 0usize;
    let mut failed = 0usize;
    let mut mount_parents: Vec<PathBuf> = Vec::new();
    for game in library.games() {
        if game.installation.mode != steamtron_core::library::InstallMode::Managed {
            continue;
        }
        let was_legacy = matches!(read_layout_record(&game.id), Some(LayoutRecord::Legacy(_)));
        match ensure_real_path(game, true) {
            Ok(Some(_)) => {
                if was_legacy {
                    migrated += 1;
                }
                repair_real_path_junction(&game.id);
            }
            Ok(None) => {}
            Err(error) => {
                failed += 1;
                eprintln!(
                    "SteamTron: could not prepare the two-root layout for {}: {error}",
                    game.title
                );
                layout_log(format!(
                    "failed game={} title={} error={error}",
                    game.id, game.title
                ));
            }
        }
        if let Some(LayoutRecord::Legacy(layout)) = read_layout_record(&game.id) {
            remove_empty_mount_dir(&layout.mount);
            if let Some(parent) = layout.mount.parent() {
                mount_parents.push(parent.to_path_buf());
            }
        }
    }
    for parent in mount_parents {
        let _ = std::fs::remove_dir(parent);
    }
    if migrated > 0 || failed > 0 {
        layout_log(format!(
            "startup layout scan migrated={migrated} failed={failed} managed={}",
            library.games().len()
        ));
    }
}

#[cfg(windows)]
fn remove_empty_mount_dir(path: &Path) {
    use std::os::windows::fs::MetadataExt;

    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_attributes() & 0x0000_0400 != 0 {
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    let empty = std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false);
    if empty {
        let _ = std::fs::remove_dir(path);
    }
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize, serde::Serialize)]
struct RealPathLayout {
    content: PathBuf,
    launch: PathBuf,
}

#[cfg(target_os = "linux")]
enum LayoutRecord {
    Current(RealPathLayout),
}

#[cfg(target_os = "linux")]
fn real_path_record_path(game_id: &str) -> PathBuf {
    steamtron_core::paths::layout()
        .home()
        .join("overlays")
        .join(format!("{game_id}.json"))
}

#[cfg(target_os = "linux")]
fn read_layout_record(game_id: &str) -> Option<LayoutRecord> {
    let bytes = std::fs::read(real_path_record_path(game_id)).ok()?;
    serde_json::from_slice::<RealPathLayout>(&bytes)
        .ok()
        .map(LayoutRecord::Current)
}

#[cfg(target_os = "linux")]
fn real_path_layout(game_id: &str) -> Option<RealPathLayout> {
    match read_layout_record(game_id)? {
        LayoutRecord::Current(layout) => layout.content.is_dir().then_some(layout),
    }
}

#[cfg(target_os = "linux")]
fn launch_root_for(content: &Path) -> Option<PathBuf> {
    steamtron_core::library::launch_root(content)
}

#[cfg(target_os = "linux")]
fn remove_empty_launch_root(launch: &Path) {
    if let Some(parent) = launch.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

#[cfg(target_os = "linux")]
fn layout_log(message: String) {
    use std::io::Write;

    let target = steamtron_core::paths::layout()
        .diagnostics()
        .join("overlay-layout.log");
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
    {
        let _ = writeln!(file, "{stamp} {message}");
    }
}

#[cfg(target_os = "linux")]
fn is_mountpoint(path: &Path) -> bool {
    let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let raw = path.to_string_lossy();
    let canonical = std::fs::canonicalize(path)
        .ok()
        .map(|resolved| resolved.to_string_lossy().into_owned());
    mountinfo.lines().any(|line| {
        line.split(" - ")
            .next()
            .and_then(|prefix| prefix.split_whitespace().nth(4))
            .map(unescape_mountinfo)
            .is_some_and(|value| {
                value == raw || canonical.as_deref().is_some_and(|resolved| value == resolved)
            })
    })
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut result = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let digits = &value[index + 1..index + 4];
            if digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
                if let Ok(decoded) = u8::from_str_radix(digits, 8) {
                    result.push(decoded as char);
                    index += 4;
                    continue;
                }
            }
        }
        result.push(bytes[index] as char);
        index += 1;
    }
    result
}

#[cfg(target_os = "linux")]
fn unmount_launch_mount(path: &Path) -> Result<(), String> {
    if !is_mountpoint(path) {
        return Ok(());
    }
    let mut last_error = String::new();
    for tool in ["fusermount3", "fusermount"] {
        for flag in ["-u", "-uz"] {
            match hidden_command(tool).args([flag]).arg(path).status() {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => last_error = format!("{tool} {flag} exited with {status}"),
                Err(error) => last_error = format!("{tool}: {error}"),
            }
        }
    }
    Err(if last_error.is_empty() {
        format!("could not unmount {}", path.display())
    } else {
        last_error
    })
}

/// Remove an idle symlink or a leftover empty mount directory.
#[cfg(target_os = "linux")]
fn clear_launch_path(path: &Path) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect launch path {}: {error}",
                path.display()
            ))
        }
    };
    if metadata.file_type().is_symlink() {
        return std::fs::remove_file(path)
            .map_err(|error| format!("could not remove {}: {error}", path.display()));
    }
    if metadata.is_dir() {
        if is_mountpoint(path) {
            return Err(format!(
                "{} is a live overlay mount; stop the game first",
                path.display()
            ));
        }
        let empty = std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty {
            return std::fs::remove_dir(path)
                .map_err(|error| format!("could not remove {}: {error}", path.display()));
        }
        return Err(format!(
            "{} is a non-empty launch folder; stop the game first",
            path.display()
        ));
    }
    if metadata.is_file() {
        use std::io::Read;
        let mut header = [0u8; 8];
        if let Ok(mut file) = std::fs::File::open(path) {
            if file.read_exact(&mut header).is_ok() && &header == b"IntxLNK\x01" {
                return std::fs::remove_file(path)
                    .map_err(|error| format!("could not remove {}: {error}", path.display()));
            }
        }
    }
    Err(format!(
        "{} is not a symlink or directory",
        path.display()
    ))
}

/// Point `link` at `target` with a relative-path-safe symlink.
#[cfg(target_os = "linux")]
fn retarget_symlink(link: &Path, target: &Path) -> Result<(), String> {
    if !target.is_dir() {
        return Err(format!(
            "launch target is not a directory: {}",
            target.display()
        ));
    }
    clear_launch_path(link)?;
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    std::os::unix::fs::symlink(target, link).map_err(|error| {
        format!(
            "could not point {} at {}: {error}",
            link.display(),
            target.display()
        )
    })
}

#[cfg(target_os = "linux")]
fn ensure_symlink(link: &Path, target: &Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(link) {
        if metadata.file_type().is_symlink() {
            let correct = std::fs::read_link(link)
                .ok()
                .is_some_and(|existing| paths_equivalent(&existing, target));
            if correct && link.is_dir() {
                return Ok(());
            }
        } else if metadata.is_dir() {
            if is_mountpoint(link) {
                return Err(format!(
                    "{} is a live overlay mount; stop the game first",
                    link.display()
                ));
            }
            let empty = std::fs::read_dir(link)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if !empty {
                return Err(format!(
                    "{} is a non-empty launch folder; stop the game first",
                    link.display()
                ));
            }
        }
    }
    retarget_symlink(link, target)
}

#[cfg(target_os = "linux")]
fn retarget_symlink_with_retry(
    link: &Path,
    target: &Path,
    attempts: usize,
    delay: std::time::Duration,
) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 0..attempts {
        match retarget_symlink(link, target) {
            Ok(()) => {
                if attempt > 0 {
                    layout_log(format!(
                        "symlink recovered after {} attempts link={} target={}",
                        attempt + 1,
                        link.display(),
                        target.display()
                    ));
                }
                return Ok(());
            }
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error.unwrap_or_else(|| format!("could not create symlink {}", link.display())))
}

#[cfg(target_os = "linux")]
fn ensure_symlink_with_retry(
    link: &Path,
    target: &Path,
    attempts: usize,
    delay: std::time::Duration,
) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 0..attempts {
        match ensure_symlink(link, target) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error.unwrap_or_else(|| format!("could not create symlink {}", link.display())))
}

#[cfg(target_os = "linux")]
fn clear_mountpoint(path: &Path) -> Result<(), String> {
    clear_launch_path(path)
}

/// Rewrite a command argument from the content root to the launch root.
#[cfg(target_os = "linux")]
fn launch_arg(value: &str, layout: &RealPathLayout) -> String {
    let content = layout.content.to_string_lossy();
    let launch = layout.launch.to_string_lossy();
    let content = content.trim_end_matches('/');
    let launch = launch.trim_end_matches('/');
    if value == content {
        return launch.to_owned();
    }
    let prefix = format!("{content}/");
    if let Some(rest) = value.strip_prefix(&prefix) {
        return format!("{launch}/{rest}");
    }
    value.to_owned()
}

#[cfg(target_os = "linux")]
fn remove_real_path_record(game_id: &str) -> Result<(), String> {
    let path = real_path_record_path(game_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", path.display())),
    }
}

#[cfg(target_os = "linux")]
fn save_real_path_layout(game_id: &str, layout: &RealPathLayout) -> Result<(), String> {
    let path = real_path_record_path(game_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let payload = serde_json::json!({
        "content": layout.content.display().to_string(),
        "launch": layout.launch.display().to_string(),
    });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|error| error.to_string())?;
    std::fs::write(&path, bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

#[cfg(target_os = "linux")]
fn real_path_status(game: &steamtron_core::library::Game) -> serde_json::Value {
    match read_layout_record(&game.id) {
        Some(LayoutRecord::Current(layout)) => serde_json::json!({
            "supported": true,
            "prepared": layout.content.is_dir(),
            "content": layout.content.display().to_string(),
            "launch": layout.launch.display().to_string(),
            "real": layout.launch.display().to_string(),
            "base": layout.content.display().to_string(),
            "mount": layout.launch.display().to_string(),
        }),
        None => serde_json::json!({ "supported": true, "prepared": false }),
    }
}

#[cfg(target_os = "linux")]
fn real_path_has_content(game_id: &str) -> bool {
    real_path_layout(game_id).is_some_and(|layout| {
        std::fs::read_dir(&layout.content)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    })
}

#[cfg(target_os = "linux")]
fn prepare_target_for_restore(game_id: &str, root: &Path) -> Result<(), String> {
    match read_layout_record(game_id) {
        Some(LayoutRecord::Current(layout)) => {
            if paths_equivalent(&layout.content, root) {
                clear_launch_path(&layout.launch)?;
                return Ok(());
            }
            if let Ok(metadata) = std::fs::symlink_metadata(&layout.launch) {
                if metadata.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&layout.launch);
                }
            }
            remove_real_path_record(game_id)?;
        }
        None => {}
    }
    if let Ok(metadata) = std::fs::symlink_metadata(root) {
        if metadata.file_type().is_symlink() {
            std::fs::remove_file(root)
                .map_err(|error| format!("could not remove {}: {error}", root.display()))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn repair_real_path_junction(game_id: &str) {
    let running = managed_runs()
        .lock()
        .map(|runs| runs.contains_key(game_id))
        .unwrap_or(true);
    if running {
        return;
    }
    let Some(layout) = real_path_layout(game_id) else {
        return;
    };
    if is_mountpoint(&layout.launch) {
        let _ = unmount_launch_mount(&layout.launch);
    }
    match std::fs::symlink_metadata(&layout.launch) {
        Err(_) => {
            let _ = ensure_symlink_with_retry(
                &layout.launch,
                &layout.content,
                4,
                std::time::Duration::from_millis(100),
            );
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let correct = std::fs::read_link(&layout.launch)
                .ok()
                .is_some_and(|existing| paths_equivalent(&existing, &layout.content));
            if !correct || !layout.launch.is_dir() {
                let _ = retarget_symlink_with_retry(
                    &layout.launch,
                    &layout.content,
                    4,
                    std::time::Duration::from_millis(100),
                );
            }
        }
        Ok(metadata) if metadata.is_dir() => {
            let empty = std::fs::read_dir(&layout.launch)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = clear_launch_path(&layout.launch);
                let _ = ensure_symlink_with_retry(
                    &layout.launch,
                    &layout.content,
                    4,
                    std::time::Duration::from_millis(100),
                );
            }
        }
        Ok(_) => {}
    }
}

#[cfg(target_os = "linux")]
fn ensure_real_path(
    game: &steamtron_core::library::Game,
    force: bool,
) -> Result<Option<RealPathLayout>, String> {
    if game.installation.mode != steamtron_core::library::InstallMode::Managed {
        return Ok(None);
    }
    match read_layout_record(&game.id) {
        Some(LayoutRecord::Current(layout)) => {
            if !layout.content.is_dir() {
                return Err(format!(
                    "the game content folder is missing: {}",
                    layout.content.display()
                ));
            }
            if is_mountpoint(&layout.launch) {
                let running = managed_runs()
                    .lock()
                    .map(|runs| runs.contains_key(&game.id))
                    .unwrap_or(true);
                if running {
                    return Err(format!(
                        "{} is already a live overlay mount",
                        layout.launch.display()
                    ));
                }
                // A crashed wrapper can leave a stale mount behind. The game
                // is not tracked as running, so release it before recreating
                // the idle symlink.
                unmount_launch_mount(&layout.launch)?;
            }
            ensure_symlink_with_retry(
                &layout.launch,
                &layout.content,
                40,
                std::time::Duration::from_millis(250),
            )
            .map_err(|error| {
                format!(
                    "could not prepare the launch symlink {} -> {}: {error}",
                    layout.launch.display(),
                    layout.content.display()
                )
            })?;
            return Ok(Some(layout));
        }
        None => {}
    }
    if !force {
        return Ok(None);
    }
    let content = game.installation.root.clone();
    if !content.is_dir() {
        return Ok(None);
    }
    let launch = launch_root_for(&content)
        .ok_or_else(|| format!("could not derive the launch root for {}", content.display()))?;
    ensure_symlink_with_retry(&launch, &content, 40, std::time::Duration::from_millis(250))?;
    let layout = RealPathLayout {
        content: content.clone(),
        launch: launch.clone(),
    };
    save_real_path_layout(&game.id, &layout)?;
    layout_log(format!(
        "prepared game={} content={} launch={}",
        game.id,
        content.display(),
        launch.display()
    ));
    Ok(Some(layout))
}

#[cfg(target_os = "linux")]
fn ensure_all_real_path_layouts() {
    let Ok(library) = steamtron_core::library::Library::load() else {
        return;
    };
    let mut prepared = 0usize;
    let mut failed = 0usize;
    for game in library.games() {
        if game.installation.mode != steamtron_core::library::InstallMode::Managed {
            continue;
        }
        let compat = steamtron_core::runtime::compat_data_path(&game.installation.prefix);
        if steamtron_overlay::is_mounted(&compat)
            && !managed_runs()
                .lock()
                .map(|runs| runs.contains_key(&game.id))
                .unwrap_or(true)
            && game_process_pids(game).is_empty()
        {
            let _ = steamtron_overlay::unmount_if_mounted(&compat);
        }
        match ensure_real_path(game, true) {
            Ok(Some(_)) => prepared += 1,
            Ok(None) => {}
            Err(error) => {
                failed += 1;
                eprintln!(
                    "SteamTron: could not prepare the Linux launch layout for {}: {error}",
                    game.title
                );
                layout_log(format!(
                    "failed game={} title={} error={error}",
                    game.id, game.title
                ));
            }
        }
    }
    if failed > 0 {
        layout_log(format!(
            "startup layout scan prepared={prepared} failed={failed} managed={}",
            library.games().len()
        ));
    }
}

#[cfg(target_os = "linux")]
fn restore_real_path_layout(game_id: &str) -> Result<serde_json::Value, String> {
    let Some(record) = read_layout_record(game_id) else {
        return Ok(serde_json::json!({ "restored": false }));
    };
    match record {
        LayoutRecord::Current(layout) => {
            clear_launch_path(&layout.launch)?;
            remove_real_path_record(game_id)?;
            remove_empty_launch_root(&layout.launch);
            layout_log(format!(
                "detached game={game_id} content={} launch={}",
                layout.content.display(),
                layout.launch.display()
            ));
            Ok(serde_json::json!({
                "restored": true,
                "content": layout.content.display().to_string(),
                "launch": layout.launch.display().to_string(),
            }))
        }
    }
}

#[cfg(target_os = "linux")]
fn restore_real_path_after_run(game_id: &str) {
    let Some(layout) = real_path_layout(game_id) else {
        return;
    };
    if !layout.content.is_dir() {
        return;
    }
    let mut restored = false;
    let mut last_error = None;
    for _ in 0..80 {
        if is_mountpoint(&layout.launch) {
            let _ = unmount_launch_mount(&layout.launch);
        }
        match ensure_symlink(&layout.launch, &layout.content) {
            Ok(()) => {
                restored = true;
                break;
            }
            Err(error) => last_error = Some(error),
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if !restored {
        let message = format!(
            "could not restore the Linux launch symlink after Stop: {} ({})",
            layout.launch.display(),
            last_error.unwrap_or_else(|| "no attempt".into())
        );
        eprintln!("SteamTron: {message}");
        layout_log(format!("stop-restore failed game={game_id} {message}"));
        let path = steamtron_core::paths::layout()
            .diagnostics_for(game_id)
            .join("stop-restore.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, message);
    }
}

#[cfg(target_os = "linux")]
struct JunctionGuard {
    link: PathBuf,
    base: PathBuf,
    active: bool,
}

#[cfg(target_os = "linux")]
impl JunctionGuard {
    fn restore(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        ensure_symlink(&self.link, &self.base)?;
        self.active = false;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drop for JunctionGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = ensure_symlink(&self.link, &self.base);
        }
    }
}

#[tauri::command]
fn restore_managed_real_path(game_id: String) -> Result<serde_json::Value, String> {
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = game_id;
        return Err("The real-path overlay is only available on Windows and Linux.".into());
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        use steamtron_core::library::Library;

        require_auth()?;
        if managed_runs()
            .lock()
            .map_err(|_| "Game state lock failed.".to_string())?
            .contains_key(&game_id)
        {
            return Err("Stop the game before removing its overlay layout.".into());
        }
        let library = Library::load().map_err(|error| error.to_string())?;
        let game = library
            .game(&game_id)
            .ok_or_else(|| format!("unknown game {game_id}"))?;
        if read_layout_record(&game.id).is_none() {
            return Err("No real-path overlay is prepared for this game.".to_string());
        }
        restore_real_path_layout(&game.id)
    }
}

#[tauri::command]
fn managed_fixes_dir(game: &steamtron_core::library::Game) -> Option<std::path::PathBuf> {
    steamtron_core::library::migrate_legacy_fixes(game).ok()
}

fn dir_has_entries(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

fn installed_proton_runner() -> Option<std::path::PathBuf> {
    let root = proton_sources::runner_root();
    let mut candidates: Vec<std::path::PathBuf> = std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    candidates.sort();
    for directory in candidates {
        let runner = directory.join("proton");
        if runner.is_file() {
            return Some(runner);
        }
        if directory.join("proton").is_dir() {
            return Some(directory.join("proton"));
        }
    }
    None
}

#[tauri::command]
fn play_managed(game_id: String) -> Result<serde_json::Value, String> {
    use std::fs::File;
    use std::process::Stdio;
    use steamtron_core::library::Library;
    use steamtron_core::runtime::{managed_launch_plan, primary_target};

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("Unknown game {game_id}"))?;
    #[cfg(not(target_os = "windows"))]
    steamtron_core::runtime::use_default_proton(&mut game, &library.settings().default_proton);
    #[cfg(not(target_os = "windows"))]
    {
        let selected_proton = if !game.launch.proton.is_empty() {
            game.launch.proton.clone()
        } else {
            game.installation.proton.clone()
        };
        let proton_usable = {
            let path = std::path::Path::new(&selected_proton);
            !selected_proton.is_empty() && (path.is_file() || path.is_dir())
        };
        if !proton_usable {
            if let Some(fallback) = installed_proton_runner() {
                let fallback = fallback.display().to_string();
                game.launch.proton = fallback.clone();
                game.installation.proton = fallback;
            } else {
                return Err(
                    "No Proton runner is installed. Open Settings → Proton Manager and install one before playing."
                        .into(),
                );
            }
        }
    }
    let profile = catalog::entry(&game).cloned();
    if let Some(entry) = profile.as_ref() {
        if entry.requires_patch {
            return Err(entry.note.clone());
        }
        catalog::apply_target(&mut game, entry)?;
    }
    #[cfg(any(windows, target_os = "linux"))]
    if game.fixes_enabled {
        if let Some(fixes) = managed_fixes_dir(&game) {
            if profile
                .as_ref()
                .map(|entry| entry.has_module("goldberg"))
                .unwrap_or(true)
                && dir_has_entries(&fixes)
                && fixes_have_launcher(&fixes)
                && !fix_tools::goldberg_applied(&game)
                && !fix_tools::fixes_have_steam_emulator(&game)
                && fix_tools::can_apply_goldberg(&game)
            {
                let title = game.title.clone();
                eprintln!("SteamTron: applying GoldBerg for {title}");
                fix_tools::apply_goldberg(&game.id, &|message| eprintln!("SteamTron: {message}"))
                    .map_err(|error| format!("Could not apply GoldBerg for {title}: {error}"))?;
                let refreshed = Library::load().map_err(|error| error.to_string())?;
                game = refreshed
                    .game(&game_id)
                    .cloned()
                    .ok_or_else(|| format!("Unknown game {game_id}"))?;
            }
        }
    }
    if let Some(entry) = profile.as_ref() {
        // GoldBerg reloads the game from disk; re-apply the catalog target.
        catalog::apply_target(&mut game, entry)?;
    }
    #[cfg(windows)]
    path_diagnostic(
        "play-before-normalize",
        &game.installation.root,
        &format!("id={} manifest={:?}", game.id, game.installation.manifest),
    );
    #[cfg(windows)]
    {
        normalize_game_paths(&mut game);
        path_diagnostic("play-normalized", &game.installation.root, "");
    }
    #[cfg(windows)]
    let real_path = {
        let drive = profile
            .as_ref()
            .is_some_and(|entry| entry.overlay_mode() == catalog::OverlayMode::Drive);
        let force = game.installation.mode == steamtron_core::library::InstallMode::Managed
            || profile
                .as_ref()
                .is_some_and(|entry| entry.overlay_mode() == catalog::OverlayMode::Real);
        if drive {
            None
        } else {
            match ensure_real_path(&game, force) {
                Ok(layout) => layout,
                Err(error) => {
                    eprintln!(
                        "SteamTron: real-path layout unavailable for {}: {error}",
                        game.title
                    );
                    None
                }
            }
        }
    };
    #[cfg(windows)]
    if let Some(layout) = real_path.as_ref() {
        path_diagnostic("play-layout-content", &layout.content, "");
        path_diagnostic("play-layout-launch", &layout.launch, "");
        ensure_junction_with_retry(
            &layout.launch,
            &layout.content,
            20,
            std::time::Duration::from_millis(250),
        )
        .map_err(|error| format!("Could not prepare the real-path overlay: {error}"))?;
        path_diagnostic("play-after-retarget-root", &game.installation.root, "");
        path_diagnostic("play-after-retarget-launch", &layout.launch, "");
    }
    #[cfg(target_os = "linux")]
    let real_path = match ensure_real_path(&game, true) {
        Ok(layout) => layout,
        Err(error) => {
            eprintln!(
                "SteamTron: Linux launch layout unavailable for {}: {error}",
                game.title
            );
            None
        }
    };
    let steam_root = steam::steam_root().ok();
    #[cfg(target_os = "windows")]
    let client_root = steam_root
        .clone()
        .unwrap_or_else(|| steamtron_core::paths::layout().home());
    #[cfg(not(target_os = "windows"))]
    let client_root = if game.launch.requires_steam {
        let root = steam_root.clone().ok_or_else(|| {
            "This game requires Steam, but Steam is not installed. Install Steam or turn off the Steam requirement in Game Settings."
                .to_string()
        })?;
        game.launch.environment.remove("PROTON_DISABLE_LSTEAMCLIENT");
        if let Some(overrides) = game.launch.environment.get_mut("WINEDLLOVERRIDES") {
            let kept: Vec<&str> = overrides
                .split(';')
                .filter(|part| !part.split('=').next().is_some_and(|name| name.trim().eq_ignore_ascii_case("lsteamclient")))
                .filter(|part| !part.is_empty())
                .collect();
            if kept.is_empty() {
                game.launch.environment.remove("WINEDLLOVERRIDES");
            } else {
                *overrides = kept.join(";");
            }
        }
        if !steam_process_running() {
            return Err(
                "This game requires a running Steam client for Steamworks. Start Steam in the background, then try again."
                    .into(),
            );
        }
        // Steamworks games borrow Steam's compatdata prefix, but still launch
        // through Proton directly; Steam is never asked to start the game.
        if let Some(app_id) = game.metadata_app_id {
            if game.launch.prefix_mode != "steam" {
                game.launch.prefix_mode = "steam".into();
                game.installation.prefix = root
                    .join("steamapps/compatdata")
                    .join(app_id.to_string());
            }
        }
        root
    } else {
        steam_root.unwrap_or_else(|| steamtron_core::paths::layout().home())
    };

    let layout = steamtron_core::paths::layout();
    let logs = layout.diagnostics_for(&game.id);
    steamtron_core::paths::ensure_private_dir(&logs)
        .map_err(|error| format!("{}: {error}", logs.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let log = logs.join(format!("play-{stamp}.log"));
    let stdout = File::create(&log).map_err(|error| format!("{}: {error}", log.display()))?;
    let stderr = stdout
        .try_clone()
        .map_err(|error| format!("{}: {error}", log.display()))?;

    let (mut command, mode, program, proton_for_hook, arguments, overlay, uses_wrapper, fixes, launch_cwd) = {
    let target = primary_target(&game)
        .cloned()
        .ok_or_else(|| "This game has no launch target yet.".to_string())?;
    #[cfg(windows)]
    if !game.installation.root.is_dir() {
        path_diagnostic(
            "play-before-plan-missing-root",
            &game.installation.root,
            &format!(
                "real_path={:?}",
                real_path
                    .as_ref()
                    .map(|layout| layout.launch.display().to_string())
            ),
        );
        // The real-path record can be missing after an interrupted overlay.
        // The content folder is still the authoritative content.
        if !repair_game_root(&game.installation.root)? {
            return Err(format!(
                "game content folder does not exist: {} (content folder is missing)",
                game.installation.root.display()
            ));
        }
        eprintln!(
            "SteamTron: repaired game root {}",
            game.installation.root.display()
        );
    }
    let mut plan = managed_launch_plan(&game, &target, &client_root)
        .map_err(|error| error.to_string())?;
    let proton_for_hook = plan.program.clone();
    let fixes = managed_fixes_dir(&game);
    // Both platforms layer fixes over the untouched install: Linux with
    // fuse-overlayfs, Windows with a WinFsp union mounted on a free drive.
    // The game content is never modified.
    let use_overlay =
        game.fixes_enabled && fixes.as_ref().is_some_and(|path| dir_has_entries(path));
    if !use_overlay
        && fixes
            .as_deref()
            .is_some_and(|root| steamtron_core::paths::path_within(&target.executable, root))
    {
        return Err(
            "This launcher comes from the fixes folder and needs the fixes overlay. Import fixes and enable them first."
                .into(),
        );
    }
    #[cfg(not(target_os = "windows"))]
    let umu_run: Option<PathBuf> = {
        use std::io::Write;
        match steamtron_core::runtime::find_umu_run().map(Ok).unwrap_or_else(umu::ensure_installed) {
            Ok(umu_path) => {
                let mut rw_paths: Vec<&Path> = vec![game.installation.root.as_path()];
                if use_overlay {
                    if let Some(fixes_dir) = fixes.as_ref() {
                        rw_paths.push(fixes_dir.as_path());
                    }
                }
                #[cfg(target_os = "linux")]
                if let Some(layout) = real_path.as_ref() {
                    rw_paths.push(layout.launch.as_path());
                    rw_paths.push(layout.content.as_path());
                }
                steamtron_core::runtime::apply_umu_environment(
                    &mut plan.environment,
                    &game,
                    &plan.program,
                    &rw_paths,
                )
                .map_err(|error| error.to_string())?;
                Some(umu_path)
            }
            Err(error) => {
                let _ = writeln!(
                    &stdout,
                    "SteamTron: umu-run unavailable ({error}); falling back to direct Proton launch."
                );
                None
            }
        }
    };
    #[cfg(target_os = "linux")]
    let prefix_needs_overlay = {
        let compat = steamtron_core::runtime::compat_data_path(&game.installation.prefix);
        if steamtron_overlay::is_mounted(&compat) && game_process_pids(&game).is_empty() {
            let _ = steamtron_overlay::unmount_if_mounted(&compat);
        }
        steamtron_core::runtime::prefix_needs_overlay(&compat)
            .map_err(|error| error.to_string())?
    };
    #[cfg(not(target_os = "linux"))]
    let prefix_needs_overlay = false;
    let uses_wrapper = use_overlay || prefix_needs_overlay;
    let command = if use_overlay {
        #[cfg(target_os = "linux")]
        steamtron_overlay::check_platform_support().map_err(|error| error.to_string())?;
        let fixes_path = fixes.as_ref().expect("checked above").clone();
        let appid = game
            .metadata_app_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| game.id.clone());
        let common = game.installation.root.display().to_string();
        #[cfg(any(windows, target_os = "linux"))]
        let (overlay_common, overlay_cwd) = match real_path.as_ref() {
            Some(layout) => (
                layout.content.display().to_string(),
                layout.launch.display().to_string(),
            ),
            None => (common.clone(), common.clone()),
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let (overlay_common, overlay_cwd) = (common.clone(), common.clone());
        let target_cwd = {
            // Windows plans the game executable directly; Linux plans Proton
            // with the game executable as arguments[1]. Use the game's own
            // directory, not the Proton directory.
            #[cfg(windows)]
            let source_path = plan.program.parent().map(Path::to_path_buf);
            #[cfg(target_os = "linux")]
            let source_path = plan
                .arguments
                .get(1)
                .and_then(|value| Path::new(value).parent())
                .map(Path::to_path_buf);
            #[cfg(not(any(windows, target_os = "linux")))]
            let source_path = plan.program.parent().map(Path::to_path_buf);
            let text = source_path
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| overlay_cwd.clone());
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text).to_string();
            #[cfg(any(windows, target_os = "linux"))]
            let text = match real_path.as_ref() {
                Some(layout) => launch_arg(&text, layout),
                None => text,
            };
            text
        };
        let fixes_display = fixes_path.display().to_string();
        let steam_root_display = client_root.display().to_string();
        let exe = steamtron_executable()?;
        let mut command = hidden_command(&exe);
        command
            .arg("--steamtron-overlay")
            .arg("--appid")
            .arg(&appid)
            .arg("--common")
            .arg(&overlay_common)
            .arg("--fixes")
            .arg(&fixes_display)
            .arg("--cwd")
            .arg(&target_cwd)
            .arg("--steam-root")
            .arg(&steam_root_display)
            .arg("--log")
            .arg(&log)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(layout) = real_path.as_ref() {
            command
                .arg("--mountpoint")
                .arg(&layout.launch)
                .arg("--junction")
                .arg(&layout.launch)
                .arg("--base")
                .arg(&layout.content);
        }
        // Linux hands the merged executable to Proton; Windows runs the
        // merged executable directly, so it must not pass --proton-path.
        #[cfg(not(target_os = "windows"))]
        {
            command
                .arg("--proton-path")
                .arg(&plan.program)
                .arg("--compat")
                .arg(steamtron_core::runtime::compat_data_path(&game.installation.prefix));
            if let Some(umu_path) = umu_run.as_ref() {
                command.arg("--umu-run").arg(umu_path);
            }
        }
        #[cfg(target_os = "windows")]
        {
            let target_text = plan.program.display().to_string();
            let target_arg = target_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&target_text)
                .to_string();
            #[cfg(windows)]
            let target_arg = match real_path.as_ref() {
                Some(layout) => launch_arg(&target_arg, layout),
                None => target_arg,
            };
            command.arg("--").arg(target_arg);
            #[cfg(windows)]
            let arguments = plan
                .arguments
                .iter()
                .map(|value| match real_path.as_ref() {
                    Some(layout) => launch_arg(value, layout),
                    None => value.clone(),
                })
                .collect::<Vec<_>>();
            #[cfg(not(windows))]
            let arguments = plan.arguments.clone();
            command.args(&arguments);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let target_arg = plan
                .arguments
                .get(1)
                .cloned()
                .unwrap_or_else(|| plan.program.display().to_string());
            #[cfg(target_os = "linux")]
            let target_arg = match real_path.as_ref() {
                Some(layout) => launch_arg(&target_arg, layout),
                None => target_arg,
            };
            command.arg("--").arg(target_arg);
            #[cfg(target_os = "linux")]
            let arguments = plan
                .arguments
                .iter()
                .skip(2)
                .map(|value| match real_path.as_ref() {
                    Some(layout) => launch_arg(value, layout),
                    None => value.clone(),
                })
                .collect::<Vec<_>>();
            #[cfg(not(target_os = "linux"))]
            let arguments = plan.arguments[2..].to_vec();
            command.args(&arguments);
        }
        // The overlay wrapper builds its own Proton command. Carry the game's
        // launch environment across, otherwise a GoldBerg fixes pack loses
        // WINEDLLOVERRIDES=steam_api64=n,b and PROTON_DISABLE_LSTEAMCLIENT and
        // the game loads Proton's Steam client instead, exiting after splash.
        command.envs(&plan.environment);
        #[cfg(target_os = "linux")]
        if !game.launch.requires_steam
            && fix_tools::fixes_have_steam_emulator(&game)
            && !plan.environment.contains_key("PROTON_DISABLE_LSTEAMCLIENT")
        {
            command.env("PROTON_DISABLE_LSTEAMCLIENT", "1");
        }
        command
    } else if prefix_needs_overlay {
        #[cfg(target_os = "linux")]
        {
            steamtron_overlay::check_platform_support().map_err(|error| error.to_string())?;
            let appid = game
                .metadata_app_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| game.id.clone());
            let steam_root_display = client_root.display().to_string();
            let exe = steamtron_executable()?;
            let mut command = hidden_command(&exe);
            command
                .arg("--steamtron-overlay")
                .arg("--prefix-only")
                .arg("--appid")
                .arg(&appid)
                .arg("--cwd")
                .arg(&plan.cwd)
                .arg("--steam-root")
                .arg(&steam_root_display)
                .arg("--log")
                .arg(&log)
                .arg("--proton-path")
                .arg(&plan.program)
                .arg("--compat")
                .arg(steamtron_core::runtime::compat_data_path(
                    &game.installation.prefix,
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(umu_path) = umu_run.as_ref() {
                command.arg("--umu-run").arg(umu_path);
            }
            let target_arg = plan
                .arguments
                .get(1)
                .cloned()
                .unwrap_or_else(|| plan.program.display().to_string());
            command.arg("--").arg(&target_arg);
            command.args(&plan.arguments[2..]);
            command.envs(&plan.environment);
            if !game.launch.requires_steam {
                let existing = plan
                    .environment
                    .get("WINEDLLOVERRIDES")
                    .map(std::ffi::OsStr::new);
                if let Some(overrides) = common_emulator_overrides(&game.installation.root, existing) {
                    if !plan.environment.contains_key("PROTON_DISABLE_LSTEAMCLIENT") {
                        command.env("PROTON_DISABLE_LSTEAMCLIENT", "1");
                    }
                    if let Some(value) = overrides {
                        command.env("WINEDLLOVERRIDES", value);
                    }
                }
            }
            command
        }
        #[cfg(not(target_os = "linux"))]
        unreachable!()
    } else {
        #[cfg(not(target_os = "windows"))]
        let mut command = if let Some(umu_path) = umu_run.as_ref() {
            let mut command = hidden_command(umu_path);
            let umu_args: Vec<&str> = if plan.arguments.first().map(String::as_str) == Some("waitforexitandrun") {
                plan.arguments.iter().skip(1).map(String::as_str).collect()
            } else {
                plan.arguments.iter().map(String::as_str).collect()
            };
            command
                .args(umu_args)
                .current_dir(&plan.cwd)
                .envs(&plan.environment);
            command
        } else {
            plan.command()
        };
        #[cfg(target_os = "windows")]
        let mut command = plan.command();
        #[cfg(target_os = "linux")]
        {
            sanitize_linux_child_env(&mut command);
            if !game.launch.requires_steam {
                let existing = plan
                    .environment
                    .get("WINEDLLOVERRIDES")
                    .map(std::ffi::OsStr::new);
                if let Some(overrides) = common_emulator_overrides(&game.installation.root, existing) {
                    if !plan.environment.contains_key("PROTON_DISABLE_LSTEAMCLIENT") {
                        command.env("PROTON_DISABLE_LSTEAMCLIENT", "1");
                    }
                    if let Some(value) = overrides {
                        command.env("WINEDLLOVERRIDES", value);
                    }
                }
            }
        }
        command
    };
    #[cfg(target_os = "windows")]
    let (launch_mode, launch_program) = ("native", plan.program.display().to_string());
    #[cfg(not(target_os = "windows"))]
    let (launch_mode, launch_program) = match umu_run.as_ref() {
        Some(umu_path) => ("umu", umu_path.display().to_string()),
        None => ("proton", plan.program.display().to_string()),
    };
    (
        command,
        launch_mode,
        launch_program,
        proton_for_hook,
        plan.arguments,
        use_overlay,
        uses_wrapper,
        fixes,
        plan.cwd,
    )
    };

    // Steam runs each app's install script before the first launch; managed
    // downloads never do. Detect the target's DirectX/VC++ imports and add
    // the matching Microsoft redistributables, so games do not fail on a
    // missing XINPUT1_3.dll or VCRUNTIME140.dll.
    #[cfg(target_os = "windows")]
    if fixes.is_some() {
        if let Some(appid) = game.metadata_app_id {
            ensure_fixes_security(&appid.to_string())?;
        }
    }
    #[cfg(target_os = "windows")]
    runtimes::ensure_for_game(
        std::path::Path::new(&program),
        &game.installation.root,
        fixes.as_deref(),
        &stdout,
    )?;

    if managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .contains_key(&game.id)
    {
        return Err("This game is already running.".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.env("STEAMTRON_GAME_ID", &game.id);
    steamtron_core::prelaunch::run(&game, &proton_for_hook, &stdout)?;
    #[cfg(not(windows))]
    let _ = &launch_cwd;
    #[cfg(windows)]
    let child = if uses_wrapper {
        // The overlay command already writes through --log and has null stdio.
        // Close the app's handles so the wrapper can append to the same file.
        drop(stdout);
        drop(stderr);
        command
            .spawn()
            .map_err(|error| format!("Could not start the game: {error}"))?
    } else {
        command
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        spawn_game(&mut command, Path::new(&program), &arguments, &launch_cwd)
            .map_err(|error| format!("Could not start the game: {error}"))?
    };
    #[cfg(not(windows))]
    let child = if uses_wrapper {
        drop(stdout);
        drop(stderr);
        command
            .spawn()
            .map_err(|error| format!("Could not start the game: {error}"))?
    } else {
        command
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .map_err(|error| format!("Could not start the game: {error}"))?
    };
    let pid = child.id();
    // Launchers often start the real game and exit (Witcher 3's
    // REDprelauncher, RDR2's Launcher.exe). Track the whole job so the run
    // marker and the Stop button survive that exit.
    #[cfg(windows)]
    let tree: Option<std::sync::Arc<process_tree::ProcessTree>> = {
        let mut handle = process_tree::ProcessTree::new();
        let assigned = handle
            .as_mut()
            .is_some_and(|handle| handle.assign(&child));
        if assigned {
            handle.map(std::sync::Arc::new)
        } else {
            eprintln!("SteamTron: process tree tracking unavailable for pid {pid}");
            None
        }
    };
    managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .insert(
            game.id.clone(),
            ManagedRun {
                pid,
                #[cfg(windows)]
                tree: tree.clone(),
            },
        );
    let tracked = game.id.clone();
    let observed_at = stamp as i64;
    std::thread::spawn(move || {
        let mut child = child;
        // Match the UmuTron milestone: two continuous seconds of the launched
        // process before it counts as a recent play.
        std::thread::sleep(std::time::Duration::from_secs(2));
        let alive = child.try_wait().ok().flatten().is_none();
        if alive {
            let _ = steamtron_core::play_history::record(&tracked, observed_at);
        }
        // Keep the run marker while the launched process or any process it
        // started is alive. The UI polls this map to switch Play to Stop;
        // removing it when the launcher exits made games look stopped while
        // the real game was still running.
        let _ = child.wait();
        #[cfg(windows)]
        if let Some(tree) = tree.as_ref() {
            while tree.active() > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        if let Ok(mut runs) = managed_runs().lock() {
            if runs.get(&tracked).map(|run| run.pid) == Some(pid) {
                runs.remove(&tracked);
            }
        }
    });
    Ok(serde_json::json!({
        "pid": pid,
        "log": log.display().to_string(),
        "mode": mode,
        "overlay": overlay,
        "fixes": fixes.map(|path| path.display().to_string()),
        "program": program,
        "arguments": arguments,
    }))
}

#[cfg(target_os = "linux")]
fn process_evidence() -> Vec<(u32, String, String, Vec<String>, String)> {
    use std::path::Path as StdPath;

    let self_pid = std::process::id();
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return result };
    for (index, entry) in entries.flatten().enumerate() {
        if index >= 8192 {
            break;
        }
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == self_pid {
            continue;
        }
        let directory = entry.path();
        let Ok(raw) = std::fs::read(directory.join("cmdline")) else { continue };
        if raw.len() > 64 * 1024 {
            continue;
        }
        let args: Vec<String> = raw
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        let Some(first) = args.first() else { continue };
        let argv0 = first
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap_or(first)
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let comm = std::fs::read_to_string(directory.join("comm"))
            .unwrap_or_default()
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let mut prefixes = Vec::new();
        let mut steamtron_game = String::new();
        if let Ok(environment) = std::fs::read(directory.join("environ")) {
            for value in environment.split(|byte| *byte == 0) {
                let text = String::from_utf8_lossy(value);
                if let Some((name, value)) = text.split_once('=') {
                    if name == "WINEPREFIX" || name == "STEAM_COMPAT_DATA_PATH" {
                        let path = StdPath::new(value);
                        prefixes.push(path.display().to_string());
                    } else if name == "STEAMTRON_GAME_ID" {
                        steamtron_game = value.to_owned();
                    }
                }
            }
        }
        result.push((pid, argv0, comm, prefixes, steamtron_game));
    }
    result
}

#[cfg(target_os = "linux")]
fn game_process_pids(game: &steamtron_core::library::Game) -> Vec<u32> {
    let Some(target) = game
        .launch_targets
        .iter()
        .find(|target| target.primary)
        .or_else(|| game.launch_targets.first())
    else {
        return Vec::new();
    };
    let _ = target;
    let mut result = Vec::new();
    for (pid, _argv0, _comm, _prefixes, steamtron_game) in process_evidence() {
        // Only processes launched by SteamTron carry this marker. Games
        // started by another launcher (including UmuTron) must not flip our
        // Play button into Stop.
        if steamtron_game == game.id {
            result.push(pid);
        }
    }
    result
}

#[cfg(not(target_os = "linux"))]
fn game_process_pids(_game: &steamtron_core::library::Game) -> Vec<u32> {
    Vec::new()
}

#[tauri::command]
fn running_managed() -> Result<Vec<String>, String> {
    use steamtron_core::library::Library;

    let mut games: std::collections::BTreeSet<String> = managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .keys()
        .cloned()
        .collect();
    #[cfg(target_os = "linux")]
    if let Ok(library) = Library::load() {
        for game in library.games() {
            if !game_process_pids(game).is_empty() {
                games.insert(game.id.clone());
            }
        }
    }
    Ok(games.into_iter().collect())
}

#[cfg(target_os = "linux")]
fn process_descendants(root: u32) -> Vec<u32> {
    let mut table = std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            let Some(close) = stat.rfind(')') else { continue };
            let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
            if let Some(parent) = fields.get(1).and_then(|value| value.parse::<u32>().ok()) {
                table.insert(pid, parent);
            }
        }
    }
    let mut owned = vec![root];
    let mut index = 0;
    while index < owned.len() && owned.len() < 4096 {
        let parent = owned[index];
        index += 1;
        for (pid, ppid) in &table {
            if *ppid == parent && !owned.contains(pid) {
                owned.push(*pid);
            }
        }
    }
    owned
}

#[cfg(target_os = "linux")]
fn signal_pid(pid: u32, signal: i32) {
    unsafe {
        libc::kill(pid as i32, signal);
    }
}

#[cfg(target_os = "linux")]
fn pid_exists(pid: u32) -> bool {
    std::path::Path::new("/proc").join(pid.to_string()).exists()
}

#[tauri::command]
async fn stop_managed(game_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || stop_managed_blocking(game_id))
        .await
        .map_err(|error| format!("stop task failed: {error}"))?
}

/// A forced Stop kills the overlay wrapper, so its junction guard cannot run.
/// Put the launch junction back on the content folder after the process tree
/// is gone, and migrate a legacy 0.1.77 layout once the game is idle.
#[cfg(windows)]
fn restore_real_path_after_run(game_id: &str) {
    let Some(record) = read_layout_record(game_id) else {
        return;
    };
    let (link, target, legacy_mount) = match &record {
        LayoutRecord::Current(layout) => (layout.launch.clone(), layout.content.clone(), None),
        LayoutRecord::Legacy(layout) => (
            layout.real.clone(),
            layout.base.clone(),
            Some(layout.mount.clone()),
        ),
    };
    if !target.is_dir() {
        return;
    }
    // Stop kills the overlay wrapper, so the launch path may still be a live
    // mount when this runs. WinFsp can take several seconds to release the
    // volume after the process is terminated. Retry long enough to survive
    // that, rather than leaving the game folder missing.
    let mut restored = false;
    let mut last_error = None;
    for _ in 0..80 {
        match retarget_junction(&link, &target) {
            Ok(()) => {
                restored = true;
                break;
            }
            Err(error) => last_error = Some(error),
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if !restored {
        let message = format!(
            "could not restore the game layout after Stop: {} ({})",
            link.display(),
            last_error.unwrap_or_else(|| "no attempt".into())
        );
        eprintln!("SteamTron: {message}");
        layout_log(format!("stop-restore failed game={game_id} {message}"));
        let path = steamtron_core::paths::layout()
            .diagnostics_for(game_id)
            .join("stop-restore.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, message);
    }
    if let Some(mount) = legacy_mount {
        let _ = std::fs::remove_dir(&mount);
        if let Some(parent) = mount.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    if restored {
        if let LayoutRecord::Legacy(layout) = &record {
            if let Err(error) = migrate_legacy_layout(game_id, layout) {
                layout_log(format!(
                    "stop-migration failed game={game_id} error={error}"
                ));
            }
        }
    }
}

fn stop_managed_blocking(game_id: String) -> Result<(), String> {
    use steamtron_core::library::Library;

    let run = managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .get(&game_id)
        .cloned();
    let game = Library::load()
        .ok()
        .and_then(|library| library.game(&game_id).cloned());
    #[cfg(target_os = "linux")]
    let mut pids: Vec<u32> = run.iter().map(|run| run.pid).collect();
    #[cfg(target_os = "linux")]
    if let Some(game) = game.as_ref() {
        pids.extend(game_process_pids(game));
    }
    #[cfg(target_os = "linux")]
    pids.sort_unstable();
    #[cfg(target_os = "linux")]
    pids.dedup();
    #[cfg(target_os = "linux")]
    if pids.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        for pid in &pids {
            for process in process_descendants(*pid) {
                signal_pid(process, libc::SIGTERM);
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let alive = pids.iter().any(|pid| pid_exists(*pid))
                || game.as_ref().is_some_and(|game| !game_process_pids(game).is_empty());
            if !alive {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        for pid in &pids {
            for process in process_descendants(*pid) {
                signal_pid(process, libc::SIGKILL);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        managed_runs()
            .lock()
            .map_err(|_| "Game state lock failed.".to_string())?
            .remove(&game_id);
        if game.as_ref().is_some_and(|game| !game_process_pids(game).is_empty()) {
            return Err("The game processes did not stop.".into());
        }
        restore_real_path_after_run(&game_id);
        if let Some(game) = game.as_ref() {
            let compat = steamtron_core::runtime::compat_data_path(&game.installation.prefix);
            let _ = steamtron_overlay::unmount_if_mounted(&compat);
        }
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let run = run.ok_or_else(|| "This game is not running.".to_string())?;
        // Kill the whole job when tracking was available; the launcher that
        // spawned the game has usually exited by now, so its pid alone cannot
        // stop the game.
        #[cfg(windows)]
        let killed = run.tree.as_ref().is_some_and(|tree| tree.terminate());
        #[cfg(not(windows))]
        let killed = false;
        if !killed {
            let status = hidden_command("taskkill")
                .args(["/PID", &run.pid.to_string(), "/T", "/F"])
                .status()
                .map_err(|error| format!("Could not stop the game: {error}"))?;
            if !status.success() {
                return Err(format!("taskkill exited with {status}"));
            }
        }
        managed_runs()
            .lock()
            .map_err(|_| "Game state lock failed.".to_string())?
            .remove(&game_id);
        #[cfg(windows)]
        restore_real_path_after_run(&game_id);
        Ok(())
    }
}

#[tauri::command]
fn pick_managed_executable(
    game_id: String,
    start: Option<String>,
) -> Result<Option<String>, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("Unknown game {game_id}"))?;
    // One dialog, starting in the linked game folder. The user can browse to
    // the fixes folder; link_game accepts a launcher from either location.
    let directory = start
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(|| game.installation.root.clone());
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose game launcher")
        .set_directory(directory)
        .add_filter("Windows executable", &["exe"])
        .add_filter("All files", &["*"])
        .pick_file()
    else {
        return Ok(None);
    };
    Ok(Some(path.display().to_string()))
}

#[tauri::command]
fn pick_managed_folder(game_id: String) -> Result<Option<String>, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("Unknown game {game_id}"))?;
    let directory = if game.installation.root.is_dir() {
        game.installation.root.clone()
    } else {
        std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default()
    };
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose installed game folder")
        .set_directory(directory)
        .pick_folder()
    else {
        return Ok(None);
    };
    Ok(Some(path.display().to_string()))
}

#[tauri::command]
fn link_managed_game(
    request: steamtron_library::managed::LinkGameRequest,
) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let report = steamtron_library::managed::link_game(request)
        .map_err(|error| error.to_string())?;
    let library = Library::load().map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "report": report,
        "library": library_json(&library),
    }))
}

#[tauri::command]
fn set_managed_launch_target(
    request: steamtron_library::managed::SetTargetRequest,
) -> Result<steamtron_library::managed::TargetReport, String> {
    require_auth()?;
    steamtron_library::managed::set_launch_target(request)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn apply_recommended_modules(game_id: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    catalog::apply_recommended(&game_id, &|message| eprintln!("SteamTron: {message}"))
}

#[tauri::command]
fn managed_fixes_status(game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let view = steamtron_library::managed::fixes_view(&game_id)
        .map_err(|error| error.to_string())?;
    let tools = fix_tools::status(game);
    let bytes: u64 = view.files.iter().map(|file| file.size).sum();
    Ok(serde_json::json!({
        "path": view.path,
        "files": view.files.len(),
        "bytes": bytes,
        "enabled": game.fixes_enabled,
        "goldberg": tools["goldberg"],
        "steamless": tools["steamless"],
        "real_path": real_path_status(game),
        "catalog": catalog::status(game),
    }))
}


#[tauri::command]
async fn export_managed_fixes(
    app: tauri::AppHandle,
    game_id: String,
    path: Option<String>,
) -> Result<Option<String>, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let fixes = managed_fixes_dir(game)
        .ok_or_else(|| "this game is not inside a managed library".to_string())?;
    if !fixes.is_dir() {
        return Err("No fixes are installed for this game.".into());
    }
    let appid = game
        .metadata_app_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| game.id.clone());
    let name = steamtron_core::fixes::export_name(&game.title);
    let path = match path {
        Some(path) => std::path::PathBuf::from(path),
        None => {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Export fixes TAR")
                .set_file_name(name)
                .add_filter("Fixes TAR", &["tar"])
                .save_file()
            else {
                return Ok(None);
            };
            path
        }
    };
    let folder = game
        .installation
        .root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&game.title)
        .to_owned();
    let operation = "fixes-export";
    let control = register_operation(operation, &game_id);
    let worker_control = control.clone();
    let emit_app = app.clone();
    let emit_game = game_id.clone();
    let started = std::time::Instant::now();
    let path_display = path.display().to_string();
    let worker_path = path.clone();
    emit_operation_stats(&app, operation, &game_id, "write", "Writing fixes TAR…", 0.0, 0, 0, started);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit = std::time::Instant::now() - std::time::Duration::from_millis(250);
        let result = steamtron_core::fixes::export_tar_with_progress(
            &fixes,
            &worker_path,
            &folder,
            &appid,
            &mut |done, total| {
                operation_check(&worker_control)?;
                if last_emit.elapsed() >= std::time::Duration::from_millis(120) || done >= total {
                    let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
                    emit_operation_stats(
                        &emit_app,
                        operation,
                        &emit_game,
                        "write",
                        "Writing fixes TAR…",
                        percent,
                        done,
                        total,
                        started,
                    );
                    last_emit = std::time::Instant::now();
                }
                Ok(())
            },
        );
        result
    })
    .await
    .map_err(|error| format!("Export task failed: {error}"))?;
    unregister_operation(operation, &game_id);
    match result {
        Ok(_) => {
            emit_operation_at(&app, operation, &game_id, "done", "done", "Export complete", 100.0);
            Ok(Some(path_display))
        }
        Err(error) => {
            if control.cancelled.load(Ordering::SeqCst) {
                emit_operation_at(&app, operation, &game_id, "done", "cancelled", "Export cancelled", 0.0);
            } else {
                emit_operation_at(&app, operation, &game_id, "done", "error", &error.to_string(), 0.0);
            }
            Err(error.to_string())
        }
    }
}

#[tauri::command]
async fn apply_managed_goldberg(
    app: tauri::AppHandle,
    game_id: String,
) -> Result<serde_json::Value, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(move || {
        let progress = |message: &str| {
            let _ = app.emit("fix-progress", message.to_string());
        };
        fix_tools::apply_goldberg(&game_id, &progress)
    })
    .await
    .map_err(|error| format!("GoldBerg task failed: {error}"))?
}

#[tauri::command]
fn remove_managed_goldberg(game_id: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    fix_tools::remove_goldberg(&game_id)
}

#[tauri::command]
async fn apply_managed_steamless(
    app: tauri::AppHandle,
    game_id: String,
) -> Result<serde_json::Value, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(move || {
        let progress = |message: &str| {
            let _ = app.emit("fix-progress", message.to_string());
        };
        fix_tools::apply_steamless(&game_id, &progress)
    })
    .await
    .map_err(|error| format!("Steamless task failed: {error}"))?
}

#[tauri::command]
fn remove_managed_steamless(game_id: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    fix_tools::remove_steamless(&game_id)
}

#[tauri::command]
fn managed_fixes(game_id: String) -> Result<steamtron_library::managed::FixesView, String> {
    steamtron_library::managed::fixes_view(&game_id).map_err(|error| error.to_string())
}

#[tauri::command]
async fn install_managed_fixes(
    app: tauri::AppHandle,
    game_id: String,
    path: Option<String>,
) -> Result<Option<steamtron_library::managed::FixesView>, String> {
    require_auth()?;
    let path = match path {
        Some(path) => std::path::PathBuf::from(path),
        None => {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Choose a fixes archive")
                .add_filter("Fixes archive", &["tar", "zip"])
                .pick_file()
            else {
                return Ok(None);
            };
            path
        }
    };
    if let Some(appid) = steamtron_core::library::Library::load()
        .ok()
        .and_then(|library| library.game(&game_id).cloned())
        .and_then(|game| game.metadata_app_id)
    {
        ensure_fixes_security(&appid.to_string())?;
    }
    let operation = "fixes-import";
    let control = register_operation(operation, &game_id);
    let worker_control = control.clone();
    let emit_app = app.clone();
    let emit_game = game_id.clone();
    let started = std::time::Instant::now();
    emit_operation_stats(&app, operation, &game_id, "extract", "Importing fixes archive…", 0.0, 0, 0, started);
    let worker_path = path.clone();
    let worker_game = game_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit = std::time::Instant::now() - std::time::Duration::from_millis(250);
        steamtron_library::managed::install_fixes_with_progress(
            &worker_game,
            &worker_path,
            &mut |done, total| {
                operation_check(&worker_control)?;
                if last_emit.elapsed() >= std::time::Duration::from_millis(120) || done >= total {
                    let percent = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
                    emit_operation_stats(
                        &emit_app,
                        operation,
                        &emit_game,
                        "extract",
                        "Importing fixes archive…",
                        percent,
                        done,
                        total,
                        started,
                    );
                    last_emit = std::time::Instant::now();
                }
                Ok(())
            },
        )
    })
    .await
    .map_err(|error| format!("Import task failed: {error}"))?;
    unregister_operation(operation, &game_id);
    match result {
        Ok(view) => {
            emit_operation_at(&app, operation, &game_id, "done", "done", "Import complete", 100.0);
            Ok(Some(view))
        }
        Err(error) => {
            if control.cancelled.load(Ordering::SeqCst) {
                emit_operation_at(&app, operation, &game_id, "done", "cancelled", "Import cancelled", 0.0);
            } else {
                emit_operation_at(&app, operation, &game_id, "done", "error", &error.to_string(), 0.0);
            }
            Err(error.to_string())
        }
    }
}

#[tauri::command]
fn remove_managed_fixes(game_id: String) -> Result<steamtron_library::managed::FixesRemoved, String> {
    require_auth()?;
    steamtron_library::managed::remove_fixes(&game_id).map_err(|error| error.to_string())
}


fn library_json(library: &steamtron_core::library::Library) -> serde_json::Value {
    let games: Vec<serde_json::Value> = library
        .games()
        .iter()
        .map(|game| {
            let mut value = serde_json::to_value(game).unwrap_or(serde_json::Value::Null);
            let root = &game.installation.root;
            let root_has_content = root.is_dir()
                && std::fs::read_dir(root)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false);
            // During Play the hidden launch path is a mount; the content stays
            // in the public game folder, so the installed snapshot is stable.
            let installed = game.installation.confirmed
                && (root_has_content || real_path_has_content(&game.id));
            value["installed"] = serde_json::json!(installed);
            value["prefix_exists"] = serde_json::json!(game.installation.prefix.is_dir());
            value
        })
        .collect();
    serde_json::json!({
        "path": library.path().display().to_string(),
        "data_home": steamtron_core::paths::layout().home().display().to_string(),
        "settings": library.settings(),
        "drives": library.drives(),
        "games": games,
        "recently_played": steamtron_core::play_history::recent_ids(),
    })
}

fn diagnostics_totals(root: &std::path::Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(meta) = entry.metadata() {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    (files, bytes)
}

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

#[tauri::command]
fn update_library_settings(
    default_display_mode: Option<String>,
    default_prefix_mode: Option<String>,
    gamemode: Option<bool>,
) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let mut library = Library::load().map_err(|error| error.to_string())?;
    if let Some(mode) = default_display_mode {
        if mode != "desktop" && mode != "fullscreen" {
            return Err("display mode must be desktop or fullscreen".into());
        }
        library.settings_mut().default_display_mode = mode;
    }
    if let Some(mode) = default_prefix_mode {
        if mode != "umu" && mode != "steam" {
            return Err("prefix source must be umu or steam".into());
        }
        library.settings_mut().default_prefix_mode = mode;
    }
    if let Some(gamemode) = gamemode {
        library.settings_mut().gamemode = gamemode;
    }
    library.save().map_err(|error| error.to_string())?;
    Ok(serde_json::json!(library.settings()))
}

fn unescape_mount(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let octal = &value[index + 1..index + 4];
            if let Ok(character) = u8::from_str_radix(octal, 8) {
                output.push(character as char);
                index += 4;
                continue;
            }
        }
        output.push(bytes[index] as char);
        index += 1;
    }
    output
}

#[cfg(target_os = "linux")]
fn disk_space(path: &std::path::Path) -> (u64, u64) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    let mut statistics: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut statistics) } != 0 {
        return (0, 0);
    }
    let block = statistics.f_frsize as u64;
    (
        statistics.f_blocks as u64 * block,
        statistics.f_bavail as u64 * block,
    )
}

#[cfg(target_os = "linux")]
fn path_writable(path: &std::path::Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(target_os = "windows")]
fn disk_space(path: &std::path::Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let mut total = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        (0, 0)
    } else {
        (total, available)
    }
}

#[cfg(target_os = "windows")]
fn path_writable(path: &std::path::Path) -> bool {
    let probe = path.join(format!(".steamtron-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn display_path(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            return std::path::PathBuf::from(rest);
        }
    }
    path
}

#[tauri::command]
fn available_library_drives() -> Result<Vec<serde_json::Value>, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let mut result: Vec<serde_json::Value> = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let pseudo = [
            "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "cgroup", "cgroup2", "pstore",
            "bpf", "tracefs", "debugfs", "securityfs", "configfs", "fusectl", "mqueue",
            "hugetlbfs", "autofs", "ramfs", "squashfs", "nsfs", "overlay", "binfmt_misc",
            "efivarfs", "rpc_pipefs", "fuse.gvfsd-fuse", "fuse.portal",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let device = fields.next().unwrap_or("");
            let mountpoint = unescape_mount(fields.next().unwrap_or(""));
            let fstype = fields.next().unwrap_or("");
            if mountpoint.is_empty() || !mountpoint.starts_with('/') {
                continue;
            }
            if pseudo.contains(&fstype) || mountpoint.starts_with("/sys") || mountpoint.starts_with("/proc") {
                continue;
            }
            let candidate_mount = mountpoint == "/"
                || mountpoint.starts_with("/mnt/")
                || mountpoint.starts_with("/media/")
                || mountpoint.starts_with("/run/media/");
            if !candidate_mount {
                continue;
            }
            if device != "none" && !device.starts_with('/') {
                continue;
            }
            let path = std::path::Path::new(&mountpoint);
            if !path.is_dir() {
                continue;
            }
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if !seen.insert(canonical.clone()) {
                continue;
            }
            let (total, free) = disk_space(&canonical);
            if total == 0 {
                continue;
            }
            let registered = library.drives().iter().any(|drive| drive.root == canonical);
            let label = if mountpoint == "/" {
                "System Root (/)".to_owned()
            } else {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&mountpoint)
                    .to_owned()
            };
            result.push(serde_json::json!({
                "path": canonical.display().to_string(),
                "label": label,
                "device": device,
                "fstype": fstype,
                "total": total,
                "free": free,
                "writable": path_writable(&canonical),
                "registered": registered,
                "default": library.drives().iter().any(|drive| drive.root == canonical && drive.default),
            }));
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

        const DRIVE_REMOVABLE: u32 = 2;
        const DRIVE_FIXED: u32 = 3;

        let mask = unsafe { GetLogicalDrives() };
        if mask != 0 {
            for index in 0..26u32 {
                if mask & (1 << index) == 0 {
                    continue;
                }
                let letter = (b'A' + index as u8) as char;
                let root = format!("{letter}:\\");
                let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
                let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
                if drive_type != DRIVE_FIXED && drive_type != DRIVE_REMOVABLE {
                    continue;
                }
                let path = std::path::PathBuf::from(&root);
                if !path.is_dir() {
                    continue;
                }
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                let (total, free) = disk_space(&canonical);
                if total == 0 {
                    continue;
                }
                let label = if index == 2 {
                    "System (C:)".to_owned()
                } else {
                    format!("Local Disk ({letter}:)")
                };
                let registered = library
                    .drives()
                    .iter()
                    .any(|drive| drive.root == canonical || drive.root == path);
                let default = library.drives().iter().any(|drive| {
                    (drive.root == canonical || drive.root == path) && drive.default
                });
                result.push(serde_json::json!({
                    "path": root,
                    "label": label,
                    "device": root,
                    "fstype": "local",
                    "total": total,
                    "free": free,
                    "writable": path_writable(&canonical),
                    "registered": registered,
                    "default": default,
                }));
            }
        }
    }

    result.sort_by(|left, right| {
        let left_root = left["path"] == "/";
        let right_root = right["path"] == "/";
        left_root.cmp(&right_root).then_with(|| {
            left["label"].as_str().unwrap_or("").cmp(right["label"].as_str().unwrap_or(""))
        })
    });
    Ok(result)
}

async fn adopt_drive_and_json(drive_root: std::path::PathBuf) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let report = tauri::async_runtime::spawn_blocking(move || {
        let backend = platform_backend().ok();
        steamtron_library::discovery::adopt_drive_games_at(
            &Library::default_path(),
            &drive_root,
            backend.as_ref().map(|item| item as &dyn RegistrationBackend),
        )
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Drive scan failed: {error}"))??;

    let library = Library::load().map_err(|error| error.to_string())?;
    let mut value = library_json(&library);
    value["adopted_count"] = serde_json::json!(report.adopted.len());
    value["adopted"] = serde_json::json!(report.adopted);
    value["scan_warnings"] = serde_json::json!(report.warnings);
    Ok(value)
}

#[tauri::command]
async fn add_library_drive(path: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let root = std::path::Path::new(&path);
    if !root.is_absolute() || !root.is_dir() {
        return Err("Choose a mounted drive or folder.".into());
    }
    let root = display_path(root.canonicalize().map_err(|error| error.to_string())?);
    if !path_writable(&root) {
        return Err("This drive is not writable.".into());
    }
    let label = if root == std::path::Path::new("/") {
        "System Root".to_owned()
    } else {
        root.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                #[cfg(target_os = "windows")]
                {
                    format!(
                        "System ({})",
                        root.display().to_string().trim_end_matches('\\')
                    )
                }
                #[cfg(not(target_os = "windows"))]
                {
                    "Drive".to_owned()
                }
            })
    };
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let default = library.drives().is_empty();
    library
        .add_drive(&root, label, default)
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;

    adopt_drive_and_json(root).await
}

#[tauri::command]
async fn scan_library_drive(id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let drive = library
        .drive(&id)
        .cloned()
        .ok_or_else(|| format!("unknown drive {id}"))?;
    if !drive.root.is_dir() {
        return Err("This drive is not mounted right now.".into());
    }
    adopt_drive_and_json(drive.root).await
}

#[tauri::command]
fn remove_library_drive(id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let mut library = Library::load().map_err(|error| error.to_string())?;
    library.remove_drive(&id).map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok(library_json(&library))
}

#[tauri::command]
fn set_default_library_drive(id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let mut library = Library::load().map_err(|error| error.to_string())?;
    library
        .set_default_drive(&id)
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok(library_json(&library))
}

#[tauri::command]
fn diagnostics_summary() -> Result<serde_json::Value, String> {
    let root = steamtron_core::paths::layout().diagnostics();
    let games = std::fs::read_dir(&root)
        .map(|entries| entries.flatten().filter(|entry| entry.path().is_dir()).count())
        .unwrap_or(0);
    let (files, bytes) = diagnostics_totals(&root);
    Ok(serde_json::json!({
        "path": root.display().to_string(),
        "games": games,
        "files": files,
        "bytes": bytes,
    }))
}

#[tauri::command]
fn clear_diagnostics() -> Result<serde_json::Value, String> {
    let root = steamtron_core::paths::layout().diagnostics();
    let (files, bytes) = diagnostics_totals(&root);
    if root.exists() {
        std::fs::remove_dir_all(&root)
            .map_err(|error| format!("{}: {error}", root.display()))?;
    }
    std::fs::create_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    Ok(serde_json::json!({ "removed_files": files, "removed_bytes": bytes }))
}

fn runner_entry(path: &std::path::Path, source: &str) -> serde_json::Value {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| *name != "proton")
        .map(str::to_owned)
        .or_else(|| {
            path.parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| path.display().to_string());
    serde_json::json!({
        "path": path.display().to_string(),
        "name": name,
        "source": source,
        "exists": path.exists(),
    })
}

fn detect_proton_runners() -> Vec<serde_json::Value> {
    let mut seen = std::collections::BTreeSet::new();
    let mut runners = Vec::new();
    let mut push = |path: std::path::PathBuf, source: &str| {
        if seen.insert(path.clone()) {
            runners.push(runner_entry(&path, source));
        }
    };
    if let Ok(libraries) = steam::libraries() {
        for library in libraries {
            let common = library.join("common");
            if let Ok(entries) = std::fs::read_dir(&common) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if !name.contains("proton") {
                        continue;
                    }
                    let runner = path.join("proton");
                    if runner.is_file() {
                        push(runner, "steam");
                    }
                }
            }
        }
    }
    runners
}

fn proton_runners_json() -> serde_json::Value {
    use steamtron_core::library::Library;
    let settings = Library::load()
        .map(|library| library.settings().clone())
        .unwrap_or_default();
    let mut detected = detect_proton_runners();
    let runners_root = steamtron_core::paths::layout().runners();
    for runner in &settings.proton_runners {
        if !detected.iter().any(|entry| entry["path"] == runner.as_str()) {
            let source = if std::path::Path::new(runner).starts_with(&runners_root) {
                "downloaded"
            } else {
                "custom"
            };
            detected.push(runner_entry(std::path::Path::new(runner), source));
        }
    }
    serde_json::json!({
        "runners": detected,
        "default": settings.default_proton,
    })
}

#[tauri::command]
fn umu_launcher_status() -> umu::UmuStatus {
    umu::status()
}

#[tauri::command]
async fn install_umu_launcher() -> Result<umu::UmuStatus, String> {
    require_auth()?;
    tauri::async_runtime::spawn_blocking(umu::install_latest)
        .await
        .map_err(|error| format!("UMU install task failed: {error}"))?
}

#[tauri::command]
fn proton_runners() -> serde_json::Value {
    proton_runners_json()
}
#[tauri::command]
async fn proton_source_releases(
    family: String,
    force: Option<bool>,
) -> Result<Vec<proton_sources::SourceRelease>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        proton_sources::list_cached(&family, force.unwrap_or(false))
    })
    .await
    .map_err(|error| format!("Proton source task failed: {error}"))?
}

fn spawn_proton_install(family: &str, tag: &str, name: &str, resume: bool) -> Result<(), String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("Could not locate SteamTron: {error}"))?;
    let mut command = hidden_command(executable);
    command
        .args(["--proton-install", family, tag, name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if resume {
        command.arg("--resume");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map_err(|error| format!("Could not start the Proton installer: {error}"))?;
    Ok(())
}

#[tauri::command]
fn install_proton_release(
    family: String,
    tag: String,
    name: String,
) -> Result<serde_json::Value, String> {
    require_auth()?;
    if proton_sources::read_states().iter().any(|state| {
        state.family == family
            && state.tag == tag
            && state.name == name
            && matches!(state.status.as_str(), "starting" | "downloading" | "extracting" | "registering")
    }) {
        return Ok(serde_json::json!({ "started": false }));
    }
    spawn_proton_install(&family, &tag, &name, false)?;
    Ok(serde_json::json!({ "started": true }))
}

#[tauri::command]
fn resume_proton_install(
    family: String,
    tag: String,
    name: String,
) -> Result<serde_json::Value, String> {
    require_auth()?;
    spawn_proton_install(&family, &tag, &name, true)?;
    Ok(serde_json::json!({ "started": true }))
}

#[tauri::command]
fn pause_proton_install(family: String, tag: String, name: String) -> Result<(), String> {
    require_auth()?;
    proton_sources::pause(&family, &tag, &name)
}

#[tauri::command]
fn cancel_proton_install(family: String, tag: String, name: String) -> Result<(), String> {
    require_auth()?;
    proton_sources::cancel(&family, &tag, &name)
}


#[tauri::command]
fn proton_install_states() -> Vec<proton_sources::InstallState> {
    proton_sources::read_states()
}

#[tauri::command]
fn uninstall_proton_release(path: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    proton_sources::uninstall(&path)?;
    Ok(serde_json::json!({ "uninstalled": true }))
}

#[tauri::command]
fn set_default_proton_runner(path: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let runner = std::path::Path::new(&path);
    if !runner.exists() {
        return Err(format!("runner does not exist: {path}"));
    }
    let mut library = Library::load().map_err(|error| error.to_string())?;
    library.settings_mut().default_proton = path;
    library.save().map_err(|error| error.to_string())?;
    Ok(proton_runners_json())
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let target = std::path::Path::new(&path);
    if !target.is_dir() {
        return Err(format!("folder does not exist: {path}"));
    }
    #[cfg(target_os = "linux")]
    let mut command = hidden_command("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = hidden_command("explorer");
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    return Err("opening folders is not supported on this platform".into());
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        command
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("could not open {}: {error}", target.display()))?;
        Ok(())
    }
}


#[tauri::command]
async fn app_details(appid: u32) -> Result<serde_json::Value, String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<u32, serde_json::Value>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(value) = cache.lock().ok().and_then(|cache| cache.get(&appid).cloned()) {
        return Ok(value);
    }
    let url = format!("https://store.steampowered.com/api/appdetails?appids={appid}&l=english");
    let response = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("Steam store returned HTTP {}", response.status()));
    }
    let payload: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let data = payload
        .get(appid.to_string())
        .and_then(|entry| entry.get("data"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let release_date = data
        .get("release_date")
        .and_then(|value| value.get("date"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let genres = data
        .get("genres")
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|genre| genre.get("description").and_then(|value| value.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let description = data
        .get("short_description")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let name = data
        .get("name")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let join_names = |key: &str| {
        data.get(key)
            .and_then(|value| value.as_array())
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let value = serde_json::json!({
        "name": name,
        "release_date": release_date,
        "genres": genres,
        "description": description,
        "developers": join_names("developers"),
        "publishers": join_names("publishers"),
    });
    if let Ok(mut cache) = cache.lock() {
        cache.insert(appid, value.clone());
    }
    Ok(value)
}


#[tauri::command]
async fn managed_artwork(game_id: String) -> Result<serde_json::Value, String> {
    let paths = artwork::ensure(&game_id).await?;
    Ok(serde_json::json!({
        "cover": paths.cover.map(|path| path.display().to_string()),
        "hero": paths.hero.map(|path| path.display().to_string()),
    }))
}



fn store_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .build()
            .expect("store HTTP client")
    })
}

fn catalog_cache_path(key: &str) -> std::path::PathBuf {
    steamtron_core::paths::layout().cache_dir().join("catalog").join(key)
}

fn catalog_cache_key(params: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    params.hash(&mut hasher);
    format!("{:016x}.json", hasher.finish())
}

fn read_catalog_cache(path: std::path::PathBuf) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_catalog_cache(path: std::path::PathBuf, value: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(value) {
        let _ = std::fs::write(path, text);
    }
}

#[tauri::command]
async fn igdb_store_status() -> Result<serde_json::Value, String> {
    igdb::status().await
}

#[tauri::command]
fn open_igdb_connect(url: String) -> Result<(), String> {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("The IGDB connection URL is invalid.".into());
    }
    webbrowser::open(url)
        .map(|_| ())
        .map_err(|error| format!("Could not open the browser: {error}"))
}

#[tauri::command]
async fn store_genres() -> Result<serde_json::Value, String> {
    let value = igdb::genres().await?;
    write_catalog_cache(catalog_cache_path("genres.json"), &value);
    Ok(value)
}

#[tauri::command]
fn store_cached_genres() -> Option<serde_json::Value> {
    read_catalog_cache(catalog_cache_path("genres.json"))
}

#[tauri::command]
async fn store_catalog(
    query: String,
    genre: Option<String>,
    sort: Option<String>,
    page: u32,
) -> Result<serde_json::Value, String> {
    let page = page.max(1);
    let genre = genre.unwrap_or_default();
    let sort = sort.unwrap_or_default();
    // Must match store_cached_catalog exactly. v2 encodes the 36-item page
    // contract so 24-item entries from the old store are never reused.
    let key = catalog_cache_key(&format!("v2|36|{query}|{genre}|{sort}|{page}"));
    let value = igdb::catalog(
        &query,
        Some(&genre).filter(|value| !value.is_empty()).map(String::as_str),
        Some(&sort).filter(|value| !value.is_empty()).map(String::as_str),
        page,
    )
    .await?;
    write_catalog_cache(catalog_cache_path(&key), &value);
    Ok(value)
}

#[tauri::command]
fn store_cached_catalog(
    query: String,
    genre: Option<String>,
    sort: Option<String>,
    page: u32,
) -> Option<serde_json::Value> {
    let key = catalog_cache_key(&format!(
        "v2|36|{query}|{}|{}|{}",
        genre.unwrap_or_default(),
        sort.unwrap_or_default(),
        page.max(1)
    ));
    read_catalog_cache(catalog_cache_path(&key))
}

#[tauri::command]
async fn managed_dlc_sizes(game_id: String, app_ids: Vec<u32>) -> Result<serde_json::Value, String> {
    require_auth()?;
    let sizes = tauri::async_runtime::spawn_blocking(move || dlc::dlc_sizes(&game_id, &app_ids))
        .await
        .map_err(|error| format!("DLC size task failed: {error}"))?;
    serde_json::to_value(sizes).map_err(|error| error.to_string())
}

#[tauri::command]
fn managed_dlc_state(game_id: String) -> Result<serde_json::Value, String> {
    let library = steamtron_core::library::Library::load().map_err(|error| error.to_string())?;
    let game = library.game(&game_id).ok_or_else(|| format!("unknown game {game_id}"))?;
    let state = dlc::load_state(&game.installation.root);
    Ok(serde_json::json!({
        "selected": state.selected,
        "installed": state.installed.keys().collect::<Vec<_>>(),
    }))
}

#[tauri::command]
fn set_managed_dlc(game_id: String, app_id: u32, enabled: bool) -> Result<serde_json::Value, String> {
    require_auth()?;
    if !enabled {
        let library = steamtron_core::library::Library::load().map_err(|error| error.to_string())?;
        let game = library.game(&game_id).ok_or_else(|| format!("unknown game {game_id}"))?;
        if !game_process_pids(game).is_empty() {
            return Err("Stop the game before removing DLC.".into());
        }
    }
    let state = dlc::set_enabled(&game_id, app_id, enabled)?;
    serde_json::to_value(state).map_err(|error| error.to_string())
}

#[tauri::command]
async fn start_managed_dlc_download(app: tauri::AppHandle, game_id: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    {
        let library = steamtron_core::library::Library::load().map_err(|error| error.to_string())?;
        let game = library.game(&game_id).ok_or_else(|| format!("unknown game {game_id}"))?;
        if !game_process_pids(game).is_empty() {
            return Err("Stop the game before downloading DLC.".into());
        }
    }
    let state = tauri::async_runtime::spawn_blocking(move || dlc::start(app, game_id))
        .await
        .map_err(|error| format!("DLC download task failed: {error}"))??;
    serde_json::to_value(state).map_err(|error| error.to_string())
}

async fn fetch_store_dlc(app_id: u32) -> Result<Vec<(u32, String, String)>, String> {
    let response = store_client()
        .get("https://store.steampowered.com/api/appdetails")
        .query(&[("appids", app_id.to_string()), ("l", "english".into()), ("cc", "US".into())])
        .header("Accept", "application/json")
        .header("User-Agent", "steamtron-desktop")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let payload: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let data = payload
        .get(app_id.to_string())
        .and_then(|entry| entry.get("data"));
    let ids: Vec<u32> = data
        .and_then(|data| data.get("dlc"))
        .and_then(|dlc| dlc.as_array())
        .map(|items| items.iter().filter_map(|id| id.as_u64().map(|id| id as u32)).collect())
        .unwrap_or_default();
    let mut entries = Vec::new();
    for id in ids {
        let detail = match store_client()
            .get("https://store.steampowered.com/api/appdetails")
            .query(&[("appids", id.to_string()), ("l", "english".into()), ("cc", "US".into())])
            .header("Accept", "application/json")
            .header("User-Agent", "steamtron-desktop")
            .send()
            .await
        {
            Ok(response) => response.json::<serde_json::Value>().await.ok(),
            Err(_) => None,
        };
        let entry = detail.as_ref().and_then(|value| value.get(id.to_string())).and_then(|entry| entry.get("data"));
        let name = entry.and_then(|data| data.get("name")).and_then(|value| value.as_str()).unwrap_or("");
        let released = entry.and_then(|data| data.get("release_date")).and_then(|value| value.get("date")).and_then(|value| value.as_str()).unwrap_or("");
        entries.push((id, name.to_owned(), released.to_owned()));
    }
    Ok(entries)
}

fn write_store_dlc_cache(app_id: u32, entries: &[(u32, String, String)]) {
    let cache_path = steamtron_core::paths::layout().cache_dir().join("dlc-catalog.json");
    let mut cache: serde_json::Value = std::fs::read(&cache_path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0);
    cache[app_id.to_string()] = serde_json::json!({
        "fetched_at": now,
        "entries": entries.iter().map(|(id, name, released)| serde_json::json!({
            "app_id": id, "name": name, "released": released
        })).collect::<Vec<_>>(),
    });
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&cache_path, serde_json::to_vec_pretty(&cache).unwrap_or_default());
}

fn spawn_dlc_refresh(app: tauri::AppHandle, app_id: u32, game_id: String) {
    use std::time::{Duration, Instant};

    static LAST_REFRESH: OnceLock<Mutex<HashMap<u32, Instant>>> = OnceLock::new();
    let now = Instant::now();
    {
        let mut refreshes = LAST_REFRESH.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
        if refreshes.get(&app_id).is_some_and(|last| now.duration_since(*last) < Duration::from_secs(300)) {
            return;
        }
        refreshes.insert(app_id, now);
    }
    tauri::async_runtime::spawn(async move {
        if let Ok(entries) = fetch_store_dlc(app_id).await {
            write_store_dlc_cache(app_id, &entries);
            let _ = app.emit(
                "dlc-catalogue-updated",
                serde_json::json!({"gameId": game_id, "appId": app_id}),
            );
        }
    });
}

#[tauri::command]
async fn managed_dlc(app: tauri::AppHandle, game_id: String) -> Result<Vec<serde_json::Value>, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let Some(app_id) = game.metadata_app_id else {
        return Ok(Vec::new());
    };
    let lua = steamtron_core::library::managed_lua_path(game)
        .filter(|path| path.is_file())
        .or_else(|| {
            steam::steam_root()
                .ok()
                .map(|root| root.join("config/stplug-in").join(format!("{app_id}.lua")))
                .filter(|path| path.is_file())
        })
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| app_id.to_string().parse::<u32>().ok().and_then(|id| steamtron_library::persistent_bundle(&id.to_string())).map(|bundle| bundle.lua))
        .unwrap_or_default();
    let dlc_state = dlc::load_state(&game.installation.root);
    let mut sidecar = steamtron_library::cache::load_for_game(game);
    let cache_path = steamtron_core::paths::layout().cache_dir().join("dlc-catalog.json");
    let cache: serde_json::Value = std::fs::read(&cache_path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0);
    let cache_entry = cache.get(app_id.to_string()).cloned().or_else(|| sidecar.dlc.clone());
    let cached_at = cache_entry.as_ref().and_then(|entry| entry.get("fetched_at")).and_then(|value| value.as_u64()).unwrap_or(now);
    let entries: Vec<(u32, String, String)> = if let Some(entry) = cache_entry.as_ref() {
        spawn_dlc_refresh(app, app_id, game_id.clone());
        entry.get("entries").and_then(|value| value.as_array()).map(|items| {
            items.iter().filter_map(|item| {
                Some((
                    item.get("app_id")?.as_u64()? as u32,
                    item.get("name")?.as_str()?.to_owned(),
                    item.get("released").and_then(|value| value.as_str()).unwrap_or("").to_owned(),
                ))
            }).collect()
        }).unwrap_or_default()
    } else {
        let fetched_entries = fetch_store_dlc(app_id).await?;
        write_store_dlc_cache(app_id, &fetched_entries);
        fetched_entries
    };
    let local_dlc = dlc::local_pics_dlc(app_id);
    let entries: Vec<(u32, String, String)> = if local_dlc.sizes.is_empty() {
        entries
    } else {
        let stored: std::collections::BTreeMap<u32, (String, String)> = entries
            .into_iter()
            .map(|(id, name, released)| (id, (name, released)))
            .collect();
        local_dlc
            .sizes
            .keys()
            .map(|id| {
                let (name, released) = stored.get(id).cloned().unwrap_or_else(|| {
                    (
                        local_dlc
                            .names
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| format!("DLC {id}")),
                        String::new(),
                    )
                });
                (*id, name, released)
            })
            .collect()
    };
    let previous_sizes: std::collections::BTreeMap<u32, u64> = sidecar.dlc.as_ref()
        .and_then(|value| value.get("entries"))
        .and_then(|value| value.as_array())
        .map(|items| items.iter().filter_map(|item| Some((item.get("app_id")?.as_u64()? as u32, item.get("size")?.as_u64()?))).collect())
        .unwrap_or_default();
    sidecar.dlc = Some(serde_json::json!({
        "fetched_at": cached_at,
        "entries": entries.iter().map(|(id, name, released)| {
            let mut entry = serde_json::json!({"app_id": id, "name": name, "released": released});
            if let Some(size) = previous_sizes.get(id) { entry["size"] = serde_json::json!(size); }
            entry
        }).collect::<Vec<_>>(),
    }));
    let _ = steamtron_library::cache::save_for_game(game, &sidecar);
    let mut result = Vec::new();
    for (id, name, released) in entries {
        let marked = lua.contains(&format!("AppID: {id}"))
            || lua.lines().any(|line| line.trim_start().starts_with(&format!("addappid({id}")));
        result.push(serde_json::json!({
            "app_id": id,
            "name": if name.is_empty() { format!("DLC {id}") } else { name },
            "released": released,
            "available": marked,
            "selected": dlc_state.selected.contains(&id),
            "installed": dlc_state.installed.contains_key(&id),
        }));
    }
    Ok(result)
}

#[tauri::command]
async fn store_game(id: u64) -> Result<serde_json::Value, String> {
    igdb::detail(id).await
}


fn main_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    use tauri::Manager;
    app.get_webview_window("main")
        .ok_or_else(|| "main window not found".to_string())
}

#[tauri::command]
fn fullscreen_state(app: tauri::AppHandle) -> Result<bool, String> {
    main_window(&app)?
        .is_fullscreen()
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn toggle_fullscreen(app: tauri::AppHandle) -> Result<bool, String> {
    let window = main_window(&app)?;
    let current = window.is_fullscreen().map_err(|error| error.to_string())?;
    window
        .set_fullscreen(!current)
        .map_err(|error| error.to_string())?;
    Ok(!current)
}


#[tauri::command]
fn set_ui_scale(app: tauri::AppHandle, scale: f64) -> Result<(), String> {
    let scale = scale.clamp(0.5, 2.0);
    main_window(&app)?
        .set_zoom(scale)
        .map_err(|error| error.to_string())
}

fn spawn_system(command: &str, args: &[&str]) -> Result<(), String> {
    hidden_command(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not run {command}: {error}"))
}

#[tauri::command]
fn reboot_system() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return spawn_system("systemctl", &["reboot"]);
    #[cfg(target_os = "windows")]
    return spawn_system("shutdown", &["/r", "/t", "0"]);
    #[allow(unreachable_code)]
    Err("reboot is not supported on this platform".into())
}

#[tauri::command]
fn shutdown_system() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return spawn_system("systemctl", &["poweroff"]);
    #[cfg(target_os = "windows")]
    return spawn_system("shutdown", &["/s", "/t", "0"]);
    #[allow(unreachable_code)]
    Err("shutdown is not supported on this platform".into())
}


fn directory_size(root: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn copy_tree(source: &std::path::Path, destination: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    for entry in std::fs::read_dir(source).map_err(|error| error.to_string())?.flatten() {
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            std::fs::copy(&path, &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn emit_operation(app: &tauri::AppHandle, operation: &str, game_id: &str, stage: &str, status: &str, message: &str) {
    let _ = app.emit("operation-progress", serde_json::json!({
        "operation": operation,
        "gameId": game_id,
        "stage": stage,
        "status": status,
        "message": message,
    }));
}

fn emit_operation_at(app: &tauri::AppHandle, operation: &str, game_id: &str, stage: &str, status: &str, message: &str, percent: f64) {
    let _ = app.emit("operation-progress", serde_json::json!({
        "operation": operation,
        "gameId": game_id,
        "stage": stage,
        "status": status,
        "message": message,
        "percent": percent.clamp(0.0, 100.0),
    }));
}

#[derive(Clone)]
struct OperationControl {
    cancelled: Arc<AtomicBool>,
    pid: Arc<Mutex<Option<u32>>>,
}

fn operation_controls() -> &'static Mutex<HashMap<String, OperationControl>> {
    static CONTROLS: OnceLock<Mutex<HashMap<String, OperationControl>>> = OnceLock::new();
    CONTROLS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn operation_key(operation: &str, game_id: &str) -> String {
    format!("{operation}:{game_id}")
}

fn register_operation(operation: &str, game_id: &str) -> OperationControl {
    let control = OperationControl {
        cancelled: Arc::new(AtomicBool::new(false)),
        pid: Arc::new(Mutex::new(None)),
    };
    if let Ok(mut controls) = operation_controls().lock() {
        controls.insert(operation_key(operation, game_id), control.clone());
    }
    control
}

fn unregister_operation(operation: &str, game_id: &str) {
    if let Ok(mut controls) = operation_controls().lock() {
        controls.remove(&operation_key(operation, game_id));
    }
}

fn operation_check(control: &OperationControl) -> Result<(), String> {
    if control.cancelled.load(Ordering::SeqCst) {
        Err("Operation cancelled".into())
    } else {
        Ok(())
    }
}

#[tauri::command]
fn cancel_operation(app: tauri::AppHandle, operation: String, game_id: String) -> Result<(), String> {
    let control = operation_controls()
        .lock()
        .map_err(|_| "operation state lock failed".to_string())?
        .get(&operation_key(&operation, &game_id))
        .cloned()
        .ok_or_else(|| "this operation is not running".to_string())?;
    control.cancelled.store(true, Ordering::SeqCst);
    if let Some(pid) = *control.pid.lock().map_err(|_| "operation PID lock failed".to_string())? {
        #[cfg(unix)]
        {
            let _ = hidden_command("kill").args(["-CONT", &format!("-{pid}")]).status();
            let _ = hidden_command("kill").args(["-TERM", &format!("-{pid}")]).status();
        }
    }
    emit_operation(&app, &operation, &game_id, "cancelled", "cancelled", "Cancelled");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_operation_stats(
    app: &tauri::AppHandle,
    operation: &str,
    game_id: &str,
    stage: &str,
    message: &str,
    percent: f64,
    completed: u64,
    total: u64,
    started: std::time::Instant,
) {
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let speed = completed as f64 / elapsed;
    let _ = app.emit("operation-progress", serde_json::json!({
        "operation": operation,
        "gameId": game_id,
        "stage": stage,
        "status": "running",
        "message": message,
        "percent": percent.clamp(0.0, 100.0),
        "completed": completed,
        "total": total,
        "speed": speed,
        "elapsed": elapsed,
    }));
}

fn collect_backup_entries(
    root: &Path,
    directory: &Path,
    directories: &mut Vec<PathBuf>,
    files: &mut Vec<(PathBuf, u64)>,
    total: &mut u64,
) -> Result<(), String> {
    let entries = std::fs::read_dir(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let relative = path.strip_prefix(root).map_err(|_| "backup path escaped the game folder".to_string())?.to_path_buf();
        if metadata.is_dir() {
            directories.push(relative);
            collect_backup_entries(root, &path, directories, files, total)?;
        } else if metadata.is_file() {
            *total = total.saturating_add(metadata.len());
            files.push((relative, metadata.len()));
        }
    }
    Ok(())
}

struct HashingWriter<W: std::io::Write> {
    inner: W,
    hasher: sha2::Sha256,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let count = self.inner.write(buf)?;
        use sha2::Digest;
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct ProgressReader<'a> {
    inner: std::fs::File,
    on_read: &'a mut dyn FnMut(u64),
    cancelled: &'a std::sync::atomic::AtomicBool,
}

impl std::io::Read for ProgressReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Operation cancelled"));
        }
        let count = std::io::Read::read(&mut self.inner, buffer)?;
        if count > 0 {
            (self.on_read)(count as u64);
        }
        Ok(count)
    }
}

#[cfg(unix)]
fn available_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(not(unix))]
fn available_space(_path: &Path) -> Option<u64> {
    None
}

fn backup_size(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = value as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn check_backup_space(directory: &Path, required: u64) -> Result<(), String> {
    let Some(available) = available_space(directory) else { return Ok(()) };
    if required <= available {
        return Ok(());
    }
    Err(format!(
        "Not enough free space in {}: this backup needs about {}, but only {} is available. The existing backup was not changed. Free space or choose another destination.",
        directory.display(),
        backup_size(required),
        backup_size(available)
    ))
}

fn replace_backup_directory(package: &Path, final_path: &Path) -> Result<(), String> {
    let name = final_path.file_name().and_then(|value| value.to_str()).unwrap_or("backup");
    let previous = final_path.with_file_name(format!(".{name}.previous-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&previous);
    let had_existing = final_path.exists();
    if had_existing {
        std::fs::rename(final_path, &previous).map_err(|error| error.to_string())?;
    }
    match std::fs::rename(package, final_path) {
        Ok(()) => {
            if had_existing {
                let _ = std::fs::remove_dir_all(&previous);
            }
            Ok(())
        }
        Err(error) => {
            if had_existing {
                let _ = std::fs::rename(&previous, final_path);
            }
            Err(error.to_string())
        }
    }
}

fn backup_safe_folder(title: &str) -> String {
    let mut value: String = title
        .chars()
        .map(|character| if matches!(character, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0') { '_' } else { character })
        .collect();
    value = value.trim().trim_matches('.').to_owned();
    if value.is_empty() { "Game".into() } else { value.chars().take(120).collect() }
}

/// Fixes archives inside a game backup use the same name as the standalone
/// "Export fixes TAR" action (`<game>.tar`), so both paths write the same
/// component contract.
fn fixes_archive_name(title: &str) -> String {
    steamtron_core::fixes::export_name(title)
}

fn backup_component_name(manifest: &serde_json::Value, key: &str, fallback: &str) -> String {
    manifest
        .get("components")
        .and_then(|value| value.get(key))
        .and_then(|value| value.get("name"))
        .and_then(|value| value.as_str())
        .and_then(|value| std::path::Path::new(value).file_name().and_then(|name| name.to_str()))
        .unwrap_or(fallback)
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
fn archive_component(
    source: &Path,
    component_path: &Path,
    top_prefix: &str,
    directories: &[PathBuf],
    files: &[(PathBuf, u64)],
    total_bytes: u64,
    written: &mut u64,
    overall_total: u64,
    emit: &mut dyn FnMut(f64, u64, u64, &str),
    control: &OperationControl,
) -> Result<(String, u64), String> {
    use sha2::Digest;
    let file = std::fs::File::create(component_path).map_err(|error| error.to_string())?;
    let writer = HashingWriter { inner: file, hasher: sha2::Sha256::new() };
    let mut archive = tar::Builder::new(writer);
    let root_header = {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_cksum();
        header
    };
    archive.append_data(&mut root_header.clone(), top_prefix, std::io::empty()).map_err(|error| error.to_string())?;
    for relative in directories {
        operation_check(control)?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_cksum();
        let path = format!("{top_prefix}/{}", relative.to_string_lossy().replace('\\', "/"));
        archive.append_data(&mut header, path, std::io::empty()).map_err(|error| error.to_string())?;
    }
    let mut last_emit = std::time::Instant::now() - std::time::Duration::from_millis(200);
    for (relative, size) in files {
        operation_check(control)?;
        let path = source.join(relative);
        let input = std::fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let archive_path = format!("{top_prefix}/{}", relative.to_string_lossy().replace('\\', "/"));
        let activity = format!("Archiving {}", relative.to_string_lossy().replace('\\', "/"));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(*size);
        header.set_mode(0o644);
        header.set_cksum();
        let mut progress = |count: u64| {
            *written = written.saturating_add(count);
            if last_emit.elapsed() >= std::time::Duration::from_millis(200) {
                let percent = if overall_total > 0 { *written as f64 / overall_total as f64 * 100.0 } else { 100.0 };
                emit(percent, *written, overall_total, &activity);
                last_emit = std::time::Instant::now();
            }
        };
        let mut reader = ProgressReader { inner: input, on_read: &mut progress, cancelled: &control.cancelled };
        archive.append_data(&mut header, archive_path, &mut reader)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    if overall_total > 0 {
        let percent = *written as f64 / overall_total as f64 * 100.0;
        emit(percent, *written, overall_total, "Archive complete");
    }
    let writer = archive.into_inner().map_err(|error| error.to_string())?;
    writer.inner.sync_data().map_err(|error| error.to_string())?;
    let digest = writer.hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    Ok((digest, total_bytes))
}

fn collect_component(root: &Path) -> Result<(Vec<PathBuf>, Vec<(PathBuf, u64)>, u64), String> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut total = 0u64;
    collect_backup_entries(root, root, &mut directories, &mut files, &mut total)?;
    Ok((directories, files, total))
}

fn backup_manifest_entries(
    app_id: Option<u32>,
    game_id: &str,
    lua: Option<&Path>,
    persistent: Option<&steamtron_library::Bundle>,
    root: &Path,
    manifest_source: &Path,
) -> Vec<(String, Vec<u8>)> {
    let lua_text = lua
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| persistent.map(|bundle| bundle.lua.clone()));
    let Some(lua_text) = lua_text else { return Vec::new() };
    let app = app_id.map(|id| id.to_string()).unwrap_or_else(|| game_id.to_owned());
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(format!("{app}.lua"), lua_text.as_bytes().to_vec());
    if let Some(id) = app_id {
        entries.insert(format!("{id}.smd.lua"), download::smd_lua_text(&lua_text, id).into_bytes());
    }
    let (depots, _) = parse_lua_metadata(&lua_text);
    for (depot, manifest) in depots {
        let name = format!("{depot}_{manifest}.manifest");
        let data = [root.join(&name), manifest_source.join(&name)]
            .into_iter()
            .find_map(|path| std::fs::read(path).ok())
            .or_else(|| persistent.and_then(|bundle| bundle.manifests.get(&name).cloned()));
        if let Some(data) = data {
            entries.insert(name, data);
        }
    }
    entries.into_iter().collect()
}

#[tauri::command]
async fn backup_managed_game(app: tauri::AppHandle, game_id: String, destination: Option<String>, replace: bool) -> Result<Option<serde_json::Value>, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library.game(&game_id).cloned().ok_or_else(|| "unknown game".to_string())?;
    if !game.installation.root.is_dir() {
        return Err("The installation folder does not exist.".into());
    }
    let parent = if let Some(destination) = destination {
        let parent = std::path::PathBuf::from(destination);
        if !parent.is_dir() {
            return Err("The selected backup destination is no longer available.".into());
        }
        parent
    } else {
        let Some(parent) = rfd::FileDialog::new()
            .set_title("Choose a backup destination folder")
            .pick_folder()
        else {
            return Ok(None);
        };
        parent
    };
    if parent.starts_with(&game.installation.root) {
        return Err("Choose a backup location outside the game folder.".into());
    }
    let folder = game.installation.root.file_name().and_then(|name| name.to_str()).unwrap_or("Game").to_owned();
    let final_path = parent.join(backup_safe_folder(&game.title));
    if final_path.exists() && !replace {
        return Ok(Some(serde_json::json!({
            "exists": true,
            "parent": parent.display().to_string(),
            "target": final_path.display().to_string(),
        })));
    }
    let staging = parent.join(format!(".steamtron-backup-{}", std::process::id()));
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let package = staging.join(backup_safe_folder(&game.title));
    std::fs::create_dir_all(&package).map_err(|error| error.to_string())?;

    let root = game.installation.root.clone();
    let fixes = managed_fixes_dir(&game);
    let lua = steamtron_core::library::managed_lua_path(&game);
    let app_id = game.metadata_app_id;
    let persistent = app_id.and_then(|id| steamtron_library::persistent_bundle(&id.to_string()));
    let title = game.title.clone();
    let fixes_name = fixes_archive_name(&game.title);
    let game_id_emit = game_id.clone();
    let emit_app = app.clone();
    let control = register_operation("backup", &game_id);
    let staging_cleanup = staging.clone();
    emit_operation_at(&app, "backup", &game_id, "prepare", "running", "Collecting game files…", 0.0);

    let result = tauri::async_runtime::spawn_blocking(move || -> Result<std::path::PathBuf, String> {
        let (content_dirs, content_files, content_total) = collect_component(&root)?;
        let (fixes_dirs, fixes_files, fixes_total) = if let Some(fixes) = fixes.as_ref().filter(|path| path.is_dir()) {
            collect_component(fixes)?
        } else {
            (Vec::new(), Vec::new(), 0)
        };
        let manifest_source = app_id
            .map(|id| steamtron_core::paths::layout().manifests_for(&id.to_string()))
            .unwrap_or_else(|| steamtron_core::paths::layout().manifests());
        let entries = backup_manifest_entries(
            app_id,
            &game.id,
            lua.as_deref(),
            persistent.as_ref(),
            &root,
            &manifest_source,
        );
        let cache = package.join(".manifest-cache");
        let mut manifest_files = Vec::new();
        if !entries.is_empty() {
            std::fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
        }
        for (name, data) in entries {
            let path = cache.join(name);
            std::fs::write(&path, &data).map_err(|error| error.to_string())?;
            manifest_files.push((path, data.len() as u64));
        }
        let manifests_total: u64 = manifest_files.iter().map(|(_, size)| *size).sum();
        let overall_total = content_total + fixes_total + manifests_total;
        let archive_overhead = ((content_files.len() + fixes_files.len() + manifest_files.len()) as u64)
            .saturating_mul(1024)
            .saturating_add(32 * 1024 * 1024);
        let required_space = overall_total.saturating_add(archive_overhead);
        let destination = final_path.parent().unwrap_or_else(|| Path::new("."));
        check_backup_space(destination, required_space)?;
        let mut written = 0u64;
        let started = std::time::Instant::now();

        let mut content_emit = |percent, completed, total, message: &str| emit_operation_stats(&emit_app, "backup", &game_id_emit, "content", message, percent, completed, total, started);
        let (content_sha, _) = archive_component(
            &root,
            &package.join("content.tar"),
            &format!("common/{folder}"),
            &content_dirs,
            &content_files,
            content_total,
            &mut written,
            overall_total,
            &mut content_emit,
            &control,
        )?;
        operation_check(&control)?;
        let (fixes_sha, _) = if fixes_total > 0 {
            let mut fixes_emit = |percent, completed, total, message: &str| emit_operation_stats(&emit_app, "backup", &game_id_emit, "fixes", message, percent, completed, total, started);
            archive_component(
                fixes.as_ref().expect("fixes checked above"),
                &package.join(&fixes_name),
                &format!("fixes/{folder}"),
                &fixes_dirs,
                &fixes_files,
                fixes_total,
                &mut written,
                overall_total,
                &mut fixes_emit,
                &control,
            )?
        } else {
            ("".into(), 0)
        };
        operation_check(&control)?;
        let manifest_tar = package.join("manifest-bundle.tar");
        let manifest_sha = if !manifest_files.is_empty() {
            use sha2::Digest;
            let file = std::fs::File::create(&manifest_tar).map_err(|error| error.to_string())?;
            let writer = HashingWriter { inner: file, hasher: sha2::Sha256::new() };
            let mut archive = tar::Builder::new(writer);
            let top = format!("manifests/{folder}");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            archive.append_data(&mut header, &top, std::io::empty()).map_err(|error| error.to_string())?;
            let mut last_emit = std::time::Instant::now();
            for (source, size) in &manifest_files {
                operation_check(&control)?;
                let name = source.file_name().and_then(|name| name.to_str()).unwrap_or("manifest");
                let mut input = std::fs::File::open(source).map_err(|error| error.to_string())?;
                archive.append_file(format!("{top}/{name}"), &mut input).map_err(|error| error.to_string())?;
                written = written.saturating_add(*size);
                if last_emit.elapsed() >= std::time::Duration::from_millis(200) {
                    let percent = if overall_total > 0 { written as f64 / overall_total as f64 * 100.0 } else { 100.0 };
                    emit_operation_stats(&emit_app, "backup", &game_id_emit, "manifests", &format!("Archiving {name}"), percent, written, overall_total, started);
                    last_emit = std::time::Instant::now();
                }
            }
            let writer = archive.into_inner().map_err(|error| error.to_string())?;
            writer.inner.sync_data().map_err(|error| error.to_string())?;
            writer.hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()
        } else {
            String::new()
        };
        operation_check(&control)?;
        let mut components = serde_json::Map::new();
        components.insert("content".into(), serde_json::json!({"name":"content.tar","sha256":content_sha}));
        if !fixes_sha.is_empty() {
            components.insert("fixes".into(), serde_json::json!({"name": fixes_name, "sha256":fixes_sha}));
        }
        if !manifest_sha.is_empty() {
            components.insert("manifest_bundle".into(), serde_json::json!({"name":"manifest-bundle.tar","sha256":manifest_sha}));
        }
        // Start from the game's config file so every setting (targets, Proton,
        // prefix mode, environment, arguments, prelaunch, fixes) is captured,
        // then add the backup-only fields.
        let mut metadata = game.appmanifest();
        if let Some(object) = metadata.as_object_mut() {
            object.insert("backup_format".into(), serde_json::json!(2));
            object.insert("title".into(), serde_json::json!(title));
            object.insert("steam_app_id".into(), serde_json::json!(app_id));
            object.insert("content_archive".into(), serde_json::json!({"name":"content.tar","sha256":content_sha}));
            object.insert("components".into(), serde_json::json!(components));
            if fixes_sha.is_empty() {
                object.insert("fixes_directory".into(), serde_json::json!(""));
            }
        }
        let _ = std::fs::remove_dir_all(package.join(".manifest-cache"));
        emit_operation_at(&emit_app, "backup", &game_id_emit, "metadata", "running", "Writing appmanifest…", 100.0);
        let manifest_name = format!("appmanifest_{}.json", game.metadata_app_id.map(|value| value.to_string()).unwrap_or_else(|| game.id.clone()));
        std::fs::write(package.join(manifest_name), serde_json::to_vec_pretty(&metadata).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        let sidecar = game.installation.manifest.with_extension("cache.json");
        if sidecar.is_file() {
            if let Some(name) = sidecar.file_name() {
                let _ = std::fs::copy(&sidecar, package.join(name));
            }
        }
        emit_operation_at(&emit_app, "backup", &game_id_emit, "finalize", "running", "Finalizing backup…", 100.0);
        replace_backup_directory(&package, &final_path)?;
        let _ = std::fs::remove_dir(&staging);
        Ok(final_path)
    })
    .await;
    unregister_operation("backup", &game_id);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging_cleanup);
    }
    let final_path = result
        .map_err(|error| format!("backup task failed: {error}"))??;
    emit_operation_at(&app, "backup", &game_id, "done", "done", "Backup complete", 100.0);
    Ok(Some(serde_json::json!({ "path": final_path.display().to_string() })))
}

#[derive(serde::Deserialize)]
struct BackupMetadata {
    #[serde(default)]
    title: String,
    #[serde(default)]
    appid: Option<u32>,
    #[serde(default)]
    game_id: String,
}

struct HashingReader {
    inner: std::fs::File,
    hasher: sha2::Sha256,
}

impl std::io::Read for HashingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let count = std::io::Read::read(&mut self.inner, buf)?;
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
}

impl HashingReader {
    fn finish(mut self) -> Result<String, String> {
        use sha2::Digest;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = std::io::Read::read(&mut self.inner, &mut buffer).map_err(|error| error.to_string())?;
            if count == 0 { break; }
            self.hasher.update(&buffer[..count]);
        }
        Ok(self.hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

/// Where a backup component's entries are restored.
#[derive(Clone, Copy)]
enum TarComponentLayout<'a> {
    /// Keep the archive's own paths below the component root.
    Archive,
    /// Replace the archive's outer folder with the installed folder.
    ///
    /// Older backups (and the metadata repair path) wrote the game title as the
    /// outer folder, which can contain characters Windows cannot create. The
    /// installed folder comes from the backup's `content_directory`.
    Bundle(&'a str),
}

/// Why this platform cannot create `name` as a file or folder name.
fn component_name_problem(name: &std::ffi::OsStr) -> Option<&'static str> {
    let Some(text) = name.to_str() else {
        return Some("a name that is not valid Unicode");
    };
    if text.is_empty() {
        return Some("an empty name");
    }
    if text.contains('\0') {
        return Some("a NUL character");
    }
    #[cfg(windows)]
    {
        if text.chars().any(|character| {
            character.is_control()
                || matches!(character, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        }) {
            return Some("a character that Windows cannot use, such as ':'");
        }
        if text.ends_with(' ') || text.ends_with('.') {
            return Some("a trailing space or dot");
        }
        let stem = text.split('.').next().unwrap_or(text).to_ascii_uppercase();
        if matches!(
            stem.as_str(),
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
        ) {
            return Some("a reserved Windows device name");
        }
    }
    None
}

/// Split a TAR entry path into plain names, rejecting roots and `..`.
fn tar_entry_parts(path: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_os_string()),
            std::path::Component::CurDir => {}
            _ => return Err("This backup contains an unsafe path.".into()),
        }
    }
    Ok(parts)
}

/// Restore-relative names for one TAR entry, or `None` for the component root.
fn restore_entry_names(
    allowed_prefix: &str,
    layout: TarComponentLayout<'_>,
    entry_path: &Path,
    is_dir: bool,
) -> Result<Option<Vec<std::ffi::OsString>>, String> {
    let root = allowed_prefix.trim_end_matches('/');
    let parts = tar_entry_parts(entry_path)?;
    if parts.first().and_then(|part| part.to_str()) != Some(root) {
        return Err("This backup contains an unsafe path.".into());
    }
    let relative: Vec<std::ffi::OsString> = parts.into_iter().skip(1).collect();
    let mut names = vec![std::ffi::OsString::from(root)];
    match layout {
        TarComponentLayout::Archive => names.extend(relative),
        TarComponentLayout::Bundle(folder) => {
            // Directory entries are not needed: every file creates its own
            // parents, and legacy bundles carry wrapper directories (often the
            // raw title) that must not be created as-is on Windows.
            if is_dir || relative.is_empty() {
                return Ok(None);
            }
            names.push(std::ffi::OsString::from(folder));
            if relative.len() > 1 {
                names.extend(relative.into_iter().skip(1));
            } else {
                names.extend(relative);
            }
        }
    }
    for name in &names {
        if let Some(problem) = component_name_problem(name) {
            return Err(format!(
                "The backup contains a name this system cannot create ({problem}): {}",
                entry_path.display()
            ));
        }
    }
    if names.len() == 1 {
        return Ok(None);
    }
    Ok(Some(names))
}

/// Resolve one TAR entry to its path inside `destination`.
fn resolve_restore_target(
    destination: &Path,
    allowed_prefix: &str,
    layout: TarComponentLayout<'_>,
    entry_path: &Path,
    is_dir: bool,
) -> Result<Option<PathBuf>, String> {
    let Some(names) = restore_entry_names(allowed_prefix, layout, entry_path, is_dir)? else {
        return Ok(None);
    };
    let mut target = destination.to_path_buf();
    for name in names {
        target.push(name);
    }
    if !target.starts_with(destination) {
        return Err("This backup contains an unsafe path.".into());
    }
    Ok(Some(target))
}

/// Read a component's TAR headers before the game content is copied.
///
/// The metadata components are a few MiB, so a backup that cannot be restored
/// fails in seconds instead of after the full multi-gigabyte extraction.
/// `content.tar` is deliberately not pre-scanned (0046).
fn validate_tar_component(
    archive_path: &Path,
    allowed_prefix: &str,
    layout: TarComponentLayout<'_>,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path)
        .map_err(|error| format!("{}: {error}", archive_path.display()))?;
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| format!("{}: {error}", archive_path.display()))?;
        let path = entry.path().map_err(|error| error.to_string())?.into_owned();
        let is_dir = entry.header().entry_type().is_dir();
        restore_entry_names(allowed_prefix, layout, &path, is_dir)?;
    }
    Ok(())
}

fn extract_tar_component(
    archive_path: &Path,
    destination: &Path,
    allowed_prefix: &str,
    layout: TarComponentLayout<'_>,
    app: &tauri::AppHandle,
    operation: &str,
    game_id: &str,
    stage: &str,
    message: &str,
    control: &OperationControl,
    written: &mut u64,
    overall_total: u64,
    started: std::time::Instant,
    progress_base: f64,
    progress_span: f64,
) -> Result<String, String> {
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let file = std::fs::File::open(archive_path).map_err(|error| format!("{}: {error}", archive_path.display()))?;
    use sha2::Digest;
    let reader = HashingReader { inner: file, hasher: sha2::Sha256::new() };
    let mut archive = tar::Archive::new(reader);
    let mut last_emit = std::time::Instant::now();
    let fraction = if overall_total > 0 { *written as f64 / overall_total as f64 } else { 0.0 };
    emit_operation_stats(app, operation, game_id, stage, message, progress_base + fraction * progress_span, *written, overall_total, started);
    last_emit = std::time::Instant::now() - std::time::Duration::from_millis(200);
    for entry in archive.entries().map_err(|error| error.to_string())? {
        operation_check(control)?;
        let mut entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path().map_err(|error| error.to_string())?.into_owned();
        let is_dir = entry.header().entry_type().is_dir();
        let Some(target) = resolve_restore_target(destination, allowed_prefix, layout, &path, is_dir)? else {
            continue;
        };
        let activity = format!("Restoring {}", target.strip_prefix(destination).unwrap_or(&target).display());
        if last_emit.elapsed() >= std::time::Duration::from_millis(200) {
            let fraction = if overall_total > 0 { *written as f64 / overall_total as f64 } else { 1.0 };
            emit_operation_stats(app, operation, game_id, stage, &activity, progress_base + fraction * progress_span, *written, overall_total, started);
            last_emit = std::time::Instant::now();
        }
        if is_dir {
            std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let mut output = std::fs::File::create(&target).map_err(|error| error.to_string())?;
            // Copy in bounded chunks so one huge game file still advances the
            // restore bar instead of jumping only after the whole file is done.
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                let count = std::io::Read::read(&mut entry, &mut buffer).map_err(|error| error.to_string())?;
                if count == 0 { break; }
                std::io::Write::write_all(&mut output, &buffer[..count]).map_err(|error| error.to_string())?;
                *written = (*written).saturating_add(count as u64);
                if last_emit.elapsed() >= std::time::Duration::from_millis(200) {
                    let fraction = if overall_total > 0 { *written as f64 / overall_total as f64 } else { 1.0 };
                    emit_operation_stats(app, operation, game_id, stage, &activity, progress_base + fraction * progress_span, *written, overall_total, started);
                    last_emit = std::time::Instant::now();
                }
            }
        }
        if last_emit.elapsed() >= std::time::Duration::from_millis(200) {
            let fraction = if overall_total > 0 { *written as f64 / overall_total as f64 } else { 1.0 };
            emit_operation_stats(app, operation, game_id, stage, &activity, progress_base + fraction * progress_span, *written, overall_total, started);
            last_emit = std::time::Instant::now();
        }
    }
    let reader = archive.into_inner();
    reader.finish()
}

/// Turn storage read failures into an actionable restore error.
///
/// `ERROR_CRC` (23) means the drive returned a bad block, not that the backup
/// format is wrong; the bytes cannot be recovered by code.
fn backup_archive_error(component: &str, error: String) -> String {
    if error.contains("os error 23") || error.to_ascii_lowercase().contains("cyclic redundancy check") {
        format!(
            "Backup component {component} is unreadable (cyclic redundancy check). The archive or the drive is damaged; re-export the backup to a healthy drive. ({error})"
        )
    } else {
        error
    }
}

#[tauri::command]
async fn restore_game_backup(app: tauri::AppHandle) -> Result<Option<serde_json::Value>, String> {
    use steamtron_core::library::{LaunchTarget, Library};

    require_auth()?;
    let Some(folder) = rfd::FileDialog::new()
        .set_title("Choose a SteamTron game backup folder")
        .pick_folder()
    else {
        return Ok(None);
    };
    emit_operation_at(&app, "restore", "", "read", "running", "Reading backup metadata…", 0.0);
    let manifest_path = steamtron_library::backup::backup_appmanifest(&folder)
        .ok_or_else(|| "This folder is not a SteamTron game backup (missing appmanifest_*.json).".to_string())?;
    let mut manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&manifest_path).map_err(|error| error.to_string())?
    ).map_err(|error| format!("Backup manifest is invalid: {error}"))?;
    steamtron_library::backup::normalize_backup_manifest(&mut manifest, &folder)
        .map_err(|error| error.to_string())?;
    let game_id = manifest.get("game_id").and_then(|value| value.as_str()).unwrap_or("").to_owned();
    let title = manifest.get("title").and_then(|value| value.as_str()).unwrap_or("").to_owned();
    let appid = manifest.get("steam_app_id").and_then(|value| value.as_u64()).map(|value| value as u32);
    let content_directory = manifest.get("content_directory").and_then(|value| value.as_str()).unwrap_or("").to_owned();
    let content_parts: Vec<&str> = content_directory.split('/').collect();
    if content_parts.len() != 2 || content_parts[0] != "common" || content_parts[1].is_empty() {
        return Err("Backup content path is invalid.".into());
    }
    let content_folder = content_parts[1].to_owned();
    if let Some(problem) = component_name_problem(std::ffi::OsStr::new(&content_folder)) {
        return Err(format!(
            "This backup's game folder name cannot be created on this system ({problem}): {content_folder}. Restore it on the platform that created the backup."
        ));
    }
    let content_tar = folder.join("content.tar");
    if !content_tar.is_file() {
        return Err("Backup does not contain content.tar.".into());
    }
    let expected_content_sha = manifest.get("content_archive").and_then(|value| value.get("sha256")).and_then(|value| value.as_str()).map(str::to_owned);

    let mut library = Library::load().map_err(|error| error.to_string())?;
    let existing = appid
        .and_then(|appid| library.game_by_app_id(appid).cloned())
        .or_else(|| if game_id.is_empty() { None } else { library.game(&game_id).cloned() })
        .or_else(|| library.games().iter().find(|game| game.title == title).cloned());
    let mut target_game = if let Some(game) = existing {
        game
    } else {
        appid.ok_or_else(|| "The backup has no Steam App ID and the game is not in the library.".to_string())?;
        let drive = library.default_drive().cloned().or_else(|| library.drives().first().cloned()).ok_or_else(|| "Register a drive before restoring a backup.".to_string())?;
        // The backup already carries the appmanifest, Lua and depot manifests.
        // Build the entry from those files instead of downloading a bundle
        // from the API only to replace it with the backup copy below.
        steamtron_library::backup::import_backup_entry(&mut library, &drive.root, &folder)
            .map_err(|error| error.to_string())?
    };
    if managed_runs()
        .lock()
        .map(|runs| runs.contains_key(&target_game.id))
        .unwrap_or(true)
    {
        return Err("Stop the game before restoring its backup.".into());
    }
    let target_root = target_game.installation.root.clone();
    target_game.fixes_enabled = manifest
        .get("fixes_enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    let fixes_component = backup_component_name(&manifest, "fixes", "fixes.tar");
    // Fixes are optional. The component entry is authoritative; a stale
    // fixes_directory without an archive must not fail the restore.
    let fixes_in_backup = manifest
        .get("components")
        .and_then(|value| value.get("fixes"))
        .is_some()
        || (manifest
            .get("fixes_directory")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty())
            && folder.join(&fixes_component).is_file());
    if fixes_in_backup {
        if let Some(appid) = appid {
            ensure_fixes_security(&appid.to_string())?;
        }
    }
    let base = target_root.parent().and_then(|path| path.parent()).ok_or_else(|| "Installation path is invalid.".to_string())?;
    let staging = base.join(format!(".restore-{}", std::process::id()));
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let control = register_operation("restore", "");
    let emit_app = app.clone();
    let restore_folder = folder.clone();
    let staging_cleanup = staging.clone();
    let target_root_worker = target_root.clone();
    let content_folder_worker = content_folder.clone();
    let manifests_component = backup_component_name(&manifest, "manifest_bundle", "manifest-bundle.tar");
    let manifest_components = manifest.get("components").cloned().unwrap_or(serde_json::Value::Null);
    let manifest_worker = manifest.clone();
    let expected_content_sha_worker = expected_content_sha.clone();
    let global_appid_worker = appid.map(|id| id.to_string());
    let target_game_worker = target_game.clone();
    let result = tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        // The metadata components are small. Validate them before the game
        // content is copied so an archive this system cannot restore fails in
        // seconds instead of after the full multi-gigabyte extraction.
        emit_operation_at(&emit_app, "restore", "", "read", "running", "Checking backup files…", 0.0);
        // The component entry is authoritative: legacy manifests sometimes omit
        // fixes_directory even though the archive is present.
        if fixes_in_backup {
            validate_tar_component(
                &restore_folder.join(&fixes_component),
                "fixes/",
                TarComponentLayout::Bundle(&content_folder_worker),
            )
            .map_err(|error| backup_archive_error(&fixes_component, error))?;
        }
        if manifest_worker.get("components").and_then(|value| value.get("manifest_bundle")).is_some() {
            validate_tar_component(
                &restore_folder.join(&manifests_component),
                "manifests/",
                TarComponentLayout::Bundle(&content_folder_worker),
            )
            .map_err(|error| backup_archive_error(&manifests_component, error))?;
        }
        // Use archive sizes as the progress denominator. Scanning every tar
        // header first made the UI sit at 10% for minutes on multi-gigabyte
        // backups; extraction already reads the same bytes.
        let content_total = std::fs::metadata(restore_folder.join("content.tar")).map(|metadata| metadata.len()).unwrap_or(0);
        let fixes_total = if fixes_in_backup { std::fs::metadata(restore_folder.join(&fixes_component)).map(|metadata| metadata.len()).unwrap_or(0) } else { 0 };
        let manifests_total = if manifest_worker.get("components").and_then(|value| value.get("manifest_bundle")).is_some() { std::fs::metadata(restore_folder.join(&manifests_component)).map(|metadata| metadata.len()).unwrap_or(0) } else { 0 };
        let overall_total = content_total + fixes_total + manifests_total;
        let mut written = 0u64;
        let started = std::time::Instant::now();
        let content_digest = extract_tar_component(&restore_folder.join("content.tar"), &staging, "common/", TarComponentLayout::Archive, &emit_app, "restore", "", "extract", "Restoring game backup…", &control, &mut written, overall_total, started, 0.0, 100.0)
            .map_err(|error| backup_archive_error("content.tar", error))?;
        if let Some(expected) = expected_content_sha_worker.as_deref() {
            if content_digest != expected {
                return Err("Backup content checksum does not match its manifest.".into());
            }
        }
        let staged_content = staging.join("common").join(&content_folder_worker);
        if !staged_content.is_dir() {
            return Err("Backup did not restore the expected game content.".into());
        }
        // Extract every component before touching the installed game. A cancel
        // or failure during extraction only discards the staging folder.
        let staged_fixes = if fixes_in_backup {
            let _ = extract_tar_component(&restore_folder.join(&fixes_component), &staging, "fixes/", TarComponentLayout::Bundle(&content_folder_worker), &emit_app, "restore", "", "fixes", "Restoring fixes…", &control, &mut written, overall_total, started, 0.0, 100.0)
                .map_err(|error| backup_archive_error(&fixes_component, error))?;
            let path = staging.join("fixes").join(&content_folder_worker);
            path.is_dir().then_some(path)
        } else {
            None
        };
        let staged_manifests = if manifest_worker.get("components").and_then(|value| value.get("manifest_bundle")).is_some() {
            let _ = extract_tar_component(&restore_folder.join(&manifests_component), &staging, "manifests/", TarComponentLayout::Bundle(&content_folder_worker), &emit_app, "restore", "", "manifests", "Restoring depot manifests…", &control, &mut written, overall_total, started, 0.0, 100.0)
                .map_err(|error| backup_archive_error(&manifests_component, error))?;
            let path = staging.join("manifests").join(&content_folder_worker);
            path.is_dir().then_some(path)
        } else {
            None
        };
        operation_check(&control)?;
        let _ = manifest_components;

        emit_operation_at(&emit_app, "restore", "", "commit", "running", "Finalizing restored files…", 100.0);
        prepare_target_for_restore(&target_game_worker.id, &target_root_worker)?;
        // Commit with rollback. The previous content/fixes are moved aside in
        // staging first; any commit error restores them and removes the new files.
        let old_target = staging.join(".old-target");
        if target_root_worker.exists() {
            std::fs::rename(&target_root_worker, &old_target).map_err(|error| error.to_string())?;
        }
        // Fixes are optional: when the backup has no fixes archive, leave any
        // existing fixes folder untouched instead of replacing it with nothing.
        let fixes_destination = staged_fixes
            .as_ref()
            .and_then(|_| managed_fixes_dir(&target_game_worker));
        let old_fixes = staging.join(".old-fixes");
        if let Some(destination) = &fixes_destination {
            if destination.exists() {
                std::fs::rename(destination, &old_fixes).map_err(|error| error.to_string())?;
            }
        }
        let commit = (|| -> Result<(), String> {
            if let Some(parent) = target_root_worker.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::rename(&staged_content, &target_root_worker).map_err(|error| error.to_string())?;
            if let (Some(staged), Some(destination)) = (&staged_fixes, &fixes_destination) {
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                std::fs::rename(staged, destination).map_err(|error| error.to_string())?;
            }
            if let Some(staged_manifests) = &staged_manifests {
                for entry in std::fs::read_dir(staged_manifests).map_err(|error| error.to_string())?.flatten() {
                    if entry.path().is_file() {
                        let name = entry.file_name();
                        std::fs::copy(entry.path(), target_root_worker.join(&name)).map_err(|error| error.to_string())?;
                        if let Some(global_appid) = global_appid_worker.as_deref() {
                            let directory = steamtron_core::paths::layout().manifests_for(global_appid);
                            let _ = std::fs::create_dir_all(&directory);
                            let _ = std::fs::copy(entry.path(), directory.join(&name));
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = commit {
            let _ = std::fs::remove_dir_all(&target_root_worker);
            if old_target.exists() {
                let _ = std::fs::rename(&old_target, &target_root_worker);
            }
            if let Some(destination) = &fixes_destination {
                let _ = std::fs::remove_dir_all(destination);
                if old_fixes.exists() {
                    let _ = std::fs::rename(&old_fixes, destination);
                }
            }
            return Err(error);
        }
        if let Err(error) = operation_check(&control) {
            let _ = std::fs::remove_dir_all(&target_root_worker);
            if old_target.exists() {
                let _ = std::fs::rename(&old_target, &target_root_worker);
            }
            if let Some(destination) = &fixes_destination {
                let _ = std::fs::remove_dir_all(destination);
                if old_fixes.exists() {
                    let _ = std::fs::rename(&old_fixes, destination);
                }
            }
            return Err(error);
        }
        Ok(())
    })
    .await;
    unregister_operation("restore", "");
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging_cleanup);
    }
    result.map_err(|error| format!("restore task failed: {error}"))??;
    emit_operation_at(&app, "restore", "", "register", "running", "Finalizing library entry…", 100.0);

    let mut game = target_game;
    let previous_targets = game.launch_targets.clone();
    let appmanifest_path = if !game.installation.manifest.as_os_str().is_empty() {
        game.installation.manifest.clone()
    } else {
        target_root.parent().and_then(|path| path.parent())
            .ok_or_else(|| "The managed library folder is invalid.".to_string())?
            .join(format!("appmanifest_{}.json", game.metadata_app_id.map(|value| value.to_string()).unwrap_or_else(|| game.id.clone())))
    };
    let appmanifest_base = appmanifest_path
        .parent()
        .ok_or_else(|| "The managed appmanifest folder is invalid.".to_string())?;
    // Apply every per-game setting from the backup's config file. Relative
    // paths resolve against the local library, not the backup folder.
    game.apply_appmanifest_settings_at(&manifest, appmanifest_base);
    game.installation.root = target_root.clone();
    game.installation.mode = steamtron_core::library::InstallMode::Managed;
    game.installation.confirmed = true;
    game.installation.manifest = appmanifest_path.clone();
    let mut backup_targets = Vec::new();
    // Backups written by older versions use `launch_targets`; accept both and
    // resolve a stale duplicate against `launcher_relative_path`.
    let manifest_targets = steamtron_core::library::manifest_target_items(&manifest);
    if let Some(items) = manifest_targets {
        for (index, item) in items.iter().enumerate() {
            let relative = item.get("executable").and_then(|value| value.as_str()).unwrap_or("");
            if relative.is_empty() { continue; }
            let executable = target_root.join(relative);
            backup_targets.push(LaunchTarget {
                id: item.get("id").and_then(|value| value.as_str()).map(str::to_owned).unwrap_or_else(|| format!("t{}", index + 1)),
                name: item.get("name").and_then(|value| value.as_str()).unwrap_or("Game").to_owned(),
                executable,
                arguments: item.get("arguments").and_then(|value| value.as_array()).map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                primary: item.get("primary").and_then(|value| value.as_bool()).unwrap_or(index == 0),
            });
        }
    }
    // Keep a configured launcher that still exists. A backup can be older
    // than a launcher change; replacing a working target with the backup's
    // stale one sends the game back to its original launcher.
    let mut targets = steamtron_library::backup::restored_launch_targets(
        &previous_targets,
        &backup_targets,
        &target_root,
    );
    if targets.is_empty() {
        if let Some((executable, name)) = download::detect_launch_target(&target_root) {
            targets.push(LaunchTarget { id: "t1".into(), name, executable, arguments: Vec::new(), primary: true });
        }
    }
    game.launch_targets = targets;
    steamtron_core::library::mark_setup_completed(&mut game);
    let sidecar_source = manifest_path.with_extension("cache.json");
    if sidecar_source.is_file() {
        let _ = std::fs::copy(&sidecar_source, appmanifest_path.with_extension("cache.json"));
    }
    library.upsert_game(game.clone()).map_err(|error| error.to_string())?;
    // Save writes the local appmanifest from the live entry, so the restored
    // config contains the targets and settings actually selected here.
    library.save().map_err(|error| error.to_string())?;
    // prepare_target_for_restore removes the hidden launch root before the
    // content folder is renamed; recreate it for the restored content.
    #[cfg(any(windows, target_os = "linux"))]
    if let Err(error) = ensure_real_path(&game, true) {
        eprintln!(
            "SteamTron: could not prepare the overlay layout after restoring {}: {error}",
            game.title
        );
    }
    let _ = std::fs::remove_dir_all(&staging_cleanup);
    emit_operation_at(&app, "restore", "", "done", "done", "Restore complete", 100.0);
    let library = Library::load().map_err(|error| error.to_string())?;
    Ok(Some(serde_json::json!({
        "title": game.title,
        "root": target_root.display().to_string(),
        "library": library_json(&library),
    })))
}

#[tauri::command]
fn move_managed_game(game_id: String, drive_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| "unknown game".to_string())?;
    if managed_runs()
        .lock()
        .map(|runs| runs.contains_key(&game_id))
        .unwrap_or(true)
    {
        return Err("Stop the game before moving its install folder.".into());
    }
    let drive = library
        .drives()
        .iter()
        .find(|drive| drive.id == drive_id)
        .cloned()
        .ok_or_else(|| "unknown drive".to_string())?;
    let layout = steamtron_core::library::game_layout(&drive.root, &game)
        .map_err(|error| error.to_string())?;
    if paths_equivalent(&game.installation.root, &layout.content) {
        return Err("The game is already on that drive.".into());
    }
    if layout.content.exists() {
        return Err("A game folder already exists on the target drive.".into());
    }
    #[cfg(any(windows, target_os = "linux"))]
    restore_real_path_layout(&game.id)
        .map_err(|error| format!("Could not remove the overlay layout: {error}"))?;
    if let Some(parent) = layout.content.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    if std::fs::rename(&game.installation.root, &layout.content).is_err() {
        copy_tree(&game.installation.root, &layout.content)?;
        std::fs::remove_dir_all(&game.installation.root).map_err(|error| error.to_string())?;
    }
    if let Some(fixes) = managed_fixes_dir(&game) {
        if fixes.is_dir() {
            if let Some(parent) = layout.fixes.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(&fixes, &layout.fixes);
        }
    }
    game.installation.root = layout.content;
    game.installation.manifest = layout.manifest;
    game.installation.mode = steamtron_core::library::InstallMode::Managed;
    #[cfg(any(windows, target_os = "linux"))]
    let updated = game.clone();
    library
        .upsert_game(game)
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    #[cfg(any(windows, target_os = "linux"))]
    if let Err(error) = ensure_real_path(&updated, true) {
        eprintln!(
            "SteamTron: could not prepare the overlay layout after moving {}: {error}",
            updated.title
        );
    }
    Ok(library_json(&library))
}

fn uninstall_managed_game_at(
    library_path: &std::path::Path,
    game_id: &str,
) -> Result<(String, bool), String> {
    use steamtron_core::library::Library;

    let mut library = Library::open(library_path).map_err(|error| error.to_string())?;
    let mut game = library
        .game(game_id)
        .cloned()
        .ok_or_else(|| "unknown game".to_string())?;
    if managed_runs()
        .lock()
        .map(|runs| runs.contains_key(game_id))
        .unwrap_or(true)
    {
        return Err("Stop the game before uninstalling it.".into());
    }
    if !game_process_pids(&game).is_empty() {
        return Err("Stop the game before uninstalling it.".into());
    }
    if game.installation.mode == steamtron_core::library::InstallMode::Linked {
        return Err("Unlink external games instead of deleting their folder.".into());
    }
    let root = game.installation.root.clone();
    if root.as_os_str().is_empty() || root == std::path::Path::new("/") {
        return Err("Refusing to delete an unsafe game folder.".into());
    }
    #[cfg(any(windows, target_os = "linux"))]
    restore_real_path_layout(&game.id)
        .map_err(|error| format!("Could not remove the overlay layout: {error}"))?;
    let existed = root.exists();
    if existed {
        std::fs::remove_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    }
    // Uninstall removes content only. The library entry, metadata, artwork,
    // Steam registration, fixes, and prefix stay so the user can download the
    // game again or explicitly remove it from the library.
    game.installation.confirmed = false;
    game.launch_targets.clear();
    game.setup_completed_at = None;
    library
        .upsert_game(game.clone())
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok((game.title, existed))
}

#[tauri::command]
fn uninstall_managed_game(game_id: String) -> Result<serde_json::Value, String> {
    require_auth()?;
    let _ = download::cancel(&game_id);
    let (title, removed) = uninstall_managed_game_at(&steamtron_core::library::Library::default_path(), &game_id)?;
    Ok(serde_json::json!({
        "uninstalled": removed,
        "title": title,
        "kept_in_library": true,
    }))
}

#[tauri::command]
async fn regenerate_managed_manifests(game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library.game(&game_id).cloned().ok_or_else(|| "unknown game".to_string())?;
    let app_id = game.metadata_app_id.ok_or_else(|| "This game has no Steam App ID.".to_string())?;
    let drive_base = steamtron_core::library::steamtronapps_base_for(&game);
    tauri::async_runtime::spawn_blocking(move || {
        use steamtron_library::managed::write_managed_manifests;

        let bundle = steamtron_library::download_bundle(&app_id.to_string()).map_err(|error| error.to_string())?;
        write_managed_manifests(&app_id.to_string(), &bundle.manifests).map_err(|error| error.to_string())?;
        if let Some(base) = drive_base.as_deref() {
            let _ = steamtron_library::discovery::write_drive_manifests(
                base,
                &app_id.to_string(),
                Some(&bundle.lua),
                &bundle.manifests,
            );
        }
        Ok::<_, String>(serde_json::json!({
            "appid": app_id,
            "manifests": bundle.manifests.len(),
            "lua": format!("manifest-bundles/{app_id}.zip"),
        }))
    })
    .await
    .map_err(|error| format!("manifest task failed: {error}"))?
}

#[tauri::command]
async fn generate_managed_appmanifest(game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| "unknown game".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let path = steamtron_library::backup::write_game_appmanifest(&game)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(serde_json::json!({
            "appid": game.metadata_app_id,
            "appmanifest": path.display().to_string(),
            "created": true,
        }))
    })
    .await
    .map_err(|error| format!("app manifest task failed: {error}"))?
}

#[tauri::command]
fn export_managed_saves(game_id: String) -> Result<Option<String>, String> {
    use std::io::Write;
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library.game(&game_id).ok_or_else(|| "unknown game".to_string())?;
    let Some(path) = rfd::FileDialog::new().set_title("Export save snapshot").set_file_name(format!("{}_saves.zip", steamtron_core::fixes::export_name(&game.title).trim_end_matches(".tar"))).add_filter("ZIP", &["zip"]).save_file() else {
        return Ok(None);
    };
    let mut files = Vec::new();
    if let Some(mut folders) = save_folders(game) {
        for (relative, folder) in folders.drain(..) {
            if let Ok(entries) = walk_files(&folder) {
                for file in entries {
                    if let Ok(inside) = file.strip_prefix(&folder) {
                        let name = format!("{relative}/{}", inside.display()).replace('\\', "/");
                        files.push((file.clone(), name));
                    }
                }
            }
        }
    }
    if files.is_empty() {
        return Err("No save files were found for this game yet.".into());
    }
    let file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (source, name) in files {
        writer.start_file(name, options).map_err(|error| error.to_string())?;
        let bytes = std::fs::read(&source).map_err(|error| error.to_string())?;
        writer.write_all(&bytes).map_err(|error| error.to_string())?;
    }
    writer.finish().map_err(|error| error.to_string())?;
    Ok(Some(path.display().to_string()))
}

#[tauri::command]
fn import_managed_saves(game_id: String) -> Result<Option<serde_json::Value>, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library.game(&game_id).ok_or_else(|| "unknown game".to_string())?;
    let Some(path) = rfd::FileDialog::new().set_title("Import save snapshot").add_filter("ZIP", &["zip"]).pick_file() else {
        return Ok(None);
    };
    let drive_c = game.installation.prefix.join("drive_c");
    if drive_c.as_os_str().is_empty() || !game.installation.prefix.is_dir() {
        return Err("This game does not have an active prefix.".into());
    }
    let file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut count = 0;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let Some(name) = entry.enclosed_name() else { continue };
        let name_text = name.to_string_lossy().replace('\\', "/");
        let destination = if name_text.starts_with("SAVES/") || name_text.starts_with("Savegame/") || name_text.starts_with("bin/SAVES/") || name_text.starts_with("bin/Savegame/") {
            game.installation.root.join(&name)
        } else {
            drive_c.join(&name)
        };
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut output = std::fs::File::create(&destination).map_err(|error| error.to_string())?;
        std::io::copy(&mut entry, &mut output).map_err(|error| error.to_string())?;
        count += 1;
    }
    Ok(Some(serde_json::json!({ "files": count })))
}

fn walk_files(root: &std::path::Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory).map_err(|error| error.to_string())?.flatten() {
            let path = entry.path();
            if path.is_dir() { stack.push(path); } else { result.push(path); }
        }
    }
    Ok(result)
}

fn save_folders(game: &steamtron_core::library::Game) -> Option<Vec<(String, std::path::PathBuf)>> {
    let prefix = &game.installation.prefix;
    let drive_c = prefix.join("drive_c");
    if !drive_c.is_dir() { return None; }
    let safe = game.title.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], " ");
    let candidates = [
        drive_c.join("users/steamuser/Saved Games").join(&safe),
        drive_c.join("users/steamuser/Documents/My Games").join(&safe),
        drive_c.join("users/steamuser/Documents").join(&safe),
        drive_c.join("users/steamuser/AppData/Local").join(&safe),
        drive_c.join("users/steamuser/AppData/Roaming").join(&safe),
        drive_c.join("users/Public/Documents").join(&safe),
    ];
    let mut result = Vec::new();
    for candidate in candidates {
        if candidate.is_dir() && std::fs::read_dir(&candidate).map(|mut entries| entries.next().is_some()).unwrap_or(false) {
            if let Ok(relative) = candidate.strip_prefix(&drive_c) {
                result.push((relative.display().to_string(), candidate));
            }
        }
    }
    if result.is_empty() { None } else { Some(result) }
}

fn parse_lua_metadata(lua: &str) -> (Vec<(String, String)>, String) {
    let mut depots = Vec::new();
    let mut keys = String::new();
    for line in lua.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("setManifestid(") {
            let mut parts = rest.splitn(2, ',');
            let depot = parts.next().unwrap_or("").trim().to_owned();
            let manifest_part = parts.next().unwrap_or("").trim();
            if let Some(start) = manifest_part.find('"') {
                if let Some(end) = manifest_part[start + 1..].find('"') {
                    let manifest = manifest_part[start + 1..start + 1 + end].to_owned();
                    if !depot.is_empty() && !manifest.is_empty() {
                        depots.push((depot, manifest));
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("addappid(") {
            let mut parts = rest.splitn(2, ',');
            let depot = parts.next().unwrap_or("").trim();
            let tail = parts.next().unwrap_or("");
            if let Some(start) = tail.find('"') {
                if let Some(end) = tail[start + 1..].find('"') {
                    let key = &tail[start + 1..start + 1 + end];
                    if !depot.is_empty() && key.len() == 64 {
                        keys.push_str(&format!("{depot};{key}\n"));
                    }
                }
            }
        }
    }
    (depots, keys)
}

pub(crate) fn depot_downloader_path() -> Option<PathBuf> {
    let stable = steamtron_core::paths::layout().tools().join("DepotDownloaderMod");
    if stable.is_file() {
        return Some(stable);
    }
    let temp = std::env::temp_dir()
        .join("SteamManifestDownloader")
        .join("DepotDownloaderMod")
        .join("DepotDownloaderMod");
    if !temp.is_file() {
        return None;
    }
    let _ = std::fs::copy(&temp, &stable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&stable, std::fs::Permissions::from_mode(0o755));
    }
    stable.is_file().then_some(stable)
}

fn ensure_verify_metadata(
    app_id: u32,
    lua_path: &Path,
    root: &Path,
) -> Result<Vec<(String, String)>, String> {
    let lua = std::fs::read_to_string(lua_path).map_err(|error| format!("{}: {error}", lua_path.display()))?;
    let (depots, keys) = parse_lua_metadata(&lua);
    if depots.is_empty() {
        return Ok(depots);
    }
    std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
    if !keys.is_empty() {
        std::fs::write(root.join("steam.keys"), keys).map_err(|error| error.to_string())?;
    }
    let missing = |pair: &(String, String)| !root.join(format!("{}_{}.manifest", pair.0, pair.1)).is_file();
    if depots.iter().any(missing) {
        let cached = steamtron_core::paths::layout().manifests_for(&app_id.to_string());
        let cached_root = steamtron_core::paths::layout().manifests();
        for (depot, manifest) in &depots {
            let name = format!("{depot}_{manifest}.manifest");
            let destination = root.join(&name);
            if destination.is_file() {
                continue;
            }
            let lua_dir = lua_path.parent().map(Path::to_path_buf);
            let source = [
                lua_dir.map(|dir| dir.join(&name)),
                Some(cached.join(&name)),
                Some(cached_root.join(&name)),
            ]
            .into_iter()
            .flatten()
            .find(|path| path.is_file());
            if let Some(source) = source {
                std::fs::copy(&source, &destination).map_err(|error| error.to_string())?;
            }
        }
    }
    if depots.iter().any(missing) {
        let bundle = steamtron_library::download_bundle(&app_id.to_string())
            .map_err(|error| format!("Could not fetch depot manifests: {error}"))?;
        for (name, bytes) in &bundle.manifests {
            let safe = Path::new(name).file_name().and_then(|value| value.to_str()).unwrap_or("manifest");
            std::fs::write(root.join(safe), bytes).map_err(|error| error.to_string())?;
        }
    }
    if let Some((depot, manifest)) = depots.iter().find(|pair| missing(pair)) {
        return Err(format!(
            "Depot metadata for {depot}_{manifest}.manifest is unavailable from the manifest source."
        ));
    }
    Ok(depots)
}

fn run_ddm_verify(
    app: &tauri::AppHandle,
    game_id: &str,
    root: &Path,
    ddm: &Path,
    depots: &[(String, String)],
    log: &Path,
    control: &OperationControl,
) -> Result<PathBuf, String> {
    use std::io::{BufRead, BufReader, Write};
    let stderr_path = log.with_extension("stderr.log");
    let mut output = std::fs::File::create(log).map_err(|error| error.to_string())?;
    let mut stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).map_err(|error| error.to_string())?;
    let mut last_emit = std::time::Instant::now();
    for (index, (depot, manifest)) in depots.iter().enumerate() {
        operation_check(control)?;
        let manifest_file = format!("{depot}_{manifest}.manifest");
        let mut command = hidden_command(ddm);
        command
            .current_dir(root)
            .args(["-app", &game_id, "-depot", depot, "-manifest", manifest, "-depotkeys", "steam.keys", "-manifestfile", &manifest_file, "-dir", ".", "-max-downloads", "8", "-verify-all"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(stderr.try_clone().map_err(|error| error.to_string())?));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| format!("could not start DepotDownloaderMod: {error}"))?;
        if let Ok(mut pid) = control.pid.lock() {
            *pid = Some(child.id());
        }
        let stdout = child.stdout.take().ok_or("DepotDownloaderMod stdout unavailable")?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut file_percent = 0.0f64;
        while control.cancelled.load(Ordering::SeqCst) == false && reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = write!(output, "{line}");
            if let Some(position) = line.find('%') {
                if let Ok(percent) = line[..position].trim().parse::<f64>() {
                    file_percent = percent.clamp(0.0, 100.0);
                }
            }
            if last_emit.elapsed() >= std::time::Duration::from_millis(250) {
                let percent = (index as f64 + file_percent / 100.0) / depots.len() as f64 * 100.0;
                emit_operation_at(app, "verify", game_id, "check", "running", "Checking files against depot manifests…", percent);
                last_emit = std::time::Instant::now();
            }
            line.clear();
        }
        if control.cancelled.load(Ordering::SeqCst) {
            let _ = hidden_command("kill").args(["-CONT", &format!("-{}", child.id())]).status();
            let _ = hidden_command("kill").args(["-TERM", &format!("-{}", child.id())]).status();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        if !status.success() && !control.cancelled.load(Ordering::SeqCst) {
            return Err(format!("DepotDownloaderMod failed while verifying depot {depot}."));
        }
        let percent = (index + 1) as f64 / depots.len() as f64 * 100.0;
        emit_operation_at(app, "verify", game_id, "check", "running", "Checking files against depot manifests…", percent);
    }
    Ok(log.to_path_buf())
}

#[tauri::command]
async fn verify_managed_files(app: tauri::AppHandle, game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let app_id = game
        .metadata_app_id
        .ok_or_else(|| "This game has no Steam App ID for integrity verification.".to_string())?;
    let root = game.installation.root.clone();
    if !root.is_dir() {
        return Err("The installation folder does not exist.".into());
    }
    let cache = steamtron_core::paths::layout().cache_dir().join("smd");
    let lua = steamtron_core::library::managed_lua_path(game)
        .filter(|path| path.is_file())
        .or_else(|| {
            steam::steam_root()
                .ok()
                .map(|root| root.join("config/stplug-in").join(format!("{app_id}.lua")))
                .filter(|path| path.is_file())
        });
    let lua_path = if let Some(path) = lua {
        path
    } else {
        let bundle = steamtron_library::download_bundle(&app_id.to_string())
            .map_err(|error| format!("Could not read the Lua manifest bundle: {error}"))?;
        std::fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
        let path = cache.join(format!("{app_id}.verify.lua"));
        std::fs::write(&path, bundle.lua.as_bytes()).map_err(|error| error.to_string())?;
        path
    };
    let smd_lua = download::smd_lua(app_id, &lua_path, &cache)?;
    let logs = steamtron_core::paths::layout().diagnostics_for(&game_id);
    std::fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
    let log = logs.join(format!("verify-{}.log", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0)));
    if let Some(ddm) = depot_downloader_path() {
        emit_operation_at(&app, "verify", &game_id, "check", "running", "Preparing depot metadata…", 0.0);
        let lua_path = lua_path.clone();
        let root_path = root.clone();
        let metadata = tauri::async_runtime::spawn_blocking(move || ensure_verify_metadata(app_id, &lua_path, &root_path))
            .await
            .map_err(|error| format!("manifest preparation failed: {error}"))??;
        if !metadata.is_empty() {
            let control = register_operation("verify", &game_id);
            let emit_app = app.clone();
            let emit_game = game_id.clone();
            let root_path = root.clone();
            let log_path = log.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                run_ddm_verify(&emit_app, &emit_game, &root_path, &ddm, &metadata, &log_path, &control)
            })
            .await;
            unregister_operation("verify", &game_id);
            let log_path = result
                .map_err(|error| format!("verification task failed: {error}"))??;
            emit_operation_at(&app, "verify", &game_id, "done", "done", "Verification complete", 100.0);
            return Ok(serde_json::json!({ "verified": true, "log": log_path.display().to_string() }));
        }
    }
    emit_operation_at(&app, "verify", &game_id, "check", "running", "Checking files against depot manifests…", 0.0);
    let emit_app = app.clone();
    let emit_game = game_id.clone();
    let control = register_operation("verify", &game_id);
    let result = tauri::async_runtime::spawn_blocking(move || {
        use std::io::{BufRead, BufReader, Write};
        let smd = download::resolve_smd()?;
        let stderr_log = log.with_extension("stderr.log");
        let stderr = std::fs::File::create(&stderr_log).map_err(|error| error.to_string())?;
        let mut command = hidden_command(&smd);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command
            .arg("--data-dir")
            .arg(cache.join("data"))
            .arg("download")
            .arg(&smd_lua)
            .args(["--update", &root.display().to_string(), "--repair", "--like-steam", "--platform", "windows", "--language", "english", "--json", "-v"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(stderr))
            .spawn()
            .map_err(|error| format!("could not start smd: {error}"))?;
        if let Ok(mut pid) = control.pid.lock() {
            *pid = Some(child.id());
        }
        let stdout = child.stdout.take().ok_or("smd stdout unavailable")?;
        let mut file = std::fs::File::create(&log).map_err(|error| error.to_string())?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut depots_total = 0u32;
        let mut depots_done = 0u32;
        let mut file_percent = 0.0f64;
        let mut last_emit = std::time::Instant::now();
        while control.cancelled.load(Ordering::SeqCst) == false
            && reader.read_line(&mut line).unwrap_or(0) > 0
        {
            let _ = write!(file, "{line}");
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else { line.clear(); continue };
            if let Some(depots) = value.get("depots").and_then(|depots| depots.as_array()) {
                depots_total = depots.len() as u32;
            }
            if let Some(total) = value.get("total").and_then(|total| total.as_u64()) {
                if total > 0 { depots_total = total as u32; }
            }
            if let Some(output) = value.get("output").and_then(|output| output.as_str()) {
                if let Some(position) = output.find('%') {
                    if let Ok(percent) = output[..position].trim().parse::<f64>() {
                        file_percent = percent.clamp(0.0, 100.0);
                    }
                }
            }
            if value.get("type").and_then(|kind| kind.as_str()) == Some("depot_complete") {
                depots_done = depots_done.saturating_add(1);
                file_percent = 0.0;
            }
            let percent = if depots_total > 0 {
                ((depots_done as f64 + file_percent / 100.0) / depots_total as f64 * 100.0).min(100.0)
            } else {
                file_percent
            };
            if last_emit.elapsed() >= std::time::Duration::from_millis(250) {
                emit_operation_at(&emit_app, "verify", &emit_game, "check", "running", "Checking files against depot manifests…", percent);
                last_emit = std::time::Instant::now();
            }
            line.clear();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        if !status.success() {
            return Err("Integrity verification failed. See the diagnostic log.".into());
        }
        Ok::<_, String>(log)
    })
    .await;
    unregister_operation("verify", &game_id);
    let log_path = result
        .map_err(|error| format!("verification task failed: {error}"))??;
    emit_operation_at(&app, "verify", &game_id, "done", "done", "Verification complete", 100.0);
    Ok(serde_json::json!({ "verified": true, "log": log_path.display().to_string() }))
}

#[tauri::command]
async fn managed_game_size(game_id: String) -> Result<u64, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    let root = library
        .game(&game_id)
        .map(|game| game.installation.root.clone())
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    tauri::async_runtime::spawn_blocking(move || directory_size(&root))
        .await
        .map_err(|error| format!("size task failed: {error}"))
}


fn proton_cache_path(appid: u32) -> std::path::PathBuf {
    steamtron_core::paths::layout()
        .cache_dir()
        .join("protondb")
        .join(format!("{appid}.json"))
}

#[tauri::command]
async fn proton_tier(appid: u32) -> Result<Option<String>, String> {
    let path = proton_cache_path(appid);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let fresh = value
                .get("at")
                .and_then(|at| at.as_u64())
                .map(|at| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_secs())
                        .unwrap_or(0);
                    now.saturating_sub(at) < 7 * 24 * 60 * 60
                })
                .unwrap_or(false);
            if fresh {
                if let Some(tier) = value.get("tier").and_then(|tier| tier.as_str()) {
                    return Ok(Some(tier.to_owned()));
                }
            }
        }
    }
    let url = format!("https://www.protondb.com/api/v1/reports/summaries/{appid}.json");
    let response = store_client()
        .get(url)
        .header("Accept", "application/json")
        .header("User-Agent", "steamtron-desktop")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let payload: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let raw = payload
        .get("tier")
        .and_then(|tier| tier.as_str())
        .or_else(|| payload.get("bestReportedTier").and_then(|tier| tier.as_str()));
    let Some(raw) = raw else { return Ok(None) };
    let mut chars = raw.chars();
    let tier = match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => return Ok(None),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let _ = std::fs::write(
        &path,
        serde_json::json!({ "tier": tier, "at": now }).to_string(),
    );
    Ok(Some(tier))
}

fn igdb_cache_path() -> std::path::PathBuf {
    steamtron_core::paths::layout()
        .cache_dir()
        .join("store/igdb-ids.json")
}

fn read_igdb_cache() -> serde_json::Map<String, serde_json::Value> {
    let text = std::fs::read_to_string(igdb_cache_path()).unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_igdb_cache(appid: u32, igdb_id: &str) {
    let mut cache = read_igdb_cache();
    cache.insert(appid.to_string(), serde_json::Value::String(igdb_id.to_owned()));
    let path = igdb_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = std::fs::write(path, text);
    }
}

#[tauri::command]
async fn igdb_id_for(appid: u32, title: Option<String>) -> Option<String> {
    // 1. SteamTron's own cache.
    if let Some(value) = read_igdb_cache().get(&appid.to_string()) {
        if let Some(number) = value.as_u64() {
            return Some(number.to_string());
        }
        if let Some(text) = value.as_str() {
            return Some(text.to_owned());
        }
    }
    // 2. Direct IGDB search by title, exact-or-edition match only.
    let title = title?;
    let data = igdb::catalog(&title, None, None, 1).await.ok()?;
    let items = data.get("items").and_then(|items| items.as_array())?;
    for item in items {
        let name = item.get("name").and_then(|name| name.as_str()).unwrap_or("");
        if !store_title_matches(&title, name) {
            continue;
        }
        let Some(id) = item.get("id").and_then(|id| id.as_u64()) else { continue };
        let id = id.to_string();
        write_igdb_cache(appid, &id);
        return Some(id);
    }
    None
}


fn normalise_title(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(|character| character.to_lowercase())
        .collect()
}

/// Strip common edition suffixes so "Batman: Arkham Asylum" matches its
/// "Game of the Year Edition" Steam listing, without matching sequels.
fn base_title(value: &str) -> String {
    let mut title = normalise_title(value);
    const EDITIONS: &[&str] = &[
        "gameoftheyearedition",
        "gameoftheyear",
        "definitiveedition",
        "completeedition",
        "ultimateedition",
        "deluxeedition",
        "premiumedition",
        "enhancededition",
        "specialedition",
        "goldedition",
        "legacyedition",
        "digitaldeluxe",
        "collectorsedition",
        "anniversaryedition",
        "directorscut",
        "remastered",
        "goty",
        "standardedition",
    ];
    for edition in EDITIONS {
        while title.contains(edition) {
            title = title.replace(edition, "");
        }
    }
    title
}

fn store_title_matches(wanted: &str, candidate: &str) -> bool {
    let wanted = base_title(wanted);
    let candidate = base_title(candidate);
    if wanted.is_empty() {
        return false;
    }
    if wanted == candidate {
        return true;
    }
    // Steam often appends a subtitle to the catalogue title, e.g.
    // "Cricket 26 - The Official Game of the Ashes". Keep the base title equal
    // and reject numbered sequels ("Red Dead Redemption" vs "… 2").
    candidate
        .strip_prefix(&wanted)
        .and_then(|rest| rest.chars().next())
        .is_some_and(|next| !next.is_ascii_digit())
}

async fn search_steam_title(term: &str) -> Result<Option<u32>, String> {
    if term.trim().is_empty() {
        return Ok(None);
    }
    let response = store_client()
        .get("https://store.steampowered.com/api/storesearch/")
        .query(&[("term", term.trim()), ("l", "english"), ("cc", "US")])
        .header("Accept", "application/json")
        .header("User-Agent", "steamtron-desktop")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let payload: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    for item in payload.get("items").and_then(|items| items.as_array()).into_iter().flatten() {
        let name = item.get("name").and_then(|name| name.as_str()).unwrap_or("");
        // Match the base title only: edition suffixes are fine, sequels are not.
        if store_title_matches(term, name) {
            if let Some(appid) = item.get("id").and_then(|id| id.as_u64()) {
                if appid > 0 && appid <= u32::MAX as u64 {
                    return Ok(Some(appid as u32));
                }
            }
        }
    }
    Ok(None)
}

#[tauri::command]
async fn store_resolve_steam(title: String) -> Result<Option<u32>, String> {
    search_steam_title(&title).await
}

fn steam_id_cache_path() -> std::path::PathBuf {
    steamtron_core::paths::layout()
        .cache_dir()
        .join("store/steam-ids.json")
}

fn read_steam_id_cache() -> serde_json::Map<String, serde_json::Value> {
    let text = std::fs::read_to_string(steam_id_cache_path()).unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_steam_id_cache(igdb_id: u64, steam_id: Option<u32>) {
    let mut cache = read_steam_id_cache();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    cache.insert(
        igdb_id.to_string(),
        serde_json::json!({ "steam": steam_id, "at": now }),
    );
    let path = steam_id_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = std::fs::write(path, text);
    }
}

#[tauri::command]
async fn store_resolve_steam_cached(igdb_id: u64, title: String) -> Result<Option<u32>, String> {
    if let Some(entry) = read_steam_id_cache().get(&igdb_id.to_string()) {
        let fresh = entry
            .get("at")
            .and_then(|at| at.as_u64())
            .map(|at| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or(0);
                now.saturating_sub(at) < 7 * 24 * 60 * 60
            })
            .unwrap_or(false);
        if fresh {
            if let Some(steam) = entry.get("steam").and_then(|steam| steam.as_u64()) {
                return Ok(Some(steam as u32));
            }
            // Do not trust a cached negative: title matching may have improved
            // since the entry was written.
        }
    }
    let steam = search_steam_title(&title).await?;
    write_steam_id_cache(igdb_id, steam);
    Ok(steam)
}

fn steam_size_cache_path(appid: u32) -> std::path::PathBuf {
    steamtron_core::paths::layout()
        .cache_dir()
        .join("store/sizes")
        .join(format!("{appid}.json"))
}

#[tauri::command]
async fn steam_download_size(appid: u32) -> Result<u64, String> {
    let path = steam_size_cache_path(appid);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let fresh = value
                .get("at")
                .and_then(|at| at.as_u64())
                .map(|at| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_secs())
                        .unwrap_or(0);
                    now.saturating_sub(at) < 24 * 60 * 60
                })
                .unwrap_or(false);
            if fresh {
                if let Some(size) = value.get("size").and_then(|size| size.as_u64()) {
                    if size > 0 {
                        return Ok(size);
                    }
                }
            }
        }
    }
    let response = store_client()
        .get(format!("https://api.steamcmd.net/v1/info/{appid}"))
        .header("Accept", "application/json")
        .header("User-Agent", "steamtron-desktop")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Ok(0);
    }
    let payload: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let depots = payload
        .get("data")
        .and_then(|data| data.get(appid.to_string()))
        .and_then(|info| info.get("depots"))
        .and_then(|depots| depots.as_object());
    let mut total = 0u64;
    if let Some(depots) = depots {
        for (key, depot) in depots {
            if !key.chars().all(|character| character.is_ascii_digit()) {
                continue;
            }
            // Skip DLC and shared redistributable depots: the detail size is
            // for the base app, matching Steam's install size.
            if depot.get("dlcappid").is_some() || depot.get("sharedinstall").is_some() {
                continue;
            }
            let manifest = depot.get("manifests").and_then(|value| value.get("public"));
            let size = manifest
                .and_then(|value| value.get("size"))
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u64>().ok())
                .or_else(|| {
                    manifest
                        .and_then(|value| value.get("download"))
                        .and_then(|value| value.as_str())
                        .and_then(|value| value.parse::<u64>().ok())
                })
                .or_else(|| depot.get("maxsize").and_then(|value| value.as_u64()))
                .unwrap_or(0);
            total = total.saturating_add(size);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let _ = std::fs::write(&path, serde_json::json!({ "size": total, "at": now }).to_string());
    Ok(total)
}

#[tauri::command]
async fn remove_managed_game(game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    if managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .contains_key(&game_id)
    {
        return Err("Stop the game before removing it from the library.".into());
    }
    // Removing the entry while its content is downloading would orphan the
    // downloader and leave a stale Downloading state in the open window.
    let _ = download::cancel(&game_id);
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let mut unregistered = false;
    if let Some(registration) = game.steam.as_ref() {
        if let Ok(backend) = platform_backend() {
            if backend
                .verify(&registration.app_id.to_string())
                .map(|state| state.registered)
                .unwrap_or(false)
            {
                backend
                    .unregister(&registration.app_id.to_string())
                    .map_err(|error| error.to_string())?;
                unregistered = true;
            }
        }
    }
    #[cfg(any(windows, target_os = "linux"))]
    if let Err(error) = restore_real_path_layout(&game_id) {
        eprintln!(
            "SteamTron: could not remove the overlay layout for {}: {error}",
            game.title
        );
    }
    library.remove_game(&game_id);
    library.save().map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "title": game.title,
        "unregistered": unregistered,
    }))
}

#[tauri::command]
async fn unlink_managed_game(game_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    if managed_runs()
        .lock()
        .map_err(|_| "Game state lock failed.".to_string())?
        .contains_key(&game_id)
    {
        return Err("Stop the game before unlinking it.".into());
    }
    let _ = download::cancel(&game_id);
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    if game.installation.mode != steamtron_core::library::InstallMode::Linked {
        return Err("Only external linked games can be unlinked. Use Uninstall for managed games.".into());
    }
    let mut unregistered = false;
    if let Some(registration) = game.steam.as_ref() {
        if let Ok(backend) = platform_backend() {
            if backend
                .verify(&registration.app_id.to_string())
                .map(|state| state.registered)
                .unwrap_or(false)
            {
                backend
                    .unregister(&registration.app_id.to_string())
                    .map_err(|error| error.to_string())?;
                unregistered = true;
            }
        }
    }
    // Unlink removes only the launchers and Steam registration. The library
    // entry, metadata, artwork, and all game files stay; removal is explicit.
    game.launch_targets.clear();
    game.installation.confirmed = false;
    game.setup_completed_at = None;
    library.upsert_game(game.clone()).map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "title": game.title,
        "unregistered": unregistered,
        "library": library_json(&library),
    }))
}

#[tauri::command]
fn choose_prelaunch_script() -> Result<Option<serde_json::Value>, String> {
    require_auth()?;
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose pre-launch script")
        .pick_file()
    else {
        return Ok(None);
    };
    let sha256 = steamtron_core::prelaunch::approve(&path)?;
    Ok(Some(serde_json::json!({
        "path": path.display().to_string(),
        "sha256": sha256,
    })))
}

#[tauri::command]
fn set_managed_prelaunch(
    game_id: String,
    path: Option<String>,
    sha256: Option<String>,
) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    let path = path.unwrap_or_default();
    if path.trim().is_empty() {
        game.launch.prelaunch.clear();
        game.launch.prelaunch_sha256.clear();
    } else {
        let script = std::path::PathBuf::from(path.trim());
        let approved = sha256.unwrap_or_default();
        steamtron_core::prelaunch::verify(&script.display().to_string(), &approved)?;
        game.launch.prelaunch = script.display().to_string();
        game.launch.prelaunch_sha256 = approved.to_ascii_lowercase();
    }
    steamtron_library::managed::persist_game_settings(&mut library, &game)
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!(game))
}

#[tauri::command]
fn update_managed_launch_settings(
    game_id: String,
    proton: Option<String>,
    arguments: Option<Vec<String>>,
    environment: Option<std::collections::BTreeMap<String, String>>,
    prefix_mode: Option<String>,
) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let mut library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    if let Some(proton) = proton {
        let proton = proton.trim().to_owned();
        if !proton.is_empty() && !std::path::Path::new(&proton).exists() {
            return Err(format!("Proton runner does not exist: {proton}"));
        }
        game.launch.proton = proton.clone();
        game.installation.proton = proton;
    }
    if let Some(arguments) = arguments {
        game.launch.arguments = arguments;
    }
    if let Some(environment) = environment {
        game.launch.environment = environment;
    }
    if let Some(mode) = prefix_mode {
        let mode = mode.trim().to_owned();
        if mode != "steam" && mode != "umu" {
            return Err("prefix source must be steam or umu".into());
        }
        if mode == "steam" {
            let app_id = game
                .metadata_app_id
                .ok_or_else(|| "Steam prefix needs a Steam App ID".to_string())?;
            let steam_root = steam::steam_root().map_err(|error| error.to_string())?;
            game.installation.prefix = steam_root
                .join("steamapps")
                .join("compatdata")
                .join(app_id.to_string())
                .join("pfx");
        } else {
            let prefix = steamtron_core::library::drive_root_for(&game.installation.root)
                .and_then(|drive| steamtron_core::library::game_layout(&drive, &game).ok())
                .map(|layout| layout.prefix)
                .unwrap_or_else(|| {
                    let folder = steamtron_core::library::safe_folder(&game.title)
                        .unwrap_or_else(|_| game.id.clone());
                    steamtron_core::paths::layout().prefixes().join(folder)
                });
            game.installation.prefix = prefix;
        }
        game.launch.prefix_mode = mode;
    }
    library
        .upsert_game(game.clone())
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok(serde_json::json!(game))
}

fn managed_log_dir(game_id: &str) -> std::path::PathBuf {
    steamtron_core::paths::layout().diagnostics_for(game_id)
}

#[tauri::command]
fn managed_game_log(game_id: String) -> Result<serde_json::Value, String> {
    let directory = managed_log_dir(&game_id);
    let entries = std::fs::read_dir(&directory).map_err(|error| error.to_string())?;
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("play-") || !name.ends_with(".log") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().map(|(time, _)| modified > *time).unwrap_or(true) {
            newest = Some((modified, path));
        }
    }
    let Some((_, path)) = newest else {
        return Ok(serde_json::json!({ "path": "", "content": "" }));
    };
    let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
    let start = bytes.len().saturating_sub(64 * 1024);
    let content = String::from_utf8_lossy(&bytes[start..]).to_string();
    Ok(serde_json::json!({
        "path": path.display().to_string(),
        "content": content,
    }))
}

#[tauri::command]
fn clear_managed_game_logs(game_id: String) -> Result<usize, String> {
    let directory = managed_log_dir(&game_id);
    let Ok(entries) = std::fs::read_dir(&directory) else { return Ok(0) };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("play-") && name.ends_with(".log") {
            if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}


#[tauri::command]
fn prepare_managed_download(game_id: String, drive_id: String) -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    require_auth()?;
    let mut library = Library::load().map_err(|error| error.to_string())?;
    let mut game = library
        .game(&game_id)
        .cloned()
        .ok_or_else(|| format!("unknown game {game_id}"))?;
    if !game_process_pids(&game).is_empty() {
        return Err("Stop the game before downloading it.".into());
    }
    let drive = library
        .drives()
        .iter()
        .find(|drive| drive.id == drive_id)
        .cloned()
        .ok_or_else(|| "unknown drive".to_string())?;
    let layout = steamtron_core::library::game_layout(&drive.root, &game)
        .map_err(|error| error.to_string())?;
    game.installation.mode = steamtron_core::library::InstallMode::Managed;
    game.installation.root = layout.content;
    game.installation.prefix = layout.prefix;
    game.installation.manifest = layout.manifest;
    library.upsert_game(game).map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())?;
    Ok(library_json(&library))
}

#[tauri::command]
async fn start_managed_download(app: tauri::AppHandle, game_id: String, expected_size: Option<u64>) -> Result<download::DownloadState, String> {
    tauri::async_runtime::spawn_blocking(move || download::start(app, game_id, expected_size))
        .await
        .map_err(|error| format!("download task failed: {error}"))?
}

#[tauri::command]
fn cancel_managed_download(game_id: String) -> Result<(), String> {
    download::cancel(&game_id)
}

#[tauri::command]
fn pause_managed_download(game_id: String) -> Result<(), String> {
    download::pause(&game_id)
}

#[tauri::command]
fn resume_managed_download(game_id: String) -> Result<(), String> {
    download::resume(&game_id)
}

#[tauri::command]
fn managed_download_status(game_id: String) -> Option<download::DownloadState> {
    download::status(&game_id)
}


#[tauri::command]
fn detach_umutron_paths() -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let mut library = Library::load().map_err(|error| error.to_string())?;
    let detached = library.detach_umutron_paths();
    library.save().map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "detached": detached,
        "library": library_json(&library),
    }))
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use ksni::blocking::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};

    struct SteamTronTray {
        app: tauri::AppHandle,
        icons: Vec<ksni::Icon>,
    }

    impl ksni::Tray for SteamTronTray {
        const MENU_ON_ACTIVATE: bool = false;

        fn id(&self) -> String {
            "steamtron".into()
        }

        fn title(&self) -> String {
            "SteamTron".into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icons.clone()
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            super::show_main_window(&self.app);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            vec![
                StandardItem {
                    label: "Show SteamTron".into(),
                    activate: Box::new(|tray: &mut SteamTronTray| super::show_main_window(&tray.app)),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit SteamTron".into(),
                    activate: Box::new(|tray: &mut SteamTronTray| tray.app.exit(0)),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn setup(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
        let Some(image) = app.default_window_icon() else {
            return Ok(());
        };
        let rgba = image.rgba();
        let mut data = vec![0u8; rgba.len()];
        for (source, target) in rgba.chunks_exact(4).zip(data.chunks_exact_mut(4)) {
            target[0] = source[3];
            target[1] = source[0];
            target[2] = source[1];
            target[3] = source[2];
        }
        let tray = SteamTronTray {
            app: app.handle().clone(),
            icons: vec![ksni::Icon {
                width: image.width() as i32,
                height: image.height() as i32,
                data,
            }],
        };
        let handle = tray.spawn()?;
        std::mem::forget(handle);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn setup_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    linux_tray::setup(app)
}

#[cfg(target_os = "windows")]
fn setup_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show", "Show SteamTron", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit SteamTron", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut builder = TrayIconBuilder::with_id("steamtron")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn setup_tray(_app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}

#[tauri::command]
fn reconcile_registrations() -> Result<steamtron_library::managed::ReconcileReport, String> {
    let backend = platform_backend().map_err(|error| error.to_string())?;
    steamtron_library::managed::reconcile_registrations(&backend)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn add_managed_game(
    request: steamtron_library::managed::ManagedAddRequest,
) -> Result<steamtron_library::managed::ManagedAdded, String> {
    use steamtron_library::managed::ManifestProvider;

    if request.provider == ManifestProvider::Api {
        require_auth()?;
    }
    let backend = platform_backend().ok();
    let backend = backend.filter(|backend| {
        backend
            .status()
            .map(|status| status.ready)
            .unwrap_or(false)
    });
    // Manifest download and optional Steam registration are blocking; keep
    // them off the main thread so the window stays responsive.
    tauri::async_runtime::spawn_blocking(move || {
        let backend = backend.as_ref().map(|backend| backend as &dyn steamtron_register::RegistrationBackend);
        steamtron_library::managed::add_managed_game(request, backend)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("add task failed: {error}"))?
}

#[tauri::command]
fn registration_verify(appid: String) -> Result<steamtron_register::RegistrationState, String> {
    let backend = platform_backend().map_err(|error| error.to_string())?;
    backend.verify(&appid).map_err(|error| error.to_string())
}

#[tauri::command]
fn library_snapshot() -> Result<serde_json::Value, String> {
    use steamtron_core::library::Library;

    let library = Library::load().map_err(|error| error.to_string())?;
    #[cfg(any(windows, target_os = "linux"))]
    for game in library.games() {
        repair_real_path_junction(&game.id);
    }
    // Use the enriched projection: raw Game structs do not carry the live
    // `installed` flag, prefix state, or recent-play order the UI depends on.
    Ok(library_json(&library))
}

#[tauri::command]
fn library_remember_picker(key: String, folder: String) -> Result<(), String> {
    use steamtron_core::library::Library;

    let mut library = Library::load().map_err(|error| error.to_string())?;
    library
        .set_picker_folder(&key, folder)
        .map_err(|error| error.to_string())?;
    library.save().map_err(|error| error.to_string())
}


fn proton_install_child() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--proton-install") {
        return None;
    }
    let family = args.get(2)?;
    let tag = args.get(3)?;
    let name = args.get(4)?;
    let resume = args.get(5).map(String::as_str) == Some("--resume");
    Some(proton_sources::run_install(family, tag, name, resume))
}

/// Whether the current process has an elevated token.
#[cfg(windows)]
fn process_is_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Relaunch the GUI through Explorer, which starts it as the signed-in user.
///
/// The installer Finish page inherits the installer's elevated token. The UI
/// does not need elevation; game/runtime children elevate themselves. A marker
/// prevents a relaunch loop if Explorer cannot drop the token.
#[cfg(windows)]
fn relaunch_gui_non_elevated() -> bool {
    const MARKER: &str = "steamtron-user-launch.flag";
    let marker = std::env::temp_dir().join(MARKER);
    if !process_is_elevated() {
        let _ = std::fs::remove_file(&marker);
        return false;
    }
    if let Ok(metadata) = std::fs::metadata(&marker) {
        if metadata
            .modified()
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age < std::time::Duration::from_secs(120))
        {
            let _ = std::fs::remove_file(&marker);
            eprintln!("SteamTron: still elevated after relaunch; continuing");
            return false;
        }
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let _ = std::fs::write(&marker, b"1");
    if std::process::Command::new("explorer.exe")
        .arg(&exe)
        .spawn()
        .is_err()
    {
        let _ = std::fs::remove_file(&marker);
        return false;
    }
    eprintln!("SteamTron: relaunching the GUI as the signed-in user");
    true
}

fn main() {
    if let Some(code) = proton_install_child() {
        std::process::exit(code);
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if let Some(code) = try_overlay_wrapper() {
        std::process::exit(code);
    }
    #[cfg(windows)]
    if relaunch_gui_non_elevated() {
        std::process::exit(0);
    }
    #[cfg(target_os = "linux")]
    linux_desktop::configure_environment();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .setup(|app| {
            #[cfg(target_os = "linux")]
            {
                linux_desktop::setup_global_menu(app)?;
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.maximize();
                }
            }
            setup_tray(app)?;
            #[cfg(any(windows, target_os = "linux"))]
            ensure_all_real_path_layouts();
            std::thread::spawn(|| {
                let _ = download::resolve_smd();
            });
            std::thread::spawn(|| {
                steamtron_library::migrate_manifest_cache();
                steamtron_library::managed::cleanup_legacy_lua_files();
                steamtron_library::managed::organize_manifest_store();
                steamtron_library::managed::populate_missing_appmanifests();
                steamtron_library::discovery::backfill_drive_manifests();
                let _ = std::fs::remove_file(
                    steamtron_core::paths::layout()
                        .diagnostics()
                        .join("path-check.log"),
                );
                if let Ok(library) = steamtron_core::library::Library::load() {
                    for game in library.games() {
                        path_diagnostic(
                            "startup",
                            &game.installation.root,
                            &format!(
                                "id={} manifest={:?}",
                                game.id, game.installation.manifest
                            ),
                        );
                        let _ = steamtron_library::cache::backfill_from_global(game);
                        if let Some(appid) = game.metadata_app_id {
                            let _ = steamtron_library::updates::available_updates(&appid.to_string());
                        }
                    }
                }
            });
            download::restore(app.handle());
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            backend_status,
            export_game_backups,
            notify_task_result,
            pick_import_paths,
            import_game_metadata,
            game_artwork,
            search_games,
            add_game,
            import_game_file,
            remove_game,
            update_versions,
            update_pin,
            clear_update_pin,
            install_desktop_entry,
            repair_launch_options,
            repair_library_entries,
            restart_steam,
            steam_running,
            ensure_steam_running,
            profile_status,
            profile_login,
            profile_logout,
            doctor_report,
            repair_steam_library,
            sync_steam_library,
            list_games,
            list_fixes,
            auto_launch_targets,
            auto_pin_installed,
            reconcile_managed_installs,
            pick_launch_executable,
            add_launch_target,
            update_launch_target,
            remove_launch_target,
            play_game,
            play_steam_game,
            stop_game,
            game_running,
            windows_security_supported,
            windows_security_status,
            windows_security_apply,
            windows_security_remove,
            windows_security_repair,
            install_fixes,
            use_fixes_folder,
            open_fixes_folder,
            export_fixes,
            apply_launch_option,
            remove_fixes,
            library_snapshot,
            add_managed_game,
            play_managed,
            reconcile_registrations,
            quit_app,
            managed_game_size,
            verify_managed_files,
            backup_managed_game,
            restore_game_backup,
            move_managed_game,
            export_managed_saves,
            import_managed_saves,
            uninstall_managed_game,
            cancel_operation,
            regenerate_managed_manifests,
            generate_managed_appmanifest,
            steam_download_size,
            remove_managed_game,
            restore_managed_real_path,
            unlink_managed_game,
            detach_umutron_paths,
            update_managed_launch_settings,
            choose_prelaunch_script,
            set_managed_prelaunch,
            managed_game_log,
            start_managed_download,
            prepare_managed_download,
            cancel_managed_download,
            pause_managed_download,
            resume_managed_download,
            managed_download_status,
            clear_managed_game_logs,
            proton_tier,
            igdb_id_for,
            store_resolve_steam,
            store_resolve_steam_cached,
            fullscreen_state,
            toggle_fullscreen,
            set_ui_scale,
            reboot_system,
            shutdown_system,
            managed_artwork,
            igdb_store_status,
            open_igdb_connect,
            store_genres,
            store_cached_genres,
            store_cached_catalog,
            store_catalog,
            store_game,
            managed_dlc,
            set_managed_dlc,
            managed_dlc_state,
            managed_dlc_sizes,
            start_managed_dlc_download,
            app_details,
            app_version,
            update_library_settings,
            add_library_drive,
            scan_library_drive,
            available_library_drives,
            set_default_library_drive,
            remove_library_drive,
            diagnostics_summary,
            clear_diagnostics,
            proton_runners,
            umu_launcher_status,
            install_umu_launcher,
            proton_source_releases,
            install_proton_release,
            proton_install_states,
            resume_proton_install,
            pause_proton_install,
            cancel_proton_install,
            uninstall_proton_release,
            set_default_proton_runner,
            open_path,
            running_managed,
            stop_managed,
            managed_fixes,
            managed_fixes_status,
            export_managed_fixes,
            apply_managed_goldberg,
            apply_recommended_modules,
            remove_managed_goldberg,
            apply_managed_steamless,
            remove_managed_steamless,
            install_managed_fixes,
            remove_managed_fixes,
            pick_managed_executable,
            set_managed_launch_target,
            pick_managed_folder,
            link_managed_game,
            registration_verify,
            library_remember_picker,
        ])
        .run(tauri::generate_context!())
        .expect("error while running SteamTron");
}

#[cfg(test)]
mod artwork_title_tests {
    use super::*;

    #[test]
    fn edition_suffixes_match_the_base_game() {
        assert!(store_title_matches(
            "Batman: Arkham Asylum",
            "Batman: Arkham Asylum Game of the Year Edition"
        ));
        assert!(store_title_matches("Red Dead Redemption", "Red Dead Redemption"));
    }

    #[test]
    fn sequels_and_different_titles_do_not_match() {
        assert!(!store_title_matches("Red Dead Redemption", "Red Dead Redemption 2"));
        assert!(!store_title_matches("Uncharted 4: A Thief's End", "Uncharted: Legacy of Thieves Collection"));
        assert!(!store_title_matches("Batman: Arkham Asylum", "Batman: Arkham City"));
    }
}

#[cfg(test)]
mod backup_manifest_tests {
    use super::*;

    #[test]
    fn progress_reader_reports_incremental_chunks_and_honours_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("large.bin");
        std::fs::write(&path, vec![7u8; 1024 * 1024]).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let mut counted = 0u64;
        let mut calls = 0usize;
        {
            let mut reader = ProgressReader {
                inner: std::fs::File::open(&path).unwrap(),
                on_read: &mut |count| { counted += count; calls += 1; },
                cancelled: &cancelled,
            };
            let mut sink = std::io::sink();
            std::io::copy(&mut reader, &mut sink).unwrap();
        }
        assert_eq!(counted, 1024 * 1024);
        assert!(calls > 1);

        cancelled.store(true, Ordering::SeqCst);
        let mut reader = ProgressReader {
            inner: std::fs::File::open(&path).unwrap(),
            on_read: &mut |_| {},
            cancelled: &cancelled,
        };
        let mut buffer = [0u8; 16];
        assert!(std::io::Read::read(&mut reader, &mut buffer).is_err());
    }

    #[test]
    fn fixes_archive_name_matches_the_standalone_fixes_export() {
        assert_eq!(
            fixes_archive_name("Assassin's Creed Origins"),
            "Assassin's Creed Origins.tar"
        );
        assert_eq!(fixes_archive_name("A/B: C?"), "A B C.tar");
        assert_eq!(fixes_archive_name(""), "Game.tar");
    }

    #[test]
    fn legacy_bundle_wrapper_maps_to_the_installed_folder() {
        let mapped = restore_entry_names(
            "manifests/",
            TarComponentLayout::Bundle("Marvel's Spider-Man Miles Morales"),
            Path::new("manifests/Marvel's Spider-Man: Miles Morales/1817190.lua"),
            false,
        )
        .unwrap()
        .unwrap();
        let names: Vec<String> = mapped
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            ["manifests", "Marvel's Spider-Man Miles Morales", "1817190.lua"]
        );
    }

    #[test]
    fn bundle_directories_and_root_files_use_the_installed_folder() {
        // Wrapper and stray directories are skipped instead of being created.
        assert!(restore_entry_names(
            "fixes/",
            TarComponentLayout::Bundle("Installed Folder"),
            Path::new("fixes/Old: Wrapper"),
            true,
        )
        .unwrap()
        .is_none());
        assert!(restore_entry_names(
            "manifests/",
            TarComponentLayout::Bundle("Installed Folder"),
            Path::new("manifests/Installed Folder/Old: Wrapper"),
            true,
        )
        .unwrap()
        .is_none());
        let nested = restore_entry_names(
            "fixes/",
            TarComponentLayout::Bundle("Installed Folder"),
            Path::new("fixes/Old: Wrapper/steam_settings/steam_appid.txt"),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            nested,
            vec![
                std::ffi::OsString::from("fixes"),
                std::ffi::OsString::from("Installed Folder"),
                std::ffi::OsString::from("steam_settings"),
                std::ffi::OsString::from("steam_appid.txt"),
            ]
        );
        let direct = restore_entry_names(
            "fixes/",
            TarComponentLayout::Bundle("Installed Folder"),
            Path::new("fixes/steam_api64.dll"),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(direct.len(), 3);
        assert_eq!(direct.last(), Some(&std::ffi::OsString::from("steam_api64.dll")));
        assert!(restore_entry_names(
            "manifests/",
            TarComponentLayout::Bundle("Installed Folder"),
            Path::new("manifests/"),
            true,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn archive_layout_keeps_its_own_paths() {
        let names = restore_entry_names(
            "common/",
            TarComponentLayout::Archive,
            Path::new("common/Sample Game/bin/game.exe"),
            false,
        )
        .unwrap()
        .unwrap();
        let names: Vec<String> = names
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["common", "Sample Game", "bin", "game.exe"]);
        assert!(restore_entry_names(
            "common/",
            TarComponentLayout::Archive,
            Path::new("common/"),
            true,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn unsafe_archive_paths_are_rejected() {
        for path in ["../evil", "/etc/passwd", "other/file", ""] {
            assert!(
                restore_entry_names("common/", TarComponentLayout::Archive, Path::new(path), false).is_err(),
                "{path}"
            );
        }
        #[cfg(windows)]
        assert!(restore_entry_names(
            "common/",
            TarComponentLayout::Archive,
            Path::new("C:\\Windows\\system32\\drivers\\etc\\hosts"),
            false,
        )
        .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_invalid_names_are_reported_with_the_entry() {
        let error = restore_entry_names(
            "common/",
            TarComponentLayout::Archive,
            Path::new("common/Bad:Name/file.bin"),
            false,
        )
        .unwrap_err();
        assert!(error.contains("cannot create"), "{error}");
        assert!(error.contains("Bad:Name"), "{error}");
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_keeps_names_that_only_windows_rejects() {
        assert!(restore_entry_names(
            "common/",
            TarComponentLayout::Archive,
            Path::new("common/Bad:Name/file.bin"),
            false,
        )
        .is_ok());
    }

    #[test]
    fn backup_component_name_prefers_the_manifest_and_blocks_paths() {
        let manifest = serde_json::json!({
            "components": { "fixes": { "name": "Little Nightmares.tar" } }
        });
        assert_eq!(
            backup_component_name(&manifest, "fixes", "fixes.tar"),
            "Little Nightmares.tar"
        );
        let unsafe_name = serde_json::json!({
            "components": { "fixes": { "name": "../evil.tar" } }
        });
        assert_eq!(
            backup_component_name(&unsafe_name, "fixes", "fixes.tar"),
            "evil.tar"
        );
        assert_eq!(
            backup_component_name(&serde_json::json!({}), "fixes", "fixes.tar"),
            "fixes.tar"
        );
    }

    #[test]
    fn task_notification_titles_cover_success_and_failure() {
        assert_eq!(notification_summary("backup", true).0, "Backup complete");
        assert_eq!(notification_summary("backup", false).0, "Backup failed");
        assert_eq!(notification_summary("download", true).0, "Download complete");
        assert_eq!(notification_summary("library-import", false).0, "Import failed");
        assert_eq!(notification_summary("unknown", true).0, "Task complete");
        assert_eq!(truncate_notification("abcdef", 3), "abc…");
    }

    #[test]
    fn backup_size_and_free_space_are_reported() {
        assert_eq!(backup_size(1024 * 1024 * 1024), "1.0 GiB");
        let temp = tempfile::tempdir().unwrap();
        let available = available_space(temp.path()).expect("statvfs on a temp directory");
        assert!(available > 0);
        let error = check_backup_space(temp.path(), u64::MAX).unwrap_err();
        assert!(error.contains("Not enough free space"));
    }

    #[test]
    fn replacing_a_backup_keeps_the_new_tree_and_removes_the_previous() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("staging/Game");
        let final_path = temp.path().join("dest/Game");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(&final_path).unwrap();
        std::fs::write(package.join("new"), b"new").unwrap();
        std::fs::write(final_path.join("old"), b"old").unwrap();
        replace_backup_directory(&package, &final_path).unwrap();
        assert!(final_path.join("new").is_file());
        assert!(!final_path.join("old").exists());
        assert!(!temp.path().join("dest").read_dir().unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().contains(".previous-")
        }));
    }

    #[test]
    fn archive_component_writes_the_whole_file_and_finishes_at_100_percent() {
        use std::io::Read;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        let data = vec![9u8; 1024 * 1024];
        std::fs::write(source.join("large.bin"), &data).unwrap();
        let tar_path = temp.path().join("content.tar");
        let files = vec![(PathBuf::from("large.bin"), data.len() as u64)];
        let control = OperationControl {
            cancelled: Arc::new(AtomicBool::new(false)),
            pid: Arc::new(Mutex::new(None)),
        };
        let mut written = 0u64;
        let mut percents = Vec::new();
        let mut activities = Vec::new();
        archive_component(
            &source,
            &tar_path,
            "common/Sample",
            &[],
            &files,
            data.len() as u64,
            &mut written,
            data.len() as u64,
            &mut |percent, _, _, message| { percents.push(percent); activities.push(message.to_owned()); },
            &control,
        ).unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(percents.last().copied(), Some(100.0));
        assert!(activities.iter().any(|message| message.contains("Archiving large.bin")));
        let mut archive = tar::Archive::new(std::fs::File::open(&tar_path).unwrap());
        let mut restored = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy().ends_with("large.bin") {
                entry.read_to_end(&mut restored).unwrap();
            }
        }
        assert_eq!(restored, data);
    }

    #[test]
    fn backup_includes_lua_smd_lua_and_bundle_manifests() {
        let mut manifests = std::collections::BTreeMap::new();
        manifests.insert("42_1.manifest".to_owned(), vec![1, 2, 3]);
        let bundle = steamtron_library::Bundle {
            lua: "addappid(42,0,\"key\")\nsetManifestid(42,\"1\")\n".to_owned(),
            manifests,
        };
        let entries = backup_manifest_entries(
            Some(42),
            "42",
            None,
            Some(&bundle),
            Path::new("/nonexistent-game-root"),
            Path::new("/nonexistent-manifest-store"),
        );
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["42.lua", "42.smd.lua", "42_1.manifest"]);
        assert_eq!(entries.iter().find(|(name, _)| name == "42_1.manifest").unwrap().1, vec![1, 2, 3]);
    }
}

#[cfg(test)]
mod uninstall_tests {
    use super::*;
    use steamtron_core::library::{
        Artwork, Game, InstallMode, Installation, LaunchSettings, LaunchTarget, Library,
    };

    #[test]
    fn uninstall_removes_content_but_keeps_the_library_entry() {
        let temp = tempfile::tempdir().unwrap();
        let library_path = temp.path().join("library.json");
        let root = temp.path().join("game");
        std::fs::create_dir_all(&root).unwrap();
        let exe = root.join("game.exe");
        std::fs::write(&exe, b"exe").unwrap();

        let mut library = Library::open(&library_path).unwrap();
        let game = Game {
            id: "42".into(),
            title: "Sample Game".into(),
            metadata_app_id: None,
            metadata_source: None,
            installation: Installation {
                mode: InstallMode::Managed,
                root: root.clone(),
                prefix: temp.path().join("prefix"),
                proton: String::new(),
                manifest: temp.path().join("appmanifest_42.json"),
                confirmed: true,
            },
            steam: None,
            launch: LaunchSettings::default(),
            launch_targets: vec![LaunchTarget {
                id: "t1".into(),
                name: "Game".into(),
                executable: exe,
                arguments: Vec::new(),
                primary: true,
            }],
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: Some(1),
        };
        library.upsert_game(game).unwrap();
        library.save().unwrap();

        let (title, removed) = uninstall_managed_game_at(&library_path, "42").unwrap();
        assert_eq!(title, "Sample Game");
        assert!(removed);
        assert!(!root.exists());

        let library = Library::open(&library_path).unwrap();
        let game = library.game("42").expect("library entry stays after uninstall");
        assert!(!game.installation.confirmed);
        assert!(game.launch_targets.is_empty());
        assert!(game.setup_completed_at.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fixes_dll_overrides_collects_nested_dlls_and_preserves_existing() {
        let temp = tempfile::tempdir().unwrap();
        let fixes = temp.path().join("fixes");
        std::fs::create_dir_all(fixes.join("bin")).unwrap();
        std::fs::create_dir_all(fixes.join(".steamtron-meta")).unwrap();
        std::fs::write(fixes.join("steam_api64.dll"), b"dll").unwrap();
        std::fs::write(fixes.join("bin/uplay_r1_loader64.dll"), b"dll").unwrap();
        std::fs::write(fixes.join("lsteamclient.dll"), b"dll").unwrap();
        std::fs::write(fixes.join(".steamtron-meta/ignored.dll"), b"dll").unwrap();

        let overrides = fixes_dll_overrides(
            &fixes,
            Some(std::ffi::OsStr::new("steam_api64=n;winmm=n,b")),
        )
        .unwrap();
        assert_eq!(overrides, "steam_api64=n;winmm=n,b;uplay_r1_loader64=n,b");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn common_emulator_overrides_ignores_plain_steam_api_and_detects_codex() {
        let temp = tempfile::tempdir().unwrap();
        let plain = temp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("steam_api64.dll"), b"dll").unwrap();
        assert!(common_emulator_overrides(&plain, None).is_none());

        let cracked = temp.path().join("cracked");
        std::fs::create_dir_all(&cracked).unwrap();
        std::fs::write(cracked.join("steam_api64.dll"), b"dll").unwrap();
        std::fs::write(cracked.join("steamclient64.dll"), b"dll").unwrap();
        std::fs::write(cracked.join("codex64.dll"), b"dll").unwrap();
        std::fs::write(cracked.join("steam_emu.ini"), b"[Settings]").unwrap();

        let overrides = common_emulator_overrides(&cracked, None).unwrap().unwrap();
        assert_eq!(overrides, "codex64=n,b;steam_api64=n,b;steamclient64=n,b");
    }
}
