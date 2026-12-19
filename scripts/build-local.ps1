param(
    [string[]]$CargoArgs = @('build', '--release', '--bin', 'lanori'),
    [string]$BuildVersion = '',
    [string]$TargetDir = (Join-Path (Split-Path -Parent $PSScriptRoot) 'target')
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath($TargetDir)
$env:RUSTC_BOOTSTRAP = 'lanori,terracotta,timestamp'
if ($BuildVersion) {
    $env:TERRACOTTA_VERSION = $BuildVersion
}

Push-Location -LiteralPath $projectRoot
try {
    & cargo @CargoArgs
    $result = $LASTEXITCODE
} finally {
    Pop-Location
}

exit $result
