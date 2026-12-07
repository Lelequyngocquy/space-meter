<a id="readme-top"></a>

<!-- PROJECT SHIELDS -->
<div align="center">

[![Contributors][contributors-shield]][contributors-url]
[![Forks][forks-shield]][forks-url]
[![Stargazers][stars-shield]][stars-url]
[![Issues][issues-shield]][issues-url]
[![MIT License][license-shield]][license-url]
[![Platform][platform-shield]][releases-url]

</div>

<!-- PROJECT HEADER -->
<br />
<div align="center">
  <h1 align="center">SpaceMeter</h1>

  <p align="center">
    <strong>Zero-Lag Windows NTFS Disk Space Delta &amp; Root-Cause Analyzer — written purely in Rust.</strong>
    <br />
    Instant answers to <em>"Why did my free disk space change between <code>[T1 &rarr; T2]</code>?"</em> — including up to 365 days of pre-install NTFS history.
    <br />
    <br />
    <a href="https://github.com/Lelequyngocquy/space-meter/releases"><strong>Download Release &raquo;</strong></a>
    <br />
    <br />
    <a href="#usage">Usage &amp; CLI</a>
    &middot;
    <a href="#architecture">Architecture</a>
    &middot;
    <a href="https://github.com/Lelequyngocquy/space-meter/issues/new?labels=bug">Report Bug</a>
    &middot;
    <a href="https://github.com/Lelequyngocquy/space-meter/issues/new?labels=enhancement">Request Feature</a>
  </p>
</div>

<!-- TABLE OF CONTENTS -->
<details>
  <summary>Table of Contents</summary>
  <ol>
    <li>
      <a href="#about-the-project">About The Project</a>
      <ul>
        <li><a href="#key-features">Key Features</a></li>
        <li><a href="#built-with">Built With</a></li>
      </ul>
    </li>
    <li><a href="#architecture">Architecture</a></li>
    <li>
      <a href="#getting-started">Getting Started</a>
      <ul>
        <li><a href="#prerequisites">Prerequisites</a></li>
        <li><a href="#installation">Installation</a></li>
      </ul>
    </li>
    <li>
      <a href="#usage">Usage</a>
      <ul>
        <li><a href="#desktop-gui--ai-ready-log-export">Desktop GUI &amp; AI-Ready Log Export</a></li>
        <li><a href="#portable-cli-quick-reference">Portable CLI Quick Reference</a></li>
        <li><a href="#custom-root-cause-rules-rulestoml">Custom Root-Cause Rules (<code>rules.toml</code>)</a></li>
      </ul>
    </li>
    <li><a href="#roadmap">Roadmap</a></li>
    <li><a href="#contributing">Contributing</a></li>
    <li><a href="#license">License</a></li>
    <li><a href="#contact">Contact</a></li>
    <li><a href="#acknowledgments">Acknowledgments</a></li>
  </ol>
</details>

---

## About The Project

Static disk scanners (WizTree, TreeSize, WinDirStat) tell you what is occupying your drive *right now*, but they cannot explain *when* your space vanished or *which process or folder* caused a sudden drop.

**SpaceMeter** bridges that gap natively on Windows NTFS with a tiny background collector and a hardware-accelerated native desktop interface:

> **"Why did my free disk space change between `[T1 -> T2]`?"**

From the very first launch, SpaceMeter reconstructs up to **365 days of pre-install history** directly from NTFS `$MFT` timestamps and the pre-existing `$UsnJrnl` buffer, then tracks every post-install byte change seamlessly with zero false spikes, zero telemetry, and near-zero idle RAM/CPU overhead.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

### Key Features

- **Zero-Lag NTFS Pipeline (`spacemeter-core`):**
  - Streams NTFS Master File Table (`$MFT`) baselines and incremental `$UsnJrnl` deltas directly via raw volume handles.
  - Measures true **Allocated Size (Size on Disk)** in clusters — accurately accounting for sparse `ext4.vhdx` files, NTFS compression, and OneDrive Files On-Demand.
  - **Estimate-First &rarr; Exact Confirm:** Handles `< 500` FRN syncs in exact mode; switches automatically to low-overhead statistical estimation during massive file storms (`>= 500` FRNs) and upgrades cleanly to `Exact` on idle or user confirmation.
  - **Edge-Case Safe:** Tracks long-lived open files (`ext4.vhdx`, `pagefile.sys`, `hiberfil.sys`), distinguishes same-volume `Move` events (zero false spike alerts), deduplicates hard links (`WinSxS`, `pnpm`), skips reparse points/junctions, reconciles hidden/VSS space via `GetDiskFreeSpaceExW`, and recovers cleanly from USN wrap-around (`Resync/Offline Gap`).
