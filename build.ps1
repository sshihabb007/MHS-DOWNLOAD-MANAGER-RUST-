param(
    [string]$OutDir = '',
    [string]$SignCertPfx = '',
    [string]$SignCertPassword = '',
    [string]$SignCertThumbprint = '',
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [string]$SignToolPath = ''
)
$ErrorActionPreference = 'Stop'
$shihabProjectRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$cargoTomlRaw = Get-Content -LiteralPath (Join-Path $shihabProjectRoot 'Cargo.toml') -Raw
$verMatch = [regex]::Match($cargoTomlRaw, '(?ms)\[workspace\.package\][^\[]*?^\s*version\s*=\s*"([^"]+)"')
if (-not $verMatch.Success) {
    throw "Failed to parse [workspace.package] version from Cargo.toml"
}
$shihabAppVersion = $verMatch.Groups[1].Value.Trim()
if ($shihabAppVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$') {
    throw "Invalid SemVer version in Cargo.toml: $shihabAppVersion"
}
$mehediBinDir = if ([string]::IsNullOrWhiteSpace($OutDir)) { Join-Path $shihabProjectRoot 'bin' } else { $OutDir }
$shihabObjDir = Join-Path $shihabProjectRoot 'obj'
$shihabAssetsDir = Join-Path $shihabProjectRoot 'assets'
$mehediIconIco = Join-Path $shihabAssetsDir 'mdm.ico'
$shihabIconPng = Join-Path $shihabAssetsDir 'mdm.png'
$shihabAuthorJpg = Join-Path $shihabAssetsDir 'author_shihab.jpg'

New-Item -ItemType Directory -Force -Path $mehediBinDir, $shihabObjDir | Out-Null

if (-not (Test-Path -LiteralPath $mehediIconIco) -or -not (Test-Path -LiteralPath $shihabIconPng) -or -not (Test-Path -LiteralPath $shihabAuthorJpg)) {
    throw "Required official icon or author portrait assets missing in $shihabAssetsDir"
}

$cargoBinDir = Join-Path $env:USERPROFILE '.cargo\bin'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and (Test-Path -LiteralPath $cargoBinDir)) {
    $env:PATH = "$cargoBinDir;$env:PATH"
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo was not found on PATH or in $cargoBinDir"
}

# Win32 PE hygiene helpers: embed native RT_RCDATA into .rsrc (keeping executable .text clean)
# and stamp a valid PE CheckSum via imagehlp.dll!CheckSumMappedFile before optional Authenticode signing.
if (-not ('ShihabBuildPeTools' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;

public static class ShihabBuildPeTools
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr BeginUpdateResourceW(string pFileName, bool bDeleteExistingResources);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool UpdateResourceW(IntPtr hUpdate, IntPtr lpType, string lpName, ushort wLanguage, byte[] lpData, uint cbData);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool EndUpdateResourceW(IntPtr hUpdate, bool fDiscard);

    [DllImport("imagehlp.dll", SetLastError = true)]
    private static extern IntPtr CheckSumMappedFile(byte[] baseAddress, uint fileLength, out uint headerSum, out uint checkSum);

    public static void EmbedRcDataResource(string exePath, string resourceName, byte[] payloadBytes)
    {
        IntPtr hUpdate = BeginUpdateResourceW(exePath, false);
        if (hUpdate == IntPtr.Zero)
        {
            throw new InvalidOperationException("BeginUpdateResourceW failed with Win32 error " + Marshal.GetLastWin32Error());
        }
        bool ok = false;
        try
        {
            IntPtr rtRcData = new IntPtr(10);
            if (!UpdateResourceW(hUpdate, rtRcData, resourceName, 1033, payloadBytes, (uint)payloadBytes.Length))
            {
                throw new InvalidOperationException("UpdateResourceW failed with Win32 error " + Marshal.GetLastWin32Error());
            }
            ok = EndUpdateResourceW(hUpdate, false);
            if (!ok)
            {
                throw new InvalidOperationException("EndUpdateResourceW failed with Win32 error " + Marshal.GetLastWin32Error());
            }
        }
        finally
        {
            if (!ok)
            {
                try { EndUpdateResourceW(hUpdate, true); } catch { }
            }
        }
    }

    public static uint StampPeCheckSum(string exePath)
    {
        byte[] bytes = File.ReadAllBytes(exePath);
        if (bytes.Length < 0x100)
        {
            throw new InvalidOperationException("PE binary too small to checksum: " + exePath);
        }
        int peOff = BitConverter.ToInt32(bytes, 0x3C);
        if (peOff <= 0 || peOff + 24 + 68 > bytes.Length)
        {
            throw new InvalidOperationException("Invalid PE header offset in " + exePath);
        }
        uint headerSum;
        uint checkSum;
        IntPtr ntHdr = CheckSumMappedFile(bytes, (uint)bytes.Length, out headerSum, out checkSum);
        if (ntHdr == IntPtr.Zero || checkSum == 0u)
        {
            throw new InvalidOperationException("CheckSumMappedFile failed for " + exePath);
        }
        byte[] csBytes = BitConverter.GetBytes(checkSum);
        Buffer.BlockCopy(csBytes, 0, bytes, peOff + 24 + 64, 4);
        File.WriteAllBytes(exePath, bytes);
        return checkSum;
    }
}
'@
}

