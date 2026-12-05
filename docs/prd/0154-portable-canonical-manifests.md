# Portable, canonical `appmanifest_*.json` and library relocation

- Status: done
- Date: 2026-12-05
- Branch: `main`
- Areas: `steamtron-core` (`library`, `runtime`), `steamtron-library` (`backup`, `discovery`), `steamtron-cli`, `steamtron-desktop`

## Problem

Installed per-game manifests (`SteamTronLibrary/steamtronapps/appmanifest_*.json`) had accumulated two classes of issues:

1. **Machine- and user-specific paths:** `"proton"` and `"launch_settings.proton"` stored raw `$HOME` paths (`/home/<user>/.local/share/umutron/...`, `/home/<user>/.local/share/Steam/steamapps/common/...`), `prelaunch.path` stored raw absolute paths even inside `installation.root`, `quicklook.size_path` held legacy `/mnt/krunal/...` paths, and `library.json` could retain old drive mount points or old `$HOME` runner paths across OS/username changes.
2. **Inconsistent schemas across manifests:** `Library::save()` and `backup::merged_game_appmanifest()` preserved all pre-existing keys from backup archives (`backup_format`, `components`, `content_archive`), legacy UmuTron imports (`quicklook`, `integrity`, `integrity_format`, `integrity_sha256`), and some manifests preserved duplicate `launch_targets` or minimal key sets while others did not.

## Goal

Ensure every `appmanifest_*.json` file uses one uniform canonical portable schema free of user-home/drive-specific paths, resolve relocated Proton runners and moved library drives automatically on load/adoption, and regenerate existing manifests cleanly.

## Requirements

- R1: Convert machine-specific Proton runner paths into portable specs (`steamtron-runner:<dir>`, `steam-proton:<dir>`) in `appmanifest_*.json`, clearing dead legacy `/umutron/` runner paths; resolve portable or cross-user paths cleanly in `resolve_proton_spec`, `use_default_proton`, `apply_appmanifest_settings_at`, and `Library::open`.
- R2: Serialize `prelaunch.path` relative to `installation.root` when inside the game folder, and resolve relative prelaunch paths on load.
- R3: Unify manifest merging behind `Game::merged_appmanifest`, strip installed-manifest bloat (`launch_targets`, `backup_format`, `components`, `content_archive`, `quicklook`, `integrity`, `integrity_format`, `integrity_sha256`) while keeping `details` when present, and normalize standalone manifests via `normalize_drive_appmanifests` and `normalize_library_and_manifests`.
- R4: Relocate moved library drives cleanly in `Library::open` (`relocate_managed_game_across_drives`) and `discovery::adopt_drive_games_at`, discover downloaded SteamTron runners directly in `detect_proton_runners`, and expose `managed normalize-manifests` in `steamtron-overlay` CLI plus startup normalization in `steamtron-desktop`.

## Acceptance criteria

- [x] `portable_proton_spec` and `resolve_proton_spec` map SteamTron and Steam runners across changed usernames/home dirs and fall back cleanly when legacy UmuTron paths are gone.
- [x] `Game::merged_appmanifest` and `normalize_drive_appmanifests` produce one uniform canonical schema across installed and standalone manifests, verified on all 24 `appmanifest_*.json` files in `/mnt/Entertainment/SteamTronLibrary/steamtronapps/`.
- [x] `discovery::adopt_drive_games_at` relocates existing entries when a drive mounts under a new path without duplicating entries.
- [x] Workspace crate tests and `v0.1.86` release build pass.

## Verification

- `cargo test -p steamtron-core -- --skip terminates_a_process_group` (2026-12-05): 71 passed, 0 failed, 1 skipped (`terminates_a_process_group` is a pre-existing failure under `procps-ng 4.0.6`).
- `cargo test -p steamtron-overlay` (2026-12-05): 4 passed, 0 failed (2 unit + 2 integration tests).
- `cargo test -p steamtron-library -- --test-threads=1` (2026-12-05): 45 passed, 0 failed (sequential run to avoid `STEAMTRON_DATA_HOME` env race across tests).
- `cargo run -p steamtron-overlay-cli -- managed normalize-manifests`: normalized all 24 `appmanifest_*.json` files in `/mnt/Entertainment/SteamTronLibrary/steamtronapps/` and all 15 entries in `~/.local/share/steamtron/library.json` (zero `/home/`, `/mnt/krunal`, or `size_path` references left in drive manifests).
- `cargo build --release -p steamtron-desktop` (2026-12-05): succeeded (`target/release/steamtron-desktop` SHA-256 `aab3841761b428b9a90702f13214256005dc8323690c73bbd849a90aca454361`).

## Links

- `crates/steamtron-core/src/runtime.rs`
- `crates/steamtron-core/src/library.rs`
- `crates/steamtron-library/src/backup.rs`
- `crates/steamtron-library/src/discovery.rs`
- `crates/steamtron-cli/src/main.rs`
- `crates/steamtron-desktop/src/main.rs`