- **Cold-Start 365-Day Historical Reconstruction:**
  - Extracts `$STANDARD_INFORMATION` and `$FILE_NAME` creation/write timestamps in the same `$MFT` pass (zero extra disk I/O) and fuses them with the existing `$UsnJrnl` window (including recent cross-directory moves and notable deletions).
  - Anchors history backwards from exact current `dir_sizes` for a seamless, zero-false-spike transition across the installation boundary, with one-time automatic backfill for upgraded databases.
- **Ultra-Light Collector & Hybrid Packed Storage (`< 1–15 MB` idle RAM):**
  - `spacemeter-service`: LocalSystem Windows Service (Delayed Auto-Start) with thread-level **EcoQoS** (`SetThreadInformation` + `IoPriorityVeryLow`), power-aware cadence (`15m` AC / `30m` Battery), `Condvar` event-driven sleep (~0% idle CPU), O(1) `dir_sizes` index, and lock-free read-only WAL IPC.
  - **Schema v10 Compact SQLite WAL:** Hybrid packed FRN store (`frn_chunks` with PresenceBitmap + Varint/RLE + `frn_hot_buffer`), deduplicated `path_dict`, and 4-tier 365-day `history_packed_blocks` (`1.5 MB` page cache cap + working-set trim).
  - `spacemeter-tray`: Pure Win32 System Tray stub (`~2–3 MB` RAM, zero GPU/wgpu overhead) delivering interactive 3-button Windows Toast spike alerts.
- **Native Fluent Dark GUI (`spacemeter-ui`, `iced`) & AI-Ready Log Export:**
  - **Multi-Line Storage History Chart:** Plots real folder sizes starting at drive root (`L1 -> L2 -> ... -> Ln`) with direct click-on-line drill-down, cached Breadcrumb/Back navigation, `15m / 1h / 24h / 7d / 30d / 90d / 365d` presets, `Linear / Log` scaling, per-line hide/isolate toggles, and `#58A6FF` discrete interval dragging (`x1 -> x2`) with **0-IPC live in-RAM slicing**.
  - **Single-Level Delta Breakdown & Treemap:** Strictly synced to the active level and `(x1 -> x2)` interval (Red `#F85149` = Growth, Green `#3FB950` = Reduction), with direct-file visibility and single-point (`x1 == x2`) fallback.
  - **AI-Ready Context Log Export (`Export Log`):** Exports a structured `.md` or `.json` diagnostic report scoped strictly to currently visible chart series (**Zero Hidden-Data Leak**), bundling deep subtree breakdowns, notable file events, timeline progression, and SpaceMeter `safe_hint` / `process_hint` guidance ready to paste into ChatGPT, Claude, or Gemini.
  - **Read-Only Safety (v1):** Bilingual (**English & Vietnamese**) root-cause inspector with safe read-only actions (*Open in Explorer*, *Copy Path*, *Ignore*, *Confirm Exact Measurement*).
- **Privacy & Security First:**
  - **Zero telemetry.** All indexing, queries, and exports stay 100% local.
  - **2-Tier Named Pipe ACL:** Standard users query timelines, live scan, export logs, confirm estimates, and edit preferences without UAC; only system-wide settings trigger targeted UAC elevation.
  - **SHA-256 Verified Auto-Updater:** Daily GitHub Releases check (`Auto`, `NotifyOnly`, `Disabled`) enforcing FIPS 180-4 SHA-256 verification before staging.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

### Built With

- [![Rust][rust-badge]][rust-url]
- [![iced][iced-badge]][iced-url]
- [![SQLite][sqlite-badge]][sqlite-url]
- [![Windows API][win32-badge]][win32-url]

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Architecture

```mermaid
flowchart LR
    NTFS["NTFS Volumes\n$MFT + $UsnJrnl"] --> Core["spacemeter-core\nMFT/USN Engine · Cold-Start · Codec"]
    Core <--> DB[("SQLite WAL (Schema v10)\nfrn_chunks · path_dict · history_packed_blocks")]
    DB <--> Svc["spacemeter-service\nLocalSystem · EcoQoS · 2-Tier ACL Pipe"]
    Svc <-->|Named Pipe IPC| UI["spacemeter-ui\nFluent Dark GUI (iced) · AI Log Export"]
    Svc <-->|Named Pipe IPC| Tray["spacemeter-tray\nPure Win32 Tray · Toast Alerts"]
    DB <--> CLI["spacemeter-cli\nPortable Admin CLI · JSON/Table"]
```