function Resolve-ShihabSignTool {
    param([string]$ExplicitPath)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath) -and (Test-Path -LiteralPath $ExplicitPath)) {
        return $ExplicitPath
    }
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kitsRoot = 'C:\Program Files (x86)\Windows Kits\10\bin'
    if (Test-Path -LiteralPath $kitsRoot) {
        $found = Get-ChildItem -Path $kitsRoot -Recurse -Filter 'signtool.exe' -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -like '*\x64\signtool.exe' } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($found) { return $found.FullName }
    }
    return ''
}

function Invoke-ShihabOptionalSign {
    param(
        [string]$FilePath,
        [string]$Description
    )
    $pfxPath = if (-not [string]::IsNullOrWhiteSpace($SignCertPfx)) { $SignCertPfx } else { $env:MHS_SIGN_PFX_PATH }
    $pfxPass = if (-not [string]::IsNullOrWhiteSpace($SignCertPassword)) { $SignCertPassword } else { $env:MHS_SIGN_PFX_PASSWORD }
    $thumb   = if (-not [string]::IsNullOrWhiteSpace($SignCertThumbprint)) { $SignCertThumbprint } else { $env:MHS_SIGN_THUMBPRINT }
    if ([string]::IsNullOrWhiteSpace($pfxPath) -and [string]::IsNullOrWhiteSpace($thumb)) {
        return
    }
    $st = Resolve-ShihabSignTool -ExplicitPath $SignToolPath
    if ([string]::IsNullOrWhiteSpace($st)) {
        throw "Authenticode signing was requested, but signtool.exe was not found."
    }
    $signArgs = @('sign', '/fd', 'SHA256', '/tr', $TimestampUrl, '/td', 'SHA256', '/d', $Description, '/du', 'https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-')
    if (-not [string]::IsNullOrWhiteSpace($pfxPath)) {
        $signArgs += @('/f', $pfxPath)
        if (-not [string]::IsNullOrWhiteSpace($pfxPass)) {
            $signArgs += @('/p', $pfxPass)
        }
    } else {
        $signArgs += @('/sha1', $thumb)
    }
    $signArgs += $FilePath
    & $st @signArgs
    if ($LASTEXITCODE -ne 0) {
        throw "signtool sign failed for $FilePath with exit code $LASTEXITCODE"
    }
    & $st verify /pa /v $FilePath | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "signtool verify failed for $FilePath with exit code $LASTEXITCODE"
    }
    Write-Output "SIGNED & VERIFIED: $FilePath"
}

$mehediOutExe = Join-Path $mehediBinDir 'mdm.exe'
$mehediUninstallBinExe = Join-Path $mehediBinDir 'Uninstall.exe'
$mehediUninstallObjExe = Join-Path $shihabObjDir 'Uninstall.exe'

