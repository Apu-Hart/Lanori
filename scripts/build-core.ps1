param(
    [string]$Source = 'easytier-candidate',
    [string[]]$CargoArgs = @('build','--locked','--release','-p','easytier','--bin','easytier-core','--bin','easytier-cli','--no-default-features','--features','wireguard,websocket,smoltcp,tun,socks5,quic'),
    [string]$TargetDir = (Join-Path $PSScriptRoot '../core-target')
)

$ErrorActionPreference = 'Stop'
$env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath($TargetDir)
Push-Location -LiteralPath (Join-Path (Split-Path -Parent $PSScriptRoot) $Source)
try {
    & cargo @CargoArgs
    $result = $LASTEXITCODE
} finally {
    Pop-Location
}
exit $result