```text
SpaceMeter/
├── spacemeter-core/      # NTFS MFT/USN engine, Cold-Start reconstruction, packed FRN/history SQLite WAL, rules, IPC, SHA-256 updater
├── spacemeter-cli/       # Elevated / Portable CLI for scripting, benchmarks, and JSON output
├── spacemeter-service/   # LocalSystem Windows Service, O(1) Watchdog, EcoQoS power-aware scheduler, read-only WAL Named Pipe server
├── spacemeter-tray/      # Pure Win32 tray icon, menu, Windows Toast notifications, on-demand UI launcher
├── spacemeter-ui/        # Native Fluent Dark desktop GUI built with iced (EN/VI, wgpu + tiny-skia, AI-ready log exporter)
└── packaging/            # Inno Setup (.iss), WiX MSI (.wxs), WinGet manifests, release packager (.ps1)
```

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Getting Started

### Prerequisites

- **OS:** Windows 10 / Windows 11 (x64) with NTFS fixed volumes
- **Privileges:** Administrator access is required once to install `SpaceMeterService` (or to run standalone `spacemeter-cli.exe` MFT/USN scans); day-to-day GUI and Tray usage runs as a standard user with zero UAC prompts.
- **Building from source:** [Rust toolchain](https://rustup.rs/) `1.85+` (`x86_64-pc-windows-msvc`)

### Installation

#### Option 1 — Installer or WinGet (Recommended)

Download and run the checksummed `SpaceMeter-Setup-v0.1.1-x64.exe` (Inno Setup) or `SpaceMeter-v0.1.1-x64.msi` (WiX MSI) from [GitHub Releases][releases-url], or install via WinGet once published:

```powershell
winget install SpaceMeter.SpaceMeter
```

#### Option 2 — Build & Run from Source

1. Clone the repository:
   ```powershell
   git clone https://github.com/Lelequyngocquy/space-meter.git
   cd space-meter
   ```
2. Build optimized release binaries:
   ```powershell
   cargo build --release --workspace
   ```
3. Register and start the background service (**Administrator PowerShell**):
   ```powershell
   .\target\release\spacemeter-service.exe install
   sc.exe start SpaceMeterService
   ```
4. Launch the Tray monitor or Desktop GUI (**standard user PowerShell**):
   ```powershell
   .\target\release\spacemeter-tray.exe
   .\target\release\spacemeter-ui.exe
   ```

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Usage

### Desktop GUI & AI-Ready Log Export

1. Pick a tracked NTFS drive (`C:\`, `D:\`, ...) and a time preset (`15m`, `1h`, `24h`, `7d`, `30d`, `90d`, `365d`).
2. Drag across the **Multi-Line Storage History Chart** to isolate any `[T1 -> T2]` interval; click a line to drill down (`L1 -> L2 -> ... -> Ln`) or click legend chips to hide/isolate specific branches.
3. Click **`Export Log`** (`Tải Log`) in the chart header to save a self-contained **`.md`** or **`.json`** diagnostic report containing only your currently visible series, deep subfolder contributors, notable file events, timeline progression, and SpaceMeter root-cause hints — ready to drop directly into an AI assistant for safe cleanup advice.

### Portable CLI Quick Reference

Run `spacemeter-cli.exe` in an Administrator terminal for standalone diagnostics or JSON automation pipelines:

```powershell
# Index fixed NTFS baseline on C: (includes Cold-Start historical reconstruction)
spacemeter-cli.exe scan --drive C:

# Sync latest USN Journal changes (--exact skips estimation)
spacemeter-cli.exe sync --drive C: --exact

# Query disk space deltas over a rolling window or custom Unix timestamps
spacemeter-cli.exe query --drive C: --last 7d
spacemeter-cli.exe query --drive C: --from 1700000000 --to 1700003600 --json

# Upgrade estimated storm entries to exact allocated sizes
spacemeter-cli.exe confirm --drive C: --path "C:\Users\dev\AppData\Local\Temp"

# Show service/database status and indexed volumes
spacemeter-cli.exe status --json
```

### Custom Root-Cause Rules (`rules.toml`)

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

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Roadmap

- [x] Zero-lag NTFS `$MFT` + `$UsnJrnl` delta engine with Estimate-First &rarr; Exact Confirm
- [x] Hybrid packed SQLite WAL storage (Schema v10) with 365-day tiered retention & EcoQoS collector
- [x] Cold-Start 365-day historical reconstruction (`$MFT` timestamps + pre-existing `$UsnJrnl` + one-time backfill)
- [x] Native Fluent Dark GUI (`iced`) with `L1 -> Ln` drill-down, EN/VI i18n, and 2-tier Named Pipe ACL
- [x] AI-Ready Context Log Export (`.md` / `.json`) with strict zero hidden-data leak
- [ ] Optional on-demand Volume Shadow Copy (VSS) diff scan when restore points are present
- [ ] Official WinGet community package publication

See the [open issues][issues-url] for a full list of proposed features and known issues.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Contributing

Contributions make the open-source community an awesome place to learn, inspire, and create. Any contributions are **greatly appreciated**.

1. Fork the Project
2. Create your Feature Branch (`git checkout -b feat/amazing-feature`)
3. Run quality checks before opening a PR:
   ```powershell
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
4. Commit your Changes (`git commit -m 'feat(scope): add amazing feature'`)
5. Push to the Branch (`git push origin feat/amazing-feature`)
6. Open a Pull Request

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## License

Distributed under the **MIT License**. See [`LICENSE`](LICENSE) for more information.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Contact

- **Repository:** [github.com/Lelequyngocquy/space-meter](https://github.com/Lelequyngocquy/space-meter)
- **Bug Reports & Feature Requests:** [GitHub Issues][issues-url]

<p align="right">(<a href="#readme-top">back to top</a>)</p>

---

## Acknowledgments

- [iced](https://iced.rs/) — Cross-platform native GUI library for Rust
- [windows-rs](https://github.com/microsoft/windows-rs) — Official Rust projections for Win32 / NTFS APIs
- [rusqlite](https://github.com/rusqlite/rusqlite) — Ergonomic SQLite bindings for Rust
- [Best-README-Template](https://github.com/othneildrew/Best-README-Template) — Inspiration for this README's structure and layout

<p align="right">(<a href="#readme-top">back to top</a>)</p>

<!-- MARKDOWN LINKS & IMAGES -->
[contributors-shield]: https://img.shields.io/github/contributors/Lelequyngocquy/space-meter.svg?style=for-the-badge
[contributors-url]: https://github.com/Lelequyngocquy/space-meter/graphs/contributors
[forks-shield]: https://img.shields.io/github/forks/Lelequyngocquy/space-meter.svg?style=for-the-badge
[forks-url]: https://github.com/Lelequyngocquy/space-meter/network/members
[stars-shield]: https://img.shields.io/github/stars/Lelequyngocquy/space-meter.svg?style=for-the-badge
[stars-url]: https://github.com/Lelequyngocquy/space-meter/stargazers
[issues-shield]: https://img.shields.io/github/issues/Lelequyngocquy/space-meter.svg?style=for-the-badge
[issues-url]: https://github.com/Lelequyngocquy/space-meter/issues
[license-shield]: https://img.shields.io/github/license/Lelequyngocquy/space-meter.svg?style=for-the-badge
[license-url]: https://github.com/Lelequyngocquy/space-meter/blob/main/LICENSE
[platform-shield]: https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?style=for-the-badge&logo=windows&logoColor=white
[releases-url]: https://github.com/Lelequyngocquy/space-meter/releases
[rust-badge]: https://img.shields.io/badge/Rust-1.85+-000000?style=for-the-badge&logo=rust&logoColor=white
[rust-url]: https://www.rust-lang.org/
[iced-badge]: https://img.shields.io/badge/iced-0.14-3584E4?style=for-the-badge
[iced-url]: https://iced.rs/
[sqlite-badge]: https://img.shields.io/badge/SQLite-WAL%20Schema%20v10-003B57?style=for-the-badge&logo=sqlite&logoColor=white
[sqlite-url]: https://www.sqlite.org/
[win32-badge]: https://img.shields.io/badge/Windows%20NTFS-Win32%20API-0078D6?style=for-the-badge&logo=windows&logoColor=white
[win32-url]: https://github.com/microsoft/windows-rs