$prevEncodedRustflags = [Environment]::GetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', 'Process')
Push-Location -LiteralPath $shihabProjectRoot
try {
    $cargoHomePath = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $flagSep = [char]0x1F
    # Preserve ALL .cargo/config.toml flags alongside --remap-path-prefix so zero dev machine paths leak (SEC-11).
    # rustc evaluates --remap-path-prefix in reverse order (last match wins), so broadest goes FIRST and most specific LAST.
    $encodedFlags = @(
        '-C', 'target-feature=+crt-static',
        '-C', 'link-arg=/DYNAMICBASE',
        '-C', 'link-arg=/NXCOMPAT',
        '-C', 'link-arg=/HIGHENTROPYVA',
        '-C', 'link-arg=/CETCOMPAT',
        '-C', 'link-arg=/ignore:4099',
        '--remap-path-prefix', 'C:\Users=users',
        '--remap-path-prefix', 'c:\users=users',
        '--remap-path-prefix', "$($env:USERPROFILE)=user",
        '--remap-path-prefix', "$cargoHomePath=cargo",
        '--remap-path-prefix', "$shihabProjectRoot=mhs"
    ) -join $flagSep
    $env:CARGO_ENCODED_RUSTFLAGS = $encodedFlags

    # 1. Build Rust x64 mdm.exe (release)
    & cargo build --release --locked --bin mdm
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release --locked --bin mdm failed with exit code $LASTEXITCODE"
    }

    # 2. Build Rust payload-free x64 Uninstall.exe (release-small)
    & cargo build --profile release-small --locked --bin Uninstall
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --profile release-small --locked --bin Uninstall failed with exit code $LASTEXITCODE"
    }

    # 3. Build Rust x64 Setup.exe (release-small)
    & cargo build --profile release-small --locked --bin Setup
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --profile release-small --locked --bin Setup failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
    if ($null -eq $prevEncodedRustflags) {
        Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedRustflags
    }
}

$builtMdmExe = Join-Path $shihabProjectRoot 'target\release\mdm.exe'
$builtUninstallExe = Join-Path $shihabProjectRoot 'target\release-small\Uninstall.exe'
$builtSetupExe = Join-Path $shihabProjectRoot 'target\release-small\Setup.exe'
foreach ($reqBuilt in @($builtMdmExe, $builtUninstallExe, $builtSetupExe)) {
    if (-not (Test-Path -LiteralPath $reqBuilt)) {
        throw "Expected built binary missing: $reqBuilt"
    }
}

Copy-Item -LiteralPath $builtMdmExe -Destination $mehediOutExe -Force
$mdmChecksum = [ShihabBuildPeTools]::StampPeCheckSum($mehediOutExe)
Invoke-ShihabOptionalSign -FilePath $mehediOutExe -Description "MHS Download Manager $shihabAppVersion"
$shihabHash = (Get-FileHash -LiteralPath $mehediOutExe -Algorithm SHA256).Hash.ToLowerInvariant()
$mehediSize = (Get-Item -LiteralPath $mehediOutExe).Length
Write-Output ("BUILD SUCCESS [APP]: {0} ({1} bytes, CheckSum=0x{2:X8}, SHA256={3})" -f $mehediOutExe, $mehediSize, $mdmChecksum, $shihabHash)

Copy-Item -LiteralPath $builtUninstallExe -Destination $mehediUninstallBinExe -Force
$uninstChecksum = [ShihabBuildPeTools]::StampPeCheckSum($mehediUninstallBinExe)
Invoke-ShihabOptionalSign -FilePath $mehediUninstallBinExe -Description "MHS Download Manager $shihabAppVersion Uninstaller"
Copy-Item -LiteralPath $mehediUninstallBinExe -Destination $mehediUninstallObjExe -Force
$uninstHash = (Get-FileHash -LiteralPath $mehediUninstallBinExe -Algorithm SHA256).Hash.ToLowerInvariant()
$uninstSize = (Get-Item -LiteralPath $mehediUninstallBinExe).Length
Write-Output ("BUILD SUCCESS [UNINSTALLER]: {0} ({1} bytes, CheckSum=0x{2:X8}, SHA256={3})" -f $mehediUninstallBinExe, $uninstSize, $uninstChecksum, $uninstHash)

