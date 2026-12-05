//! Portable overlay configuration with the Linux `fuse-overlayfs` backend.
//!
//! The overlay engine deliberately owns the game/fixes layout. Platform
//! backends only present that layout to the game process.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{
    LinuxOverlay, LinuxPrefixOverlay, check_platform_support, is_mounted, unmount_if_mounted,
};

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "windows")]
pub use windows::WindowsOverlay;

#[cfg(not(target_os = "linux"))]
pub fn check_platform_support() -> Result<(), OverlayError> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub type PlatformOverlay = LinuxOverlay;

#[cfg(target_os = "windows")]
pub type PlatformOverlay = WindowsOverlay;

/// Overlay failures that must be surfaced to the desktop UI or launcher.
#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("invalid game layout: {0}")]
    InvalidGame(String),
    #[error("overlay tool is missing: {0}")]
    ToolMissing(String),
    #[error("could not mount the fixes overlay: {0}")]
    MountFailed(String),
    #[error("could not unmount the fixes overlay: {0}")]
    UnmountFailed(String),
    #[error("overlay path already contains a live mount: {0}")]
    AlreadyMounted(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl OverlayError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// One game plus the fixes directory that should sit above it.
#[derive(Clone, Debug)]
pub struct OverlayGame {
    common: PathBuf,
    fixes: PathBuf,
    appid: Option<String>,
}

impl OverlayGame {
    pub fn new(
        common: impl Into<PathBuf>,
        fixes: impl Into<PathBuf>,
        appid: Option<impl Into<String>>,
    ) -> Result<Self, OverlayError> {
        let common = common.into();
        let fixes = fixes.into();
        let appid = appid.map(Into::into);

        if let Some(value) = appid.as_deref() {
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(OverlayError::InvalidGame(
                    "Steam App ID must be numeric".into(),
                ));
            }
        }

        let common = fs::canonicalize(&common).map_err(|error| OverlayError::io(&common, error))?;
        let fixes = fs::canonicalize(&fixes).map_err(|error| OverlayError::io(&fixes, error))?;
        if !common.is_dir() {
            return Err(OverlayError::InvalidGame(format!(
                "game directory is not a directory: {}",
                common.display()
            )));
        }
        if !fixes.is_dir() {
            return Err(OverlayError::InvalidGame(format!(
                "fixes directory is not a directory: {}",
                fixes.display()
            )));
        }
        if common == fixes || common.starts_with(&fixes) || fixes.starts_with(&common) {
            return Err(OverlayError::InvalidGame(
                "game and fixes directories must be separate".into(),
            ));
        }

        Ok(Self {
            common,
            fixes,
            appid,
        })
    }

    pub fn common(&self) -> &Path {
        &self.common
    }

    pub fn fixes(&self) -> &Path {
        &self.fixes
    }

    pub fn appid(&self) -> Option<&str> {
        self.appid.as_deref()
    }

    /// Stable identifier used for the persistent upper/work layers.
    pub fn key(&self) -> String {
        if let Some(appid) = self.appid.as_deref() {
            return appid.to_owned();
        }
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(self.common.as_os_str().as_encoded_bytes());
        digest.update(b"\0");
        digest.update(self.fixes.as_os_str().as_encoded_bytes());
        format!("{:x}", digest.finalize())[..16].to_owned()
    }

    /// Rewrite an absolute command argument from the game root or the fixes
    /// root to the merged root.
    ///
    /// Windows canonicalization yields verbatim `\\?\D:\...` paths while the
    /// launch arguments carry plain `D:\...`; compare without the verbatim
    /// prefix and case-insensitively there, or the rewrite silently no-ops and
    /// the game runs from the untouched content instead of the merged view.
    ///
    /// Fixes often ship their own launcher (for example RDR2's Razor1911
    /// `Launcher.exe`). Such a launcher lives in the fixes folder but still
    /// needs the merged view so the game content and every other fix are
    /// visible while it runs.
    pub fn rewrite_arg(&self, value: &str, merged: &Path) -> String {
        if let Some(rewritten) = rewrite_under(value, &self.common, merged)
            .or_else(|| rewrite_under(value, &self.fixes, merged))
        {
            return rewritten;
        }
        #[cfg(unix)]
        if let Some(canonical) = canonicalize_existing_prefix(Path::new(value)) {
            let text = canonical.to_string_lossy();
            if let Some(rewritten) = rewrite_under(&text, &self.common, merged)
                .or_else(|| rewrite_under(&text, &self.fixes, merged))
            {
                return rewritten;
            }
        }
        value.to_owned()
    }

    /// Rewrite a working directory if it is inside the game root or fixes.
    pub fn rewrite_cwd(&self, cwd: &Path, merged: &Path) -> PathBuf {
        PathBuf::from(self.rewrite_arg(&cwd.to_string_lossy(), merged))
    }
}

