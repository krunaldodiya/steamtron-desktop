//! Adaptive Linux desktop integration for native window decorations and global menus.
//!
//! Adjusts GTK/GDK backend and AppMenu integration dynamically at startup based on the
//! running compositor's Wayland protocols and D-Bus services rather than hardcoding
//! specific distributions or desktop environments:
//! - On Wayland compositors that advertise `zxdg_decoration_manager_v1` without legacy
//!   `org_kde_kwin_server_decoration_manager` (e.g. KWin 6 / KDE Plasma, Cutefish,
//!   Hyprland, Sway) when XWayland (`DISPLAY`) is present and `GDK_BACKEND` is unset,
//!   selects `GDK_BACKEND=x11` and `GTK_CSD=0` so GTK3 uses native compositor
//!   Server-Side Decorations instead of falling back to unthemed Adwaita CSD.
//! - On CSD-only Wayland compositors (GNOME, Ubuntu, Fedora Workstation, Pantheon),
//!   `zxdg_decoration_manager_v1` is absent, so native Wayland is kept untouched.
//! - When `com.canonical.AppMenu.Registrar` is active on the session D-Bus and GTK3's
//!   `libappmenu-gtk-module.so` is installed, enables `appmenu-gtk-module` and attaches
//!   a native Tauri application menu (`File`, `Edit`, `View`, `Window`, `Help`) so it
//!   exports into the desktop's top global menu bar without adding an in-window bar.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{Emitter, Manager};

