//! Launch planning for SteamTron-managed games.
//!
//! The plan is a plain process description: Proton runner, target executable,
//! arguments, environment and working directory. Nothing here mounts an
//! overlay; fixes overlays remain a separate phase.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::library::{Game, LaunchTarget};

use crate::process::hidden_command;
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("game has no launch target")]
    NoTarget,
    #[error("launch target does not exist: {0}")]
    MissingExecutable(PathBuf),
    #[error("game content folder does not exist: {0}")]
    MissingContent(PathBuf),
    #[error("{0} is not configured")]
    MissingRuntime(&'static str),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

impl LaunchPlan {
    /// Build a std process command; stdout/stderr handling stays with the caller.
    pub fn command(&self) -> std::process::Command {
        let mut command = hidden_command(&self.program);
        command.args(&self.arguments).current_dir(&self.cwd);
        command.envs(&self.environment);
        command
    }
}

pub fn primary_target(game: &Game) -> Option<&LaunchTarget> {
    game.launch_targets
        .iter()
        .find(|target| target.primary)
        .or_else(|| game.launch_targets.first())
}

const STEAMTRON_RUNNER_SPEC_PREFIX: &str = "steamtron-runner:";
const STEAM_PROTON_SPEC_PREFIX: &str = "steam-proton:";

fn normalize_slashes(raw: &str) -> String {
    raw.trim().replace('\\', "/")
}

fn proton_entry_in(dir: &Path) -> Option<PathBuf> {
    let nested = dir.join("proton");
    if nested.is_file() {
        Some(nested)
    } else if dir.is_dir() {
        Some(dir.to_path_buf())
    } else {
        None
    }
}

fn runner_dir_after<'a>(normalized: &'a str, marker: &str) -> Option<&'a str> {
    let idx = normalized.find(marker)?;
    let tail = &normalized[idx + marker.len()..];
    let dir = tail.split('/').find(|part| !part.is_empty())?;
    (!dir.is_empty()).then_some(dir)
}

/// Convert a local machine Proton path into a portable identifier for shared
/// drive manifests (`steamtron-runner:<dir>`, `steam-proton:<dir>`), avoiding
/// username- or `$HOME`-specific paths on external drives.
pub fn portable_proton_spec(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(STEAMTRON_RUNNER_SPEC_PREFIX)
        || trimmed.starts_with(STEAM_PROTON_SPEC_PREFIX)
    {
        return trimmed.to_owned();
    }
    let normalized = normalize_slashes(trimmed);
    if let Some(dir) = runner_dir_after(&normalized, "/steamtron/runners/") {
        return format!("{STEAMTRON_RUNNER_SPEC_PREFIX}{dir}");
    }
    if let Some(dir) = runner_dir_after(&normalized, "/steamapps/common/") {
        if dir.to_ascii_lowercase().contains("proton")
            || normalized.ends_with("/proton")
        {
            return format!("{STEAM_PROTON_SPEC_PREFIX}{dir}");
        }
    }
    if normalized.contains("/umutron/") {
        if let Some(dir) = runner_dir_after(&normalized, "/runners/") {
            let local_equivalent = crate::paths::layout().runners().join(dir);
            if proton_entry_in(&local_equivalent).is_some() {
                return format!("{STEAMTRON_RUNNER_SPEC_PREFIX}{dir}");
            }
        }
        return String::new();
    }
    trimmed.to_owned()
}

fn resolve_proton_spec_with(
    raw: &str,
    runners_root: &Path,
    steam_libraries: &[PathBuf],
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(name) = trimmed.strip_prefix(STEAMTRON_RUNNER_SPEC_PREFIX) {
        return proton_entry_in(&runners_root.join(name.trim()));
    }
    if let Some(name) = trimmed.strip_prefix(STEAM_PROTON_SPEC_PREFIX) {
        let name = name.trim();
        for lib in steam_libraries {
            if let Some(found) = proton_entry_in(&lib.join("common").join(name)) {
                return Some(found);
            }
        }
        return None;
    }
    let literal = Path::new(trimmed);
    if literal.exists() {
        return Some(literal.to_path_buf());
    }
    let normalized = normalize_slashes(trimmed);
    if let Some(name) = runner_dir_after(&normalized, "/steamtron/runners/") {
        if let Some(found) = proton_entry_in(&runners_root.join(name)) {
            return Some(found);
        }
    }
    if let Some(name) = runner_dir_after(&normalized, "/steamapps/common/") {
        for lib in steam_libraries {
            if let Some(found) = proton_entry_in(&lib.join("common").join(name)) {
                return Some(found);
            }
        }
    }
    if let Some(name) = runner_dir_after(&normalized, "/runners/") {
        if let Some(found) = proton_entry_in(&runners_root.join(name)) {
            return Some(found);
        }
    }
    None
}