#[cfg(unix)]
fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut missing = Vec::new();
    let mut current = path;
    while let Some(name) = current.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            return None;
        };
        if let Ok(canonical) = fs::canonicalize(parent) {
            let mut result = canonical;
            for component in missing.into_iter().rev() {
                result.push(component);
            }
            return Some(result);
        }
        current = parent;
    }
    None
}

fn rewrite_under(value: &str, root: &Path, merged: &Path) -> Option<String> {
    let root_text = root.to_string_lossy();
    let root_text = root_text
        .strip_prefix(r"\\?\")
        .unwrap_or(&root_text)
        .trim_end_matches(['\\', '/']);
    if root_text.is_empty() {
        return None;
    }
    let value = value.strip_prefix(r"\\?\").unwrap_or(value);
    let head = value.get(..root_text.len())?;
    let tail = &value[root_text.len()..];
    let matches = if cfg!(windows) {
        head.eq_ignore_ascii_case(root_text)
    } else {
        head == root_text
    };
    if !matches || (!tail.is_empty() && !tail.starts_with(['\\', '/'])) {
        return None;
    }
    let merged_text = merged.to_string_lossy();
    let merged_text = merged_text.trim_end_matches(['\\', '/']);
    let rest = tail.trim_start_matches(['\\', '/']);
    Some(if rest.is_empty() {
        merged_text.to_owned()
    } else {
        format!("{merged_text}{}{rest}", std::path::MAIN_SEPARATOR)
    })
}

/// Per-user data root, matching the existing Python SteamTron layout.
pub fn default_data_home() -> PathBuf {
    if let Some(value) = std::env::var_os("STEAMTRON_DATA_HOME") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(value) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA")) {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(value) = std::env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/share")
}

/// Runtime directory owned by this process/session.
pub(crate) fn runtime_base() -> PathBuf {
    std::env::temp_dir().join(format!("steamtron-{}", user_id()))
}

#[cfg(unix)]
fn user_id() -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .unwrap_or(0)
}

#[cfg(not(unix))]
fn user_id() -> u32 {
    0
}

pub(crate) fn session_id() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Common runtime layout for the platform backend.
#[derive(Clone, Debug)]
pub struct OverlayLayout {
    pub upper: PathBuf,
    pub work: PathBuf,
    pub runtime: PathBuf,
    pub merged: PathBuf,
}

impl OverlayLayout {
    pub fn for_game(game: &OverlayGame, data_home: &Path) -> Self {
        let key = game.key();
        let id = session_id();
        let short_key = &key[..key.len().min(10)];
        let runtime = runtime_base().join(format!("{short_key}-{id}"));
        Self {
            upper: data_home.join("steamtron/upper").join(&key),
            work: data_home.join("steamtron/work").join(format!("{key}-{id}")),
            merged: runtime.join("merged"),
            runtime,
        }
    }

    pub fn prepare(&self) -> Result<(), OverlayError> {
        prepare_private_dir(&self.runtime)?;
        prepare_private_dir(&self.merged)?;
        prepare_private_dir(&self.upper)?;
        prepare_private_dir(&self.work)?;
        Ok(())
    }
}

