# SpaceMeter

**Zero-Lag Windows NTFS Disk Space Delta & Root-Cause Analyzer — written purely in Rust.**

SpaceMeter fills the gap left by static disk scanners (WizTree, TreeSize, WinDirStat) by answering a single question accurately and instantaneously:

> **"Why did my free disk space change between `[T1 → T2]`?"**

---

## Key Features

- **Zero-Lag NTFS Pipeline (`spacemeter-core`):**
  - Reads NTFS Master File Table (MFT) baseline and incremental `$UsnJrnl` deltas directly via raw volume handles.
  - Measures true **Allocated Size (Size on Disk)** in clusters — accurately accounting for sparse `ext4.vhdx` files, NTFS compression, and OneDrive Files On-Demand.
  - **Estimate-First → Exact Confirm:** Handles `< 500` FRN syncs directly in exact mode; automatically switches to low-overhead statistical estimation during massive file storms (`>= 500` FRNs) and upgrades seamlessly to `Exact` on idle or user confirmation.
  - **Edge-Case Safe:** Tracks unclosed long-lived files (`ext4.vhdx`, `pagefile.sys`, `hiberfil.sys`), distinguishes same-volume `Move` events (zero false spike alerts), deduplicates hard links (`WinSxS`, `pnpm`), skips reparse points/junctions, reconciles hidden/VSS space via `GetDiskFreeSpaceExW`, and recovers cleanly from USN wrap-around (`Resync/Offline Gap`).
- **Ultra-Light Background Architecture (`< 10–15 MB` total idle RAM):**
  - `spacemeter-service`: LocalSystem Windows Service running under `PROCESS_MODE_BACKGROUND_BEGIN` + `IoPriorityVeryLow`, O(1) 60s Watchdog, O(1) `dir_sizes` index, single SQLite WAL database (`4 MB` cache cap, `< 150 MB` automatic tiered rollup), and 2-tier ACL Named Pipe IPC.
  - `spacemeter-tray`: Pure Win32 System Tray stub (`~2–3 MB` RAM, zero GPU/wgpu overhead) delivering interactive 3-button Windows Toast spike alerts.
- **Native Fluent Dark Desktop GUI (`spacemeter-ui`, `iced`):**
  - **Multi-Line Storage History Chart (`0 → dynamic ceiling`):** Plots real stored folder sizes starting at drive root (`L1` children) with direct click-on-line **on-demand drill-down** (`L1 → L2 → … → Ln`), **Breadcrumb & Back** navigation with cached instant parent restore, `Linear / Log` scaling, per-line visibility toggles, silent background delta patching, and `#58A6FF` discrete Selection Interval `(x1 → x2)` dragging with **0-IPC live in-RAM updates**.
  - **Single-Level Delta Breakdown & Delta Treemap:** Strictly synced 100% to the browsed level and `(x1 → x2)` interval without nested branch clutter (Red `#F85149` = Growth, Green `#3FB950` = Reduction), with direct-file visibility and clean single-point (`x1 == x2`) fallback.
  - **Read-Only Safety (v1):** Click any folder to inspect bilingual (**English & Vietnamese**) root-cause explanations, notable file events (`>= 1 MiB`), and safe read-only actions (*Open in Explorer*, *Copy Path*, *Ignore*, *Confirm Exact Measurement*).
- **Privacy & Security First:**
  - **Zero telemetry.**
  - **2-Tier Named Pipe ACL:** Standard users query timelines, live scan, confirm estimates, and edit preferences without UAC; only system-wide settings trigger selective UAC elevation.
  - **SHA-256 Verified Auto-Updater:** Daily GitHub Releases check (configurable: `Auto`, `NotifyOnly`, `Disabled`) enforcing 100% FIPS 180-4 SHA-256 integrity before staging.

---

## Workspace Structure

```text
SpaceMeter/
├── spacemeter-core/      # NTFS MFT/USN engine, SQLite WAL + O(1) dir_sizes, rollup, rules, IPC, SHA-256 updater
├── spacemeter-cli/       # Elevated / Portable CLI for scripting, benchmarks, and JSON output
├── spacemeter-service/   # LocalSystem Windows Service, O(1) Watchdog, adaptive scheduler, ACL Named Pipe server
├── spacemeter-tray/      # Pure Win32 tray icon, menu, Windows Toast notifications, on-demand UI launcher
├── spacemeter-ui/        # Native Fluent Dark desktop GUI built with iced (EN/VI, wgpu + tiny-skia)
└── packaging/            # Inno Setup (.iss), WiX MSI (.wxs), WinGet manifests, release packager (.ps1)
```

---

## Installation

### Option 1 — Installer / WinGet (Recommended)
Run the signed/checksummed `SpaceMeter-Setup-v0.1.1-x64.exe` (Inno Setup) or `SpaceMeter-v0.1.1-x64.msi` (WiX MSI) installer, or install via WinGet once published:
```powershell
winget install SpaceMeter.SpaceMeter
```

### Option 2 — Build & Run from Source (Windows 10/11 x64, Rust 1.85+)
```powershell
# 1. Build optimized release binaries
cargo build --release --workspace

# 2. Register and start the background service (Administrator PowerShell)
.\target\release\spacemeter-service.exe install
sc.exe start SpaceMeterService

# 3. Launch the tray monitor or desktop GUI (normal user PowerShell)
.\target\release\spacemeter-tray.exe
.\target\release\spacemeter-ui.exe
```

---

## Portable CLI Quick Reference

Run `spacemeter-cli.exe` in an Administrator terminal for standalone diagnostics or JSON pipelines:

```powershell
# Index fixed NTFS baseline on C:
spacemeter-cli.exe scan --drive C:

# Sync latest USN Journal changes (--exact skips estimation)
spacemeter-cli.exe sync --drive C: --exact

# Query disk space deltas over the last 1 hour or custom timestamps
spacemeter-cli.exe query --drive C: --last 1h
spacemeter-cli.exe query --drive C: --from 1700000000 --to 1700003600 --json

# Upgrade estimated storm entries to exact allocated sizes
spacemeter-cli.exe confirm --drive C: --path "C:\Users\dev\AppData\Local\Temp"

# Show service/database status and indexed volumes
spacemeter-cli.exe status --json
```

---

## Custom Root-Cause Rules (`rules.toml`)

Override or add custom folder classifiers in `%ProgramData%\SpaceMeter\rules.toml` (syntax errors fall back safely to built-in rules):

```toml
[[rules]]
id = "unreal_ddc"
category = "dev_artifacts"
patterns = ["**/DerivedDataCache/**"]
title_en = "Unreal Engine Derived Data Cache"
title_vi = "Bộ đệm Derived Data Cache của Unreal Engine"
safe_hint_en = "Safe to prune older cache entries from Unreal Editor settings."
safe_hint_vi = "Có thể dọn an toàn các tệp đệm cũ trong cài đặt Unreal Editor."
```

---

## License

Licensed under the [MIT License](LICENSE).
