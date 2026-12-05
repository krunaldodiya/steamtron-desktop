//! Linux backend: `fuse-overlayfs` with a persistent per-game upper layer.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{
    OverlayError, OverlayGame, OverlayLayout, default_data_home, prepare_private_dir, session_id,
};

pub struct LinuxOverlay {
    game: OverlayGame,
    layout: OverlayLayout,
    mount_point: PathBuf,
    explicit_mount_point: Option<PathBuf>,
    mounted: bool,
}

impl LinuxOverlay {
    pub fn new(game: OverlayGame) -> Self {
        Self::with_data_home(game, default_data_home())
    }

    pub fn with_data_home(game: OverlayGame, data_home: impl Into<PathBuf>) -> Self {
        let layout = OverlayLayout::for_game(&game, &data_home.into());
        let mount_point = layout.merged.clone();
        Self {
            game,
            layout,
            mount_point,
            explicit_mount_point: None,
            mounted: false,
        }
    }

    /// Mount the union at a stable local path instead of the session runtime
    /// directory.
    ///
    /// Linux uses this for `common/.steamtron-junction/<Game>` so launchers see
    /// the same install path on every run. The path is a symlink while idle and
    /// the caller removes it before mounting.
    pub fn with_mount_point(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.mount_point = path.clone();
        self.explicit_mount_point = Some(path);
        self
    }

    pub fn game(&self) -> &OverlayGame {
        &self.game
    }

    pub fn layout(&self) -> &OverlayLayout {
        &self.layout
    }

    pub fn merged(&self) -> &Path {
        &self.mount_point
    }

    pub fn mount(&mut self) -> Result<&Path, OverlayError> {
        if self.mounted {
            return Ok(&self.mount_point);
        }
        let fuse = check_runtime_requirements()?;

        self.layout.prepare()?;
        self.prepare_mount_point()?;
        if is_mountpoint(&self.mount_point) {
            return Err(OverlayError::AlreadyMounted(
                self.mount_point.display().to_string(),
            ));
        }

        let lower = format!(
            "{}:{}",
            escape_mount_option(self.game.fixes()),
            escape_mount_option(self.game.common())
        );
        let options = format!(
            "lowerdir={lower},upperdir={},workdir={}",
            escape_mount_option(&self.layout.upper),
            escape_mount_option(&self.layout.work)
        );
        if let Err(error) = mount_fuse_overlayfs(&fuse, &options, &self.mount_point) {
            self.cleanup_runtime();
            return Err(error);
        }
        self.mounted = true;
        Ok(&self.mount_point)
    }

    /// Ensure an explicit mount point is a plain directory, or create it.
    fn prepare_mount_point(&self) -> Result<(), OverlayError> {
        if self.explicit_mount_point.is_none() {
            return Ok(());
        }
        if let Some(parent) = self.mount_point.parent() {
            fs::create_dir_all(parent).map_err(|error| OverlayError::io(parent, error))?;
        }
        match fs::symlink_metadata(&self.mount_point) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                // The idle launch root is a symlink; the caller normally
                // removes it first, but be defensive.
                fs::remove_file(&self.mount_point)
                    .map_err(|error| OverlayError::io(&self.mount_point, error))?;
                fs::create_dir_all(&self.mount_point)
                    .map_err(|error| OverlayError::io(&self.mount_point, error))?;
            }
            Ok(metadata) if metadata.is_dir() => {
                let empty = fs::read_dir(&self.mount_point)
                    .map_err(|error| OverlayError::io(&self.mount_point, error))?
                    .next()
                    .is_none();
                if !empty {
                    return Err(OverlayError::MountFailed(format!(
                        "mountpoint is not empty: {}",
                        self.mount_point.display()
                    )));
                }
            }
            Ok(_) => {
                return Err(OverlayError::MountFailed(format!(
                    "mountpoint is not a directory: {}",
                    self.mount_point.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.mount_point)
                    .map_err(|error| OverlayError::io(&self.mount_point, error))?;
            }
            Err(error) => return Err(OverlayError::io(&self.mount_point, error)),
        }
        Ok(())
    }

