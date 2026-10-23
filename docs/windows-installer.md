# Windows Installer (Squirrel)

`aura` uses `Squirrel.Windows` for per-user installation and update packaging.

## Install Scope

- Installs into user space under `%LOCALAPPDATA%`.
- No administrator rights are required.

## Startup Behavior

- Installer registers app startup using Squirrel shortcut management.
- Startup is always enabled for the current user.
- Startup and Start Menu shortcuts are created on install/update and removed on uninstall.

## Runtime Lifecycle Flags

Squirrel may launch the app with one of these internal flags:

- `--squirrel-install`
- `--squirrel-updated`
- `--squirrel-uninstall`
- `--squirrel-obsolete`
- `--squirrel-firstrun`

`aura` handles these flags at startup before normal runtime initialization.

## Build Artifacts

The release pipeline publishes both existing assets and Squirrel assets:

- `aura-<version>-windows.exe`
- `aura-<version>-windows.zip`
- `aura-<version>-windows-installer.exe`
- `aura-<version>-windows-installer.zip`
- `RELEASES`
- `*.nupkg` (full package and delta package when generated)

These Squirrel artifacts are required for in-app self-update support.

## Packaging Determinism

- `scripts/windows/package-squirrel.ps1` installs a pinned `Squirrel.Windows` version for deterministic local/CI behavior.
- CI sets this via `SQUIRREL_WINDOWS_VERSION` in `.github/workflows/release.yml`.
- Packaging runs `Squirrel.exe --releasify` as a blocking process and waits for a readable `Setup.exe` before post-processing.
- Packaging hard-fails if `Setup.exe` matches the Squirrel template binary, is unexpectedly small for the emitted release package, or contains known dummy marker text.

## Runtime Self-Updates

- `aura` checks for updates on startup and periodically in the background (default `6h`).
- Tray menu includes `Check for Updates` for manual checks.
- When an update is available, `aura` downloads and installs silently via `Update.exe --update`.
- In image mode, restart is deferred until the next wallpaper-switch cycle.
- In shader mode, restart is immediate after install completes.

## Single Instance And Version Hand-off

`aura --tray` (the default on Windows) is guarded by a named mutex,
`Local\aura-tray-single-instance`. The holder also publishes its own version into a
named pagefile-backed section, `Local\aura-tray-single-instance-version`, which is
destroyed together with the guard, so a crashed or exited instance can never leave a
readable version behind.

Startup calls `tray::claim_single_instance()` and branches on what it finds:

| Running instance | Incoming instance | Behaviour |
| --- | --- | --- |
| none | any | acquires the lock and runs |
| version < ours | newer build | posts `WM_AURA_REQUEST_EXIT` to the tray window, waits up to 15s for the lock, then takes over |
| version > ours | older or equal build | stands down: logs, prints `aura <version> is already running` to stderr, exits 0 |
| no version advertised (pre-1.2.9 build) | any | keeps the legacy behaviour — asks it to exit and takes over |
| equal version | equal | stands down (the mutex is a process-lifetime object, so the running one owns it) |

Comparison is semver (`semver::Version`), so `1.10.0 > 1.9.9`, and a prerelease such as
`1.2.9-dev` ranks below `1.2.9`. A version that does not parse ranks as *not* newer, so
neither side can force a hand-off.

`--no-tray` runs (one-shot switches, debugging) do not take the lock at all, so they
never disturb the running instance. macOS keeps its `flock`-based guard without the
version channel; Linux has no single-instance guard yet.

## Feed Requirements

- The updater feed URL must host Squirrel `RELEASES` and matching `.nupkg` files at the same base URL.
- Default feed URL is GitHub release latest-download assets:
  - `https://github.com/hmerritt/aura/releases/latest/download`
