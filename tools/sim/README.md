# Watch UI Simulator (`tools/sim`)

Standalone desktop Slint simulator for previewing and screenshotting `ui/slint/shell.slint` (Waveshare C6, 410×502) and `ui/cyd/shell.slint` (CYD, 320×240) on the host without flashing hardware.

Uses Slint's software renderer with `EmbedForSoftwareRenderer` so both interactive windows and headless PNG screenshots match the exact glyphs and pixels rendered on hardware.

## Quick Start

```bash
# Interactive desktop window (Waveshare C6, 410x502)
tools/sim/run.sh

# Interactive desktop window (CYD, 320x240)
tools/sim/run.sh --cyd

# Optimized build (faster subsequent runs)
tools/sim/run.sh --release
```

## Headless Screenshots

Renders a single frame via `MinimalSoftwareWindow` with no GUI window / display server required:

```bash
# Clock face (410x502)
tools/sim/run.sh -- --time 12:34 --screenshot /tmp/sim-clock.png

# Launcher overlay in Amber theme
tools/sim/run.sh -- --overlay launcher --theme 2 --screenshot /tmp/sim-launcher.png

# CYD clock face (320x240)
tools/sim/run.sh --cyd -- --time 12:34 --screenshot /tmp/sim-cyd.png

# Any page or overlay
tools/sim/run.sh -- --page 2 --screenshot /tmp/sim-system.png
tools/sim/run.sh -- --overlay climate --theme paper --screenshot /tmp/sim-climate.png
tools/sim/run.sh -- --aod --time 09:41 --screenshot /tmp/sim-aod.png
```

## CLI Flags

| Flag | Description |
| --- | --- |
| `--cyd` | (`run.sh` flag) Build with `--features cyd` (`ui/cyd/shell.slint`, 320×240) |
| `--release` | (`run.sh` flag) Build in release mode |
| `--page <0..4>` | Initial page: `0` Clock, `1` Sensors, `2` System, `3` Power, `4` Mesh |
| `--overlay <name>` | `launcher`, `settings`, `shade`, `climate`, `lights`, `energy`, `wled`, `ping`, `ping-pulse`, `theme`, `power-menu`, `switcher`, `volume`, `voice`/`ask`, `message`, `sound`, `hunt`, `story` |
| `--theme <0..3\|name>` | `0`/`midnight`, `1`/`paper`, `2`/`amber`, `3`/`violet` |
| `--time <HH:MM[:SS]>` | Pin clock time for deterministic screenshots |
| `--aod` | Always-On Display preview |
| `--launcher-page <n>` | Initial launcher page index |
| `--settings-page <0..6>` | Initial settings page index |
| `--story-page <0..3>` | Initial story page index |
| `--screenshot <out.png>` | Render headlessly to PNG and exit 0 |

## Interactive Keyboard Shortcuts

| Key | Action |
| --- | --- |
| `Left` / `Right` | Previous / next page (or overlay sub-page) |
| `Up` / `Down` | Cycle launcher / settings pages |
| `1` – `5` | Jump to Clock / Sensors / System / Power / Mesh |
| `L` | Toggle Launcher |
| `S` | Toggle Settings |
| `N` | Toggle Notification Shade |
| `T` | Toggle Theme Picker (`[` / `]` cycles theme directly) |
| `A` | Toggle AOD preview |
| `V` | Toggle Volume HUD |
| `P` | Toggle Power Menu |
| `Esc` | Return home (close all overlays & AOD) |

## Live Hot-Reload Tip (`slint-viewer`)

For instant live editing of layout tweaks without recompiling Rust, you can also run Slint's standalone viewer directly on the `.slint` files:

```bash
slint-viewer --auto-reload ui/slint/shell.slint
# or for CYD:
slint-viewer --auto-reload ui/cyd/shell.slint
```

`tools/sim/run.sh` is preferred when you need populated mock data, interactive callbacks, or headless screenshots.