    pub fn unmount(&mut self) -> Result<(), OverlayError> {
        if self.mounted {
            if is_mountpoint(&self.mount_point) {
                unmount_path(&self.mount_point)?;
            }
            self.mounted = false;
        }
        if self.explicit_mount_point.is_some() {
            let _ = fs::remove_dir(&self.mount_point);
        }
        self.cleanup_runtime();
        Ok(())
    }

    fn cleanup_runtime(&self) {
        if self.layout.runtime.exists() {
            let _ = fs::remove_dir_all(&self.layout.runtime);
        }
        if self.layout.work.exists() {
            let _ = fs::remove_dir_all(&self.layout.work);
        }
    }
}

impl Drop for LinuxOverlay {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}

/// In-place `fuse-overlayfs` writable layer over a Wine/Proton compat-data
/// directory on filesystems that reject Wine's `X::` device symlinks.
///
/// The configured prefix stays on its drive as `lowerdir`; writes and POSIX
/// symlinks (`dosdevices/<letter>::`, Proton DLL symlinks) land in a persistent
/// `upper/` directory under the Linux data home and unmount cleanly on exit.
pub struct LinuxPrefixOverlay {
    compat: PathBuf,
    upper: PathBuf,
    work: PathBuf,
    mounted: bool,
}

impl LinuxPrefixOverlay {
    pub fn new(compat: impl Into<PathBuf>, key_hint: Option<&str>) -> Self {
        Self::with_data_home(compat, key_hint, default_data_home())
    }

    pub fn with_data_home(
        compat: impl Into<PathBuf>,
        key_hint: Option<&str>,
        data_home: impl Into<PathBuf>,
    ) -> Self {
        let compat = compat.into();
        let data_home = data_home.into();
        let key = prefix_key(&compat, key_hint);
        let id = session_id();
        Self {
            upper: data_home.join("steamtron/upper").join(&key),
            work: data_home
                .join("steamtron/work")
                .join(format!("{key}-{id}")),
            compat,
            mounted: false,
        }
    }

    pub fn compat(&self) -> &Path {
        &self.compat
    }

    pub fn upper(&self) -> &Path {
        &self.upper
    }

    pub fn mount(&mut self) -> Result<&Path, OverlayError> {
        if self.mounted {
            return Ok(&self.compat);
        }
        let fuse = check_runtime_requirements()?;
        fs::create_dir_all(&self.compat).map_err(|error| OverlayError::io(&self.compat, error))?;
        if is_mountpoint(&self.compat) {
            return Err(OverlayError::AlreadyMounted(
                self.compat.display().to_string(),
            ));
        }
        prepare_private_dir(&self.upper)?;
        prepare_private_dir(&self.work)?;

        let options = format!(
            "lowerdir={},upperdir={},workdir={}",
            escape_mount_option(&self.compat),
            escape_mount_option(&self.upper),
            escape_mount_option(&self.work)
        );
        if let Err(error) = mount_fuse_overlayfs(&fuse, &options, &self.compat) {
            let _ = fs::remove_dir_all(&self.work);
            return Err(error);
        }
        self.mounted = true;
        Ok(&self.compat)
    }

    pub fn unmount(&mut self) -> Result<(), OverlayError> {
        if self.mounted {
            if is_mountpoint(&self.compat) {
                unmount_path(&self.compat)?;
            }
            self.mounted = false;
        }
        if self.work.exists() {
            let _ = fs::remove_dir_all(&self.work);
        }
        Ok(())
    }
}

impl Drop for LinuxPrefixOverlay {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}

fn prefix_key(compat: &Path, key_hint: Option<&str>) -> String {
    if let Some(hint) = key_hint.map(str::trim).filter(|value| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }) {
        return format!("prefix-{hint}");
    }
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(compat.as_os_str().as_encoded_bytes());
    format!("prefix-{}", &format!("{:x}", digest.finalize())[..16])
}