static GLOBAL_MENU_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WaylandDecorationCaps {
    pub has_xdg_decoration: bool,
    pub has_kde_ssd: bool,
    pub roundtrip_done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDesktopEnvPlan {
    pub set_gdk_backend: Option<&'static str>,
    pub set_gtk_csd: Option<&'static str>,
    pub set_gtk_modules: Option<String>,
    pub set_ubuntu_menuproxy: Option<&'static str>,
    pub enable_global_menu: bool,
}

/// Configure GTK/GDK and global-menu environment variables before GTK initializes.
///
/// Must run once at process startup on the single main thread before spawning worker
/// threads or building the Tauri runtime.
pub fn configure_environment() {
    let gdk_backend_set = env_non_empty("GDK_BACKEND").is_some();
    let gtk_csd_set = env_non_empty("GTK_CSD").is_some();
    let wayland_display = env_non_empty("WAYLAND_DISPLAY");
    let x11_display_set = env_non_empty("DISPLAY").is_some();
    let existing_gtk_modules = env_non_empty("GTK_MODULES");
    let ubuntu_menuproxy_set = env_non_empty("UBUNTU_MENUPROXY").is_some();

    let wayland_caps = if !gdk_backend_set && x11_display_set {
        wayland_display
            .as_deref()
            .and_then(|display| probe_wayland_decoration_caps(display, env_non_empty("XDG_RUNTIME_DIR").as_deref()))
    } else {
        None
    };

    let has_module = find_appmenu_gtk_module().is_some();
    let has_registrar = if has_module {
        has_dbus_appmenu_registrar()
    } else {
        false
    };

    let plan = decide_linux_env(
        gdk_backend_set,
        gtk_csd_set,
        wayland_display.is_some(),
        x11_display_set,
        wayland_caps,
        has_registrar,
        has_module,
        existing_gtk_modules.as_deref(),
        ubuntu_menuproxy_set,
    );

    // SAFETY: Called synchronously at the start of `main()` before any threads or GTK init.
    unsafe {
        if let Some(backend) = plan.set_gdk_backend {
            std::env::set_var("GDK_BACKEND", backend);
        }
        if let Some(csd) = plan.set_gtk_csd {
            std::env::set_var("GTK_CSD", csd);
        }
        if let Some(modules) = &plan.set_gtk_modules {
            std::env::set_var("GTK_MODULES", modules);
        }
        if let Some(proxy) = plan.set_ubuntu_menuproxy {
            std::env::set_var("UBUNTU_MENUPROXY", proxy);
        }
    }

    GLOBAL_MENU_ENABLED.store(plan.enable_global_menu, Ordering::Relaxed);
}

/// Attach a native Tauri menu bar when the desktop session exports a global menu.
pub fn setup_global_menu(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    if !GLOBAL_MENU_ENABLED.load(Ordering::Relaxed) {
        return Ok(());
    }

    let handle = app.handle();
    let settings_item = MenuItem::with_id(handle, "menu:settings", "Settings…", true, Some("CmdOrCtrl+,"))?;
    let scan_item = MenuItem::with_id(handle, "menu:scan-drives", "Scan Library Drives", true, None::<&str>)?;
    let close_item = MenuItem::with_id(handle, "menu:hide", "Close Window", true, Some("CmdOrCtrl+W"))?;
    let quit_item = MenuItem::with_id(handle, "menu:quit", "Quit SteamTron", true, Some("CmdOrCtrl+Q"))?;
    let file_menu = Submenu::with_items(
        handle,
        "File",
        true,
        &[
            &settings_item,
            &scan_item,
            &PredefinedMenuItem::separator(handle)?,
            &close_item,
            &quit_item,
        ],
    )?;

    let edit_menu = Submenu::with_items(
        handle,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(handle, None)?,
            &PredefinedMenuItem::redo(handle, None)?,
            &PredefinedMenuItem::separator(handle)?,
            &PredefinedMenuItem::cut(handle, None)?,
            &PredefinedMenuItem::copy(handle, None)?,
            &PredefinedMenuItem::paste(handle, None)?,
            &PredefinedMenuItem::select_all(handle, None)?,
        ],
    )?;

    let home_item = MenuItem::with_id(handle, "menu:nav:home", "Home", true, None::<&str>)?;
    let library_item = MenuItem::with_id(handle, "menu:nav:library", "Library", true, None::<&str>)?;
    let store_item = MenuItem::with_id(handle, "menu:nav:store", "Store", true, None::<&str>)?;
    let view_menu = Submenu::with_items(
        handle,
        "View",
        true,
        &[
            &home_item,
            &library_item,
            &store_item,
            &PredefinedMenuItem::separator(handle)?,
            &PredefinedMenuItem::fullscreen(handle, None)?,
        ],
    )?;

    let minimize_item = PredefinedMenuItem::minimize(handle, None)?;
    let maximize_item = MenuItem::with_id(handle, "menu:toggle-maximize", "Zoom / Maximize", true, None::<&str>)?;
    let show_item = MenuItem::with_id(handle, "menu:show", "Show Main Window", true, None::<&str>)?;
    let window_menu = Submenu::with_items(
        handle,
        "Window",
        true,
        &[
            &minimize_item,
            &maximize_item,
            &PredefinedMenuItem::separator(handle)?,
            &show_item,
        ],
    )?;

    let logs_item = MenuItem::with_id(handle, "menu:logs", "Open Diagnostic Logs Folder", true, None::<&str>)?;
    let about_item = MenuItem::with_id(handle, "menu:about", "About SteamTron", true, None::<&str>)?;
    let help_menu = Submenu::with_items(handle, "Help", true, &[&logs_item, &about_item])?;

    let menu = Menu::with_items(
        handle,
        &[&file_menu, &edit_menu, &view_menu, &window_menu, &help_menu],
    )?;
    app.set_menu(menu)?;

    app.on_menu_event(|app, event| {
        match event.id().as_ref() {
            "menu:settings" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "settings");
            }
            "menu:scan-drives" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "scan-drives");
            }
            "menu:hide" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            "menu:quit" => {
                app.exit(0);
            }
            "menu:nav:home" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "nav:home");
            }
            "menu:nav:library" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "nav:library");
            }
            "menu:nav:store" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "nav:store");
            }
            "menu:toggle-maximize" => {
                if let Some(window) = app.get_webview_window("main") {
                    if window.is_maximized().unwrap_or(false) {
                        let _ = window.unmaximize();
                    } else {
                        let _ = window.maximize();
                    }
                }
            }
            "menu:show" => {
                crate::show_main_window(app);
            }
            "menu:logs" => {
                let dir = steamtron_core::paths::layout().diagnostics().to_path_buf();
                let _ = std::fs::create_dir_all(&dir);
                let _ = crate::open_path(dir.display().to_string());
            }
            "menu:about" => {
                crate::show_main_window(app);
                let _ = app.emit("menu:action", "about");
            }
            _ => {}
        }
    });

    Ok(())
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn decide_linux_env(
    gdk_backend_set: bool,
    gtk_csd_set: bool,
    wayland_display_set: bool,
    x11_display_set: bool,
    wayland_caps: Option<WaylandDecorationCaps>,
    dbus_appmenu_registrar: bool,
    has_appmenu_gtk_module: bool,
    existing_gtk_modules: Option<&str>,
    ubuntu_menuproxy_set: bool,
) -> LinuxDesktopEnvPlan {
    let use_x11_ssd = !gdk_backend_set
        && wayland_display_set
        && x11_display_set
        && wayland_caps.is_some_and(|caps| caps.has_xdg_decoration && !caps.has_kde_ssd);

    let set_gdk_backend = use_x11_ssd.then_some("x11");
    let set_gtk_csd = (use_x11_ssd && !gtk_csd_set).then_some("0");

    let enable_global_menu = dbus_appmenu_registrar && has_appmenu_gtk_module;
    let set_gtk_modules = if enable_global_menu {
        merge_gtk_module(existing_gtk_modules, "appmenu-gtk-module")
    } else {
        None
    };
    let set_ubuntu_menuproxy = (enable_global_menu && !ubuntu_menuproxy_set).then_some("1");

    LinuxDesktopEnvPlan {
        set_gdk_backend,
        set_gtk_csd,
        set_gtk_modules,
        set_ubuntu_menuproxy,
        enable_global_menu,
    }
}

