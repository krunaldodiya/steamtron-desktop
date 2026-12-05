# Linux `umu` prefixes in data home (`~/.local/share/steamtron/prefixes`)

- Status: done
- Date: 2026-12-05
- Branch: `main`
- Areas: `steamtron-core` (`library`, `paths`, `runtime`, `import`), `steamtron-library` (`discovery`, `managed`), `steamtron-overlay`, `steamtron-desktop`

## Problem

In `v0.1.84` ([0152](0152-linux-prefix-overlay.md)), Wine/Proton prefixes for games stored on Linux `ntfs3` (`ads`) drives kept an empty/lower `compatdata/<Game>` folder on the NTFS library drive while writing POSIX symlinks (`dosdevices/<letter>::`, Proton DLL symlinks) and runtime files into a `fuse-overlayfs` upper directory under `~/.local/share/steamtron/upper/prefix-*`.

Splitting prefix files across `<drive>/SteamTronLibrary/steamtronapps/compatdata/<Game>` and `~/.local/share/steamtron/upper/prefix-*` had two UX/operational drawbacks:

- Prefix state was scattered across two locations and required `fuse-overlayfs` mounts during Play.
- `game.installation.prefix` pointed to the NTFS `compatdata` folder while actual prefix writes landed inside `upper/prefix-*`.

## Goal

Store every Linux `umu` Wine/Proton prefix in a single native POSIX location under `<data home>/steamtron/prefixes/<Game>` (typically `~/.local/share/steamtron/prefixes/<Game>`), without breaking Windows per-drive `compatdata/<Game>`, Steam-owned (`prefix_mode == "steam"`) prefixes, or Linux game launches on `ntfs3`.

## Non-goals

- Changing Windows per-drive `compatdata/<Game>` layout.
- Moving game content (`common/<Game>`), fixes (`fixes/<Game>`), or manifests (`manifests/`, `appmanifest_*.json`) off the library drive.
- Modifying `/etc/fstab` mount options.

## Requirements

- R1: Resolve `managed_prefix_for` / `game_layout` on Linux (`#[cfg(not(target_os = "windows"))]`) to `<data home>/steamtron/prefixes/<Game>`, while keeping `<drive>/SteamTronLibrary/steamtronapps/compatdata/<Game>` on Windows (`#[cfg(target_os = "windows")]`).
- R2: Normalize existing Linux `umu` managed games (`apply_appmanifest`, `Library::open`, `play_managed`, and `discovery::adopt_drive_games_at`) from legacy `compatdata/<Game>` paths onto `<data home>/steamtron/prefixes/<Game>`, while preserving `prefix_mode == "steam"` prefixes untouched.
- R3: Remove the temporary `fuse-overlayfs` prefix layer (`LinuxPrefixOverlay`, `--prefix-only`, `prefix_needs_overlay`) while retaining `unmount_path` retry polish and `IntxLNK\x01` junction cleanup for the fixes overlay.
- R4: Remove leftover `v0.1.84` `upper/prefix-*` overlay artifacts (prefixes regenerate cleanly on Play).

## Acceptance criteria

- [x] Linux `game_layout`, `adopt_drive_games_at`, `apply_appmanifest`, and `normalize_linux_umu_prefix` place `umu` prefixes under `prefixes/<Game>`.
- [x] `prefix_mode == "steam"` prefixes remain untouched under Steam's `steamapps/compatdata/<appid>`.
- [x] `LinuxPrefixOverlay` and `--prefix-only` removed; fixes overlay (`LinuxOverlay`) remains intact.
- [x] Workspace crate unit tests and release build (`v0.1.85`) pass.

## Verification

- `cargo test -p steamtron-core -- --skip terminates_a_process_group` (2026-12-05): 68 passed, 0 failed, 1 skipped (`linux_umu_prefixes_resolve_in_data_home_while_steam_prefix_stays_untouched` passed; `terminates_a_process_group` is a pre-existing failure on `main` under `procps-ng 4.0.6`).
- `cargo test -p steamtron-overlay` (2026-12-05): 4 passed, 0 failed (2 unit + 2 integration tests).
- `cargo test -p steamtron-library -- --test-threads=1` (2026-12-05): 44 passed, 0 failed (run sequentially due to process-wide `STEAMTRON_DATA_HOME` env usage across library/backup tests).
- `cargo build --release -p steamtron-desktop` (2026-12-05): succeeded (`target/release/steamtron-desktop` SHA-256 `23c82ca9378f331dedd5f2f8d26b19fb962eb3efa32f86602b8186296b623a13`).

## Decisions and risks

- Keeping each prefix whole inside `~/.local/share/steamtron/prefixes/<Game>` avoids `fuse-overlayfs` overhead on prefix I/O, gives UI prefix actions (Open Prefix / Delete Prefix / Import Save) the real on-disk directory directly, and avoids `ntfs3` `ads` `EINVAL` on Wine `X::` symlinks.
- Because OS home drives are typically smaller NVMe SSDs than external/secondary game drives, future cleanup/uninstall prompts should continue offering separate deletion for prefixes (`game.installation.prefix`).

## Links

- [docs/STORAGE-LAYOUT.md](../STORAGE-LAYOUT.md)
- [0152-linux-prefix-overlay.md](0152-linux-prefix-overlay.md)
- `crates/steamtron-core/src/library.rs`
- `crates/steamtron-core/src/paths.rs`
- `crates/steamtron-library/src/discovery.rs`
- `crates/steamtron-desktop/src/main.rs`