fn mount_fuse_overlayfs(
    fuse: &Path,
    options: &str,
    mount_point: &Path,
) -> Result<(), OverlayError> {
    let mut command = Command::new(fuse);
    sanitize_appimage_env(&mut command);
    let output = command
        .args(["-o", options, "-o", "nosuid,nodev"])
        .arg(mount_point)
        .output()
        .map_err(|error| OverlayError::io(fuse, error))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(OverlayError::MountFailed(if detail.is_empty() {
            "fuse-overlayfs returned a non-zero status".into()
        } else {
            detail
        }));
    }

    // fuse-overlayfs normally returns after the mount is visible, but give
    // it a short bounded window for the mountinfo update.
    for _ in 0..20 {
        if is_mountpoint(mount_point) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Err(OverlayError::MountFailed(
        "the overlay did not become a mountpoint".into(),
    ))
}

/// Whether `path` is currently listed as a mountpoint in `/proc/self/mountinfo`.
pub fn is_mounted(path: &Path) -> bool {
    is_mountpoint(path)
}

/// Unmount `path` if it is currently a mountpoint (for example after a crash).
pub fn unmount_if_mounted(path: &Path) -> Result<(), OverlayError> {
    if is_mountpoint(path) {
        unmount_path(path)?;
    }
    Ok(())
}

/// Verify that `fuse-overlayfs`, `fusermount3`/`fusermount`, and `/dev/fuse`
/// are available for mounting the fixes overlay on Linux.
pub fn check_platform_support() -> Result<(), OverlayError> {
    check_runtime_requirements().map(|_| ())
}

fn check_runtime_requirements() -> Result<PathBuf, OverlayError> {
    let fuse = require_tool("fuse-overlayfs")?;
    if which("fusermount3").is_none() && which("fusermount").is_none() {
        return Err(OverlayError::ToolMissing(
            "fusermount3 or fusermount (install fuse3)".into(),
        ));
    }
    if !Path::new("/dev/fuse").exists() {
        return Err(OverlayError::MountFailed(
            "/dev/fuse is missing; FUSE kernel support is required".into(),
        ));
    }
    Ok(fuse)
}

fn escape_mount_option(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | ':' | ',') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn sanitize_appimage_env(command: &mut Command) {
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

fn require_tool(name: &str) -> Result<PathBuf, OverlayError> {
    which(name).ok_or_else(|| {
        OverlayError::ToolMissing(format!(
            "{name} (install the {name} package on your Linux distribution)"
        ))
    })
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

fn is_mountpoint(path: &Path) -> bool {
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let raw = path.to_string_lossy();
    let canonical = fs::canonicalize(path)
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

fn unmount_path(path: &Path) -> Result<(), OverlayError> {
    let tools = ["fusermount3", "fusermount"];
    let mut last_error = String::new();
    for tool in tools {
        let Some(binary) = which(tool) else {
            continue;
        };
        // Give short-lived background writers such as `wineserver` flushing
        // registry hives a brief window to close files before lazy unmount.
        for attempt in 0..10 {
            let mut command = Command::new(&binary);
            sanitize_appimage_env(&mut command);
            let status = command
                .args(["-u", &path.to_string_lossy()])
                .status()
                .map_err(|error| OverlayError::io(path, error))?;
            if status.success() {
                return Ok(());
            }
            last_error = format!("{tool} exited with {status}");
            if attempt + 1 < 10 && is_mountpoint(path) {
                std::thread::sleep(Duration::from_millis(150));
            } else {
                break;
            }
        }
        let mut lazy = Command::new(&binary);
        sanitize_appimage_env(&mut lazy);
        let status = lazy
            .args(["-uz", &path.to_string_lossy()])
            .status();
        if status.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    Err(OverlayError::UnmountFailed(if last_error.is_empty() {
        format!("no usable fusermount tool for {}", path.display())
    } else {
        last_error
    }))
}