/// Resolve a stored Proton runner (portable tag, current path, or relocated
/// user-home path) to an existing runner binary/directory on this machine.
pub fn resolve_proton_spec(raw: &str) -> Option<PathBuf> {
    let runners_root = crate::paths::layout().runners();
    let libraries = crate::steam::libraries().unwrap_or_default();
    resolve_proton_spec_with(raw, &runners_root, &libraries)
}

/// True when `raw` points to a user/machine-specific path (for example under
/// `/home/<user>` or `/umutron/`) or portable runner spec rather than a generic path.
pub fn is_portable_or_user_runner_spec(raw: &str) -> bool {
    let normalized = normalize_slashes(raw);
    normalized.starts_with(STEAMTRON_RUNNER_SPEC_PREFIX)
        || normalized.starts_with(STEAM_PROTON_SPEC_PREFIX)
        || normalized.starts_with("/home/")
        || normalized.starts_with("/Users/")
        || normalized.contains("/umutron/")
        || normalized.contains("/steamtron/runners/")
        || normalized.contains("/steamapps/common/")
}

/// Honour the globally selected Proton runner when a game has no working runner.
pub fn use_default_proton(game: &mut Game, default_proton: &str) {
    let has_working = proton_runner(game).is_some_and(|path| path.exists());
    if !has_working && !default_proton.is_empty() {
        game.launch.proton = resolve_proton_spec(default_proton)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| default_proton.to_owned());
    }
}

fn prefix_is_usable(prefix: &Path) -> bool {
    prefix.join("system.reg").is_file()
        || prefix.join("pfx/system.reg").is_file()
        || prefix.join("drive_c").is_dir()
        || prefix.join("pfx/drive_c").is_dir()
}

/// Resolve a stored launch target against the current library layout.
///
/// Imported libraries can hold absolute paths from another machine (for
/// example `/mnt/krunal/SteamLibrary/...` rewritten to `D:/mnt/krunal/...`).
/// The tail of the path after the folder named like the game root is re-rooted
/// onto `root`, so callers never depend on the raw string being valid.
pub fn resolve_executable(root: &Path, executable: &Path) -> Option<PathBuf> {
    if executable.is_file() {
        return Some(executable.to_path_buf());
    }
    if !executable.is_absolute() {
        let candidate = root.join(executable);
        return candidate.is_file().then_some(candidate);
    }
    let root_name = root.file_name()?;
    for ancestor in executable.ancestors().skip(1) {
        if ancestor.file_name() != Some(root_name) {
            continue;
        }
        let suffix = executable.strip_prefix(ancestor).ok()?;
        let candidate = root.join(suffix);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let candidate = root.join(executable.file_name()?);
    candidate.is_file().then_some(candidate)
}

fn proton_runner(game: &Game) -> Option<PathBuf> {
    for value in [&game.launch.proton, &game.installation.proton] {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resolved) = resolve_proton_spec(trimmed) {
            return Some(resolved);
        }
        let raw = Path::new(trimmed);
        if raw.exists() {
            return Some(raw.to_path_buf());
        }
    }
    None
}

/// Launch options saved on the game plus the selected target's arguments.
///
/// `launch_options` in the appmanifest is the game-level list edited in Game
/// Settings; it must reach the process, not only the library file.
fn combined_launch_arguments(game: &Game, target: &LaunchTarget) -> Vec<String> {
    let mut arguments = game.launch.arguments.clone();
    arguments.extend(target.arguments.iter().cloned());
    arguments
}