# 4. Stage & Package Installer Payload (checksummed/signed mdm.exe + Uninstall.exe + extension/ + README.md + LICENSE)
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$mehediPayloadStage = Join-Path $shihabObjDir 'installer_stage'
$shihabPayloadZip = Join-Path $shihabObjDir 'shihab_installer_payload.zip'
if (Test-Path -LiteralPath $mehediPayloadStage) {
    Remove-Item -LiteralPath $mehediPayloadStage -Recurse -Force
}
if (Test-Path -LiteralPath $shihabPayloadZip) {
    Remove-Item -LiteralPath $shihabPayloadZip -Force
}

New-Item -ItemType Directory -Force -Path $mehediPayloadStage | Out-Null
Copy-Item -LiteralPath $mehediOutExe -Destination (Join-Path $mehediPayloadStage 'mdm.exe') -Force
Copy-Item -LiteralPath $mehediUninstallObjExe -Destination (Join-Path $mehediPayloadStage 'Uninstall.exe') -Force
Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'extension') -Destination (Join-Path $mehediPayloadStage 'extension') -Recurse -Force
if (Test-Path -LiteralPath (Join-Path $shihabProjectRoot 'README.md')) {
    Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'README.md') -Destination (Join-Path $mehediPayloadStage 'README.md') -Force
}
if (Test-Path -LiteralPath (Join-Path $shihabProjectRoot 'LICENSE')) {
    Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'LICENSE') -Destination (Join-Path $mehediPayloadStage 'LICENSE') -Force
}

[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $mehediPayloadStage,
    $shihabPayloadZip,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false)
Remove-Item -LiteralPath $mehediPayloadStage -Recurse -Force -ErrorAction SilentlyContinue

# Verify embedded payload zip includes mdm.exe, Uninstall.exe, and complete unpacked extension/ folder (18 entries)
$mehediPayloadInspect = [System.IO.Compression.ZipFile]::OpenRead($shihabPayloadZip)
try {
    $shihabZipNames = @($mehediPayloadInspect.Entries | ForEach-Object { $_.FullName -replace '\\', '/' })
    foreach ($mehediExpected in @(
        'mdm.exe',
        'Uninstall.exe',
        'extension/manifest.json',
        'extension/manifest.firefox.json',
        'extension/mehedi_content.js',
        'extension/mehedi_page_hook.js',
        'extension/shihab_background.js',
        'extension/shihab_popup.html',
        'extension/shihab_popup.css',
        'extension/mehedi_popup.js',
        'extension/shihab_captured.html',
        'extension/mehedi_captured.js',
        'extension/images/shihab_logo16.png',
        'extension/images/shihab_logo24.png',
        'extension/images/shihab_logo32.png',
        'extension/images/shihab_logo48.png',
        'extension/images/shihab_logo128.png',
        'extension/images/author_shihab.jpg'
    )) {
        if ($shihabZipNames -notcontains $mehediExpected) {
            throw "Installer payload zip missing required entry: $mehediExpected"
        }
    }
} finally {
    $mehediPayloadInspect.Dispose()
}

