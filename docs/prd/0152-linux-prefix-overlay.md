# Linux in-place `fuse-overlayfs` prefix layer for `:`-unsafe drives

- Status: superseded by 0153
- Date: 2026-12-05
- Branch: `fix/linux-game-launch`
- Areas: `steamtron-core` (runtime), `steamtron-overlay` (linux), `steamtron-desktop` (launch, overlay wrapper)

## Problem

On Linux kernels with `ntfs3` `ads` enabled by default (Linux 7.1+, observed on
Ubuntu 26.10 kernel `7.3.0-11-generic`), a Wine/Proton prefix stored on NTFS
under `<drive>/SteamTronLibrary/steamtronapps/compatdata/<Game>` cannot create
Wine's mandatory raw-device symlinks (`dosdevices/<letter>::`):

- Kernel log: `ntfs3(nvme0n1p1): failed to create ads` (74k+ retries/5s).
- `symlink("/dev/null", ".../.probe_colon::")` fails with `EINVAL`.
- Wine's `mountmgr` holds `device_section` while retrying `d::`, causing games
  (observed on GTA V `271590` and A Plague Tale: Innocence `752590`) to hang
  before opening a window, and Proton prefix creation on `ntfs3` can abort on
  DLL symlink creation (`Far Cry 5` `psapi.dll`, `ENOENT`).

Moving `compatdata/<Game>` off the library drive violates SteamTron's per-drive
storage layout (`docs/STORAGE-LAYOUT.md`).

## Goal

Keep `compatdata/<Game>` in place on its library drive (`STORAGE-LAYOUT.md`
unchanged) and make managed Linux launches succeed automatically when the
prefix filesystem rejects `::` symlinks, without changing behavior on `ext4`,
`btrfs`, `ntfs-3g`, `ntfs3` with `noads`, or Windows.

## Non-goals

- Moving or deleting `compatdata/<Game>` from the library drive.
- Modifying `library.json`, `appmanifest_*.json`, or `docs/STORAGE-LAYOUT.md`.
- Changing Windows behavior or POSIX Linux launches.

## Requirements

- R1: Probe `closest_existing_dir(&compat)` with a short-lived `::` symlink
  (`.steamtron-colon-probe:: -> /dev/null`) and remove it immediately.
- R2: When the probe succeeds (`ext4`, `btrfs`, `ntfs-3g`, `ntfs3` `noads`),
  launch completely unchanged with no prefix overlay.
- R3: When the probe fails (`EINVAL`, `EOPNOTSUPP`, `ENOENT`), keep
  `compatdata/<Game>` in place and mount `fuse-overlayfs` over `<compat>`
  during Play (`lowerdir=<compat>`, persistent `upperdir` and transient
  `workdir` under `<data home>/steamtron/`), unmounting cleanly on Stop/exit.
- R4: Cover both fixes-overlay launches and direct (no-fixes) managed launches.
- R5: Recover from stale prefix mounts left behind by killed launches when the
  game is not running.

## Acceptance criteria

- [x] On POSIX filesystems (`ext4`/`tmpfs`), `prefix_needs_overlay` returns
      `false` and leaves no probe symlink behind.
- [x] `LinuxPrefixOverlay` mounts `fuse-overlayfs` over a lower directory,
      reads existing files, allows `d::` symlinks, and unmounts cleanly while
      keeping `lowerdir` intact and `upperdir` persisted.
- [x] `cargo test -p steamtron-core` (69/69 non-process-group tests; pre-existing
      `terminates_a_process_group` skipped due to `procps-ng 4.0.6` `kill`
      behavior also present on `main`) and `cargo test -p steamtron-overlay`
      (5/5) pass.
- [x] Rebuilt `steamtron-desktop` launches managed games on `/mnt/Entertainment`
      with `compatdata/<Game>` still in place and zero `failed to create ads`
      loops.

## Verification

- `cargo test -p steamtron-overlay` (2026-12-05): 5 passed, 0 failed (including
  `prefix_overlay_mounts_in_place_and_allows_colon_symlinks`).
- `cargo test -p steamtron-core -- --skip terminates_a_process_group`
  (2026-12-05): 69 passed, 0 failed (`prefix_needs_overlay_is_false_on_posix_and_cleans_probe`
  and `prefix_needs_overlay_probes_closest_existing_parent_for_pfx` passed;
  `terminates_a_process_group` was a pre-existing failure on clean `main`
  under `procps-ng 4.0.6`).
- `cargo build --release -p steamtron-desktop` (2026-12-05): succeeded
  (updated binary hash `d60abd5257e9bddf34c4e6a0f720ae258eddefe7e4a96e3e14676f494fd0610e`).
- Live verification on Ubuntu 26.10 (`ntfs3` with `ads` active) against the
  installed `10a93a2b...` build (2026-12-05): both GTA V (`271590`,
  `play-1796488868.log`) and A Plague Tale: Innocence (`752590`,
  `play-1796483431.log`) launched and ran cleanly with `prefix_overlay=fuse-overlayfs`.

## Decisions and risks

- Using `fuse-overlayfs` self-mounted at `<compat>` keeps every prefix path,
  save root, and manifest contract identical while redirecting POSIX symlinks
  (`dosdevices/d::`, Proton DLL symlinks) to the Linux data home's `upper/`.
- Prefix upper layers live under `<data home>/steamtron/upper/prefix-<key>`
  and transient work dirs under `<data home>/steamtron/work/prefix-<key>-<id>`,
  matching the existing `OverlayLayout` convention.
- Windows dual-boot note: writes made on Linux while overlaid remain in
  `<data home>/steamtron/upper/prefix-<key>`; existing NTFS files in
  `compatdata/<Game>` stay untouched and readable through `lowerdir`.

## Links

- `docs/STORAGE-LAYOUT.md`
- `docs/prd/0151-linux-hidden-launch-root.md`
- `crates/steamtron-core/src/runtime.rs`
- `crates/steamtron-overlay/src/linux.rs`
- `crates/steamtron-desktop/src/main.rs`
