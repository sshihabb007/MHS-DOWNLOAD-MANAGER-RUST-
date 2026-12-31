<div align="center">

<img src="assets/mdm.png" width="96" height="96" alt="MHS Download Manager Logo" />

# MHS Download Manager `v2.3.0` (100% Pure-Rust Native Edition)

**Native Rust + Win32/Direct2D Windows x64 Download Accelerator, Full BitTorrent P2P Client, Smart Browser Stream Sniffer, Lossless Media Muxer & 16-Tool MCP Server**

Developed by **[Mehedi Hasan Shihab](https://sshihabb007.github.io/)** (`@sshihabb007`)

[![Latest Release](https://img.shields.io/github/v/release/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-?label=Release&color=0D74E7&style=for-the-badge&logo=github)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases)
[![Rust 2024](https://img.shields.io/badge/Rust-Edition%202024%20(Native%20Win32%20%2B%20D2D)-EA580C?style=for-the-badge&logo=rust&logoColor=white)](#build-from-source)
[![Build & Release](https://img.shields.io/github/actions/workflow/status/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/build.yml?branch=main&label=Build&color=10B981&style=for-the-badge&logo=githubactions&logoColor=white)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/actions/workflows/build.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20(x64)-06B6D4?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases)
[![Zero Runtime Dependencies](https://img.shields.io/badge/Runtime-Zero%20Dependencies%20(%2Bcrt--static)-3B82F6?style=for-the-badge)](#security-and-hygiene)
[![License: MIT](https://img.shields.io/badge/License-MIT-F59E0B?style=for-the-badge)](LICENSE)

<br />

[![Download Setup Installer](https://img.shields.io/badge/%E2%AC%87%20DOWNLOAD%20SETUP%20INSTALLER%20(x64%20Recommended)-v2.3.0-0D74E7?style=for-the-badge&logo=windows11&logoColor=white)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Setup-2.3.0-x64.exe)
[![Download Portable ZIP](https://img.shields.io/badge/%E2%AC%87%20Download%20Portable%20ZIP%20(x64)-v2.3.0-1E293B?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Portable-2.3.0-x64.zip)
[![Download Extension ZIP](https://img.shields.io/badge/%E2%AC%87%20Browser%20Extension%20ZIP-v2.3.0-7C3AED?style=for-the-badge&logo=googlechrome&logoColor=white)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Browser-Extension-2.3.0.zip)

[**🚀 What's New in v2.3.0**](#whats-new-v2) · [**⬇ Download & Install**](#download-installer) · [**🌐 Browser Extension**](#extension-setup) · [**✨ Features**](#key-features) · [**🏗️ Rust Architecture**](#architecture) · [**🛡️ Security**](#security-and-hygiene) · [**🛠️ Build from Source**](#build-from-source) · [**⌨️ CLI & MCP**](#cli-reference) · [**📜 History**](#release-history) · [**👨‍💻 Developer**](#developer)

</div>

---

<a id="whats-new-v2"></a>
## 🚀 What's New in `v2.3.0` (100% Pure Rust & Maximum Optimization)

**MHS Download Manager `v2.3.0`** eliminates every remaining legacy C# / `.NET` file and inline build/audit script (`0` `.cs` files, `0` `Add-Type` calls), introduces the pure-Rust `mhs-xtask` build/packaging/SEC-11 auditor, and optimizes the full native stack:

- **100% Pure-Rust Codebase & Tooling (`bins/mhs-xtask`):** Deleted all 71 archived C# sources (`src/`) and replaced all inline C# build/audit tooling with a 15-member pure-Rust Cargo workspace (pure-Rust PE CheckSum, `RT_RCDATA` resource embedding, Deflate level-9 ZIP packaging, and `SEC-11` PE entropy/header auditing).
- **Leaner Native Binaries (`-344 KiB` on `mdm.exe`, `-122.5 KiB` on `Setup.exe`):** Enabled `/OPT:REF` & `/OPT:ICF`, pruned unused crate features (`qrcode`, `reqwest`, `regex`, `Setup` `windows`/`zip`), replaced `trash` (duplicate `windows 0.62` + `jiff`) with native Win32 `SHFileOperationW`, and tuned hot-crate `opt-level = 3`.
- **Higher Throughput & Lower Latency:** Lock-free `ArcSwap<AppConfig>`, bounded Tokio runtime (`2..=6` workers), larger HTTP/2 flow-control windows (`2 MiB`/`8 MiB`) & `128` pooled connections/host, `128 KiB` VPN relay buffers, `thread_local!` Win32 overlapped I/O events with `512 KiB` disk coalescing & checksum buffers, zero redundant post-download SHA-256 disk re-reads, and zero-disk-I/O cached `bridge.token` verification.
- **0% Idle CPU/GPU & Faster Startup (`-7.0%` Working Set):** Guarded 5-second idle scheduler repaints, eliminated redundant `UiSnapshot` clones and `WM_PAINT` double-renders, lazily initialized `StandalonePopupManager` & `FloatingDropTarget` D2D stacks, cached the DirectWrite font probe, and skipped unchanged Taffy `VirtualGrid` layouts (`8.63 µs` / frame across `100,000` rows).

### Version Manager & Zero-Bloat Rollback (`v2.2.0`+)

**MHS Download Manager `v2.2.0`** introduces a built-in, security-hardened **Version Manager & Rollback** suite inside **Settings → Updates & P2P** — letting you move cleanly back and forth between published releases with **0 B of leftover installation/staging bloat** and non-intrusive smart update notifications:

- **In-App Version Manager & One-Click Rollback:** Browse all published GitHub Releases (`Version`, `Status`, `Published`, `Package`) directly in **Settings → Updates & P2P**, inspect SHA-256 verification badges and release notes, and **Upgrade**, **Rollback**, or **Reinstall** any release (or click **`Quick Rollback`**) while preserving all downloads, settings, and DPAPI secrets.
- **Zero-Bloat Stream-Verify-Swap-Purge Architecture:** Old release binaries are never cached locally. Portable mode swaps `mdm.exe` and `extension/` atomically in place and deletes `updates\stage_<uuid>\` before exit (`0 B` leftover); Setup mode tracks `<InstallDir>\install_manifest.json` (`< 2 KB`) to automatically prune obsolete files and empty subdirectories on rollback, and Settings exposes a live `Update Staging: 0 B` readout + `[Clean Staging]` action.
- **Smart Notification Cadence:** Rolled-back users are never nagged about versions they rolled back from and receive **only one notification** when a brand-new release ships on GitHub; latest-track users receive automatic update notifications only after each **4-day gap** (while manual **Check for Updates Now...** always runs immediately).
- **Full `SEC-10` Verification & CLI Parity:** Keeps strict anti-downgrade checks on automatic updates, enforces official HTTPS origin + constant-time `SHA256SUMS.txt` + non-inheritable pinned-handle re-hashing on every explicit switch, updates all desktop/installer/extension defaults to `sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-`, and adds `mdm.exe --cli versions`, `switch-version <tag>`, and `clean-updates` (34 CLI subcommands total).

### Core Pure-Rust Native Architecture (`v2.0.0`+)

**MHS Download Manager `v2.0.0`** is a ground-up, clean-room rewrite of the entire desktop application, transfer engines, BitTorrent stack, lossless media muxer, local servers, Setup Wizard, and Uninstaller in **Rust (Edition 2024)** — delivering true native Win32/Direct2D performance with **zero `.NET Framework` and zero VC++ Redistributable dependencies** (`+crt-static`), while preserving **100% drop-in upgrade compatibility** with existing `v1.2.4` user settings, download history, DPAPI secrets, CLI switches, and browser extension workflows.

- **Pure-Rust Win32 + Direct2D + DirectWrite + Taffy UI (`mhs-ui`):** Hardware-accelerated native GUI that preserves the familiar dark/light DWM custom chrome, 6-menu MenuStrip, 11-button 3-stop gradient vector ribbon, `TRANSFERS` sidebar + Local Storage card, 8-column `VirtualGrid`, 4-pill status footer, 10 built-in themes + custom `.toml` themes, and 11-tab multiline `Configuration` (`Options`) dialog.
- **Standalone Native Win32 Download Popups & Dual-Bar Telemetry:** Browser captures open standalone TopMost **Download File Info** (`626×402`) with live URL probing, multi-window **Download Progress** (`596×474` / `596×318`) with a Direct2D cyan-to-violet **Overall Progress Bar**, **Dynamic Segmentation Map Bar**, real-time speed sparkline, `MBps ↔ Mbps` unit switcher, live 1-based **Connections** table, and green `Resume capability: Yes • Server: [CC] IP` badge, plus standalone **Download Complete**, **Download All Links**, **Add Torrent / Magnet**, and 3-tab **Torrent Inspector** dialogs.
- **High-Speed Async Engine + YouTube/Facebook CDN Hardening (`mhs-engine`, `mhs-net`, `mhs-media`):** Tokio async `1–128` NTFS sparse dynamic segment engine with authoritative live-probe size reconciliation (eliminating bitrate-estimate `HTTP 206 Content-Range total mismatch` failures on Facebook `fbcdn.net` DASH streams), parallel ranged companion audio downloads (`4` concurrent workers) + lossless pure-Rust ISO-BMFF/Matroska muxing, `fbcdn.net`/`cdninstagram.com` raw query sanitization (`bytestart`/`byteend`/`alr` stripped while preserving base64 `efg=...==`), `VISIONOS`/`ANDROID`/`IOS`/`ANDROID_VR` YouTube InnerTube healing, post-probe HLS routing, and `416`/HTML-interstitial/`BrowserRelayHub` fallbacks.
- **Browser Extension `v2.0.0` (Chromium + Firefox MV3):** Synced across both manifests and popup UI to `v2.0.0` with `chrome.storage.session` bridge token persistence across MV3 Service Worker sleeps, proactive `X-MHS-Bridge-Token` auth with automatic `401`/`403` token refresh + Native Messaging fallback, structured JSON error surfacing, resilient `/shihab/relay-jobs?wait=20000` long-polling, and authoritative `206 Content-Range` tracking during browser relay transfers.
- **Hardware-Hardened Native PE Binaries (`SEC-11`):** Every compiled executable (`mdm.exe`, `Uninstall.exe`, `MHS-Download-Manager-Setup-2.0.0-x64.exe`) is statically linked (`+crt-static`), built with LTO (`lto = "fat"`), stripped symbols, `/DYNAMICBASE`, `/NXCOMPAT`, `/HIGHENTROPYVA`, `/CETCOMPAT` (`DllCharacteristics = 0x8160`), `asInvoker` manifest, valid PE `CheckSum`, clean `.rsrc` `RT_RCDATA` installer payload packaging, zero developer paths, and verified automatically by [`scripts/audit_pe_hygiene.ps1`](scripts/audit_pe_hygiene.ps1).
- **100% `v1.2.4` Upgrade & Data Compatibility:** Existing `%LOCALAPPDATA%\ShihabMehediIDM\shihab_config.json`, `mehedi_downloads.json`, DPAPI/AES vault entries, `bridge.token`, paired LAN devices, legacy IDM `/d /p /f /n /q /a /s /fromhost` switches, all 31 `--cli` subcommands, and all 16 `--mcp` JSON-RPC tools continue working seamlessly out of the box.

---

<a id="download-installer"></a>
## ⬇️ Download & Install MHS Download Manager `v2.3.0` (Windows x64)

> [!TIP]
> ### ⭐ Recommended: Official Windows x64 Setup Installer (`v2.3.0`)
>
> 👉 **[Download `MHS-Download-Manager-Setup-2.3.0-x64.exe` (Latest Official Setup Installer)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Setup-2.3.0-x64.exe)**
>
> - **All-in-One Program Files Setup:** Installs cleanly into `C:\Program Files (x86)\MHS Download Manager` (using `asInvoker` + targeted UAC elevation when writing to Program Files) with native Rust `mdm.exe`, dedicated payload-free `Uninstall.exe` (`~346 KB`), Desktop & Start Menu shortcuts, `magnet:` & `.torrent` associations, 14+ browser Native Messaging host registration, clean-state `install_manifest.json` orphan pruning on upgrade/rollback, and an atomically updated **`<InstallDir>\extension\`** folder on every switch.
> - **Built-in SHA-256 Auto-Updater, Version Rollback & SLSA Provenance:** Checks GitHub Releases automatically (`REST API` + rate-limit-free `GitHub Web` fallback), verifies `SHA256SUMS.txt` under a non-inheritable read lock, supports clean upgrades/rollbacks/reinstalls from Settings with `0 B` staging leftovers, and ships with GitHub SLSA provenance. See [`docs/CODE_SIGNING_AND_TRUST.md`](docs/CODE_SIGNING_AND_TRUST.md) for Authenticode signing and SmartScreen trust setup.

### Official Release Downloads

| Release Asset | Recommended For | Direct Download (`v2.3.0`) | What It Contains |
| :--- | :--- | :--- | :--- |
| **`MHS-Download-Manager-Setup-2.3.0-x64.exe`** | **⭐ Standard Desktop Install *(Recommended)*** | [**⬇ Download Setup `.exe`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Setup-2.3.0-x64.exe) | Native Rust x64 Setup Wizard (`mdm.exe` + unpacked `<InstallDir>\extension\` + dedicated `Uninstall.exe` + shortcuts + `magnet:`/`.torrent` associations + Native Messaging). |
| **`MHS-Download-Manager-Portable-2.3.0-x64.zip`** | **Portable Bundle (App + Extension)** | [**⬇ Download Portable `.zip`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Portable-2.3.0-x64.zip) | Ready-to-extract portable bundle containing `mdm.exe`, unpacked `extension\` (`v2.3.0`), `README.md`, and `LICENSE`. |
| **`MHS-Download-Manager-Portable-2.3.0-x64.exe`** | **Single-File Portable EXE** | [**⬇ Download Portable `.exe`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Portable-2.3.0-x64.exe) | Standalone zero-install `mdm.exe` executable. Run from any folder (auto-registers per-user Native Messaging for browser integration). |
| **`MHS-Browser-Extension-2.3.0.zip`** | **Standalone Extension Archive** | [**⬇ Download Extension `.zip`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Browser-Extension-2.3.0.zip) | Unpacked Manifest V3 browser extension archive (`v2.3.0`) for Chromium & Firefox *(Setup `.exe` and Portable `.zip` users already have `extension\`)*. |
| **`SHA256SUMS.txt`** | **Cryptographic Integrity Check** | [**⬇ View `SHA256SUMS.txt`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/SHA256SUMS.txt) | Official SHA-256 checksums used both for manual verification and the built-in fail-closed Auto-Updater. |

### Option A — Install Using the Setup `.exe` *(Recommended)*

1. Download **[`MHS-Download-Manager-Setup-2.3.0-x64.exe`](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Setup-2.3.0-x64.exe)** from [**GitHub Releases**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases).
2. Double-click `MHS-Download-Manager-Setup-2.3.0-x64.exe` to launch the Setup Wizard.
3. Choose your installation folder (default preserves seamless `v1.2.4` / `v2.0.x` / `v2.1.0` / `v2.2.0` → `v2.3.0` in-place upgrades):
   ```text
   C:\Program Files (x86)\MHS Download Manager
   ```
4. Click **Install Now**. Setup installs the desktop app and places the ready-to-load `v2.3.0` browser extension inside `<InstallDir>\extension\`:
   ```text
   <InstallDir>\
   ├── mdm.exe                      # MHS Download Manager 2.3.0 (Native Rust x64 Desktop App)
   ├── extension\                   # Unpacked Browser Extension v2.3.0 (load this folder in your browser!)
   │   ├── manifest.json            # Chromium MV3 manifest (Chrome / Brave / Edge / Opera / Vivaldi)
   │   ├── manifest.firefox.json    # Firefox / Gecko MV3 manifest
   │   ├── mehedi_content.js        # Floating 'Download Video' pill, sniffer, page relay & update toast
   │   ├── mehedi_page_hook.js      # MSE / XHR / fetch / Comet / Fiber media & player hook
   │   ├── shihab_background.js     # Gesture guard, Incognito isolation, token/relay & multi-server sync
   │   ├── shihab_popup.html        # Toolbar popup UI, server switcher & update banner
   │   ├── shihab_popup.css         # Popup styling
   │   ├── mehedi_popup.js          # Popup controller & inline error feedback
   │   ├── shihab_captured.html     # Captured-downloads helper view
   │   ├── mehedi_captured.js       # Captured-downloads controller
   │   └── images\                  # Extension & developer icons
   ├── Uninstall.exe                # Dedicated Payload-Free Native Rust Uninstaller
   ├── README.md                    # Documentation
   └── LICENSE                      # MIT License
   ```
5. Keep **"Launch MHS Download Manager 2.3.0 now"** checked and click **Finish**.

### Option B — Run Portable *(Zero Installation)*

1. Download **[`MHS-Download-Manager-Portable-2.3.0-x64.zip`](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest/download/MHS-Download-Manager-Portable-2.3.0-x64.zip)** and extract it into any permanent folder (e.g., `D:\Tools\MHS-Download-Manager\`).
2. Run `mdm.exe`. It starts the local loopback bridge automatically on `http://127.0.0.1:45779` and registers per-user HKCU Native Messaging for your installed browsers.
3. Load the extracted `extension\` folder in your browser using the steps below.

---

<a id="extension-setup"></a>
## 🌐 Browser Extension Setup (`v2.3.0` MV3)

> [!IMPORTANT]
> **No Web Store account required — takes 30 seconds!**
> When installed via **`MHS-Download-Manager-Setup-2.3.0-x64.exe`**, the unpacked `v2.3.0` extension is already ready at:
> ```text
> C:\Program Files (x86)\MHS Download Manager\extension
> ```
> *(Or `<YourCustomInstallDir>\extension` / your extracted Portable ZIP `extension` folder.)*

### Step 1 — Open or Copy Your Extension Folder Path

Use **any** of these 3 instant methods:
1. **Setup Finish Screen:** `<InstallDir>\extension` is **automatically copied to your clipboard** (with **Copy Path** and **Open Folder** buttons).
2. **Inside MHS Download Manager:** Click **Help → Open Browser Extension Folder...** (or **`☰` Menu → Open Browser Extension Folder...**).
3. **Windows Start Menu:** Open **Start → MHS Download Manager → MHS Browser Extension Folder**.

### Step 2 — Load Into Your Browser

| Browser | Extensions Page URL | Enable Developer Mode | Action |
| :--- | :--- | :--- | :--- |
| **Google Chrome** | `chrome://extensions` | Top-right toggle (**Developer mode**) | Click **Load unpacked** → select `extension` folder |
| **Brave Browser** | `brave://extensions` | Top-right toggle (**Developer mode**) | Click **Load unpacked** → select `extension` folder |
| **Microsoft Edge** | `edge://extensions` | Left sidebar (**Developer mode**) | Click **Load unpacked** → select `extension` folder |
| **Opera / Opera GX** | `opera://extensions` | Top-right toggle (**Developer mode**) | Click **Load unpacked** → select `extension` folder |
| **Vivaldi / Chromium** | `vivaldi://extensions` | Top-right toggle (**Developer mode**) | Click **Load unpacked** → select `extension` folder |
| **Mozilla Firefox** | `about:debugging#/runtime/this-firefox` | Built-in Temporary Add-on loader | Copy `manifest.firefox.json` over `manifest.json` in a copy of `extension`, then click **Load Temporary Add-on...** → select `manifest.json` |

### Detailed Chromium Steps (Chrome, Brave, Edge, Opera, Vivaldi)

1. Open your browser's Extensions page (`chrome://extensions`, `brave://extensions`, `edge://extensions`, or `opera://extensions`).
2. Switch **Developer mode** **ON**.
3. Click **Load unpacked**.
4. Paste `C:\Program Files (x86)\MHS Download Manager\extension` into the folder dialog address bar, press **Enter**, verify you are inside the **`extension`** folder (containing `manifest.json`), and click **Select Folder**.
5. Pin **MHS Download Manager Integration Module** from the browser Extensions puzzle menu.
6. Click the pinned **MHS** icon — when `mdm.exe` is running, the status dot turns green and shows **`Connected · mdm.exe v2.3.0`**.

> [!TIP]
> **Upgrading from `v1.2.4` / `v2.0.x` / `v2.1.0` / `v2.2.0` → `v2.3.0`:**
> - After upgrading `mdm.exe`, open `chrome://extensions` (or `brave://extensions` / `edge://extensions`) and click **Reload (`↻`)** on the MHS Download Manager card so the browser activates the updated `v2.3.0` scripts.
> - **Private / Incognito Windows:** Enable *"Allow in Incognito"* / *"Allow in Private"* on the extension card if you want private-window capture — MHS strictly isolates Incognito cookie stores (`inc:` vs `std:`) and never persists private download metadata unless you opt in.

---

<a id="auto-updater"></a>
## 🔄 Automatic Updates, Version Manager & Zero-Bloat Rollback

MHS Download Manager includes a built-in, fail-closed **GitHub Releases Auto-Updater & Version Manager** in **Settings → Updates & P2P**:
- **Smart Notification Cadence:** Checks GitHub Releases in the background while respecting non-intrusive notification rules — **latest-track users** receive automatic update notifications only after each **4-day gap**, **rolled-back users** are notified **only once** when a brand-new release ships on GitHub, and manual **Check for Updates Now... (`Ctrl+U`)** or CLI (`mdm.exe --cli check-update` / `versions` / `switch-version` / `clean-updates`) always executes immediately.
- **Rate-Limit Resilient:** Queries `api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases` first and falls back to `https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases` + `SHA256SUMS.txt` if unauthenticated GitHub REST API limits (`403`/`429`) are encountered.
- **Fail-Closed Cryptographic Verification (`SEC-10`):** Streams the release asset to a staging file, enforces constant-time SHA-256 verification against `SHA256SUMS.txt` under an active non-inheritable read lock, preserves strict anti-downgrade protection on automatic upgrades, and deletes any tampered or mismatched file immediately.
- **Zero-Bloat In-Place Upgrade & Rollback (`0 B` Leftovers):**
  - **Installed Setup Mode:** Launches verified `MHS-Download-Manager-Setup-*-x64.exe` silently (`--shihab-update-mode`, `--shihab-cleanup-stage`), waits for the exiting PID, updates `mdm.exe`, `<InstallDir>\extension\`, `Uninstall.exe`, prunes obsolete files removed in the target version via `<InstallDir>\install_manifest.json`, and relaunches `mdm.exe` at Medium integrity.
  - **Portable Mode:** Atomically swaps `mdm.exe` in place (with pinned re-hash and rollback on error), refreshes a sibling `extension\` folder when present, deletes `updates\stage_<uuid>\` immediately before exit (`0 B` leftover), and cleans `mdm.exe.old` on restart.

---

<a id="key-features"></a>
## ✨ Key Features

| Capability | Details |
| :--- | :--- |
| **⚡ 1–128 Sparse Dynamic Segment Engine & Parallel HLS** | Tokio async `1–128` connection engine with NTFS sparse pre-allocation (`FSCTL_SET_SPARSE`) and overlapped disk pool, `4096`-byte page-aligned halving, TTFB stall preemption, slow-connection shedding, RFC 9110 `ETag` + `64`-byte resume overlap verification, authoritative probe `Content-Length` reconciliation, `416` / `200 OK` / `BrowserRelayHub` fallbacks, **8-worker parallel HLS downloader** with post-probe `.m3u8` detection & `#EXT-X-KEY` DRM enforcement, RFC 5987/2047/`%XX` `Content-Disposition` decoding, HTML-instead-of-file guard, multi-segment `FTP`/`FTPS`, and `CRC32`/`MD5`/`SHA-1`/`SHA-256`/`SHA-512` checksum verification. |
| **🎬 Native Media Pipeline, Parallel Companion Audio & 5 Debrid Providers** | Pure-Rust **lossless ISO-BMFF (MP4/M4A) & EBML/Matroska (WebM/MKV) muxer** (`mhs-muxer`), **4-worker parallel ranged companion audio** downloader, native YouTube InnerTube (`VISIONOS`/`ANDROID`/`IOS`/`ANDROID_VR`) resolution & poisoned-URL healing, Facebook/Instagram raw query sanitizer (`bytestart`/`byteend`/`alr` stripping preserving base64 `efg=...==`), managed `yt-dlp` / `ffmpeg` / **Deno** / `gallery-dl` runners inside Windows Job Objects, `"Most compatible (H.264 + AAC)"` & HDR/FPS/chapter presets, Live Stream `"Stop & Save MP4"`, **5 Debrid providers** (**Real-Debrid**, **AllDebrid**, **Premiumize**, **TorBox**, **Mega-Debrid**), Google Drive single-file/Docs/shared-folder resolution, RSS Feed Watcher, and Site Grabber. |
| **🧲 Pure-Rust BitTorrent P2P & Magnet Client** | Full BitTorrent stack (`mhs-torrent`) supporting `BEP-3` peer wire, `BEP-5` Kademlia UDP DHT (trackerless magnets), `BEP-6` Fast extension, `BEP-7` IPv6 `peers6`, `BEP-9`/`BEP-10` parallel magnet metadata, `BEP-11` `ut_pex`, `BEP-12` tracker tiers, `BEP-14` LSD, `BEP-15` UDP trackers, single & multi-file `BEP-19` WebSeeds, strict `BEP-27` private-torrent isolation, `BEP-53` `so=` file selection, real TCP seeding with share-ratio/time caps, piece buffer pooling, LRU handle cache, IP blocklists, **3-Tab Torrent Inspector (`Files`/Recheck, `Peers`, `Trackers`, live pieces bitmap)**, and OS `magnet:`/`.torrent` registration. |
| **🎨 Native Direct2D UI, Standalone Popups & 10 Themes** | Hardware-accelerated Win32 + Direct2D + DirectWrite + DWM + Taffy UI matching classic `v1.2.4` ergonomics: 6-menu `MenuStrip`, 11-button 3-stop gradient vector ribbon, `TRANSFERS` sidebar + Local Storage card, 8-column `VirtualGrid`, **10 built-in themes** (`Obsidian Dark`, `Midnight Nord`, `Emerald Matrix`, `Solarized Dark`, `Classic Light`, `Luna XP`, `Aero Glass`, `Adwaita`, `Breeze`, `High Contrast`) + custom `.toml` themes with WCAG contrast guard, `90%–200%` UI scale, standalone TopMost **Download File Info**, multi-window **Download Progress** (dual Overall + Dynamic Segmentation Map bars, speed sparkline, `MBps ↔ Mbps` switcher, live Connections table), **Download Complete**, **Download All Links**, **Deferred Rename**, **Global Hotkey**, and **Archive Extractor** (DPAPI saved archive passwords, AES ZIP, TAR, HatchZip, `7z` fallback). |
| **🌐 14-Browser MV3 Extension, Multi-Server Pairing & Click'n'Load 2** | Native Messaging across Chromium & Firefox browsers, closed Shadow DOM outside-corner `Download Video` pill (compact mode, wildcard exclusions, **Hide in Fullscreen**), universal stream sniffer (YouTube, Facebook Home Feed/Reels/Ads, X/Twitter, LinkedIn, TikTok, Vimeo, HTML5/HLS/DASH), MV3 `chrome.storage.session` bridge token caching + `401`/`403` auto-recovery, strict Incognito cookie-store isolation, Multi-Server Remote Pairing, and opt-in **Click'n'Load 2 local server (`127.0.0.1:9666`)** with pure-Rust AES-128-CBC decryption. |
| **🛡️ Privacy, Network Kill-Switch & DPAPI Vault** | Encrypted DNS (`DoH` Cloudflare/Google/Quad9/AdGuard/NextDNS/Custom) + `PlainDNS`, authenticated Manual HTTP / `SOCKS5` / `PAC` local proxy relay, strict **VPN / Network Adapter Kill-Switch** with auto-resume, Windows `DPAPI` + `aes3:` ACL-hardened fallback secret vault (`zeroize`-backed, `--forget-sign-ins`), and Mark-of-the-Web (`Zone.Identifier`) tagging. |
| **📱 LAN Remote QR Web UI, 31-Command CLI & 16-Tool MCP Server** | Mobile-responsive LAN Remote Web UI (`:8463`) with QR `#pair=` auto-pairing, `.torrent` upload, `/api/speedlimit`, and strict private-download filtering; out-of-process `--crash-monitor` named `MemoryMappedFile` freeze watchdog; `--headless` daemon (and GUI-free `--no-default-features` build); full 31-subcommand `--cli` + legacy IDM switches; and **16-tool `--mcp` JSON-RPC 2.0 stdio server**. |

---

<a id="architecture"></a>
## 🏗️ Rust Workspace & System Architecture

```mermaid
flowchart LR
    subgraph Browser["Browser Extension v2.0.0 (Chromium + Firefox MV3)"]
        PH["mehedi_page_hook.js - MAIN World MSE / XHR / Comet / Fiber Hook"]
        CS["mehedi_content.js - Closed Shadow DOM Pill, Sniffer & Page Relay"]
        SW["shihab_background.js - Gesture Guard, Session Token Auth, Incognito & Relay"]
        PU["shihab_popup.html / mehedi_popup.js - Popup UI & Server Switcher"]
        PH --> CS
        CS <--> SW
        PU <--> SW
    end

    subgraph Desktop["MHS Download Manager v2.0.0 (mdm.exe - Rust Edition 2024)"]
        SRV["mhs-servers - Bridge (:45779), Native Host, CNL2 (:9666), Remote UI (:8463), MCP"]
        UI["mhs-ui - Win32 + Direct2D + DirectWrite + DWM + Taffy + Standalone Popups"]
        APP["mhs-app - AppKernel, 60 Hz ArcSwap Bus, 31-Cmd CLI & Auto-Updater"]
        ENG["mhs-engine - 1-128 Sparse HTTP/FTP, 8-Worker HLS, Parallel Audio, RelayHub"]
        BT["mhs-torrent - BEP-3/5/6/7/9/11/14/15/19/27/53 P2P + Seeding"]
        MED["mhs-media + mhs-muxer - InnerTube, yt-dlp/Deno, 5 Debrid, Lossless MP4/MKV Muxer"]
        CORE["mhs-core + mhs-net + mhs-storage + mhs-win32 - DoH/VPN/SSRF, DPAPI Vault, Sparse I/O"]

        SRV --> APP
        UI <--> APP
        APP --> ENG
        APP --> BT
        APP --> MED
        ENG --> CORE
        BT --> CORE
        MED --> CORE
    end

    SW <-->|"X-MHS-Bridge-Token Loopback JSON, Native Messaging & Remote Bearer API"| SRV
```

### 15-Member Pure-Rust Cargo Workspace Layout

| Path | Kind | Responsibility |
| :--- | :--- | :--- |
| [`crates/mhs-core`](crates/mhs-core) | Library | Domain models, `v1.2.4`-compatible JSON/TOML codecs, GCRA rate limiter, SSRF/path/URL safety, checksums, redacting `SecretString`/`SecretBytes` (`zeroize`). |
| [`crates/mhs-win32`](crates/mhs-win32) | Library | Safe `windows-sys` Win32 FFI: NTFS sparse overlapped disk I/O, DPAPI zeroize-before-free, Job Objects (grandchild kill + non-inheritable sockets), Registry Native Messaging & file associations, COM `IShellLinkW`, `Zone.Identifier` MOTW, named `MemoryMappedFile` crash watchdog. |
| [`crates/mhs-storage`](crates/mhs-storage) | Library | Atomic `shihab_config.json` / `mehedi_downloads.json` persistence, `v1.2.4` drop-in compatibility, DPAPI + `aes3:` ACL-restricted `SecretsVault`. |
| [`crates/mhs-muxer`](crates/mhs-muxer) | Library | Pure-Rust, zero-external-dependency lossless ISO-BMFF (MP4/M4A) and EBML/Matroska (WebM/MKV) audio+video muxer with `tkhd` rotation preservation. |
| [`crates/mhs-net`](crates/mhs-net) | Library | Async HTTP/2 + HTTP/1.1 client (`reqwest` + Schannel `native-tls`), DoH/PlainDNS (`hickory-resolver`), HTTP/SOCKS5/PAC local relay, VPN Kill-Switch, `fbcdn.net`/`googlevideo.com` sanitizers, RFC 5987/2047 filename decoder, GeoIP. |
| [`crates/mhs-engine`](crates/mhs-engine) | Library | `1–128` sparse dynamic HTTP segment engine, parallel companion audio & post-processor, 8-worker HLS downloader, multi-segment FTP/FTPS, `BrowserRelayHub`, Queue Scheduler, Archive Extractor, Checksum Verifier. |
| [`crates/mhs-torrent`](crates/mhs-torrent) | Library | Pure-Rust BitTorrent client (`BEP-3/5/6/7/9/10/11/12/14/15/19/27/53`), TCP seeding, piece buffer pool, LRU handle cache, IP blocklists, `.torrent` creator/inspector. |
| [`crates/mhs-media`](crates/mhs-media) | Library | Native YouTube InnerTube (`VISIONOS`/`ANDROID`/`IOS`/`ANDROID_VR`), managed `yt-dlp`/`ffmpeg`/`Deno`/`gallery-dl`, 5 Debrid providers, Google Drive resolver, RSS Feed Watcher, Site Grabber. |
| [`crates/mhs-app`](crates/mhs-app) | Library | `AppKernel` orchestrator, 60 Hz coalesced `arc-swap` snapshot bus, 31-subcommand CLI + legacy IDM parser, fail-closed GitHub Releases Auto-Updater. |
| [`crates/mhs-servers`](crates/mhs-servers) | Library | Token-authenticated Loopback Bridge (`:45779`), Native Messaging host, Click'n'Load 2 (`:9666`), LAN Remote Web UI (`:8463`), 16-tool MCP JSON-RPC 2.0 server (`--mcp`). |
| [`crates/mhs-ui`](crates/mhs-ui) | Library | Native Win32 + Direct2D + DirectWrite + DWM + Taffy UI: MainWindow, 10 themes, 11-tab Options, standalone Download File Info / dual-bar Progress / Complete / Batch / Torrent / Scheduler / Updater dialogs, Tray & Drop Target. |
| [`bins/mhs-desktop`](bins/mhs-desktop) | Binary (`mdm.exe`) | Desktop GUI, `--headless` daemon, `--cli`, `--mcp`, Native Host, and `--crash-monitor` entry point (`default = ["gui", "torrent"]`, optional headless-only `--no-default-features`). |
| [`bins/mhs-setup`](bins/mhs-setup) | Binary (`Setup.exe`) | Native Rust Windows x64 Setup Wizard (`asInvoker` + targeted UAC worker), `RT_RCDATA` payload extraction, silent upgrade (`--shihab-update-mode`), legacy migration, associations & Native Messaging registration. |
| [`bins/mhs-uninstall`](bins/mhs-uninstall) | Binary (`Uninstall.exe`) | Dedicated payload-free native Rust uninstaller with non-following junction-safe directory removal and bottom-up reboot cleanup for locked files. |
| [`bins/mhs-xtask`](bins/mhs-xtask) | Binary (`mhs-xtask.exe`) | Pure-Rust release builder, PE CheckSum stamper, Win32 `RT_RCDATA` resource packager, ZIP packager, and `SEC-11` PE hygiene auditor (zero C# / `.NET` build helpers). |

### Repository Directory Map

```text
MHS-DOWNLOAD-MANAGER-RUST-/
├── .cargo/config.toml                      # +crt-static, /DYNAMICBASE, /NXCOMPAT, /HIGHENTROPYVA, /CETCOMPAT, /OPT:REF, /OPT:ICF
├── .github/workflows/build.yml             # CI: fmt, clippy, cargo test, build.ps1, SEC-11 audit, Setup smoke test, SLSA release
├── assets/                                 # Official mdm.ico, mdm.png, author_shihab.jpg
├── bins/                                   # 4 binary crates (mhs-desktop, mhs-setup, mhs-uninstall, mhs-xtask)
├── crates/                                 # 11 modular Rust library crates (mhs-core .. mhs-ui)
├── docs/
│   ├── CODE_SIGNING_AND_TRUST.md           # Authenticode signing, SmartScreen & AV trust setup guide
│   └── RUST_MIGRATION_PLAN.md              # Architecture & v1.2.4 -> v2.0.0 Rust migration specification
├── extension/                              # Manifest V3 Browser Extension v2.3.0 (Chromium + Firefox)
├── scripts/
│   └── audit_pe_hygiene.ps1                # Thin PowerShell wrapper invoking pure-Rust `mhs-xtask audit`
├── tests/fixtures/v1_2_4_compat/           # Golden config, downloads, vault & bridge wire compatibility fixtures
├── build.ps1                               # Thin PowerShell wrapper invoking pure-Rust `mhs-xtask build`
├── Cargo.toml / Cargo.lock                 # Pinned Rust Edition 2024 workspace manifest & lockfile
├── rust-toolchain.toml                     # Pinned stable x86_64-pc-windows-msvc toolchain (clippy, rustfmt, llvm-tools)
├── CHANGELOG.md                            # Detailed release history
├── LICENSE                                 # MIT License
└── README.md                               # Project documentation
```

---

<a id="security-and-hygiene"></a>
## 🛡️ Security & PE Hygiene (`SEC-01` – `SEC-11`)

Every security boundary is enforced in code and covered by automated workspace regression tests:

- **Zero-Runtime Static Native Binaries (`SEC-11`):** Linked with `+crt-static` and full Windows exploit mitigations (`/DYNAMICBASE`, `/NXCOMPAT`, `/HIGHENTROPYVA`, `/CETCOMPAT`, `DllCharacteristics = 0x8160`), `asInvoker` execution manifests, valid PE `CheckSum` headers, Win32 `.rsrc` `RT_RCDATA` payload storage (clean `.text` entropy), zero leaked developer paths, and verified on every build by [`scripts/audit_pe_hygiene.ps1`](scripts/audit_pe_hygiene.ps1).
- **Bridge, Origin & Socket Isolation (`SEC-04`):** Loopback bridge (`127.0.0.1:45779`) validates loopback `Host`, enforces Chromium/Firefox extension `Origin` pinning + Private Network Access (`PNA`) headers, requires `X-MHS-Bridge-Token` on all non-ping endpoints, caps concurrent connections & JSON/binary body sizes, clears `HANDLE_FLAG_INHERIT` on listening sockets, and isolates child tools inside Windows Job Objects.
- **Secret Protection & DPAPI Vault (`SEC-01` / `SEC-02`):** Credentials, cookies, tokens, archive passwords, and paired device keys are wrapped in `zeroize`-backed `SecretString`/`SecretBytes` (never printed in `Debug` logs) and encrypted via Windows `DPAPI` (with zeroize-before-`LocalFree`) or an ACL-restricted `aes3:` HMAC-authenticated fallback.
- **Filesystem, SSRF & Protocol Safety:** Blocks NTFS junctions/symlinks and Windows reserved device names across downloads, archive extraction, installer, uninstaller, and updater; enforces fail-closed SSRF/loopback/metadata IP filtering; validates HTTP `206 Content-Range` offsets and authoritative totals; holds a non-inheritable read lock across Auto-Updater SHA-256 verification and launch; and strips secrets from external tool arguments.

---

<a id="build-from-source"></a>
## 🛠️ Building from Source & Running Verification

### Prerequisites
- **Windows 10 / 11 (x64)**
- **Rust stable toolchain (`x86_64-pc-windows-msvc`)** via [rustup](https://rustup.rs/) (auto-configured by [`rust-toolchain.toml`](rust-toolchain.toml) with `clippy`, `rustfmt`, and `llvm-tools`)
- **Node.js** *(optional, for `node --check` validation of `extension/*.js`)*

### Clone & Build Official Release Binaries

```powershell
# Clone the Rust Native Edition repository
git clone https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-.git
cd MHS-DOWNLOAD-MANAGER-RUST-

# Build mdm.exe, Uninstall.exe, Portable ZIP, Setup .exe & SHA256SUMS.txt into bin\
powershell -NoProfile -ExecutionPolicy Bypass -File .\build.ps1

# Verify SEC-11 PE hygiene (entropy, CheckSum, DllCharacteristics, asInvoker, zero dev paths)
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\audit_pe_hygiene.ps1
```

Build outputs generated in `bin\`:
- `bin\mdm.exe` — Native Rust x64 desktop application
- `bin\Uninstall.exe` — Dedicated payload-free native Rust uninstaller (`~346 KB`)
- `bin\MHS-Download-Manager-Portable-2.3.0-x64.zip` — Portable bundle (`mdm.exe` + `extension\` + `README.md` + `LICENSE`)
- `bin\MHS-Download-Manager-Setup-2.3.0-x64.exe` — Graphical Windows x64 Setup Wizard (embeds payload ZIP in `.rsrc` `RT_RCDATA`)
- `bin\SHA256SUMS.txt` — SHA-256 verification manifest

### Developer Quality Gates

```powershell
# Format check, zero-warning Clippy lint, headless feature check & full workspace tests (332 tests)
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo check --locked -p mhs-desktop --no-default-features
cargo test --locked --workspace

# Optional: build minimal headless/CLI/MCP binary without Direct2D GUI
cargo build --locked --release -p mhs-desktop --no-default-features

# Validate browser extension JS syntax & MV3 manifests
Get-ChildItem .\extension\*.js | ForEach-Object { node --check $_.FullName }
```

---

<a id="cli-reference"></a>
## ⌨️ Command-Line & 16-Tool MCP Reference

### Application CLI (`mdm.exe`)

Supports legacy IDM switches, all **34 modern CLI subcommands** (via `mdm.exe --cli <cmd>` or direct `mdm.exe <cmd>`), headless daemon mode, and JSON-RPC 2.0 MCP stdio mode:

```text
mdm.exe /d <URL> [/p <LocalPath>] [/f <LocalFileName>] [/n] [/q] [/a] [/s] [/fromhost]
mdm.exe --cli <subcommand> [options] [--json] [--shihab-config-dir <Dir>]
```

| Command / Flag | Description |
| :--- | :--- |
| `/d <URL>` `[ /p /f /n /q /a /s /fromhost ]` | IDM-compatible download switches (`/fromhost` launches stealth without raising main window) |
| `add <URL>` `[-o Dir] [-f Name] [-c Cat] [-q Queue] [-l KB/s] [--no-start] [--private] [--checksum <alg:hex>] [--cookie <v>] [--referer <v>] [--user-agent <v>] [--deferred-rename <Name>]` | Add or start an HTTP/HTTPS/FTP/FTPS/Magnet/`.torrent` transfer with full options |
| `status` / `list` / `get <id>` `[--json] [--id <id>] [--status <st>] [--search <q>] [--category <c>] [--queue <q>] [--limit <n>]` | Live bridge status table or filtered JSON (including `freeSpaceBytes`) |
| `start <id>` / `resume <id>` / `pause <id>` / `remove <id>` / `delete <id>` | Control transfers by full or 6+ char short ID |
| `start-queue [Name]` / `stop-queue [Name]` | Start or stop a specific queue (default: `Main Download Queue`) |
| `video-info <URL>` / `playlist-info <URL>` / `video-get <URL> [-q compatible] [--audio-only]` / `playlist-get <URL>` / `gallery-get <URL>` | Inspect or download videos, playlists, and galleries via managed `yt-dlp` / Deno / `ffmpeg` / `gallery-dl` |
| `install-ytdlp` / `install-ffmpeg` / `install-deno` / `install-gallery-dl` | Install or update managed helper tools into `%LOCALAPPDATA%\ShihabMehediIDM\tools\` |
| `torrent-info <target>` / `torrent-get <target>` / `torrent-create <src>` | Inspect, download, or create `.torrent` files and `magnet:` links |
| `check-update` / `check-updates` `[--json]` / `update [--verify-only]` | Check, cryptographically verify (`SHA256SUMS.txt`), and apply GitHub Releases |
| `versions [--json]` / `switch-version <tag> [--verify-only]` / `clean-updates [--json]` | List published releases, upgrade/rollback/reinstall any verified release tag, or purge update staging leftovers (`0 B`) |
| `pair [--json]` / `api [on\|off]` | Generate LAN Remote pairing code + QR, or toggle Local Automation API |
| `--mcp` | Run the Model Context Protocol (`MCP`) JSON-RPC 2.0 stdio server (**16 tools**) |
| `--headless` | Run background download engine, bridge, Click'n'Load 2, Remote UI & scheduler without GUI |
| `--forget-sign-ins` | Purge all DPAPI-encrypted credentials, tokens, archive passwords & paired devices |
| `help` / `--help` / `-h` | Display CLI help |

### Model Context Protocol (`--mcp`, 16 Tools)

Launch `mdm.exe --mcp` as a stdio MCP server (`protocolVersion: "2024-11-05"`, server name `mhs-download-manager-mcp`):

```json
{
  "mcpServers": {
    "mhs-download-manager": {
      "command": "C:\\Program Files (x86)\\MHS Download Manager\\mdm.exe",
      "args": ["--mcp"]
    }
  }
}
```

Exposed tools (16): `list_downloads`, `add_download`, `pause_downloads`, `resume_downloads`, `remove_downloads`, `start_queue`, `stop_queue`, `probe_url`, `video_info`, `playlist_info`, `torrent_info`, `start_video`, `start_playlist`, `start_gallery`, `start_torrent`, `check_updates`.

### Setup Installer CLI (`MHS-Download-Manager-Setup-2.3.0-x64.exe`)

```text
MHS-Download-Manager-Setup-2.3.0-x64.exe [--shihab-silent] [--shihab-install-dir <Path>] [--shihab-no-registry]
```

| Flag | Description |
| :--- | :--- |
| `--shihab-silent` / `/S` / `--silent` / `/quiet` | Perform an unattended silent installation (or silent uninstallation with `Uninstall.exe`) |
| `--shihab-install-dir <Path>` / `/D <Path>` | Install into a custom target directory |
| `--shihab-no-registry` | Extract files without writing `HKLM`/`HKCU` shortcuts, Startup, associations, or Uninstall registry keys |
| `--shihab-update-mode` / `--update` | In-place silent upgrade/rollback mode used automatically by the Auto-Updater (`--shihab-wait-pid`, `--shihab-relaunch`, `--shihab-updated-from`, `--shihab-cleanup-stage`) |
| `--shihab-uninstall` / `/uninstall` | Run uninstallation routine (also invoked automatically by `<InstallDir>\Uninstall.exe`) |

---

<a id="release-history"></a>
## 📜 Release History (Reverse Chronological — Latest First)

Browse all full release downloads on [**GitHub Releases**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases) or read the detailed version log in [**CHANGELOG.md**](CHANGELOG.md).

| Version | Date | Key Highlights | Key Bug Fixes & Hardening |
| :--- | :--- | :--- | :--- |
| [**`v2.3.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.3.0) | 2026-12-31 | **100% Pure-Rust Codebase (`0` `.cs` files, `0` `Add-Type`)**, pure-Rust `bins/mhs-xtask` builder & `SEC-11` PE auditor, `/OPT:REF` + `/OPT:ICF` & dependency pruning (`-344 KiB` on `mdm.exe`, `-122.5 KiB` on `Setup.exe`), lock-free `ArcSwap<AppConfig>`, bounded Tokio runtime, HTTP/2 `2 MiB`/`8 MiB` windows, `128 KiB` relay buffers, `512 KiB` disk/checksum buffers + `thread_local!` Win32 overlapped events, and lazy D2D/DropTarget/PopupManager (`-7.0%` baseline working set) | Replaced `trash` (duplicate `windows 0.62` + `jiff`) with reparse-safe Win32 `SHFileOperationW`; eliminated redundant post-download SHA-256 full-disk re-reads, unconditional 5-second idle scheduler repaints (0% idle CPU/GPU), redundant `UiSnapshot` clones, `WM_PAINT` double-renders, throwaway `FontCache` scans, unchanged `VirtualGrid` Taffy layouts (`8.63 µs`/frame @ 100k rows), and per-request `bridge.token` disk reads (`332` tests passing) |
| [**`v2.2.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.2.0) | 2026-12-25 | **In-App Version Manager & Zero-Bloat Rollback (`Settings → Updates & P2P`)**, scrollable release catalog + `Quick Rollback`, direction-aware `AutoUpdaterDialog`, Setup `install_manifest.json` orphan-file pruning, **smart update notification cadence** (1x per new release when rolled back; 4-day gap for latest-track users), and 3 new CLI commands (`versions`, `switch-version`, `clean-updates`) | Fixed Portable in-place swap (re-hashed `.shihab_new` + immediate `updates\stage_<uuid>\` deletion leaving `0 B`), prevented Setup-only releases from overwriting Portable `mdm.exe`, fixed `tidy_old_update_artifacts()` to clean stale `stage_*` folders + retry `*.old` locks, switched desktop/installer/MV3 extension update origins to `MHS-DOWNLOAD-MANAGER-RUST-` with dual-slug SSRF allowlist, and preserved strict `SEC-10` verification across all explicit switches |
| [**`v2.1.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.1.0) | 2026-12-19 | **Full Settings UI & Feature Parity with `v1.2.4`**, standalone 11-tab modal Options window with 1:1 `80%–200%` Direct2D UI scaling, native Win32 Open/Save/Folder pickers, 14-language i18n + RTL, secondary dialog parity, live engine/server/hotkey/theme rebinding, and **universal floating download icon fix (`v2.1.0` MV3 extension)** | Switched floating pill & update toast hosts from `<div>` to `<mhs-video-panel>`/`<mhs-update-toast>` custom elements with `!important` visibility to bypass Stands AdBlocker (`STYLE#stndz-general-13`) and EasyList `head ~ div[style*="z-index"]` popunder rules; fixed hidden overlapping `<video>` deadlock, transparent `role="dialog"` false-hides, `display: contents` clipping, fade-in/skeleton/YouTube Shorts recovery, large preview-wrapper & playing-video occlusion false-hides, YouTube masthead overlap, stream-collection `try/catch`, and frame-0 fallback open-tab re-injection; enforced fail-closed Debrid offload, shared `GcraLimiter`, safe `7z.exe`/HatchZip extraction, and `SEC-11` Clippy/lint compliance |
| [**`v2.0.1`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.1) | 2026-12-12 | **Facebook & Instagram Floating `"Download Video"` Button Stability Fix**, synced `v2.0.1` binaries & MV3 extension, and green GitHub Actions CI + SLSA Provenance pipeline | Fixed floating download pill moving/jumping with the mouse pointer on Facebook & Instagram via paint-order modal occlusion detection (`document.elementsFromPoint`), ancestor `opacity`/`visibility`/`overflow` clipping, landscape & portrait seekbar preview filtering, pointer stability lock + `20px` pill bridge corridor, `<html>` fixed-host mounting, `10px` placement hysteresis, and `3px` deadband; fixed Windows 8.3 short-path canonicalization in `mhs-servers` bridge test |
| [**`v2.0.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.0) | 2026-12-06 | **Complete Pure-Rust Native Rewrite (Edition 2024, 14-crate workspace, zero `.NET`/VC++ runtime dependencies)** — native Win32 + Direct2D + DirectWrite + Taffy UI matching `v1.2.4` pixel-for-pixel, standalone Win32 download popups + dual-bar Progress dialog (Overall + Dynamic Segmentation Map + sparkline + live Connections table), pure-Rust async `1–128` sparse engine, BitTorrent P2P client, lossless MP4/MKV muxer, parallel companion audio, 16-tool MCP server, native Rust Setup Wizard & dedicated `348 KB` `Uninstall.exe`, `SEC-11` PE hygiene verification, and **Browser Extension `v2.0.0`** | Reconciled authoritative HTTP probe `Content-Length` over extension DASH bitrate estimates (fixing Facebook `fbcdn.net` `HTTP 206 Content-Range total mismatch` and companion audio size errors); added Rust `fbcdn.net`/`cdninstagram.com` `bytestart`/`byteend`/`alr` sanitization preserving base64 `efg=...==`; fixed YouTube 1080p 99.6% companion-audio stall with 4-worker parallel ranged audio + `VISIONOS`/`ANDROID`/`IOS`/`ANDROID_VR` InnerTube heal-before-relay; added post-probe HLS routing, `HEAD` & `416` fallbacks, and companion audio `BrowserRelayHub` fallback; added MV3 `chrome.storage.session` bridge token persistence, `401`/`403` auto-recovery, structured JSON error surfacing, resilient relay long-polling, and Native Host `yt-streams` `force` forwarding |
| [**`v1.2.4`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.2.4) | 2026-12-01 | **Instant Facebook Home Feed, Reels-in-Feed & Sponsored Ad video tracking** without clicking into full view — deep Comet GraphQL/NDJSON & `all_video_dash_prefetch_representations` extraction, upgraded React Fiber progressive stream discovery, and virtualized feed recycling protection | Removed `"viewer"`/`"extensions"` skip in `shihabWalkJsonForMediaMetadata`; expanded Relay NDJSON (`400` lines / `80k` nodes / `8 MB` cap + salvage) & `videoDeliveryResponseResult` SD/HD parsing; upgraded 65-hop React Fiber walk with Context/hook scanning, `efg=` image poster rejection & direct Fiber stream emission; fixed V8 `URLSearchParams.delete()` `%3D%3D` URL-unification mismatch across all 3 scripts; added 64-bit-safe `efg` decoding, `vencode_tag`/WebM/extensionless `fbcdn.net` fixes, `<video>` DOM recycling reset, `"Ad · "` caption boundary fix, bidirectional `asset:`/`vid:` unification, `64 KB` video floor, and quota-safe `chrome.storage.session` persistence |
| [**`v1.2.3`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.2.3) | 2026-11-28 | **Installer PE trust & AV false-positive remediation** (Win32 `.rsrc` `RT_RCDATA` packaging, dedicated `Uninstall.exe`, `asInvoker` + UAC worker, native `IShellLinkW` / `MoveFileExW` / `QueryFullProcessImageNameW`, Authenticode CI signing & SLSA provenance), **full security audit hardening**, and **major browser + desktop CPU/RAM/I/O optimization** | Closed installer/updater junction LPE & pre-UAC TOCTOU races, extension SSRF/cookie exfiltration/spoofing (closed Shadow DOM, `isTrusted`, tab-scoped relay), bridge auth bypass, local proxy auth, archive traversal, `yt-dlp.conf` hijack, and Remote Control/Click'n'Load CSRF; switched to `/shihab/relay-jobs?wait=20000` long-polling and 4 KB `MemoryMappedFile` crash heartbeats |
| [**`v1.2.2`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.2.2) | 2026-11-26 | **Universal multi-site video stream detection** across X/Twitter, LinkedIn, Vimeo, TikTok, and sandboxed HLS/MP4 streaming embeds (`match_about_blank`), in-page `#EXTM3U` + MSE `blob:` lineage tracking, **flicker-free in-place dropdown menu**, and disguised HLS desktop routing | Fixed `shihabHVal` `ReferenceError` on `206 Partial Content` streams; eliminated dropdown DOM destruction & dropped clicks on LinkedIn Video.js feeds via persistent Shadow DOM menu & 80 ms click-protection lock; added WebM `SeekHead`/DRM & MP4 `tkhd` rotation fixes |
| [**`v1.2.1`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.2.1) | 2026-11-24 | Instant single-click switching across all 11 multiline **Options** tabs, crisp tab hover tracking, and clean Options section banners | Fixed first-row multiline tab click bounce, 64-bit-safe `WM_SETCURSOR` hand cursor, unescaped `&` in section banners, and Options → Downloads 100%-DPI layout |
| [**`v1.2.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.2.0) | 2026-11-23 | **Live inline `MBps ↔ Mbps` Speed Unit Switcher**, persistent **Default Speed Unit** setting app-wide, and standard `C:\Program Files (x86)\MHS Download Manager` installer with Medium-IL de-elevation & legacy migration | Fixed Options → General clipping, elevated deferred self-uninstall path escaping, cross-IL mutex coordination, and Auto-Updater UAC decline guards |
| [**`v1.1.1`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.1.1) | 2026-11-20 | Seamless zero-freeze in-place auto-updates, non-inheritable bridge/listener handles, instant non-blocking `Download Video` dropdown, atomic in-place extension updates, and PID-aware crash watchdog | Fixed 3-generation Win32 TCP socket-handle inheritance zombieing `:45779`, unbounded Native Messaging hangs, popup bridge hang, and PID-blind false watchdog logs |
| [**`v1.1.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v1.1.0) | 2026-11-20 | Complete **BitTorrent P2P overhaul**, **Click'n'Load 2 (`:9666`)**, **8-worker parallel HLS**, **Managed Deno JS runtime**, **5 Debrid providers**, **10 built-in themes** + custom `.toml` WCAG guard, **Deferred Rename**, **Drag-out**, **Global Hotkey**, **Batch Complete + Snooze**, **DPAPI Saved Archive Passwords**, **Multi-Server Pairing**, **16-tool MCP**, and expanded CLI | Fixed `bridge.token` desync, `PlainDNS` mismatch, Manual HTTP proxy auth & VPN leaks, LAN Remote QR `#pair=` & privacy filter, RFC 5987/2047/`%XX` filenames, own-UA `403` fallback, and HTML-instead-of-file guard |
| [**`v1.0.7` → `v1.0.0`**](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases) | 2026-10-30 – 2026-11-13 | Initial releases establishing Obsidian-Violet DWM custom chrome, 11-button ribbon, `1–128` sparse segment engine, InnerTube 4K + lossless MP4/WebM/MKV muxer, GitHub Auto-Updater, DoH/SOCKS5/VPN Kill-Switch, DPAPI vault, LAN QR Web UI, 14-browser Native Messaging, and x64 Setup Wizard | See [CHANGELOG.md](CHANGELOG.md) for the complete version-by-version log (`v1.0.7` through `v1.0.0`) |

---

<a id="developer"></a>
## 👨‍💻 About the Developer

**MHS Download Manager** is designed, engineered, and maintained by **Mehedi Hasan Shihab** — a **Software & Systems Engineer** focused on building fast, clean, user-centric desktop tools and full-stack web applications.

| Field | Details |
| :--- | :--- |
| **Developer** | **Mehedi Hasan Shihab** *(Software & Systems Engineer)* |
| **GitHub** | [@sshihabb007](https://github.com/sshihabb007) |
| **Portfolio** | [https://sshihabb007.github.io/](https://sshihabb007.github.io/) |
| **LinkedIn** | [linkedin.com/in/mehedi-hasan-shihab](https://www.linkedin.com/in/mehedi-hasan-shihab) |
| **Email** | [sshihabb007@gmail.com](mailto:sshihabb007@gmail.com) |
| **Project Repository** | [github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-) |

<div align="center">

[![Portfolio](https://img.shields.io/badge/Portfolio-sshihabb007.github.io-0D74E7?style=for-the-badge&logo=googlechrome&logoColor=white)](https://sshihabb007.github.io/)
[![GitHub](https://img.shields.io/badge/GitHub-@sshihabb007-181717?style=for-the-badge&logo=github&logoColor=white)](https://github.com/sshihabb007)
[![LinkedIn](https://img.shields.io/badge/LinkedIn-Mehedi%20Hasan%20Shihab-0A66C2?style=for-the-badge&logo=linkedin&logoColor=white)](https://www.linkedin.com/in/mehedi-hasan-shihab)
[![Email](https://img.shields.io/badge/Email-sshihabb007%40gmail.com-EA4335?style=for-the-badge&logo=gmail&logoColor=white)](mailto:sshihabb007@gmail.com)

</div>

---

## 📄 License & Responsible Use

Released under the **[MIT License](LICENSE)** — Copyright © 2026 **Mehedi Hasan Shihab (`sshihabb007`)**.

> **Note:** MHS Download Manager accelerates standard HTTP/HTTPS file transfers, BitTorrent swarms, and non-DRM media streams that your browser already has permission to access. Encrypted DRM / EME streams (`Widevine`, `PlayReady`, `FairPlay`, `SAMPLE-AES`) are strictly respected and never bypassed.
