param(
    [string]$OutDir = '',
    [string]$SignCertPfx = '',
    [string]$SignCertPassword = '',
    [string]$SignCertThumbprint = '',
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [string]$SignToolPath = ''
)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$cargoBinDir = Join-Path $env:USERPROFILE '.cargo\bin'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and (Test-Path -LiteralPath $cargoBinDir)) {
    $env:PATH = "$cargoBinDir;$env:PATH"
}

$xtaskArgs = @('run', '--release', '--locked', '--bin', 'mhs-xtask', '--', 'build')
if (-not [string]::IsNullOrWhiteSpace($OutDir)) { $xtaskArgs += @('--out-dir', $OutDir) }
if (-not [string]::IsNullOrWhiteSpace($SignCertPfx)) { $xtaskArgs += @('--sign-cert-pfx', $SignCertPfx) }
if (-not [string]::IsNullOrWhiteSpace($SignCertPassword)) { $xtaskArgs += @('--sign-cert-password', $SignCertPassword) }
if (-not [string]::IsNullOrWhiteSpace($SignCertThumbprint)) { $xtaskArgs += @('--sign-cert-thumbprint', $SignCertThumbprint) }
if (-not [string]::IsNullOrWhiteSpace($TimestampUrl)) { $xtaskArgs += @('--timestamp-url', $TimestampUrl) }
if (-not [string]::IsNullOrWhiteSpace($SignToolPath)) { $xtaskArgs += @('--sign-tool', $SignToolPath) }

Push-Location -LiteralPath $repoRoot
try {
    & cargo @xtaskArgs
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
} finally {
    Pop-Location
}
