# Changelog — MHS Download Manager

All notable releases, new features, security enhancements, and bug fixes for **MHS Download Manager** (`mdm.exe` + Manifest V3 Browser Extension + Windows x64 Setup Wizard) are documented here in **reverse chronological order (newest first)**.

> **Live GitHub Releases:** [All Releases (`v2.3.0` → `v2.0.0`)](https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases)

---

## [v2.3.0] — 2026-12-31

### 100% Pure-Rust Codebase & Pure-Rust Release/Audit Tooling (`mhs-xtask`)
- **Complete Legacy C# & `.NET` Elimination (`0` `.cs` files, `0` `Add-Type` calls)**:
  - Removed all 71 archived `.cs` files under `src/` (`2.82 MiB`) and the obsolete C# golden generator script `scripts/generate_v124_goldens.ps1`.
  - Introduced the 15th workspace member `bins/mhs-xtask` — a 100% pure-Rust release builder, PE `CheckSum` stamper, Win32 `RT_RCDATA` (`MHS_INSTALL_PAYLOAD`) embedder, Deflate level-9 ZIP packager + 18-entry payload verifier, and `SEC-11` PE hygiene auditor (zero `.NET`/C# `Add-Type` dependencies across `build.ps1`, `scripts/audit_pe_hygiene.ps1`, and `.github/workflows/build.yml`).
  - Preserved a 100% pure-Rust standard allocator (zero C/C++ allocator crates or `cc` build scripts).

### Full-Stack Binary Size, Startup, RAM, I/O & UI Optimizations
- **Smaller, Cleaner Native PE Binaries (`Cargo.toml`, `.cargo/config.toml`, `mhs-win32`, `mhs-muxer`)**:
  - Enabled MSVC linker `/OPT:REF` and `/OPT:ICF`, pruned unused crate features (`qrcode` without `image`, `reqwest` without unused `gzip`/`deflate`, narrowed `regex` Unicode tables, decoupled `Setup.exe` from UI `windows` features and `zip` `aes-crypto`/`time`), and replaced `trash` (which pulled a duplicate `windows 0.62` tree + `jiff`) with a native Win32 `SHFileOperationW` `move_to_recycle_bin` helper with reparse-point safety.
  - Tuned per-crate `opt-level = 3` for tight byte-processing crates (`mhs-muxer`, `bytes`, `httparse`, crypto, deflate) while keeping async state machines compact at `opt-level = "s"`, cutting `mdm.exe` by **`-344 KiB` (`8.13 MiB` → `7.80 MiB`)** and `Setup.exe` by **`-122.5 KiB` (`5.04 MiB` → `4.92 MiB`)** while keeping all `SEC-11` PE entropy margins strictly `< 6.50`.
- **Throughput, Lock-Free Config, Tokio & Disk/Checksum Pipeline (`mhs-app`, `mhs-net`, `mhs-engine`, `mhs-win32`, `mhs-storage`, `mhs-servers`, `mhs-core`)**:
  - Migrated `AppKernel` and `NetworkPolicyManager` configuration reads to lock-free `ArcSwap<AppConfig>` (`load_full()` / `rcu`), eliminating per-request and per-frame `AppConfig` deep clones.
  - Bounded the Tokio multi-thread runtime (`2..=6` workers, `max_blocking_threads(16)`), expanded HTTP/2 flow-control windows (`2 MiB` stream / `8 MiB` connection) and per-host idle pool (`128`), and upgraded VPN `LoopbackRelay` copy buffers from `8 KiB` → `128 KiB`.
  - Cached a `thread_local!` manual-reset Win32 Event with synchronous completion fast paths in `SparsePartFile`, doubled `OverlappedDiskPool` chunk coalescing (`256 KiB` → `512 KiB`), raised `mhs-core` checksum I/O buffers (`64 KiB` → `512 KiB`), eliminated redundant full-file SHA-256 disk re-reads in `DownloadPostProcessor` when already hashed by `http_transfer`, and added a zero-disk-I/O in-memory `bridge.token` validation fast path.
- **0% Idle CPU/GPU, Faster Startup & Lean Direct2D Frame Budget (`mhs-ui`, `mhs-app`)**:
  - Guarded `AppKernel::tick_scheduler()` to publish UI snapshots only when scheduler state actually mutates (eliminating unconditional 5-second idle repaints), removed redundant `UiSnapshot` clones (`sync_snapshot_arc` + owned `SnapshotBus` commit), and eliminated redundant `InvalidateRect` double-renders and duplicate `sync_from_snapshot` passes.
  - Cached the process-wide `Segoe UI Variable Text` font probe, removed the throwaway `FontCache::new` scan during D2D stack creation, lazily initialized `StandalonePopupManager` D2D resources and `FloatingDropTarget` on demand (cutting baseline working set by **`-4.0 MiB` (`-7.0%`)** on first-paint probe and avoiding 2 extra D3D11/D2D stacks on desktop startup), and skipped unchanged Taffy layout passes in `VirtualGrid` (`8.63 µs` / frame across `100,000` rows).
  - Synchronized workspace crates, PE manifests, and Chromium/Firefox MV3 extension manifests to **`v2.3.0`** (`332` workspace tests passing, `0` clippy warnings, `SEC-11` PE hygiene passing).

---

## [v2.2.0] — 2026-12-25

### Built-In Version Manager & Zero-Bloat Rollback (`Settings → Updates & P2P`)
- **Browse & Switch Releases Directly Inside Settings (`mhs-ui`, `mhs-app`, `mhs-media`)**:
  - Added a scrollable **Version Manager & Rollback** catalog table (`Version`, `Status`, `Published`, `Package`) in **Settings → Updates & P2P** with live GitHub Releases discovery (REST API + rate-limit-free HTML `/releases` fallback), SHA-256 verification status badges, `[GitHub Notes]` links, dynamic **Upgrade / Rollback / Reinstall** actions, one-click **`Quick Rollback to v<prev>`**, and a confirmation modal (`VersionSwitchConfirm`).
  - Upgraded `AutoUpdaterDialog` to be direction-aware (`Upgrade`, `Rollback`, `Reinstall`) with live `Downloading → Verifying SHA-256 → Swapping & Cleaning Old Files → Restarting` phases, explicit target preservation across cancel/retry, and live `UpdateStatusView` syncing into the standalone Settings window (`popup_host.rs`).
  - Added 3 new CLI subcommands (`--json` supported, 34 total): `mdm.exe --cli versions`, `mdm.exe --cli switch-version <tag> [--verify-only]`, and `mdm.exe --cli clean-updates`.
- **Zero-Bloat Swap, Staging Cleanup & Orphan File Pruning (`mhs-media`, `mhs-setup`, `mhs-uninstall`)**:
  - **Stream-Verify-Swap-Purge (0 B Leftovers)**: Old binaries are never cached locally. Portable mode now performs an atomic in-place swap (`mdm.exe` → `mdm.exe.old` with pinned `.shihab_new` SHA-256 re-verification, safe `extension/` swap, automatic failure rollback, and immediate deletion of `%LOCALAPPDATA%\ShihabMehediIDM\updates\stage_<uuid>\` before exiting).
  - Upgraded `tidy_old_update_artifacts()` to retry `*.old` locks (`5×150 ms`), recursively remove all stale `stage_*` folders (rejecting reparse points), delete empty `updates\` directories, and expose live `Update Staging: 0 B` readout + `[Clean Staging]` button in Settings.
  - Added `<InstallDir>\install_manifest.json` (`< 2 KB`) in `Setup.exe` so rolling back or upgrading automatically prunes obsolete files and empty subdirectories removed in the target release (strict containment & reparse-point checks), added `--shihab-cleanup-stage`, scheduled elevated legacy `< v2.2.0` Setup stage cleanup via Win32 `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT)` (zero `cmd.exe`/PowerShell subprocesses), and allowlisted `install_manifest.json` in `Uninstall.exe`.
- **Smart Update Notification Cadence & Rollback Suppression**:
  - Persists lightweight `<data_dir>\version_history.json` (`< 2 KB`, max 10 switch entries, never clobbered by legacy `v2.0.0`–`v2.1.0` binaries).
  - **Rolled-back users** are never nagged about versions they intentionally rolled back from and receive **at most one notification** when a brand-new release (`> rollback baseline`) is published on GitHub.
  - **Latest-track users** receive automatic update notifications only after each **4-day (`96 h`) gap** (`LATEST_USER_NOTIFICATION_GAP_SECS = 345_600`), while manual **Check for Updates Now...** always runs immediately and resolves status in place.
- **`SEC-10` Security Preservation & Rust Repository Default**:
  - Preserved strict anti-downgrade protection (`remote > current`) on automatic background updates (`UpdateIntent::AutomaticUpgrade`), while enforcing 100% of `SEC-10` (HTTPS origin allowlist, hop-by-hop redirect validation, fail-closed constant-time `SHA256SUMS.txt` verification, restricted ACL, non-inheritable `FILE_SHARE_READ` handle pinning, pinned re-hash, and Portable Setup-filename rejection) on explicit user-confirmed version switches (`UpdateIntent::ExplicitVersionSwitch`).
  - Allowlisted both `sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-` and legacy `sshihabb007/MHS-DOWNLOAD-MANAGER` in `mhs-core` SSRF checks and switched all desktop, installer, UI, and MV3 browser extension defaults to `sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-` with transparent legacy default migration.
  - Synchronized workspace crates, Win32 PE manifests, `audit_pe_hygiene.ps1`, and Chromium/Firefox MV3 extension manifests to **`v2.2.0`** (`328` workspace tests passing, `0` clippy warnings, `SEC-11` PE hygiene passing).

---

## [v2.1.0] — 2026-12-19

### Full Settings UI & Feature Parity with v1.2.4
- **Standalone 11-Tab Configuration (`Options`) Window (`mhs-ui`)**:
  - Hosted `OptionsDialog` as a dedicated centered standalone Win32 OS modal window (`680×560` DIP) with `Esc`/Cancel rollback, per-tab `AutoScroll`, strict clip bounds and clipped hit-testing, floating dropdowns above clip regions, non-overlapping status/validation banner, real hover/press states, and native Win32 `IFileOpenDialog` / `IFileSaveDialog` / folder pickers.
  - Fixed 1:1 Direct2D `80%–200%` UI scaling via `SetTransform` without font double-inflation so layout, text, and mouse hit-testing stay aligned across all scale factors.
  - Fixed `TextInput` (multiline `\n` editing, soft word-wrapping, click-to-caret, drag/double-click selection, horizontal/vertical scroll, context menu, recalibrated Segoe UI glyph widths), `Dropdown` (outside-click dismiss repaint, `220 DIP` scrollable popup, keyboard navigation), and `CheckedListBox` (draggable scrollbar thumb + keyboard navigation).
  - Completed every missing/stubbed control across all 11 tabs: General (default browsers, live Bridge `Restart`, `Add browser...` picker, UI Scale), File types (`Edit list ...` excluded addresses, editable min capture size + stepper, soft-wrapped lists), Save to (folder `Browse` pickers), Downloads (Virus Scanner `Browse`, live `Register Native Host`, live `Custom Theme...`), Connection (editable default max conn, rolling quota readout, scrollable per-host limits), Proxy / Socks (clean 3-GroupBox layout), Sites Logins (scrollable 3-column table + inline `New`/`Del`), Dial Up / VPN (live Windows network adapters), Sounds (`Browse` + `Play ▶` preview buttons via `PlaySoundW`/`MessageBeep`), Debrid & Vault (scrollable table, `Save & Test`, confirmed `Forget All Sign-Ins`), and Updates & P2P (`Check for Updates Now...`, instant `Reset Skipped Version`).
- **Main Window, Secondary Dialogs, i18n & Backend Runtime Parity**:
  - Fixed close/minimize-to-tray + working-set trim, `Alt` mnemonics, `WM_IME_*`, Boss-Key Global Hotkey live re-registration, `NIN_BALLOONUSERCLICK`, DropTarget persistence + monitor work area, clipboard seeding (`magnet:` + exclusions), `.ef2`/`.txt` import/export, light-theme QR quiet zone, `VirtualGrid` column resize/scrollbars/ID-preserved selection/newest-first sort/`CF_HDROP` drag, ribbon width at 125% scale, and 14-language i18n with RTL (`ar`/`ur`).
  - Wired all secondary dialogs (`EditDownload`, Progress Speed Limiter/Completion/Torrent/Stop Live Recording/Sparkline, Properties Save + async Checksum + Archive Extraction, Scheduler blank-date fix + queue management, Batch `*` wildcard & browser batch links, live BFS Site Grabber, unified Torrent Inspector + `keep_seeding` fix + `CreateTorrent`, Media probe/helpers/subtitles/chapters, RSS live fetch + filters, LAN Remote live toggle/port, Safe Archive Extractor, Network Diagnostics/Speed Test/Crash Recovery, Auto-Updater release notes scrolling, Tell a Friend, Registration, compact DeleteConfirm, Browser Extension Guide, CLI/MCP Help, and Queue Countdown).
  - Enforced fail-closed Debrid torrent offload (refusing silent fallback to direct P2P), shared single `Arc<GcraLimiter>` across HTTP/HLS/FTP/PostProcessor/BitTorrent, HTTP/HTTPS `site_logins`, `auto_detect_browser_user_agent`, SSRF-checked BFS `crawl_site` grabber, safe `7z.exe` pre-audit + `.7z`/`.rar`/`.xz` & HatchZip extraction, `temporary_directory` staging, `duplicate_file_mode`, `remember_last_save_path`, MotW on multi-file torrents & `gallery-dl`, post-queue power/VPN-hangup/command actions, Periodic Sync Queue + wake timer, NIC OS watcher + `auto_resume_on_network_restore`, HKCU `Run` startup sync, and dynamic Remote Web / Click'n'Load / Bridge server rebinding.

### Browser Extension Floating Download Icon Fix (Adblocker Compatibility & Recovery)
- **Defeated Adblocker `head ~ div[style*="z-index"]` Popunder Rules (`extension/mehedi_content.js`)**:
  - Switched the floating pill host and update toast host from `<div>` to custom elements (`<mhs-video-panel>` and `<mhs-update-toast>`) and enforced `!important` inline `display`/`visibility`/`opacity` via `shihabSetHostDisplay()`, fixing the issue where **Stands AdBlocker** (`STYLE#stndz-general-13`) and similar EasyList/uBlock/AdGuard rules hid the `<html>`-mounted floating download button on YouTube, Facebook, and other sites.
- **Occlusion, Scrubber, Fade-In & Stream-Error Hardening (`extension/mehedi_content.js`)**:
  - Fixed overlapping hidden `<video>` deadlock, transparent `role="dialog"`/`aria-modal="true"` false-hides, and `display: contents` + `overflow` clipping bugs via shared visibility helpers.
  - Added `transitionend`/`animationend`/`visibilitychange` listeners plus a bounded retry timer (`400ms`, max 30 retries, stopped when visible/dismissed/hidden/disposed) so fade-in videos, skeleton overlays, and YouTube Shorts recover automatically instead of staying permanently hidden.
  - Prevented large main players (`>= 300×200`) inside `[data-testid*="preview"]`/`[aria-label*="progress"]` wrappers from being treated as scrubbers, stopped non-dialog opaque `<div>` checks from hiding actively playing videos, cleared `shihabPanelDismissedUrl` on SPA URL change, added YouTube `#masthead-container` clearance (avoiding search/mic/Sign-In overlap), and wrapped stream collection in `try/catch` with atomic cache updates.
- **Resilient Open-Tab Re-Injection (`extension/shihab_background.js`)**:
  - Added `shihabInjectScriptWithFrame0Fallback` (falling back to `allFrames: false` if a sandboxed iframe causes `allFrames: true` to fail), isolated `MAIN`-world `mehedi_page_hook.js` from `mehedi_content.js` via `Promise.allSettled`, skipped discarded/non-HTTP(S) tabs, and triggered re-injection on `chrome.runtime.onStartup`.
- **CI & Hygiene**:
  - Resolved `cargo fmt`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and a `SEC-11` error-string literal in `mhs-win32/src/power.rs`. Synchronized all binaries, Win32 manifests, and Chromium/Firefox MV3 extension manifests to **`v2.1.0`**.

---

## [v2.0.1] — 2026-12-12

### Browser Extension Stability Fix (Facebook & Instagram)
- **Rock-Solid Floating `"Download Video"` Button Anchoring (`extension/mehedi_content.js`)**:
  - Added paint-order occlusion detection (`document.elementsFromPoint` with Shadow DOM host awareness) and ancestor `opacity`/`visibility`/`overflow` clipping so hidden/stacked Reels and occluded background Explore/Profile/Feed grid `<video>` tiles behind Instagram/Facebook modals can no longer hijack the pill or make it jump across the screen as the cursor moves.
  - Filtered out moving seekbar/timeline/scrubber thumbnail preview `<video>` elements (both landscape and 9:16 portrait `pointer-events: none` previews) and added playing-video dominance so hovering controls never causes the pill to chase the mouse pointer.
  - Locked `pointermove`/`pointerover` hit-testing inside the currently anchored video and added a `20px` bridge corridor across the gap between the video and the pill so approaching the button never triggers repositions or causes it to dodge away to an adjacent feed card.
  - Mounted the non-fullscreen closed Shadow DOM host on `document.documentElement` (`<html>`) instead of `document.body`, added `10px` placement-mode hysteresis + a `3px` same-video deadband, restricted `ResizeObserver` callbacks to the active tracked video, and reset anchor caches cleanly on SPA navigation, close, and dispose.
- **Version Sync & CI Test Reliability (`Cargo.toml`, `extension/*`, `mhs-servers`)**:
  - Synchronized workspace binaries, Win32 manifests, UI titles, torrent labels, and Chromium/Firefox MV3 extension manifests to **`v2.0.1`**.
  - Resolved Windows 8.3 short-path (`RUNNER~1`) canonicalization in `sec04_host_origin_pinning_options_pna_and_payload_limits` so GitHub Actions `windows-latest` CI builds, `SEC-11` audits, and SLSA Build Provenance attestations run cleanly end-to-end.

---

## [v2.0.0] — 2026-12-06

### Rust Native Edition (Zero .NET Runtime)
- **Complete 14-Crate Native Rust Rewrite (`mdm.exe`, `Uninstall.exe`, `MHS-Download-Manager-Setup-2.0.0-x64.exe`)**:
  - Replaced the legacy `.NET Framework 4.8` WinForms runtime with a standalone native Windows x64 Rust architecture (`mhs-core`, `mhs-win32`, `mhs-storage`, `mhs-muxer`, `mhs-net`, `mhs-engine`, `mhs-torrent`, `mhs-media`, `mhs-app`, `mhs-servers`, `mhs-ui`, `mhs-desktop`, `mhs-uninstall`, `mhs-setup`) compiled with Edition 2024, `lto = "fat"`, `panic = "abort"`, and native Direct2D 1.1 / DirectWrite / D3D11 (with automatic WARP fallback) + `taffy` virtualized rendering.
  - Preserved 100% feature parity across the 1–128 dynamic sparse segment engine, BitTorrent P2P (`BEP-3/5/6/7/9/10/11/12/14/15/19/27/53`), parallel HLS/DASH downloader + native MP4/WebM muxer, managed `yt-dlp`/`ffmpeg`/`gallery-dl`/Deno helpers, 5-provider Debrid cloud + Google Drive unlockers, DPAPI secret vault, local bridge (`:45779`), Click'n'Load 2 (`:9666`), LAN Remote Control (`:8463`), 16-tool MCP stdio server, CLI, headless daemon (`--no-default-features`), 10 built-in themes + custom `.toml`, and 25 native dialogs.

### Security, Memory-Safety, Performance & Footprint Hardening
- **DLL/Binary Hijack & Native FFI Memory-Safety Fixes (`mhs-ui`, `mhs-win32`, `mhs-servers`, `mhs-engine`)**:
  - Hardened `gdiplus.dll` loading via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` and resolved `<System32>\rundll32.exe` explicitly via `GetSystemDirectoryW` to eliminate Portable Mode search-order hijacking from `Downloads`.
  - Fixed a negative-stride heap out-of-bounds read in GDI+ `decode_jpeg_circular_avatar_bgra` by validating `BitmapData` dimensions/pixel format/stride invariants, computing signed `sy * stride` row offsets for both top-down and bottom-up bitmaps, and wrapping `GdipBitmapUnlockBits` in an RAII `Drop` guard.
  - Hardened Win32 WndProc and window teardown re-entrancy (`MainWindow::drop`, `ChromeWindow`, `FloatingDropTarget`) by dropping `RefCell` guards before synchronous Win32/OLE teardown calls (`KillTimer`, `RevokeDragDrop`, `DestroyWindow`) and using non-panicking `try_borrow`/`try_borrow_mut` across WndProc callbacks.
  - Wired `UiEvent::DownloadCompleted { exit_app_on_complete: true }` cleanly into desktop shutdown and propagated the `incognito` flag end-to-end through `BrowserBatchLinksDialog` (`BatchCaptureRequest`).
- **UI Rendering & Allocation Optimization (`MainWindowController`, `FontCache`)**:
  - Added snapshot-generation + filter/sort state guards in `MainWindowController::sync_from_snapshot` to skip redundant filtering and `O(N log N)` sorting on unchanged frames, plus zero-sort in-place row updates during high-frequency progress/speed ticks when sorted on immutable columns.
  - Eliminated per-draw heap allocations in `FontCache` via borrowed zero-alloc `HashMap` lookups, a reusable bounded `utf16_scratch` buffer, and per-format cached `IDWriteInlineObject` ellipsis trimming signs.
- **Lightweight Binary Footprint & CI Alignment (`Cargo.toml`, `d2d_device.rs`, `assets/author_shihab.jpg`, `build.yml`)**:
  - Switched `[profile.release]` to `opt-level = "s"` while preserving `opt-level = 3` overrides for crypto/checksum/compression hot crates (`sha1`, `sha2`, `aes`, `crc32fast`, `miniz_oxide`, `flate2`).
  - Loaded the app logo bitmap directly from the executable's `.rsrc` `RT_GROUP_ICON #1` / `RT_ICON` resource in release builds (removing the duplicate `193.5 KiB` `mdm.ico` embedding from `.rdata`) and downscaled `assets/author_shihab.jpg` from `2000×2000` (`158.6 KiB`, `16 MiB` decode RAM) to `384×384` JPEG (`13.0 KiB`, `576 KiB` decode RAM).
  - Updated GitHub Actions CI triggers to `rust` and added a headless `cargo check --locked -p mhs-desktop --no-default-features` verification gate.

---

## [v1.2.4] — 2026-12-01

### Facebook Home Feed Video Tracking & Comet Sniffer Overhaul
- **Immediate Home Feed, Reels-in-Feed & Sponsored Ad Stream Discovery (`mehedi_page_hook.js`)**:
  - Removed the `"viewer"` and `"extensions"` key exclusions in `shihabWalkJsonForMediaMetadata` that silently skipped Facebook Comet News Feed posts (`data.viewer.news_feed.edges[*]`), Reels-in-Feed, Sponsored Ad cards, and `extensions.all_video_dash_prefetch_representations` (`representations[*].base_url`), while preserving Story captions across `StoryAttachment` wrappers and retaining `require`/`__bbox` SSR payloads.
  - Expanded Facebook Comet GraphQL / Relay streaming NDJSON handling (`400` lines, shared `80,000`-node budget, `8 MB` Meta response cap with completed-line NDJSON salvage), added modern `videoDeliveryResponseResult` / `dash_manifest*` / `progressive_urls` extraction (fixing SD vs. HD quality labeling), added defensive DASH + progressive merge (`96`-entry LRU), and added a bounded `20s` head/body late-SSR `<script type="application/json">` observer.
  - Upgraded React Fiber inspection (`65` hops with feed-list & Story/Tweet ancestor stop guards, React Context `.value`, `implementations[*].data`, `videoFBID`, cross-origin-safe `memoizedState` hook scan, and `efg=` `.jpg`/`.webp` poster rejection) and emitted discovered Fiber progressive streams directly so paused Home Feed videos and Sponsored Ads expose downloadable qualities immediately without entering full view.
- **V8 URL Normalization, MSE Lineage, Codec Classification & Re-Track (`mehedi_page_hook.js`, `mehedi_content.js`, `shihab_background.js`)**:
  - Fixed V8 `URLSearchParams.delete()` percent-encoding mismatch (`%3D%3D` vs. `==`) across all three extension scripts via raw query-parameter stripping so `fbcdn.net` DASH/progressive URLs unify reliably across `webRequest`, MSE `blob:`, GraphQL, and Fiber sources.
  - Added 64-bit-safe `efg` Base64 JSON `video_id` decoding, fixed `vencode_tag` audio/video classification (`progressive` + `aac`, `sve_`, `_abr` video tags, WebM container preservation, and extensionless `fbcdn.net` `application/octet-stream` XHR handling), raised MSE slice indexing (`6` slices/URL, `2,400` hashes), and fixed `↻` re-track replay ordering to prevent duplicate ping storms or wiping sibling Home Feed videos.
- **Virtualized Feed DOM Recycling, Caption Extraction & Background Unification (`mehedi_content.js`, `shihab_background.js`)**:
  - Added `<video>` DOM recycling detection (`src`/`srcObject` identity reset + 1-out/1-in container swap detection) so Facebook's virtualized feed never binds stale streams from an earlier scrolled post onto a new video.
  - Raised semantic `[role="article"]` container lookup to `34` hops, allowed 90°/270° rotated portrait aspect ratios strictly on authoritative matches, coalesced forced background syncs with UI re-renders, and fixed `"Ad · "` sponsored label stripping without corrupting legitimate titles beginning with `"Ad"` (e.g., `"Adobe"`, `"Adele"`).
  - Enabled safe bidirectional `asset:` ↔ `vid:` group unification and companion audio fallback, honored the `64 KB` confirmed-video floor at the desktop `300 KB` default threshold, separated `"inflight"` vs. `"failed"` probe states, added quota-safe (`700 KB`) session persistence with a `260`-entry per-tab LRU, and enforced `https?://` scheme + batch-cap validation on manifest registration.

---

## [v1.2.3] — 2026-11-28

### Installer Trust, PE Hygiene & Antivirus False-Positive Remediation
- **Clean Win32 `.rsrc` Packaging & Valid PE Headers (`build.ps1`, `ShihabSetupWizard.cs`, `MehediProgramEntry.cs`)**:
  - Moved the Setup install payload out of the executable `.text` section into a standard Win32 `RT_RCDATA` resource (`MHS_INSTALL_PAYLOAD`) via `BeginUpdateResourceW`/`UpdateResourceW`/`EndUpdateResourceW`, reducing `Setup.exe` `.text` Shannon entropy from **`7.9607` → `5.5875`** (normal `.NET` IL) and shrinking Setup size by ~180 KB.
  - Built a dedicated, payload-free **`Uninstall.exe`** (`279 KB` vs. the previous `1.92 MB` installer self-copy), compiled all binaries with `/subsystemversion:6.00`, stamped valid PE `CheckSum` values via `imagehlp.dll!CheckSumMappedFile`, and added `[assembly: NeutralResourcesLanguage("en-US")]`.
- **Removed AV-Heuristic Win32 APIs & LOLBin Patterns (`setup.manifest`, `ShihabSetupWizard.cs`, `ShihabProcessAndPathSafety.cs`, `ShihabAutoUpdater.cs`)**:
  - Switched `setup.manifest` from `requireAdministrator` to `asInvoker` with targeted UAC worker elevation (`--shihab-elevated-worker`), completely removing `OpenProcessToken`/`DuplicateTokenEx`/`CreateProcessWithTokenW` token duplication and `IShellWindows` late-bound COM reflection.
  - Replaced `WScript.Shell` reflection with strongly-typed COM `[ComImport] IShellLinkW` + `IPersistFile`, `cmd.exe /c ... ping ... del` self-deletion with `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT)`, hidden `ie4uinit.exe` spawns with `SHChangeNotify`, and `Process.MainModule` (`PROCESS_VM_READ`) with `QueryFullProcessImageNameW` (`PROCESS_QUERY_LIMITED_INFORMATION`).
  - Excluded unused LOLBin tool names (`powershell.exe`, `rundll32.exe`, `cmd.exe`) from Setup and Uninstall binaries via `#if !SHIHAB_INSTALLER`.
- **Authenticode Code Signing & SLSA Supply-Chain Provenance (`build.ps1`, `.github/workflows/build.yml`, `docs/CODE_SIGNING_AND_TRUST.md`)**:
  - Added optional Authenticode code signing (`-SignCertPfx` / `-SignCertThumbprint` / `MHS_CODESIGN_PFX_BASE64` + `MHS_CODESIGN_PFX_PASSWORD` GitHub Secrets) with RFC 3161 SHA-256 timestamping, inner-before-outer signing (`mdm.exe` & `Uninstall.exe` before `Setup.exe`), and `signtool verify /pa /v`.
  - Hardened GitHub Actions CI with `permissions: contents: read`, `persist-credentials: false`, SHA-pinned actions, SemVer verification, `actions/attest-build-provenance` (SLSA attestations), and safe release preservation (`force_recreate_release` opt-in). Added [docs/CODE_SIGNING_AND_TRUST.md](docs/CODE_SIGNING_AND_TRUST.md) covering SignPath Foundation (free OSS signing), Azure Artifact Signing, BYO PFX CI setup, and Microsoft WDSI submission.

### Comprehensive Security Hardening
- **Installer & Auto-Updater LPE / TOCTOU Protection (`ShihabSetupWizard.cs`, `ShihabAutoUpdater.cs`, `ShihabProcessAndPathSafety.cs`)**:
  - Enforced NTFS junction/symlink detection (`HasAnyReparsePointInPath`) and non-following directory deletion (`SafeDeleteDirectoryNoFollow`) across install, uninstall, and updater cleanup.
  - Held a non-inheritable `FileShare.Read` file lock across SHA-256 verification and `Process.Start` in `ShihabAutoUpdater` to eliminate pre-UAC TOCTOU, pinned update origins to official GitHub releases (`IsOfficialMhsReleaseHttpsUri`), and verified loopback listener PID via `GetExtendedTcpTable` before sending `X-MHS-Bridge-Token` during setup shutdown.
- **Browser Extension Isolation, SSRF & Spoofing Defenses (`shihab_background.js`, `mehedi_content.js`, `mehedi_page_hook.js`)**:
  - Strictly separated privileged popup/extension-page commands (`isExtensionPage`) from content-script messages, enforced per-tab ownership (`activeRelayJobOwnerTabById`) on relay chunks, blocked private/loopback/metadata SSRF URLs, and scoped browser cookie attachment to observed/same-site/known-CDN media URLs (including expanded HLS variants).
  - Switched the floating video button overlay to a **closed Shadow DOM**, required `ev.isTrusted === true` on interactive clicks, removed page-observable DOM attributes/`CustomEvent`s, pinned `postMessage` origins, and narrowed `POST` body secret redaction to credentials/payment fields without breaking CSRF or download tokens.
- **Local Bridge, Proxy Relay, Archives, External Tools, Vault & Remote UI Hardening**:
  - Removed the unauthenticated `|| isPinnedExtension` bridge bypass (requiring `X-MHS-Bridge-Token` on all non-ping endpoints), added idempotent per-user HKCU Native Messaging registration on Portable startup + Chrome Beta/Dev/Canary, Edge Beta/Dev, and Opera GX support, blocked wildcard `delete all`, and added concurrency caps (`SemaphoreSlim`) and HTTP security headers across Bridge (`:45779`), Proxy Relay, Remote Control (`:8463`), and Click'n'Load (`:9666`).
  - Added ephemeral 128-bit CSPRNG `Proxy-Authorization` on the local proxy relay, fail-closed `aes3:` ACL-restricted CSPRNG vault fallback with HMAC domain separation, sealed `ShihabPostBody` storage, atomic Remote Control pairing rotation + pre-body auth + CSRF `Host`/`Origin`/`Content-Type` checks, and removed `/crossdomain.xml`.
  - Added pre-extraction `7z.exe l -slt -ba` symlink/traversal audit, staged HatchZip extraction, ZIP Windows reparse check, SSRF & `WorkingDirectory = toolsDir` isolation for `yt-dlp`/`gallery-dl` (blocking `yt-dlp.conf` hijack from Downloads), secret-free external tool arguments, Google Drive host pinning, TorBox query-token removal, UNC/device path & `.exe`-only virus scanner guards, and same-cluster redirect cookie preservation with cross-origin `Authorization` stripping.

### Browser & Desktop Resource Optimization (Zero Feature Compromise)
- **Browser Extension CPU, Wakeup & Memory Reduction (`extension/*`, `BrowserRelayHub.cs`)**:
  - Replaced 450 ms relay polling with server-side `/shihab/relay-jobs?wait=20000` long-polling (`AutoResetEvent`, `< 5 ms` wakeup when online, zero requests when offline/paused), guarded `chrome.alarms` scheduling, and dirty-checked DNR/storage/badge updates so the MV3 Service Worker sleeps cleanly when idle.
  - Filtered `webRequest` listeners by resource `types`, removed unused `extraHeaders`, cached single-pass `new URL()`, deferred 32 KB probes behind a concurrency-2 queue, debounced `storage.session` writes, and capped caches.
  - Removed the 900 ms `setInterval` and global `style`/`class`/`src` `MutationObserver` in `mehedi_content.js` in favor of per-video `IntersectionObserver`/`ResizeObserver`, GPU `translate3d` positioning, no always-on `backdrop-filter: blur`, `WeakRef` video references, and O(1) stream lookups.
  - Gated `fetch`/`XHR` cloning and 128 KB MSE `appendBuffer` byte scanning without losing universal HLS/DASH or generic JSON video config capture, removed the leaking `mehediBlobUrlToMediaSource` map, reused a single `TextDecoder`, enabled instant cached popup rendering, and downscaled `extension/images/author_shihab.jpg` from `2000×2000` (`158 KB`) to `96×96` (`2.1 KB`).
- **Desktop App Disk I/O, RAM, GC LOH & GDI+ Handle Optimization (`src/*`)**:
  - Replaced file-based crash heartbeats with a 4 KB named `MemoryMappedFile` (`ShihabCrashMonitor.cs`, eliminating ~72,000 disk I/O ops/day and UI stalls) and cached bound network adapter IPs with `NetworkChange` invalidation.
  - Standardized 64 KB SOH buffers across HTTP, HLS, Muxer, PostProcessor, ChecksumVerifier, and streamed `/shihab/relay-chunk` (eliminating 32 MB LOH allocations), replaced blocking proxy `Stream.CopyTo` threads with full-duplex async `NetworkStream` pumping, added debounced off-lock `downloads.json` persistence, O(1) `_itemsById` lookup, and lock-free quota batching.
  - Added BitTorrent `TorrentPieceBufferPool`, 16-handle LRU `TorrentDiskIoCache`, debounced `.state` writes, O(1) piece counting, and binary `SemaphoreSlim(0, 1)` signaling.
  - Fixed 24 `HICON` handle leaks via shared `CreateShihabAppIcon()`, cached `CurrentUserSid` (fixing `WindowsIdentity` leaks), disposed `ContextMenuStrip`s and dynamic items, stopped caching a `2000×2000` bitmap in WinForms (`16 MB → 64 KB`), gated/paused WinForms UI timers when minimized or idle, lazy-initialized disabled Remote/Click'n'Load servers, cached GDI+ brushes/pens, and reduced `RegexOptions.Compiled` usage from **69 → 1**.

---

## [v1.2.2] — 2026-11-26

### Universal Multi-Site Video Stream Sniffing & LinkedIn Stability Fixes
- **Fixed `webRequest.onHeadersReceived` Crash on All `206 Partial Content` Videos (`shihab_background.js`)**:
  - Fixed a silent `ReferenceError` (`shihabHVal` → `mehediHVal`) inside `shihabParseResponseHeadersMeta` that crashed stream sniffing on every ranged HTTP `206` media response with `Content-Range` across non-YouTube/FB/IG sites (X/Twitter, LinkedIn, Vimeo, streaming embeds, HTML5 players).
- **Universal Non-FB/YT/IG Stream Detection, In-Page HLS Parsing & Sandboxed Iframe Coverage (`mehedi_page_hook.js`, `shihab_background.js`, `mehedi_content.js`, `manifest*.json`)**:
  - Added byte-capped (`<= 512 KB`) in-page `#EXTM3U` master & media playlist parsing with segment→playlist MSE `blob:` lineage tracking (supporting hotlink/Referer-protected embeds and disguised `.txt`/extensionless HLS playlists) and DASH `<BaseURL>` inheritance.
  - Added and upgraded extractors for **X/Twitter** (`rest_id` + `video_info.variants` with 25k JSON node budget, poster thumb ID, and bidirectional `tw:<tweetId>` ↔ `twv:<videoId>` group unification), **LinkedIn** (`[data-sources]`, Voyager `progressiveStreams`/`adaptiveStreams`, per-video `li:<assetId>` grouping, `640p` labels, and `/hls-manifest` detection), **TikTok**, **Vimeo**, **Video.js**, **JWPlayer**, and HTML5 `src`/`srcObject`/`ManagedMediaSource`.
  - Enabled `match_about_blank` / `match_origin_as_fallback` for sandboxed player iframes, persisted tab streams across MV3 Service Worker restarts via `chrome.storage.session` with top-level navigation cleanup, preserved third-party signed CDN query parameters and media `Referer`/`Origin` headers, and made `shihab_query_tab_streams` & toolbar popup non-blocking when `mdm.exe` is offline.
  - Fixed WebM/MKV binary header parsing (scanning real `Tracks` before `Cluster` while ignoring `SeekHead` `SeekID` refs and payload `0x6D 0x80` false-positive DRM bytes), added MP4 `tkhd` 90°/270° portrait rotation matrix decoding, and fixed false-positive EME DRM capability-probe triggers while strictly enforcing real `setMediaKeys` / `video.mediaKeys` / `#EXT-X-KEY` / `#EXT-X-SESSION-KEY` DRM compliance.
- **Fixed Fast-Blinking `Download` Button & Dropped Clicks on LinkedIn (`mehedi_content.js`, `shihab_background.js`)**:
  - Mounted the floating dropdown header (`↻`, `×`) and persistent rows container once inside Shadow DOM with a single delegated click handler, content-signature diffing (zero DOM churn when unchanged), in-place row patching, and a click-protection lock (`pointerdown` + 80 ms post-`pointerup` grace window) so hover states never blink and clicks register on the first press.
  - Scoped `shihabDomObserver` to ignore 60 fps Video.js progress-bar `style`/`class` mutations, replaced full-DOM `querySelectorAll("*")` video scans with targeted Shadow DOM player host queries (`shreddit-player`, `shreddit-player-2`, `media-player`, `mux-player`, `vimeo-player`, etc.), prevented cross-post group bleed on LinkedIn/X feeds, and coalesced `shihabPushUpdatedStreamsToTab` with 120 ms debouncing and delivery-confirmed metadata signature diffing.
- **Disguised HLS Desktop Routing (`BridgeHttpServer.cs`, `ShihabMainIdmWindow.RibbonAndEvents.cs`, `MehediDynamicSegmentEngine.cs`, `MehediHlsDownloader.cs`)**:
  - Propagated `mehediMimeType` (`application/vnd.apple.mpegurl`) from extension to desktop so extensionless/disguised HLS streams route cleanly into the 8-worker parallel HLS downloader, with per-line `#EXT-X-KEY` / `#EXT-X-SESSION-KEY` DRM enforcement and comment-tolerant `#EXT-X-STREAM-INF` variant parsing.

---

## [v1.2.1] — 2026-11-24

### Options UI & Multiline Tab Fixes
- **Fixed First-Row Options Tabs Requiring Multiple Clicks (`ShihabDarkTabControl`)**:
  - Removed the redundant post-`DefWndProc` `OnMouseDown` hit-test loop that re-queried `GetTabRect()` *after* Win32 `SysTabControl32` had already selected the clicked tab and swapped the multiline rows — which immediately bounced `SelectedIndex` back onto whichever bottom-row tab shifted into that top-row slot.
  - All 11 Options tabs (`General`, `File types`, `Save to`, `Downloads`, `Connection`, `Proxy / Socks`, `Sites Logins`, `Dial Up / VPN`, `Sounds`, `Debrid & Vault`, `Updates & P2P`) now switch reliably on the **first single click** from any tab or focused child control.
  - Synchronized hover highlighting in `OnSelectedIndexChanged` right after multiline row swaps and added a 64-bit-safe `WM_SETCURSOR` handler (`m.WParam == Handle`) so tab headers display a hand cursor without leaking an ambient hand cursor onto child `TabPage` controls.
- **Options Dialog Polish (`ShihabOptionsConfigForm`)**:
  - Set `UseMnemonic = false` on `AddShihabSectionBanner` so `&` characters render cleanly in section banners (`Download dialogs, duplicates & virus protection`, `Multi-Host Debrid Accounts & DPAPI Encrypted Secret Vault`, `GitHub Releases Auto-Updater, BitTorrent P2P & Watchdog`).
  - Tightened the bottom two GroupBoxes on **Options → Downloads** so the tab fits cleanly at 100% DPI without an unnecessary vertical scrollbar.

---

## [v1.2.0] — 2026-11-23

### Highlights & New Features
- **Live Inline `MBps ↔ Mbps` Speed Unit Switcher (`ShihabDownloadProgressForm`, `ShihabSpeedUnitSwitcher`, `ShihabFormatHelpers`)**:
  - Added a theme- and high-DPI-aware segmented **`MBps | Mbps`** pill right beside **`Transfer rate:`** on the Download Progress dialog (**Download status** tab), supporting mouse clicks, hover highlights, keyboard navigation (`Left`/`Right`/`Space`/`Enter`), and instant live toggling between binary Bytes/sec (`B/sec`, `KB/sec`, `MB/sec`, `GB/sec`) and standard decimal networking bits/sec (`× 8`: `bps`, `Kbps`, `Mbps`, `Gbps`).
  - Automatically formats the active transfer rate, speed-limit cap indicator (`(limit: ...)`), and BitTorrent upload speed in the selected unit, inheriting the user's configured default unit on open and syncing live when Options change.
- **Persistent Default Speed Unit Setting Across the Entire App (`Options → General`)**:
  - Added a **`Speed Unit:`** dropdown (`MBps (Bytes/sec)` / `Mbps (Bits/sec)`) in **Options → General** persisted as `ShihabDefaultSpeedUnit` in `shihab_config.json` (backward-compatible default `"MBps"` for existing configs).
  - Applied the user's preferred speed unit consistently across the main transfers grid `SPEED` column, footer speed pill & speed-limit indicator, system tray tooltip, sidebar storage-card limit badge, floating Drop Target, Download Progress dialogs, and LAN Remote Control Web UI (`/api/status` & `/api/list`).
- **Standard `C:\Program Files (x86)\MHS Download Manager` Windows Setup Installer & UAC Architecture (`ShihabSetupWizard`, `mdm.manifest`, `setup.manifest`, `ShihabAutoUpdater`)**:
  - Updated `MHS-Download-Manager-Setup-1.2.0-x64.exe` to install cleanly into **`C:\Program Files (x86)\MHS Download Manager`** by default while keeping all writable runtime state (`shihab_config.json`, `mehedi_downloads.json`, `bridge.token`, `DwnlData\`, `tools\`, `updates\`) safely under `%LOCALAPPDATA%\ShihabMehediIDM`.
  - Embedded dedicated Win32 application manifests (`asInvoker` + `PerMonitorV2` + `longPathAware` on `mdm.exe`; `requireAdministrator` + `PerMonitorV2` + `longPathAware` on `Setup.exe` & installed `Uninstall.exe`).
  - Implemented Medium-IL de-elevation (`CreateProcessWithTokenW` with an Explorer COM `IShellWindows` → `ShellExecute` fallback) so elevated Setup launches `mdm.exe` at normal user integrity, preserving drag-and-drop, DPAPI user vault access, and single-instance behavior.
  - Added machine-wide `HKLM` Installed Apps registration, dual 64-bit + 32-bit (`WOW6432Node`) `HKLM` Native Messaging host registration across 14 browsers, `HKLM\Software\Classes` `magnet:`/`.torrent` associations, Public Desktop & All-Users Start Menu shortcuts, and clean automatic migration from legacy `%LOCALAPPDATA%\Programs\MHS Download Manager` installs (clearing stale `HKCU` shadowing entries and displaying a Finish-screen extension reload notice when migrated).

### Hardening & Bug Fixes
- Hardened cross-IL mutex coordination (`MehediProgramEntry.TryCreateInstanceMutex` and `NativeMessagingHost.IsNamedMutexActive` using `MutexRights.Synchronize` + `UnauthorizedAccessException` guard) so Medium-IL `mdm.exe` / Native Host never crash or race against an elevated installer.
- Hardened `ShihabAutoUpdater` for protected Program Files installs: detects both `HKLM` (64-bit/32-bit) and `HKCU` installs, refuses portable fallback for Setup installs, handles UAC decline (`Win32Exception` `1223`) cleanly before exiting `mdm.exe`, and guards portable self-replace with directory write probes.
- Hardened deferred self-uninstall cleanup (`ScheduleDeferredSelfUninstallCleanup`) and `shihab_native_host_launcher.cmd` against special characters (`)`, `&`, `|`, `%`) using environment-variable indirection and explicit `%` batch escaping, retrying directory removal cleanly from `%TEMP%`.
- Fixed **Options → General** tab vertical clipping and checkbox overlap (`Launch on startup` / `Minimize to Tray` / bottom `Language`, `UI Scale`, `Speed Unit` row) with dynamic horizontal spacing and `AutoScroll = true`, plus proper `Dispose(bool)` cleanup for progress dialog `ToolTip`, `Timer`, and DPI-scaled switcher font resources.

---

## [v1.1.1] — 2026-11-20

### Critical Post-Update & Browser Extension Fixes
- **Fixed Zombie Loopback Bridge (`127.0.0.1:45779`) After Silent Auto-Update (`ShihabAutoUpdater`, `ShihabSetupWizard`, `BridgeHttpServer`, `ShihabProcessAndPathSafety`)**:
  - Eliminated 3-generation Win32 socket-handle inheritance (`bInheritHandles = TRUE` via `UseShellExecute = false`) where launching `Setup.exe` from the running `mdm.exe` and silently relaunching the new `mdm.exe` caused the newly updated app (and its crash watchdog) to inherit the old listening TCP handle permanently, causing `WSAEADDRINUSE (10048)` while hanging every extension request on port `45779`.
  - Marked all local TCP/UDP listeners (`BridgeHttpServer`, `ShihabRemoteControlServer`, `ShihabClickNLoadServer`, `ShihabLocalNetworkRelay`, `ShihabTorrentSeedServer`) non-inheritable via `SetHandleInformation(..., HANDLE_FLAG_INHERIT, 0)`, switched updater/setup/native-host launches to `UseShellExecute = true`, added bounded bind retry (`25 × 200ms`) + UI self-heal recovery timer so upgrades from unpatched `v1.0.7`/`v1.1.0` cleanly reclaim `:45779`, and closed `ShihabAutoUpdateDialog` cleanly on launch.
- **Fixed Native Messaging Freeze, Detached Process Launch & Update Mutex Coordination (`NativeMessagingHost`, `ShihabSetupWizard`)**:
  - Stopped passive `/shihab/ping` checks from falling back to Native Messaging or auto-spawning `mdm.exe` (preventing 37–75 second extension hangs and mid-update app respawns).
  - Bounded explicit Native Messaging auto-launch waits to `<= 3.2s`, switched `mdm.exe /fromhost` launch to `UseShellExecute = true` (preventing Chrome stdio pipe / Job Object inheritance), respected `Local\ShihabMehediIDM_InstallerActive` during in-place upgrades, and passed `--shihab-config-dir` consistently into the Native Messaging loop.
- **Fixed Frozen `"Download Video"` Pill, Stuck Popup & Missed Browser Interceptions (`mehedi_content.js`, `mehedi_popup.js`, `shihab_background.js`)**:
  - Opened the floating **`Download Video`** dropdown immediately on click using cached/DOM streams while refreshing sniffed streams asynchronously with a bounded `2.5s` timeout, and added immediate toast feedback + `5.5s` dispatch timeout so the button never freezes even if `mdm.exe` is offline or busy.
  - Added bounded timeouts (`3.5s`) and `try/catch` guards in `mehedi_popup.js` so the toolbar popup never stalls forever on `"Checking mdm.exe bridge..."`.
  - Fixed `mehediAuthenticatedBridgeFetch` to avoid burning the `1.8s` HTTP timeout on cold Service Worker token lookups before trying the pinned-origin local bridge, serialized `mehediInstallContextMenus` to eliminate duplicate menu ID runtime errors, and scoped the 10-second browser-startup capture suppression strictly to `chrome.runtime.onStartup` (not extension reloads or SW wakeups).
- **Fixed v1.1.0 Extension & Setup Regressions**:
  - Fixed `shihabUpsertTabStreamRecord` missing `shihabScopedCacheKey` (`std:`/`inc:`) when looking up sniffed media `Origin`/`Referer`/`hadCookie` headers.
  - Added a storage hydration gate (`shihabServersReadyPromise`) so cold Service Worker starts cannot wipe paired remote servers; fixed Incognito cookie-store isolation in batch context-menu downloads; fixed `magnet:?` `preventDefault()` under non-passive click listeners and cleaned up leaked `chrome.storage.onChanged` listeners; raised `/shihab/video-info` timeout to `20s`.
  - Replaced destructive `Directory.Delete(extension, true)` during upgrades with atomic in-place file replacement (`ReplaceFileAtomicallyWithRenameFallback`), preserved custom `allowed_origins` in `com.shihab.mehedi.idm.json`, logged silent update errors to `crashes/update_error.log`, and added `ie4uinit.exe` to `AllowedSystem32Tools`.
  - Fixed PID-blind `session.running` false crash reports (`ExitCode: 0x00000000`) in `ShihabCrashMonitor`, guarded hidden/minimized crash recovery dialogs from blocking startup, and cached `bridge.token` in memory in `ShihabStateStore` to eliminate per-request NTFS ACL thrashing.

---

## [v1.1.0] — 2026-11-20

### Highlights & New Features
- **Complete BitTorrent P2P & Magnet Engine Overhaul (`ShihabTorrentManager`, `ShihabTorrentDhtAndSeeding`, `ShihabBencodeParser`)**:
  - Added full `BEP-5` Kademlia UDP DHT (trackerless magnets), `BEP-6` Fast extension (`Have All`/`Have None`/`Reject`), `BEP-7` IPv6 `peers6`, `BEP-9`/`BEP-10` parallel magnet metadata resolution, `BEP-11` `ut_pex`, `BEP-12` tracker tiers, `BEP-14` LSD multicast, `BEP-15` UDP trackers with cryptographic transaction IDs, single & multi-file `BEP-19` WebSeeds, strict `BEP-27` private-torrent isolation (zero DHT/PEX/LSD leaks), `BEP-53` `so=` selective file download, Base32+Hex BTIH, and `x.pe` direct peer hints.
  - Replaced placeholder seeding with a real TCP BitTorrent seed listener (`ShihabTorrentSeedServer`) serving `BEP-3` pieces & `BEP-9` metadata with live upload speed, share ratio, and time limits.
  - Added SHA-1 hash-verified resume & corrupt-piece auto-repair, atomic `.mhs.btstate` checkpoints, fail-closed path traversal / reserved device / case-collision / v2-only validation, merged overlapping IP blocklist ranges, no-outer-folder option, **3-Tab Torrent Inspector (`Files`/Recheck, `Peers`, `Trackers`, live pieces bitmap)**, and HKCU `magnet:` / `.torrent` OS file associations in `ShihabSetupWizard`.
- **Parallel HLS, Managed Deno JS Runtime & Media Suite Upgrades**:
  - Upgraded `MehediHlsDownloader` to a bounded **8-worker parallel segment fetcher** with shared speed limiting, retries, and exact sequential reassembly.
  - Added managed **Deno JS runtime** support (`--js-runtimes` + `--cli install-deno`), `bgutil` PO-Token server detection, optional **"Use my `yt-dlp` config file"** toggle, rich codec/FPS/HDR format labels (`1080p MP4 · AV1 · 60 fps · HDR10`), **"Most compatible (H.264 + AAC)"** preset (`video-get -q compatible`), `--embed-chapters`, `--concurrent-fragments`, and **Live Stream "Stop & Save MP4"** remuxing.
- **Click'n'Load 2 Local Server (`:9666`) & 5-Provider Debrid Cloud**:
  - Added opt-in `ShihabClickNLoadServer` (`/jdcheck.js`, `/crossdomain.xml`, `/flash/add`, `/flash/addcrypted2` pure-C# AES-128-CBC decrypt, CORS + Private Network Access, DNS-rebinding `403` guard, SSRF filter, and 10 req/min rate limiting) across GUI, `--headless`, and Options.
  - Expanded Debrid cloud to **5 providers** (added **TorBox** and **Mega-Debrid** alongside Real-Debrid, AllDebrid with magnet/torrent unlock, and Premiumize) and added **Google Drive shared-folder video** resolution.
- **10 Built-In Themes, Desktop Power UX, Archive Manager & Extension Upgrades**:
  - Expanded to **10 built-in themes** (`Obsidian Dark`, `Midnight Nord`, `Emerald Matrix`, `Solarized Dark`, `Classic Light`, `Luna XP`, `Aero Glass`, `Adwaita`, `Breeze`, `High Contrast`) with dynamic `View → Theme`, luminance-derived dark/light mode, custom `.toml` WCAG contrast guard, and `90%–200%` UI scaling.
  - Added **Deferred Rename** while downloading (GUI, Bridge, CLI `--deferred-rename`, MCP), **Drag finished files OUT** of the main list, **Global Show/Hide Hotkey** (Win32 `RegisterHotKey`), **Batch "Downloads Complete" coalescing + Snooze (`30m`/`1h`/`8h`/Until restart)**, Download File Info duplicate overwrite prompt, Batch/Grabber `Save to` override, regex clipboard batch extraction, dynamic tray speed tooltip, and stealth `/fromhost` handoff.
  - Added **DPAPI Saved Archive Passwords** (MRU auto-try + Options modal), split-volume archive re-trigger, AES ZIP `7z` fallback, and **HatchZip** in-place extraction.
  - Upgraded the MV3 Browser Extension with **strict Incognito cookie-store isolation** (`inc:`/`std:` keys), **Multi-Server Remote Pairing & Switcher**, dynamic context-menu sync, **"Hide floating video button in fullscreen"** toggle, Google Drive shared-folder sniffing, and magnet/torrent link interception.
- **Expanded CLI & 16-Tool MCP Server**:
  - Added CLI `add` (with `-o`, `-f`, `-c`, `-q`, `-l`, `--no-start`, `--private`, `--checksum`, `--cookie`, `--referer`, `--user-agent`, `--deferred-rename`), `start-queue`, `stop-queue`, `install-deno`, filtered live non-JSON `status`, and expanded `--mcp` to **16 tools** (adding `stop_queue`, filtered `list_downloads` with `freeSpaceBytes`, and full `add_download` options).

### Bug Fixes & Hardening
- Fixed `bridge.token` rotation/desync between startup and local bridge authentication (`ShihabStateStore` & `MehediProgramEntry`).
- Fixed `PlainDNS` vs `"Plain"` config mismatch, Manual HTTP proxy `Proxy-Authorization` & plain-HTTP forwarding inside `ShihabLocalNetworkRelay`, and VPN/proxy bypasses across FTP, YouTube InnerTube, DoH/PAC, Debrid, and media helpers.
- Fixed RFC 5987 (`UTF-8'en'...`), RFC 2047, and `%XX` `Content-Disposition` filename decoding, `archive.org` cluster cookie redirects, own-UA `403`/`412` bot-check fallback, HTML-instead-of-file error guards, and resume overlap mismatch clean auto-restart.
- Fixed LAN Remote QR `#pair=` auto-pairing, "New Code" expiry refresh, `/api/speedlimit`, `.torrent` upload, and strict private-item exclusion from Remote Web UI & `.txt` exports.
- Fixed Options `Forget All Sign-Ins` leaving stale in-memory credentials, dead `View → Theme` menu entries, `ShihabAutomationApiEnabled` HTTP `403` enforcement, queue scheduler active-days/wake re-arm & per-queue quota, VPN kill-switch auto-resume, `--headless` queue power actions, out-of-process freeze watchdog heartbeat, and offline CLI queueing as `ShihabQueued`.

---

## [v1.0.7] — 2026-11-13

### Highlights & New Features
- **Rock-Solid Dark & Light Custom Window Chrome (`ShihabChromeForm`)**:
  - Updated `ShihabChromeForm` non-client message handling (`WM_NCCALCSIZE`, `WM_NCPAINT`, `WM_NCACTIVATE`, `WM_SETTEXT`, `WM_SETICON`, `WM_DWMCOMPOSITIONCHANGED`, `WM_THEMECHANGED`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`) to prevent Windows classic steel-blue caption bars and thick outer borders from bleeding through after focus changes, tray restore, or theme switches.
  - Synchronized active/inactive border colors (`DWMWA_BORDER_COLOR` / `DWMWA_CAPTION_COLOR` / `DWMWA_TEXT_COLOR`) across `ShihabMainIdmWindow`, `ShihabDownloadProgressForm`, `MehediDownloadFileInfoForm`, and all modal/utility dialogs.
  - Added working-area `WM_GETMINMAXINFO` clipping and `WM_WINDOWPOSCHANGED` / `SetBoundsCore` restore stabilization so chromeless `WS_THICKFRAME` windows never grow by `+14×14px` across repeated minimize/maximize/restore cycles.
- **Automatic Desktop & Taskbar Icon Refresh Across Upgrades**:
  - Updated `ShihabSetupWizard` (including `--shihab-update-mode`) and `ShihabAutoUpdater` (Portable in-place updates) to refresh Desktop `.lnk` shortcuts, Start Menu shortcuts, and matching pinned Taskbar shortcuts (`User Pinned\TaskBar\*.lnk`), explicitly clear icon resource location (`IconLocation = "<exe>,0"`), and broadcast `SHChangeNotify` (`SHCNE_UPDATEITEM`, `SHCNE_UPDATEDIR`, `SHCNE_ASSOCCHANGED`) + `ie4uinit.exe -show`.
  - Fixed `ShihabThemePalette.CreateShihabAppIcon()` to return cloned `Icon` instances and explicitly apply `SM_CXSMICON` (`WM_SETICON` `ICON_SMALL`) + `SM_CXICON` (`WM_SETICON` `ICON_BIG`) window HICONs across forms so dialogs cannot dispose a shared process icon.

### Bug Fixes
- Fixed classic Windows caption `[□] [×] [?]` and mismatched thick outer border appearing over the custom dark UI after updates, deactivation (`WM_NCACTIVATE`), or window restore (`SC_RESTORE`).
- Fixed `+14×14px` cumulative window growth caused by `Form.RestoreWindowBoundsIfNecessary` re-adding `WS_THICKFRAME` insets on restore.
- Fixed stale Desktop and Taskbar icons remaining cached from earlier versions (`v1.0.5` -> `v1.0.6`) after silent or GUI upgrades.
- Fixed shared `Icon` disposal bug when closing `ShihabAutoUpdateDialog` that could revert secondary window/taskbar icons.

---

## [v1.0.6] — 2026-11-13

### Highlights & New Features
- **Resilient Cross-Layer Auto-Updater & Update Popups for All Users (`mdm.exe` + Browser Extension)**:
  - Added automatic **GitHub Web fallback** (`https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest` + release page + `SHA256SUMS.txt` verification) in `ShihabAutoUpdater` whenever `api.github.com` hits HTTP `403` rate-limits or `429` throttling.
  - Enabled startup + 6-hour periodic background update checks in `--headless` daemon mode (`MehediProgramEntry`), plus automatic retry on `OnNetworkRestored` when startup occurred before network readiness.
  - Added `POST /shihab/open-updater` loopback bridge endpoint (`BridgeHttpServer`) so clicking **Update** inside the browser extension popup or page toast immediately raises `mdm.exe` and opens `ShihabAutoUpdateDialog` on top (`Activated` & centered).
  - Upgraded the MV3 browser extension (`shihab_background.js`, `mehedi_popup.js`, `mehedi_content.js`) with rate-limit-free GitHub Web release polling (`chrome.alarms`), a `NEW` toolbar badge indicator, an always-available `#shihabUpdateBanner` (even when `mdm.exe` is offline), and a compact dismissible dark-glass update notification toast on active tabs.
- **Zero-Duplicate Browser Native Save-As Suppression (Brave / Chrome / Edge / Opera / Firefox)**:
  - Multi-stage download capture across `chrome.downloads.onCreated`, `onDeterminingFilename` (cancelling & erasing BEFORE `suggest()`), and `onChanged`, completely eliminating simultaneous native browser Save-As popups and MDM Download File Info popups.
  - Added `webRequestBlocking` declaration to `extension/manifest.firefox.json` for reliable Firefox/Gecko header interception.
- **Dedicated Background Minimize Button (`mdm.exe`)**:
  - Added a top-right **Background Minimize** button next to standard Minimize on custom DWM chrome windows (`ShihabChromeTitleBar`), a **Minimize to Background** control on Download Progress dialogs (`ShihabProgressDialogs`), plus View menu / `Ctrl+Shift+B` shortcut to keep downloads and browser capture running quietly in System Tray.
- **New Glowing 3D Blue-Magenta Brand Identity**:
  - Updated `assets/mdm.ico` (`16×16`–`256×256` 32-bit frames), `assets/mdm.png`, desktop forms & tray icon, Setup & Uninstaller executables, `extension/images/shihab_logo{16,24,32,48,128}.png`, `shihab_captured.html` favicon, and inline `SHIHAB_MHS_ICON_DATA_URI` across injected page UI.
- **Modular Clean Architecture Refactor & Hardening**:
  - Split monolithic C# sources into cohesive domain modules (`Bridge/`, `Core/`, `Engine/`, `Models/`, `Muxer/`, `Network/`, `Process/`, `Qr/`, `Security/`, `Shared/`, `Storage/`, `Subsystems/`, `UI/`, `Updater/`) compiled cleanly under `.NET Framework 4.8` (`/langversion:5`, `/highentropyva+`) with centralized `ShihabProcessAndPathSafety` URL/SSRF/path-traversal guards, `DPAPI` secret protection, Windows Job Object child isolation, and smoother double-buffered WinForms painting.
- **Full Release History & Documentation**:
  - Added `CHANGELOG.md`, synchronized GitHub Releases (`v1.0.6` down to `v1.0.0`), and updated `README.md` with modular architecture layout and reverse-chronological release history.

### Bug Fixes
- Fixed simultaneous Brave/Chrome/Edge native Save-As file chooser popup race during intercepted downloads (`onDeterminingFilename` cancellation & erase before `suggest()`).
- Fixed silent desktop update check failures when unauthenticated GitHub REST API calls returned `403 Forbidden` rate-limit errors.
- Fixed browser extension popup (`mehedi_popup.js`) hiding `#shihabUpdateBanner` on early return whenever `mdm.exe` was offline or not yet running.
- Fixed `--headless` mode leaving `updateAvailable`/`latestVersion` unpopulated in `/shihab/ping` replies.
- Tightened origin checks for update release links opened from extension (`https://github.com/...`), redirect target validation during update downloads, and archive extraction traversal safety.

---

## [v1.0.5] — 2026-11-12

### Highlights & New Features
- **Classic Top Menu Bar & Full-Width 11-Button Gradient Vector Ribbon**:
  - Added top menu bar (`Tasks`, `File`, `Downloads`, `View`, `Help`, `Registration`) paired with a responsive GDI+ 3-stop gradient toolbar (`Add URL`, `Resume`, `Stop`, `Stop All`, `Delete`, `Delete Completed`, `Options`, `Scheduler`, `Start Queue ▾`, `Stop Queue ▾`, `Tell a Friend`).
- **Scheduler, Queue & Utility Dialog Upgrades**:
  - Upgraded Queue Scheduler (`Sun..Sat` day-of-week schedules, periodic sync timer, queue ordering), added **Tell a Friend** QR sharing dialog, and added **Registration** status dialog.
- **UI & Build Polish**:
  - Updated toolbar & dialog layout responsiveness, dark-mode theming fidelity, and single-command CI release metadata.

### Bug Fixes
- Fixed toolbar button clipping and layout spacing between compact (`955px`) and wide (`1320px+`) main window widths.
- Fixed Queue Scheduler persistence edge cases and periodic queue sync synchronization issues.
- Fixed dialog icon/theme synchronization across secondary dialogs and Setup finish hints.

---

## [v1.0.4] — 2026-11-12

### Highlights & New Features
- **GitHub Releases Auto-Updater**:
  - Introduced `ShihabAutoUpdater` and `ShihabAutoUpdateDialog` with automatic startup/6h checks, System Tray balloon notifications, extension update banner, fail-closed `SHA256SUMS.txt` verification, and one-click silent update + restart for Setup and Portable editions.
- **1–128 Sparse Dynamic Segment Engine**:
  - Pre-allocated NTFS sparse `.mhs.part` zero-copy storage, `4096`-byte page-aligned halving, kept probe stream reuse, TTFB stall preemption, slow-connection shedding, RFC 9110 `ETag` + `64`-byte resume overlap validation, shared token-bucket speed limiter, multi-segment FTP/FTPS, and multi-algorithm checksum verification (`CRC32`, `MD5`, `SHA-1`, `SHA-256`, `SHA-512`).
- **BitTorrent P2P, Managed Media Helpers & Debrid Cloud**:
  - Added built-in BitTorrent & magnet engine (`BEP-3`, `BEP-9/10`, `BEP-15` UDP trackers, `BEP-19` WebSeeds, `.torrent` creator, IP blocklists), managed `yt-dlp`/`ffmpeg`/`gallery-dl` runner inside Windows Job Objects, Real-Debrid/AllDebrid/Premiumize + Google Drive/Docs unlockers, hardened archive auto-extractor, and background RSS auto-downloader.
- **Privacy, Network Security & Remote Control**:
  - Added `ShihabLocalNetworkRelay` (`SOCKS5`, WinHTTP PAC, DoH + plain DNS, strict VPN/adapter kill-switch), Windows `DPAPI` secret vault (`ShihabSecretsVault`), ISO/IEC 18004 QR code encoder, LAN Remote Web UI (`:8463`), token-authenticated local bridge (`X-MHS-Bridge-Token`), 14-browser Native Messaging (Chromium + Firefox MV3), EME DRM badge, 5 themes + custom `.toml`, `100%–200%` UI scaling, 28-language localization, out-of-process crash recovery watchdog, full CLI, and 15-tool MCP stdio server.

### Bug Fixes
- Eliminated resume corruption via RFC 9110 `ETag` + `64`-byte boundary overlap verification before appending resumed segments.
- Fixed slow/stalled worker tail latency via TTFB preemption and dynamic connection shedding across high segment counts (`1–128`).
- Hardened unauthenticated local RPC endpoints by requiring per-session cryptographic `X-MHS-Bridge-Token` authentication and hardened archive extraction paths.

---

## [v1.0.3] — 2026-11-02

### Highlights & New Features
- **Dark Transfers Dashboard UI**:
  - Redesigned main window with the `TRANSFERS` filter sidebar, live `Local Storage` & speed-limit card, rounded pill action bar + instant `Filter transfers...` search, 8-column progress grid, and 4-pill live socket/speed footer.
- **Outside-Corner `Download Video` Pill & `MHS STREAM SNIFFER` Dropdown**:
  - Refined translucent pill outside the top-right corner of `<video>` with quality selector rows (`MAX`, `1080p`, `720p`, `480p`, `AUDIO`, and sniffed streams).
- **Single-Setup + Portable Distribution & Refreshed Branding**:
  - Streamlined releases to ship one official Setup `.exe` (bundling `<InstallDir>\extension`), one standalone Portable `.exe`, unpacked Extension `.zip`, and `SHA256SUMS.txt`, plus updated circular developer portrait About dialog and Dodger Blue popup accents.

### Bug Fixes
- Eliminated duplicate setup executable naming in GitHub Release asset staging (`build.yml`).
- Improved video container sniffing and accurate resolution/bitrate badge classification in dropdown rows.
- Fixed dark scrollbar and high-DPI scaling alignment glitches in main transfers table and About dialog.

---

## [v1.0.2] — 2026-10-31

### Highlights & New Features
- **Zero Unsolicited Startup & Background Download Popups**:
  - Added `chrome.storage.session` browser-startup & user-gesture download guard (`event.isTrusted === true` + per-tab / child-popup gesture propagation + historical download ID seeding) so launching Brave, Chrome, or Edge never emits unwanted popups without explicit user clicks.
- **Sequential Capture Modals & Duplicate Suppression**:
  - Serialized Download File Info dialogs into an ordered FIFO queue inside `mdm.exe`, suppressed duplicate capture bursts within `4s`, and seeded startup clipboard monitor state.

### Bug Fixes
- Fixed unsolicited `Download File Info` popups firing on Brave/Chrome/Edge startup due to browser session restore or existing `chrome.downloads` history items.
- Fixed overlapping capture dialogs stacking simultaneously when multiple redirects/links triggered within milliseconds.
- Fixed spurious clipboard capture popups immediately after launching `mdm.exe` when a URL was already present on the clipboard.

---

## [v1.0.1] — 2026-10-31

### Highlights & New Features
- **Outside Top-Right Corner Video Download Bar**:
  - Anchored floating video bar outside top-right edge of `<video>` elements (`5px` above top edge, or `5px` outside right edge on full-height Shorts/Reels/TikTok players) with `62%` translucent glass resting finish transitioning to `96%` on hover.
- **DOM-Coordinated Singleton Video Widget**:
  - Cross-instance DOM coordination (`shihab-mehedi-idm-supersede` custom event + owner liveness verification + background ping check) guarantees strictly one download bar per page across extension reloads and SPA navigation.
- **Setup Extension Verifier & Automated CI Release Pipeline**:
  - Setup Wizard verifies unpacked `<InstallDir>\extension` integrity during installation and exposes Finish **Copy Path** + **Open Folder** buttons; added CI extension syntax check and silent Setup smoke testing.

### Bug Fixes
- Fixed duplicate overlapping floating download icons appearing after extension updates/reloads or dynamic React/YouTube navigation.
- Prevented the floating bar from obscuring player controls on full-height vertical videos (YouTube Shorts, Instagram Reels, TikTok).
- Fixed stale unpacked extension scripts persisting in `<InstallDir>\extension` when upgrading over an older installation.

---

## [v1.0.0] — 2026-10-30

### Highlights & New Features
- **Initial Open-Source Release (`mdm.exe` + MV3 Extension + Windows x64 Setup Wizard)**:
  - **Obsidian-Violet Dark Theme**: Pitch-dark DWM window frames, native dark scrollbars, live search, `40px` borderless rows with inline progress meters, and full developer branding.
  - **High-Speed YouTube HD/4K & Companion Audio Acceleration**: Direct InnerTube stream resolution (`144p`–`2160p 4K` + `M4A`/`Opus` audio) with burst-sliced HTTP `206` range workers over warm `KeepAlive` TLS sockets.
  - **Zero-Dependency Lossless Media Muxer**: Built-in ISO-BMFF & Matroska muxer (`MP4/fMP4 + M4A -> .mp4`, `MP4 + Opus -> .mp4`, `WebM + WebM -> .webm`, `WebM + M4A -> .mkv`) respecting DRM boundaries.
  - **Download Management Suite**: Dynamic `1–32` in-flight segment splitting, Pause/Resume, Speed Limiter, Queues, Scheduler, Site Grabber, Batch Download, `.ef2`/`.txt` Import/Export, 9-Tab Options, System Tray, Browser Fetch Relay (`403` recovery), and Native Messaging host (`com.shihab.mehedi.idm`).

### Bug Fixes
- Resolved YouTube HTTP `403` throttling and playback restrictions on companion audio streams via InnerTube client selection and parallel burst slicing.
- Fixed cross-video metadata leakage on multi-video feeds (Facebook/Instagram/X/TikTok) with strict DOM video UID isolation and one-click Reloader (`↻`).