fn merge_gtk_module(existing: Option<&str>, module: &str) -> Option<String> {
    let parts: Vec<&str> = existing
        .unwrap_or_default()
        .split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.iter().any(|part| *part == module) {
        return None;
    }
    let mut next = parts;
    next.push(module);
    Some(next.join(":"))
}

fn has_dbus_appmenu_registrar() -> bool {
    let Ok(conn) = dbus::blocking::Connection::new_session() else {
        return false;
    };
    let proxy = conn.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        Duration::from_millis(400),
    );
    let result: Result<(bool,), _> = proxy.method_call(
        "org.freedesktop.DBus",
        "NameHasOwner",
        ("com.canonical.AppMenu.Registrar",),
    );
    result.map(|(owned,)| owned).unwrap_or(false)
}

fn find_appmenu_gtk_module() -> Option<PathBuf> {
    const MODULE: &str = "libappmenu-gtk-module.so";
    let mut candidates = Vec::new();
    if let Some(gtk_path) = env_non_empty("GTK_PATH") {
        for base in gtk_path.split(':').filter(|item| !item.is_empty()) {
            candidates.push(Path::new(base).join("modules").join(MODULE));
            candidates.push(Path::new(base).join("3.0.0/modules").join(MODULE));
        }
    }
    for dir in [
        "/usr/lib/x86_64-linux-gnu/gtk-3.0/modules",
        "/usr/lib/aarch64-linux-gnu/gtk-3.0/modules",
        "/usr/lib64/gtk-3.0/modules",
        "/usr/lib/gtk-3.0/modules",
        "/usr/local/lib/gtk-3.0/modules",
    ] {
        candidates.push(Path::new(dir).join(MODULE));
    }
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return Some(found);
    }
    // Check multiarch subdirectories under /usr/lib/*/gtk-3.0/modules (Debian/Ubuntu/Arch variants).
    if let Ok(entries) = std::fs::read_dir("/usr/lib") {
        for entry in entries.flatten() {
            let candidate = entry.path().join("gtk-3.0/modules").join(MODULE);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn wayland_socket_path(wayland_display: &str, xdg_runtime_dir: Option<&str>) -> Option<PathBuf> {
    let display_path = Path::new(wayland_display);
    if display_path.is_absolute() {
        return Some(display_path.to_path_buf());
    }
    let runtime_dir = xdg_runtime_dir?;
    Some(Path::new(runtime_dir).join(display_path))
}

fn probe_wayland_decoration_caps(
    wayland_display: &str,
    xdg_runtime_dir: Option<&str>,
) -> Option<WaylandDecorationCaps> {
    let socket_path = wayland_socket_path(wayland_display, xdg_runtime_dir)?;
    let mut stream = UnixStream::connect(socket_path).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

    // Wayland wire requests on object 1 (wl_display):
    // - get_registry(new_id=2): opcode 1, length 12 bytes
    // - sync(new_id=3): opcode 0, length 12 bytes
    let mut request = Vec::with_capacity(24);
    for word in [1u32, (12u32 << 16) | 1, 2u32, 1u32, (12u32 << 16) | 0, 3u32] {
        request.extend_from_slice(&word.to_ne_bytes());
    }
    stream.write_all(&request).ok()?;

    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut caps = WaylandDecorationCaps::default();
    let mut parsed_offset = 0usize;

    for _ in 0..16 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                parsed_offset = parse_wayland_events(&buffer, parsed_offset, &mut caps);
                if caps.roundtrip_done || buffer.len() >= 128 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    Some(caps)
}

fn parse_wayland_events(buffer: &[u8], mut offset: usize, caps: &mut WaylandDecorationCaps) -> usize {
    while offset + 8 <= buffer.len() {
        let obj = u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
        let size_and_op = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
        let size = (size_and_op >> 16) as usize;
        let op = (size_and_op & 0xFFFF) as u16;
        if size < 8 || offset + size > buffer.len() {
            break;
        }
        let payload = &buffer[offset + 8..offset + size];
        if obj == 2 && op == 0 && payload.len() >= 12 {
            // wl_registry::global(name: uint, interface: string, version: uint)
            let iface_len = u32::from_ne_bytes(payload[4..8].try_into().unwrap()) as usize;
            if iface_len > 0 && 8 + iface_len <= payload.len() {
                let raw_iface = &payload[8..8 + iface_len];
                let trimmed = raw_iface.strip_suffix(&[0]).unwrap_or(raw_iface);
                match trimmed {
                    b"zxdg_decoration_manager_v1" => caps.has_xdg_decoration = true,
                    b"org_kde_kwin_server_decoration_manager" => caps.has_kde_ssd = true,
                    _ => {}
                }
            }
        } else if obj == 3 && op == 0 {
            // wl_callback::done
            caps.roundtrip_done = true;
        }
        offset += size;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_global_event(interface: &str) -> Vec<u8> {
        let mut iface = interface.as_bytes().to_vec();
        iface.push(0);
        let padded_len = (iface.len() + 3) & !3;
        let size = 8 + 4 + 4 + padded_len + 4;
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(&2u32.to_ne_bytes()); // obj=2 (wl_registry)
        bytes.extend_from_slice(&(((size as u32) << 16) | 0).to_ne_bytes()); // op=0 (global)
        bytes.extend_from_slice(&1u32.to_ne_bytes()); // name
        bytes.extend_from_slice(&(iface.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&iface);
        bytes.resize(8 + 8 + padded_len, 0);
        bytes.extend_from_slice(&1u32.to_ne_bytes()); // version
        bytes
    }

    fn encode_sync_done_event() -> Vec<u8> {
        let mut bytes = Vec::with_capacity(12);
        bytes.extend_from_slice(&3u32.to_ne_bytes()); // obj=3 (wl_callback)
        bytes.extend_from_slice(&((12u32 << 16) | 0).to_ne_bytes()); // op=0 (done)
        bytes.extend_from_slice(&0u32.to_ne_bytes()); // callback_data
        bytes
    }

    #[test]
    fn parses_wayland_registry_globals_and_sync_done() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&encode_global_event("xdg_wm_base"));
        stream.extend_from_slice(&encode_global_event("zxdg_decoration_manager_v1"));
        stream.extend_from_slice(&encode_sync_done_event());

        let mut caps = WaylandDecorationCaps::default();
        let consumed = parse_wayland_events(&stream, 0, &mut caps);
        assert_eq!(consumed, stream.len());
        assert!(caps.has_xdg_decoration);
        assert!(!caps.has_kde_ssd);
        assert!(caps.roundtrip_done);
    }

    #[test]
    fn ssd_wayland_compositor_uses_x11_when_xwayland_is_available() {
        let caps = WaylandDecorationCaps {
            has_xdg_decoration: true,
            has_kde_ssd: false,
            roundtrip_done: true,
        };
        let plan = decide_linux_env(false, false, true, true, Some(caps), false, false, None, false);
        assert_eq!(plan.set_gdk_backend, Some("x11"));
        assert_eq!(plan.set_gtk_csd, Some("0"));
        assert!(!plan.enable_global_menu);
    }

    #[test]
    fn gnome_csd_wayland_compositor_stays_on_native_wayland() {
        let caps = WaylandDecorationCaps {
            has_xdg_decoration: false,
            has_kde_ssd: false,
            roundtrip_done: true,
        };
        let plan = decide_linux_env(false, false, true, true, Some(caps), false, false, None, false);
        assert_eq!(plan.set_gdk_backend, None);
        assert_eq!(plan.set_gtk_csd, None);
    }

    #[test]
    fn explicit_user_gdk_backend_is_never_overridden() {
        let caps = WaylandDecorationCaps {
            has_xdg_decoration: true,
            has_kde_ssd: false,
            roundtrip_done: true,
        };
        let plan = decide_linux_env(true, false, true, true, Some(caps), false, false, None, false);
        assert_eq!(plan.set_gdk_backend, None);
        assert_eq!(plan.set_gtk_csd, None);
    }

    #[test]
    fn global_menu_enables_only_when_registrar_and_module_exist() {
        let enabled = decide_linux_env(false, false, false, true, None, true, true, Some("gail"), false);
        assert!(enabled.enable_global_menu);
        assert_eq!(enabled.set_gtk_modules.as_deref(), Some("gail:appmenu-gtk-module"));
        assert_eq!(enabled.set_ubuntu_menuproxy, Some("1"));

        let missing_module = decide_linux_env(false, false, false, true, None, true, false, None, false);
        assert!(!missing_module.enable_global_menu);
        assert_eq!(missing_module.set_gtk_modules, None);
    }
}