pub(crate) fn prepare_private_dir(path: &Path) -> Result<(), OverlayError> {
    fs::create_dir_all(path).map_err(|error| OverlayError::io(path, error))?;
    if fs::symlink_metadata(path)
        .map_err(|error| OverlayError::io(path, error))?
        .file_type()
        .is_symlink()
    {
        return Err(OverlayError::InvalidGame(format!(
            "overlay directory is a symbolic link: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| OverlayError::io(path, error))?;
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod rewrite_tests {
    use super::*;

    fn game() -> OverlayGame {
        OverlayGame {
            common: PathBuf::from(r"\\?\D:\Lib\Game"),
            fixes: PathBuf::from(r"\\?\D:\Lib\fixes"),
            appid: Some("1".into()),
        }
    }

    #[test]
    fn rewrite_arg_maps_verbatim_game_root_to_merged_drive() {
        // canonicalize() yields `\\?\D:\...` while Play passes `D:\...`.
        assert_eq!(
            game().rewrite_arg(r"D:\Lib\Game\Atlas\Binaries\Win64\Game.exe", Path::new("S:\\")),
            r"S:\Atlas\Binaries\Win64\Game.exe"
        );
    }

    #[test]
    fn rewrite_arg_ignores_case_and_leaves_outside_paths_alone() {
        assert_eq!(
            game().rewrite_arg(r"d:\lib\game\Atlas\Game.exe", Path::new("S:\\")),
            r"S:\Atlas\Game.exe"
        );
        assert_eq!(
            game().rewrite_arg(r"E:\Other\Game.exe", Path::new("S:\\")),
            r"E:\Other\Game.exe"
        );
        assert_eq!(
            game().rewrite_arg(r"D:\Lib\GameData2\RDR2.exe", Path::new("S:\\")),
            r"D:\Lib\GameData2\RDR2.exe"
        );
    }

    #[test]
    fn rewrite_arg_maps_fixes_launchers_to_the_merged_drive() {
        assert_eq!(
            game().rewrite_arg(r"D:\Lib\fixes\Launcher.exe", Path::new("S:\\")),
            r"S:\Launcher.exe"
        );
        assert_eq!(
            game().rewrite_arg(r"\\?\D:\Lib\fixes\bin\Launcher.exe", Path::new("S:\\")),
            r"S:\bin\Launcher.exe"
        );
    }
}

#[cfg(all(test, unix))]
mod rewrite_unix_tests {
    use super::*;

    fn game() -> OverlayGame {
        OverlayGame {
            common: PathBuf::from("/mnt/games/Red Dead Redemption 2"),
            fixes: PathBuf::from("/mnt/library/steamtronapps/fixes/Red Dead Redemption 2"),
            appid: Some("1174180".into()),
        }
    }

    #[test]
    fn rewrite_arg_maps_game_and_fixes_paths_but_not_siblings() {
        let merged = Path::new("/tmp/steamtron/merged");
        assert_eq!(
            game().rewrite_arg(
                "/mnt/games/Red Dead Redemption 2/RDR2.exe",
                merged
            ),
            "/tmp/steamtron/merged/RDR2.exe"
        );
        assert_eq!(
            game().rewrite_arg(
                "/mnt/library/steamtronapps/fixes/Red Dead Redemption 2/Launcher.exe",
                merged
            ),
            "/tmp/steamtron/merged/Launcher.exe"
        );
        assert_eq!(
            game().rewrite_arg(
                "/mnt/library/steamtronapps/fixes/Red Dead Redemption 2 Backup/Launcher.exe",
                merged
            ),
            "/mnt/library/steamtronapps/fixes/Red Dead Redemption 2 Backup/Launcher.exe"
        );
    }

    #[test]
    fn rewrite_arg_resolves_symlinked_ancestors_to_merged() {
        let temp = tempfile::tempdir().unwrap();
        let real_root = temp.path().join("real");
        let common = real_root.join("common/Sample");
        let fixes = real_root.join("fixes/Sample");
        fs::create_dir_all(&common).unwrap();
        fs::create_dir_all(&fixes).unwrap();
        fs::write(fixes.join("Launcher.exe"), b"MZ").unwrap();

        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&real_root, &alias).unwrap();

        let game = OverlayGame::new(&common, &fixes, Some("42")).unwrap();
        let merged = temp.path().join("merged");
        assert_eq!(
            game.rewrite_arg(&alias.join("fixes/Sample/Launcher.exe").to_string_lossy(), &merged),
            merged.join("Launcher.exe").to_string_lossy()
        );
        assert_eq!(
            game.rewrite_arg(&alias.join("fixes/Sample/sub").to_string_lossy(), &merged),
            merged.join("sub").to_string_lossy()
        );
    }
}
