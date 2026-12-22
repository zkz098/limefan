<div align="center">

<img src="crates/limefan-ui/ui/assets/logo.svg" width="128" height="128" alt="limefan logo" />

# limefan

**Open-source fan control for Windows — written in Rust + Slint with a non-elevated UI and a privileged service.**

[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![CI](https://github.com/zkz098/limefan/actions/workflows/ci.yml/badge.svg)](https://github.com/zkz098/limefan/actions/workflows/ci.yml)
[![Release](https://github.com/zkz098/limefan/actions/workflows/release.yml/badge.svg)](https://github.com/zkz098/limefan/actions/workflows/release.yml)

</div>

---

## Overview

**limefan** is a Windows fan control application that reads hardware temperature sensors, evaluates fan curves, and writes PWM duty cycles to Super-I/O / EC hardware registers.

It is designed from the ground up to solve three long-standing issues in traditional Windows fan control utilities:

| Problem | Typical Tools | limefan |
|---|---|---|
| **Always-elevated UI** | Run the entire GUI as Administrator, causing UAC prompts on startup, broken drag-and-drop/IME, and exposing driver IOCTLs in an interactive process | **Privileged daemon + non-elevated UI** (`asInvoker`), with one-time elevation during installation |
| **Deprecated / blocked drivers** | Rely on WinRing0, which is widely flagged or blocked by Windows Defender | **PawnIO only** (signed driver + verified bytecode modules); WinRing0 is permanently banned via `deny.toml` |
| **Unsafe plugin model** | Load arbitrary native DLLs directly into the main process address space | Rust traits for built-in backends; **WASM sandbox** planned for third-party plugins |

When the control loop stops or exits, **limefan** cleanly restores fan control back to motherboard firmware (`Engine::drop` + watchdog fallback) so fans are never left stuck at a fixed duty cycle.

---

## Current Status

| Milestone | Scope | Status |
|---|---|---|
| **M0 — Foundation** | Domain layer (7 curve types, hysteresis, calibration, avoidance zones), 1 Hz engine, mock backend, CLI, CI | ✅ Done |
| **M1 — Configuration** | Human-editable TOML config (validation, schema migrations, multi-profile, config adoption/import) | ✅ Done |
| **M1.5 — Real Hardware (LHM)** | .NET 8 `lhm-sidecar` over named pipes, dry-run safety wrapper, `hardware` diagnostics, auto-calibration | ✅ Done |
| **M2 — Service & Pure-Rust PawnIO** | `limefan-service` daemon + watchdog, Task Scheduler auto-start, `limefan-ctl` IPC, direct PawnIO IOCTL backend | ✅ Done |
| **M3 — Desktop UI** | Slint GUI (`limefan-ui`), visual curve editor, sensors/controls/curves/settings pages, system tray, `en` / `zh-CN` i18n | ✅ Done |
| **M4 / M5 — Packaging & Ecosystem** | Inno Setup installer + GitHub Releases CI; code signing, auto-updater, WASM plugins | 🚧 In Progress |

See [`docs/implementation-plan.md`](docs/implementation-plan.md) for the full roadmap.

---

## Installation & Quick Start

### Windows Installer & Portable Archive

Pre-built Windows x64 packages are published on the [Releases](https://github.com/zkz098/limefan/releases) page:

- **Installer (`limefan-setup-<version>.exe`)**: Installs `limefan-ui.exe`, `limefan-service.exe`, `limefan.exe`, and `lhm-sidecar.exe` into the same directory, optionally registers the elevated `LimeFan` scheduled task (`limefan service install`) so the daemon starts at logon without UAC prompts, and checks for the [PawnIO](https://pawnio.eu) driver.
- **Portable (`limefan-<version>-x64.zip`)**: Extract all binaries into a single folder and run `limefan-ui.exe` or `limefan.exe` directly.

> **Prerequisite**: Real hardware sensor reading and PWM control require the signed [PawnIO](https://pawnio.eu) kernel driver.

### Try Without Hardware (Linux or Windows)

All configuration, validation, and control-loop semantics run natively on both Linux and Windows using the built-in mock backend:

```bash
git clone https://github.com/zkz098/limefan.git && cd limefan

# 1) Create a sample TOML profile and set it as active
cargo run -p limefan-cli -- profile init

# 2) Inspect profiles
cargo run -p limefan-cli -- profile list
cargo run -p limefan-cli -- profile show

# 3) Validate the configuration
cargo run -p limefan-cli -- validate

# 4) Run 15 control-loop ticks against the mock hardware backend
cargo run -p limefan-cli -- sim --ticks 15
```

You can also feed a temperature script (`temps.txt`) into `sim` to observe curve response, hysteresis, step limits, and start/stop thresholds:

```bash
printf '40\n40\n55\n70\n85\n85\n60\n45\n' > temps.txt
cargo run -p limefan-cli -- sim --ticks 8 --script temps.txt

# Or target specific sensor IDs (`-` simulates a missing reading)
printf '/amdcpu/0/temperature/0=80; /lpc/nct6687d/temperature/0=-\n' > temps.txt
cargo run -p limefan-cli -- sim --ticks 3 --script temps.txt --format csv
```

To test the full named-pipe IPC pipeline without Windows hardware, run the built-in fake sidecar:

```bash
cargo run -p limefan-ipc --example fake-sidecar -- --pipe limefan-lhm
cargo run -p limefan-cli -- --sidecar-pipe limefan-lhm hardware doctor
cargo run -p limefan-cli -- sim --backend lhm --ticks 10
```

### Real Hardware (Windows)

Writing PWM registers is the only operation with physical side effects, so CLI hardware commands default to **dry-run** (`DryRunHardware`) unless `--apply` or `--yes` is passed:

```powershell
# Build the .NET 8 self-contained LHM sidecar
dotnet build lhm-sidecar -c Release

# Place lhm-sidecar.exe next to limefan.exe (or set LIMEFAN_LHM_SIDECAR)
limefan --spawn-sidecar hardware list
limefan --spawn-sidecar hardware doctor

# Dry-run 10 ticks (computes commands without writing registers)
limefan --spawn-sidecar sim --backend lhm --ticks 10

# Apply fan control (restores firmware control on exit)
limefan --spawn-sidecar sim --backend lhm --apply

# Install/manage the elevated logon scheduled task (requires Admin once)
limefan service install
limefan service status
limefan service uninstall
```

---

## Configuration

Profiles are stored as human-readable TOML files (run `limefan profile path` to locate yours):

```toml
format_version = 1

[[curves]]
name = "CPU"
mode = "percent"
type = "graph"
temperature_source = "/amdcpu/0/temperature/0"
points = [
  { temp = 40.0, speed = 20.0 },
  { temp = 60.0, speed = 45.0 },
  { temp = 85.0, speed = 100.0 },
]
hysteresis = { up_c = 2.0, down_c = 2.0, response_up_ticks = 1, response_down_ticks = 1, ignore_at_limits = true }

[[controls]]
id = "/lpc/nct6687d/control/0"
name = "CPU Fan"
enabled = true
curve = "CPU"
paired_rpm = "/lpc/nct6687d/fan/0"
start_percent = 30.0     # Startup pulse: 30% for the first 5 ticks
stop_percent = 20.0      # Output 0% when target drops below 20%
step_up = 8.0            # Max +8% per tick
step_down = 8.0          # Max -8% per tick
```

- `[[curves]]`, `[[controls]]`, and `[[custom_sensors]]` preserve ordering in the UI.
- Invalid entries are reported per item with line numbers without crashing the rest of the config.
- `format_version` enables automatic forward migration of older profiles.

---

## Repository Structure

```text
crates/
  limefan-core/            Domain logic: 7 curve types, hysteresis, calibration, avoidance zones (proptest)
  limefan-config/          TOML configuration model, validation, migrations, multi-profile store
  limefan-ipc/             Sidecar wire protocol, framing, named-pipe client/server, FakeSidecar
  limefan-engine/          Hardware trait, 1 Hz control loop, MockHardware, DryRunHardware
  limefan-ctl/             Control-plane IPC protocol & EngineLock (Global\LimeFan.Engine)
  limefan-service/         Privileged daemon host (--daemon / --watchdog) & Task Scheduler manager
  limefan-ui/              Non-elevated Slint desktop UI, curve editor, system tray, i18n (en / zh-CN)
  limefan-backend-lhm/     LHM sidecar backend client (pure Rust IPC, no FFI/.NET dependency)
  limefan-backend-pawnio/  Pure-Rust PawnIO IOCTL backend (Nuvoton Super-I/O)
  limefan-cli/             CLI tool: profile / validate / sim / hardware / adopt / calibrate / service
lhm-sidecar/               .NET 8 self-contained LibreHardwareMonitor sidecar
installer/                 Inno Setup script (limefan.iss) for Windows x64 installer
fuzz/                      libFuzzer targets for IPC & config decoders
docs/                      Specifications, architecture docs, hardware support matrix, and ADRs
tools/                     Developer helper scripts
```

---

## Documentation

| Document | Description |
|---|---|
| [`docs/control-semantics.md`](docs/control-semantics.md) | Control semantics specification (`C-01`..`C-25`) mapped 1:1 to tests |
| [`docs/configuration.md`](docs/configuration.md) | TOML schema reference, migrations, and multi-profile layout |
| [`docs/architecture.md`](docs/architecture.md) | Layering, process/thread model, data flow, and error handling |
| [`docs/hardware-support.md`](docs/hardware-support.md) | Verified motherboards, CPUs, GPUs, and known hardware quirks |
| [`docs/implementation-plan.md`](docs/implementation-plan.md) | Milestones, work breakdown, dependencies, and risk register |
| [`lhm-sidecar/README.md`](lhm-sidecar/README.md) | Sidecar wire protocol and behavioral contract |
| [`docs/adr/`](docs/adr/) | Architecture Decision Records |

---

## Development & Testing

```bash
# Run all workspace unit & integration tests
cargo test --workspace

# Lint with warnings treated as errors
cargo clippy --workspace --all-targets -- -D warnings

# Check formatting
cargo fmt --all --check

# Cross-check Windows target from Linux
rustup target add x86_64-pc-windows-gnu
cargo check --workspace --target x86_64-pc-windows-gnu

# License & advisory audit + architecture gate
cargo deny check licenses advisories bans sources
cargo warden check
```

### Building the Windows Installer Locally

On Windows (with Rust, .NET 8 SDK, and Inno Setup 6 installed):

```powershell
cargo build --release -p limefan-ui -p limefan-service -p limefan-cli
dotnet publish lhm-sidecar -c Release -r win-x64 -p:PublishSingleFile=true -p:IncludeNativeLibrariesForSelfExtract=true -o dist/sidecar
# Copy target/release/limefan-ui.exe, limefan-service.exe, limefan.exe, dist/sidecar/*, LICENSE, NOTICE into dist/staging/
iscc /DAppVersion=0.1.0 /DStagingDir=..\dist\staging installer\limefan.iss
```

Please read [`CONTRIBUTING.md`](CONTRIBUTING.md) before modifying control semantics: specifications and tests must be updated together.

---

## License

Licensed under **`GPL-3.0-or-later`** (chosen for compatibility with PawnIO's `GPL-2.0-or-later` + IOCTL exception). See [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE) for third-party notices and clean-room boundaries.

limefan is an independent open-source project and is not affiliated with or derived from Rem0o's "Fan Control".
