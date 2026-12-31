# Code Signing, SmartScreen & Antivirus Trust Guide

## Why New-Device Downloads Show "Harmful / Malicious File" Warnings

When a Windows executable (`.exe`) is downloaded from GitHub Releases onto a brand-new Windows device, browsers attach a Mark of the Web (`Zone.Identifier`) and run **three independent trust checks**:

1. **Microsoft Defender Static ML & Behavioral Heuristics** — inspects PE structure, executable section entropy, embedded resources, API imports, and install/uninstall behavior.
2. **Windows Defender SmartScreen** — checks publisher Authenticode identity and historical download prevalence for that SHA-256 / publisher certificate.
3. **Google Chrome / Edge Safe Browsing** — checks Authenticode publisher reputation and download prevalence on `github.com` / `release-assets.githubusercontent.com`.

### What Is Already Fixed in the Installer & Build Pipeline

- **Clean executable `.text` section:** The installation payload is stored in the non-executable Win32 `.rsrc` resource section (`RT_RCDATA`), keeping native Rust x64 `.text` Shannon entropy strictly below `6.5` bits/byte across `mdm.exe`, `Uninstall.exe`, and `Setup.exe`.
- **Dedicated payload-free `Uninstall.exe`:** Setup never self-copies its installer executable onto disk.
- **Standard `asInvoker` + UAC worker elevation:** Uses `asInvoker` manifests with targeted UAC elevation and zero token manipulation (`OpenProcessToken` / `DuplicateTokenEx` / `CreateProcessWithTokenW`) or late-bound shell reflection.
- **100% Pure-Rust Native Win32 APIs:** Self-deletion uses `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT)`, shortcuts use typed Rust COM `IShellLinkW` + `IPersistFile`, process inspection uses `QueryFullProcessImageNameW` (`PROCESS_QUERY_LIMITED_INFORMATION`), and build/audit tooling (`bins/mhs-xtask`) is written in pure Rust with zero `.NET`/C# dependencies.
- **Modern PE headers & provenance:** Static CRT (`+crt-static`), `/DYNAMICBASE`, `/NXCOMPAT`, `/HIGHENTROPYVA`, `/CETCOMPAT` (`DllCharacteristics = 0x8160`), valid PE `CheckSum` computed & stamped in pure Rust by `mhs-xtask`, remapped source paths, and GitHub SLSA Build Provenance Attestations (`actions/attest-build-provenance`).

---

## Final Mandatory Step for Zero Warnings on Brand-New Devices: Authenticode Code Signing

Even a 100% clean PE executable will still trigger Chrome Safe Browsing *"Uncommon download"* or Windows SmartScreen *"Unknown publisher"* on a brand-new machine **until it is signed with a publicly trusted Authenticode certificate**.

### Option 1 (Recommended & Free for Public MIT Open Source): SignPath Foundation
[SignPath Foundation](https://signpath.org/) provides **free** HSM-backed Authenticode code signing for open-source projects under OSI-approved licenses (including MIT) hosted publicly on GitHub, available worldwide.

1. Apply at https://signpath.org/ for `sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-`.
2. Once approved, connect the GitHub Actions integration (`signpath/github-action-submit-signing-request`) so CI signs `mdm.exe` and `Uninstall.exe` first, packages Setup, and signs `MHS-Download-Manager-Setup-*-x64.exe` and `MHS-Download-Manager-Portable-*-x64.exe`.

### Option 2: Microsoft Azure Artifact Signing (Trusted Signing)
If you hold an eligible individual/organization identity in a supported region, [Azure Artifact Signing](https://learn.microsoft.com/en-us/azure/artifact-signing/) issues short-lived certificates directly recognized by Windows Defender SmartScreen.

### Option 3: Bring-Your-Own Authenticode Certificate in GitHub Actions (Already Wired!)
`.github/workflows/build.yml` and `build.ps1` already support automated Authenticode signing with RFC 3161 SHA-256 timestamping out of the box:

1. Add these GitHub Repository Secrets (**Settings → Secrets and variables → Actions**):
   - `MHS_CODESIGN_PFX_BASE64`: Base64-encoded `.pfx` code-signing certificate (`[Convert]::ToBase64String([IO.File]::ReadAllBytes("cert.pfx"))`).
   - `MHS_CODESIGN_PFX_PASSWORD`: Certificate export password.
2. Optional Repository Variable:
   - `MHS_CODESIGN_TIMESTAMP_URL` (defaults to `http://timestamp.digicert.com`).
3. Or sign locally with `build.ps1`:
   ```powershell
   .\build.ps1 -SignCertPfx "C:\path\to\cert.pfx" -SignCertPassword "..."
   ```
   `build.ps1` automatically signs inner `mdm.exe` and `Uninstall.exe` **before** packaging, then signs `MHS-Download-Manager-Setup-*-x64.exe`, and verifies every signature with `signtool verify /pa /v`.

---

## Clearing Any Residual False Positives After a Release

After publishing a tagged GitHub Release:

1. **Microsoft Security Intelligence (Defender / SmartScreen):** Submit the exact released `MHS-Download-Manager-Setup-*-x64.exe` and `MHS-Download-Manager-Portable-*-x64.exe` as **Software Developer** at https://www.microsoft.com/en-us/wdsi/filesubmission (select *Incorrectly detected as malware/PUA*).
2. **SmartScreen URL Feedback:** Report any flagged release download URL at https://feedback.smartscreen.microsoft.com/feedback.aspx.
3. **Google Safe Browsing False-Positive Report:** If Chrome flags the GitHub Release URL, submit at https://safebrowsing.google.com/safebrowsing/report_badware/.
4. **Avoid Recreating Published Releases:** Keep `force_recreate_release: false` so every release keeps a stable SHA-256 and builds cumulative SmartScreen / Safe Browsing reputation.