/// Plan a native Windows launch for one managed game.
#[cfg(target_os = "windows")]
pub fn managed_launch_plan(
    game: &Game,
    target: &LaunchTarget,
    _steam_root: &Path,
) -> Result<LaunchPlan, RuntimeError> {
    let root = &game.installation.root;
    if !root.is_dir() {
        return Err(RuntimeError::MissingContent(root.clone()));
    }
    let executable = resolve_executable(root, &target.executable)
        .ok_or_else(|| RuntimeError::MissingExecutable(target.executable.clone()))?;
    let environment = game.launch.environment.clone();
    Ok(LaunchPlan {
        program: executable,
        arguments: combined_launch_arguments(game, target),
        environment,
        cwd: root.clone(),
    })
}

/// Normalize a prefix path for `STEAM_COMPAT_DATA_PATH`.
///
/// Steam-mode prefixes are sometimes stored pointing at the inner `pfx`
/// directory (`.../compatdata/<appid>/pfx`), while Proton expects the parent
/// compatdata root and appends `pfx` itself.
pub fn compat_data_path(prefix: &Path) -> PathBuf {
    if prefix.file_name().and_then(|name| name.to_str()) == Some("pfx") {
        if let Some(parent) = prefix.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    prefix.to_path_buf()
}

/// Resolve the Proton directory expected by `umu-run`'s `PROTONPATH`.
pub fn proton_dir(proton: &Path) -> PathBuf {
    if proton.is_dir() {
        return proton.to_path_buf();
    }
    if proton.file_name().and_then(|name| name.to_str()) == Some("proton") || proton.is_file() {
        if let Some(parent) = proton.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    proton.to_path_buf()
}

/// Resolve the compatdata root directory expected by `umu-run`'s `WINEPREFIX`.
///
/// `umu-run`'s `setup_pfx` treats `WINEPREFIX` as `compat_path` and looks for
/// `pfx/` inside it. Passing `.../pfx` instead causes `umu-run` to look for
/// `.../pfx/pfx` and fail when symlinking `.` on filesystems like `ntfs3`.
pub fn wine_prefix_path(prefix: &Path) -> PathBuf {
    compat_data_path(prefix)
}

#[cfg(unix)]
fn current_unix_username() -> Option<String> {
    unsafe {
        let pwd = libc::getpwuid(libc::geteuid());
        if !pwd.is_null() && !(*pwd).pw_name.is_null() {
            if let Ok(name) = std::ffi::CStr::from_ptr((*pwd).pw_name).to_str() {
                if !name.is_empty() {
                    return Some(name.to_owned());
                }
            }
        }
    }
    std::env::var("USER")
        .ok()
        .filter(|name| !name.is_empty())
}

#[cfg(unix)]
fn ensure_symlink_or_dir(link: &Path, target: &str) -> std::io::Result<()> {
    if link.exists() || fs::symlink_metadata(link).is_ok() {
        return Ok(());
    }
    if std::os::unix::fs::symlink(target, link).is_ok() {
        return Ok(());
    }
    // Non-POSIX mounts such as Linux `ntfs3` reject relative symlinks with
    // ENOENT; creating a real directory satisfies `umu_run.setup_pfx`.
    fs::create_dir_all(link)
}

/// Prepare `compat_path` so `umu_run.setup_pfx` works on POSIX and NTFS mounts.
///
/// On `ntfs3` drives shared with Windows, `umu-run`'s relative symlinks
/// (`pfx -> .` and `users/<user> -> steamuser`) fail with `ENOENT`. Ensuring
/// `pfx/` and both user directories exist avoids `umu_run.setup_pfx` failing
/// on symlink creation while keeping Wine/Proton prefix data in `pfx/`.
#[cfg(not(target_os = "windows"))]
pub fn prepare_umu_prefix(compat_path: &Path) -> Result<(), RuntimeError> {
    let io_err = |path: &Path, source: std::io::Error| RuntimeError::Io {
        path: path.to_path_buf(),
        source,
    };
    fs::create_dir_all(compat_path).map_err(|error| io_err(compat_path, error))?;
    let pfx = compat_path.join("pfx");
    // Preserve flat Wine prefixes (`drive_c` directly inside `compat_path`)
    // when they live on POSIX filesystems where `umu-run` manages `pfx -> .`.
    if !pfx.exists() && compat_path.join("drive_c").is_dir() {
        return Ok(());
    }
    fs::create_dir_all(&pfx).map_err(|error| io_err(&pfx, error))?;
    #[cfg(unix)]
    {
        let users_dir = pfx.join("drive_c").join("users");
        let steamuser = users_dir.join("steamuser");
        let unixuser = current_unix_username();
        let wineuser = unixuser
            .as_deref()
            .filter(|name| *name != "steamuser")
            .map(|name| users_dir.join(name));
        let wineuser_exists = wineuser.as_ref().is_some_and(|path| path.is_dir());
        if !steamuser.is_dir() && !wineuser_exists {
            fs::create_dir_all(&steamuser).map_err(|error| io_err(&steamuser, error))?;
        }
        if let (Some(name), Some(user_dir)) = (unixuser.as_deref(), wineuser.as_ref()) {
            if steamuser.is_dir() && !user_dir.exists() {
                ensure_symlink_or_dir(user_dir, "steamuser")
                    .map_err(|error| io_err(user_dir, error))?;
            } else if user_dir.is_dir() && !steamuser.exists() {
                ensure_symlink_or_dir(&steamuser, name)
                    .map_err(|error| io_err(&steamuser, error))?;
            }
        }
    }
    Ok(())
}

/// Build the UMU `GAMEID` identifier used for `umu-database` / `protonfixes`.
pub fn umu_game_id(game: &Game) -> String {
    match game.metadata_app_id {
        Some(app_id) => format!("umu-{app_id}"),
        // Use a `umu-` prefixed default rather than `"0"` because ProtonFixes
        // splits `GAMEID` on `-` and indexes the second token unconditionally.
        None => "umu-default".to_owned(),
    }
}

/// Append read-write directories to `PRESSURE_VESSEL_FILESYSTEMS_RW`.
pub fn merge_pressure_vessel_rw(existing: Option<&str>, paths: &[&Path]) -> Option<String> {
    let mut entries = Vec::new();
    if let Some(raw) = existing {
        for part in raw.split(':') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !entries.iter().any(|entry| entry == trimmed) {
                entries.push(trimmed.to_owned());
            }
        }
    }
    for path in paths {
        let text = path.display().to_string();
        if !text.is_empty() && !entries.iter().any(|entry| entry == &text) {
            entries.push(text);
        }
    }
    (!entries.is_empty()).then(|| entries.join(":"))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Locate an installed `umu-run` executable from override, managed tools, or `PATH`.
#[cfg(not(target_os = "windows"))]
pub fn find_umu_run() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("STEAMTRON_UMU_RUN") {
        let candidate = PathBuf::from(override_path);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    let managed = crate::paths::layout().umu_run();
    if is_executable_file(&managed) {
        return Some(managed);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path_var) {
            let candidate = directory.join("umu-run");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Populate `umu-run` container, runtime, and database lookup environment keys.
#[cfg(not(target_os = "windows"))]
pub fn apply_umu_environment(
    environment: &mut BTreeMap<String, String>,
    game: &Game,
    proton: &Path,
    rw_paths: &[&Path],
) -> Result<PathBuf, RuntimeError> {
    let steam_mode = game.launch.prefix_mode == "steam";
    let wine_prefix = wine_prefix_path(&game.installation.prefix);
    prepare_umu_prefix(&wine_prefix)?;
    environment.insert(
        "PROTONPATH".into(),
        proton_dir(proton).display().to_string(),
    );
    environment.insert("WINEPREFIX".into(), wine_prefix.display().to_string());
    environment
        .entry("PROTON_VERB".into())
        .or_insert_with(|| "waitforexitandrun".into());
    environment
        .entry("GAMEID".into())
        .or_insert_with(|| umu_game_id(game));
    if game.metadata_app_id.is_some() || steam_mode {
        environment
            .entry("STORE".into())
            .or_insert_with(|| "steam".into());
    }
    environment
        .entry("UMU_LOG".into())
        .or_insert_with(|| "1".into());
    let existing_rw = environment.get("PRESSURE_VESSEL_FILESYSTEMS_RW").cloned();
    if let Some(merged_rw) = merge_pressure_vessel_rw(existing_rw.as_deref(), rw_paths) {
        environment.insert("PRESSURE_VESSEL_FILESYSTEMS_RW".into(), merged_rw);
    }
    Ok(wine_prefix)
}

/// Plan a `umu-run` containerized Proton launch for one managed game.
#[cfg(not(target_os = "windows"))]
pub fn managed_umu_launch_plan(
    game: &Game,
    target: &LaunchTarget,
    steam_root: &Path,
    umu_run: &Path,
) -> Result<LaunchPlan, RuntimeError> {
    let mut plan = managed_launch_plan(game, target, steam_root)?;
    let root = game.installation.root.as_path();
    apply_umu_environment(&mut plan.environment, game, &plan.program, &[root])?;
    plan.program = umu_run.to_path_buf();
    if plan.arguments.first().map(String::as_str) == Some("waitforexitandrun") {
        plan.arguments.remove(0);
    }
    Ok(plan)
}

/// Plan a Steam-free Proton launch for one managed game.
#[cfg(not(target_os = "windows"))]
pub fn managed_launch_plan(
    game: &Game,
    target: &LaunchTarget,
    steam_root: &Path,
) -> Result<LaunchPlan, RuntimeError> {
    let root = &game.installation.root;
    if !root.is_dir() {
        return Err(RuntimeError::MissingContent(root.clone()));
    }
    let executable = resolve_executable(root, &target.executable)
        .ok_or_else(|| RuntimeError::MissingExecutable(target.executable.clone()))?;
    let proton = proton_runner(game).ok_or(RuntimeError::MissingRuntime("Proton runner"))?;
    // UmuTron/Steam runners are directories containing the real `proton`
    // launcher; accept either form.
    let proton = if proton.is_dir() {
        let nested = proton.join("proton");
        if !nested.is_file() {
            return Err(RuntimeError::MissingRuntime("Proton runner"));
        }
        nested
    } else {
        proton.to_path_buf()
    };
    if !proton.is_file() {
        return Err(RuntimeError::MissingRuntime("Proton runner"));
    }
    let prefix = &game.installation.prefix;
    if prefix.as_os_str().is_empty() {
        return Err(RuntimeError::MissingRuntime("game prefix"));
    }
    if game.launch.prefix_mode == "steam"
        && crate::steam::steam_root().is_err()
        && !prefix_is_usable(prefix)
    {
        return Err(RuntimeError::MissingRuntime("Steam installation"));
    }
    let compat_path = compat_data_path(prefix);
    fs::create_dir_all(&compat_path).map_err(|error| RuntimeError::Io {
        path: compat_path.clone(),
        source: error,
    })?;

    let mut arguments = vec![
        "waitforexitandrun".to_owned(),
        executable.display().to_string(),
    ];
    arguments.extend(combined_launch_arguments(game, target));

    let mut environment = game.launch.environment.clone();
    environment.insert(
        "STEAM_COMPAT_DATA_PATH".into(),
        compat_path.display().to_string(),
    );
    environment.insert(
        "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
        steam_root.display().to_string(),
    );
    if let Some(app_id) = game.metadata_app_id {
        environment.insert("SteamAppId".into(), app_id.to_string());
        environment.insert("SteamGameId".into(), app_id.to_string());
        if game.launch.prefix_mode == "steam" {
            let app_id = app_id.to_string();
            environment.insert("STEAM_COMPAT_APP_ID".into(), app_id.clone());
            environment.insert("SteamPath".into(), steam_root.display().to_string());
            environment.insert("SteamOverlayGameId".into(), app_id);
            environment.insert("STORE".into(), "steam".into());
        }
    }
    Ok(LaunchPlan {
        program: proton.to_path_buf(),
        arguments,
        environment,
        cwd: root.clone(),
    })
}


/// Send SIGTERM (or SIGKILL) to the process group started for a game.
#[cfg(unix)]
pub fn terminate_process_group(pid: u32, force: bool) -> Result<(), RuntimeError> {
    let signal = if force { "-KILL" } else { "-TERM" };
    let status = hidden_command("kill")
        .args([signal, &format!("-{pid}")])
        .status()
        .map_err(|error| RuntimeError::Io {
            path: PathBuf::from("kill"),
            source: error,
        })?;
    if !status.success() {
        return Err(RuntimeError::Io {
            path: PathBuf::from("kill"),
            source: std::io::Error::other(format!("kill {signal} exited with {status}")),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn terminate_process_group(_pid: u32, _force: bool) -> Result<(), RuntimeError> {
    Err(RuntimeError::MissingRuntime("process supervision"))
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamLaunchPlan {
    pub program: PathBuf,
    pub arguments: Vec<String>,
}

/// Plan a launch through the Steam client (`steam -applaunch <id>`).
pub fn steam_launch_plan(app_id: u32, steam_root: &Path) -> SteamLaunchPlan {
    let program = if steam_root.join("steam.sh").is_file() {
        steam_root.join("steam.sh")
    } else if steam_root.join("steam").is_file() {
        steam_root.join("steam")
    } else {
        PathBuf::from("steam")
    };
    SteamLaunchPlan {
        program,
        arguments: vec!["-applaunch".to_owned(), app_id.to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Artwork, Installation, InstallMode, LaunchSettings};

    fn game(root: &Path, proton: &Path, prefix: &Path) -> Game {
        Game {
            id: "42".into(),
            title: "Sample".into(),
            metadata_app_id: Some(42),
            metadata_source: None,
            installation: Installation {
                mode: InstallMode::Managed,
                root: root.to_path_buf(),
                prefix: prefix.to_path_buf(),
                proton: proton.display().to_string(),
                manifest: PathBuf::new(),
                confirmed: true,
            },
            steam: None,
            launch: LaunchSettings::default(),
            launch_targets: vec![LaunchTarget {
                id: "t1".into(),
                name: "Sample".into(),
                executable: PathBuf::from("Sample.exe"),
                arguments: vec!["-windowed".into()],
                primary: true,
            }],
            fixes_enabled: true,
            artwork: Artwork::default(),
            setup_completed_at: None,
        }
    }


    #[test]
    fn combines_game_and_target_launch_arguments() {
        let mut sample = game(
            Path::new("/tmp"),
            Path::new("/tmp/proton"),
            Path::new("/tmp/prefix"),
        );
        sample.launch.arguments = vec!["-nolauncher".into()];
        let target = primary_target(&sample).unwrap().clone();
        assert_eq!(
            combined_launch_arguments(&sample, &target),
            vec!["-nolauncher".to_owned(), "-windowed".to_owned()]
        );
    }

    #[test]
    fn default_proton_fills_an_unset_game() {
        let mut sample = game(
            Path::new("/tmp"),
            Path::new("/tmp/proton"),
            Path::new("/tmp/prefix"),
        );
        sample.launch.proton.clear();
        sample.installation.proton.clear();
        use_default_proton(&mut sample, "/runners/proton");
        assert_eq!(sample.launch.proton, "/runners/proton");
    }

    #[cfg(unix)]
    #[test]
    fn terminates_a_process_group() {
        use std::os::unix::process::CommandExt;

        let mut child = hidden_command("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        terminate_process_group(child.id(), false).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success(), "SIGTERM ends the sleep");
    }


    #[test]
    fn steam_launch_uses_the_client_binary() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("steam.sh"), b"#!/bin/sh\n").unwrap();
        let plan = steam_launch_plan(42, temp.path());
        assert_eq!(plan.program, temp.path().join("steam.sh"));
        assert_eq!(plan.arguments, vec!["-applaunch".to_owned(), "42".to_owned()]);

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(steam_launch_plan(7, empty.path()).program, PathBuf::from("steam"));
    }


    #[test]
    fn resolves_a_proton_runner_directory() {
        let temp = tempfile::tempdir().unwrap();
        let runner = temp.path().join("runner");
        fs::create_dir_all(&runner).unwrap();
        let proton = runner.join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&proton, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        let game = game(&root, &runner, &temp.path().join("prefix"));
        let plan = managed_launch_plan(&game, primary_target(&game).unwrap(), temp.path()).unwrap();
        assert_eq!(plan.program, proton);
    }

    #[test]
    fn plans_proton_with_prefix_and_app_id() {
        let temp = tempfile::tempdir().unwrap();
        let proton = temp.path().join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        let prefix = temp.path().join("compatdata/Sample");
        let steam_root = temp.path().join("Steam");
        let game = game(&root, &proton, &prefix);
        let plan = managed_launch_plan(&game, primary_target(&game).unwrap(), &steam_root).unwrap();
        assert_eq!(plan.program, proton);
        assert_eq!(
            plan.arguments,
            vec![
                "waitforexitandrun".to_owned(),
                root.join("Sample.exe").display().to_string(),
                "-windowed".to_owned()
            ]
        );
        assert_eq!(plan.cwd, root);
        assert_eq!(
            plan.environment.get("STEAM_COMPAT_DATA_PATH").unwrap(),
            &prefix.display().to_string()
        );
        assert_eq!(plan.environment.get("SteamAppId").unwrap(), "42");
        assert!(prefix.is_dir(), "the prefix is created before launch");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn preserves_game_environment_and_normalizes_pfx_compatdata() {
        let temp = tempfile::tempdir().unwrap();
        let proton = temp.path().join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        let compat = temp.path().join("compatdata/42");
        let pfx = compat.join("pfx");
        let mut sample = game(&root, &proton, &pfx);
        sample
            .launch
            .environment
            .insert("PROTON_DISABLE_LSTEAMCLIENT".into(), "1".into());
        sample
            .launch
            .environment
            .insert("WINEDLLOVERRIDES".into(), "steam_api64=n,b".into());
        let plan = managed_launch_plan(&sample, primary_target(&sample).unwrap(), temp.path()).unwrap();
        assert_eq!(
            plan.environment.get("PROTON_DISABLE_LSTEAMCLIENT").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            plan.environment.get("WINEDLLOVERRIDES").map(String::as_str),
            Some("steam_api64=n,b")
        );
        assert_eq!(
            plan.environment.get("STEAM_COMPAT_DATA_PATH").unwrap(),
            &compat.display().to_string()
        );
    }

    #[test]
    fn reports_missing_executable_and_content() {
        let temp = tempfile::tempdir().unwrap();
        let proton = temp.path().join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        let mut game = game(&root, &proton, &temp.path().join("prefix"));
        let target = primary_target(&game).unwrap().clone();
        assert!(matches!(
            managed_launch_plan(&game, &target, temp.path()),
            Err(RuntimeError::MissingExecutable(_))
        ));
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(matches!(
            managed_launch_plan(&game, &target, temp.path()),
            Err(RuntimeError::MissingContent(_))
        ));
        game.launch.proton.clear();
        game.installation.proton.clear();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        assert!(matches!(
            managed_launch_plan(&game, &target, temp.path()),
            Err(RuntimeError::MissingRuntime("Proton runner"))
        ));
    }

    #[test]
    fn recognizes_an_existing_prefix_without_steam() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!prefix_is_usable(temp.path()));
        fs::create_dir_all(temp.path().join("pfx/drive_c")).unwrap();
        fs::write(temp.path().join("pfx/system.reg"), b"").unwrap();
        assert!(prefix_is_usable(temp.path()));
    }

    #[test]
    fn rebases_an_absolute_target_to_the_managed_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("SteamTronLibrary/common/Sample");
        fs::create_dir_all(root.join("Bin")).unwrap();
        fs::write(root.join("Bin/Game.exe"), b"MZ").unwrap();
        // A Windows import stores the old drive path (`D:/mnt/...`); a Unix
        // one has no drive. Both must re-root onto the current library.
        let old = if cfg!(windows) {
            PathBuf::from("D:/mnt/old/SteamLibrary/steamapps/common/Sample/Bin/Game.exe")
        } else {
            PathBuf::from("/mnt/old/SteamLibrary/steamapps/common/Sample/Bin/Game.exe")
        };
        assert_eq!(resolve_executable(&root, &old), Some(root.join("Bin/Game.exe")));
    }

    #[test]
    fn primary_target_wins() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        let proton = temp.path().join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        let mut game = game(&root, &proton, &temp.path().join("prefix"));
        game.launch_targets = vec![
            LaunchTarget {
                id: "t1".into(),
                name: "Launcher".into(),
                executable: PathBuf::from("launcher.exe"),
                arguments: Vec::new(),
                primary: false,
            },
            LaunchTarget {
                id: "t2".into(),
                name: "Game".into(),
                executable: PathBuf::from("game.exe"),
                arguments: Vec::new(),
                primary: true,
            },
        ];
        assert_eq!(primary_target(&game).unwrap().id, "t2");
        game.launch_targets[1].primary = false;
        assert_eq!(primary_target(&game).unwrap().id, "t1");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn umu_launch_plan_sets_protonpath_wineprefix_and_gameid() {
        let temp = tempfile::tempdir().unwrap();
        let proton_root = temp.path().join("GE-Proton11-16");
        fs::create_dir_all(&proton_root).unwrap();
        let proton = proton_root.join("proton");
        fs::write(&proton, b"#!/bin/sh\n").unwrap();
        let umu = temp.path().join("umu-run");
        fs::write(&umu, b"#!/bin/sh\n").unwrap();
        let root = temp.path().join("common/Sample");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Sample.exe"), b"MZ").unwrap();
        let prefix = temp.path().join("compatdata/Sample");
        fs::create_dir_all(prefix.join("pfx")).unwrap();
        let mut sample = game(&root, &proton, &prefix);
        sample.launch.environment.insert("PRESSURE_VESSEL_FILESYSTEMS_RW".into(), "/custom".into());

        let plan = managed_umu_launch_plan(&sample, primary_target(&sample).unwrap(), temp.path(), &umu).unwrap();
        assert_eq!(plan.program, umu);
        assert_eq!(
            plan.arguments,
            vec![
                root.join("Sample.exe").display().to_string(),
                "-windowed".to_owned(),
            ]
        );
        assert_eq!(
            plan.environment.get("PROTONPATH").map(String::as_str),
            Some(proton_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            plan.environment.get("WINEPREFIX").map(String::as_str),
            Some(prefix.to_string_lossy().as_ref())
        );
        assert!(prefix.join("pfx").is_dir(), "pfx dir must be prepared for umu-run");
        assert!(
            prefix.join("pfx/drive_c/users/steamuser").is_dir(),
            "steamuser directory must exist before umu setup_pfx"
        );
        assert_eq!(plan.environment.get("GAMEID").map(String::as_str), Some("umu-42"));
        assert_eq!(plan.environment.get("STORE").map(String::as_str), Some("steam"));
        assert_eq!(plan.environment.get("PROTON_VERB").map(String::as_str), Some("waitforexitandrun"));
        assert_eq!(
            plan.environment.get("PRESSURE_VESSEL_FILESYSTEMS_RW").map(String::as_str),
            Some(format!("/custom:{}", root.display()).as_str())
        );
    }

    #[test]
    fn portable_proton_spec_strips_user_home_and_resolves_across_users() {
        let temp = tempfile::tempdir().unwrap();
        let bob_runners = temp.path().join("bob/.local/share/steamtron/runners");
        let bob_proton_dir = bob_runners.join("GE-Proton11-16");
        fs::create_dir_all(&bob_proton_dir).unwrap();
        let bob_proton = bob_proton_dir.join("proton");
        fs::write(&bob_proton, b"#!/bin/sh\n").unwrap();

        let bob_steam = temp.path().join("bob/.local/share/Steam/steamapps");
        let bob_steam_proton = bob_steam.join("common/Proton - Experimental/proton");
        fs::create_dir_all(bob_steam_proton.parent().unwrap()).unwrap();
        fs::write(&bob_steam_proton, b"#!/bin/sh\n").unwrap();

        assert_eq!(
            portable_proton_spec("/home/alice/.local/share/steamtron/runners/GE-Proton11-16/proton"),
            "steamtron-runner:GE-Proton11-16"
        );
        assert_eq!(
            portable_proton_spec("/home/alice/.local/share/Steam/steamapps/common/Proton - Experimental/proton"),
            "steam-proton:Proton - Experimental"
        );
        assert_eq!(
            portable_proton_spec("/home/alice/.local/share/umutron/proton-manager/runners/gone-runner"),
            ""
        );

        assert_eq!(
            resolve_proton_spec_with("steamtron-runner:GE-Proton11-16", &bob_runners, &[bob_steam.clone()]),
            Some(bob_proton.clone())
        );
        assert_eq!(
            resolve_proton_spec_with(
                "/home/alice/.local/share/steamtron/runners/GE-Proton11-16/proton",
                &bob_runners,
                &[bob_steam.clone()]
            ),
            Some(bob_proton)
        );
        assert_eq!(
            resolve_proton_spec_with("steam-proton:Proton - Experimental", &bob_runners, &[bob_steam.clone()]),
            Some(bob_steam_proton.clone())
        );
        assert_eq!(
            resolve_proton_spec_with(
                "/home/alice/.local/share/Steam/steamapps/common/Proton - Experimental/proton",
                &bob_runners,
                &[bob_steam]
            ),
            Some(bob_steam_proton)
        );
    }
}
