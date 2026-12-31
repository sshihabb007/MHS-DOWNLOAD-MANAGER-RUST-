param(
    [string]$BinDir = '',
    [string]$Version = ''
)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$cargoBinDir = Join-Path $env:USERPROFILE '.cargo\bin'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and (Test-Path -LiteralPath $cargoBinDir)) {
    $env:PATH = "$cargoBinDir;$env:PATH"
}

$xtaskArgs = @('run', '--release', '--locked', '--bin', 'mhs-xtask', '--', 'audit')
if (-not [string]::IsNullOrWhiteSpace($BinDir)) { $xtaskArgs += @('--bin-dir', $BinDir) }
if (-not [string]::IsNullOrWhiteSpace($Version)) { $xtaskArgs += @('--version', $Version) }

Push-Location -LiteralPath $repoRoot
try {
    & cargo @xtaskArgs
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
} finally {
    Pop-Location
}