# 5. Build Portable ZIP (MHS-Download-Manager-Portable-2.0.0-x64.zip: mdm.exe + extension/ + README.md + LICENSE)
Get-ChildItem -Path $mehediBinDir -Filter 'MHS-Download-Manager-Portable-*-x64.zip' -ErrorAction SilentlyContinue | Remove-Item -Force
$mehediPortableStage = Join-Path $shihabObjDir 'portable_stage'
$mehediPortableZip = Join-Path $mehediBinDir "MHS-Download-Manager-Portable-$shihabAppVersion-x64.zip"
if (Test-Path -LiteralPath $mehediPortableStage) {
    Remove-Item -LiteralPath $mehediPortableStage -Recurse -Force
}
if (Test-Path -LiteralPath $mehediPortableZip) {
    Remove-Item -LiteralPath $mehediPortableZip -Force
}
New-Item -ItemType Directory -Force -Path $mehediPortableStage | Out-Null
Copy-Item -LiteralPath $mehediOutExe -Destination (Join-Path $mehediPortableStage 'mdm.exe') -Force
Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'extension') -Destination (Join-Path $mehediPortableStage 'extension') -Recurse -Force
if (Test-Path -LiteralPath (Join-Path $shihabProjectRoot 'README.md')) {
    Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'README.md') -Destination (Join-Path $mehediPortableStage 'README.md') -Force
}
if (Test-Path -LiteralPath (Join-Path $shihabProjectRoot 'LICENSE')) {
    Copy-Item -LiteralPath (Join-Path $shihabProjectRoot 'LICENSE') -Destination (Join-Path $mehediPortableStage 'LICENSE') -Force
}
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $mehediPortableStage,
    $mehediPortableZip,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false)
Remove-Item -LiteralPath $mehediPortableStage -Recurse -Force -ErrorAction SilentlyContinue
$portableZipHash = (Get-FileHash -LiteralPath $mehediPortableZip -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Output "BUILD SUCCESS [PORTABLE ZIP]: $mehediPortableZip ($((Get-Item -LiteralPath $mehediPortableZip).Length) bytes, SHA256=$portableZipHash)"

# 6. Package x64 Setup Wizard (MHS-Download-Manager-Setup-2.0.0-x64.exe)
# Executable .text contains strictly compiled native Rust code; payload ZIP lives in .rsrc RT_RCDATA ("MHS_INSTALL_PAYLOAD").
Get-ChildItem -Path $mehediBinDir -Filter 'MHS-Download-Manager-Setup-*-x64.exe' -ErrorAction SilentlyContinue | Remove-Item -Force
$mehediSetupOutExe = Join-Path $mehediBinDir "MHS-Download-Manager-Setup-$shihabAppVersion-x64.exe"
Copy-Item -LiteralPath $builtSetupExe -Destination $mehediSetupOutExe -Force

$payloadBytes = [System.IO.File]::ReadAllBytes($shihabPayloadZip)
[ShihabBuildPeTools]::EmbedRcDataResource($mehediSetupOutExe, 'MHS_INSTALL_PAYLOAD', $payloadBytes)
$setupChecksum = [ShihabBuildPeTools]::StampPeCheckSum($mehediSetupOutExe)
Invoke-ShihabOptionalSign -FilePath $mehediSetupOutExe -Description "MHS Download Manager $shihabAppVersion Setup"

$mehediSetupHash = (Get-FileHash -LiteralPath $mehediSetupOutExe -Algorithm SHA256).Hash.ToLowerInvariant()
$shihabSetupSize = (Get-Item -LiteralPath $mehediSetupOutExe).Length
Write-Output ("BUILD SUCCESS [SETUP]: {0} ({1} bytes, CheckSum=0x{2:X8}, SHA256={3})" -f $mehediSetupOutExe, $shihabSetupSize, $setupChecksum, $mehediSetupHash)

# 7. Write bin\SHA256SUMS.txt (UTF-8 without BOM)
$shaSumsPath = Join-Path $mehediBinDir 'SHA256SUMS.txt'
$shaLines = @(
    "$mehediSetupHash  MHS-Download-Manager-Setup-$shihabAppVersion-x64.exe",
    "$portableZipHash  MHS-Download-Manager-Portable-$shihabAppVersion-x64.zip",
    "$shihabHash  mdm.exe",
    "$uninstHash  Uninstall.exe"
)
[System.IO.File]::WriteAllText($shaSumsPath, ($shaLines -join "`n") + "`n", (New-Object System.Text.UTF8Encoding($false)))
Write-Output "BUILD SUCCESS [SHA256SUMS]: $shaSumsPath"
