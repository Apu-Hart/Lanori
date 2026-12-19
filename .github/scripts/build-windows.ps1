param(
    [Parameter(Mandatory)][string]$MsysRoot,
    [switch]$Release
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).ProviderPath
$buildRoot = Join-Path $env:RUNNER_TEMP 'lanori-build'
$gcc = Join-Path $MsysRoot 'mingw64/bin'
$env:PATH = "$gcc;$env:PATH"
$env:LIBCLANG_PATH = $gcc
$env:PROTOC = Join-Path $gcc 'protoc.exe'
$env:CC = Join-Path $gcc 'gcc.exe'
$env:AR = Join-Path $gcc 'ar.exe'
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $env:CC
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_AR = $env:AR
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_WINDRES_PATH = Join-Path $gcc 'windres.exe'
$env:RUSTUP_TOOLCHAIN = '1.99.1-x86_64-pc-windows-gnu'
$env:RUSTC_BOOTSTRAP = 'lanori,timestamp'
$env:CARGO_TARGET_DIR = Join-Path $buildRoot 'desktop'
$coreTarget = Join-Path $buildRoot 'core'
$env:TERRALINK_ASSETS_DIR = Join-Path $coreTarget 'release'

rustup toolchain install $env:RUSTUP_TOOLCHAIN --profile minimal
if ($LASTEXITCODE -ne 0) { throw 'Rust setup failed.' }
$sysroot = rustc --print sysroot
if ($LASTEXITCODE -ne 0) { throw 'Could not resolve the Rust sysroot.' }
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$pathMappings = foreach ($mapping in @(@($root, '/lanori'), @($buildRoot, '/build'),
                                      @($cargoHome, '/cargo'), @($sysroot, '/toolchain'))) {
    "$($mapping[0].Replace('/', '\'))=$($mapping[1])"
    "$($mapping[0].Replace('\', '/'))=$($mapping[1])"
}
$rustFlags = foreach ($mapping in $pathMappings) { "--remap-path-prefix=$mapping" }
$env:CARGO_ENCODED_RUSTFLAGS = ($rustFlags + '-Clink-arg=-static-libgcc') -join [char]31

# KCP is compiled from C and its assertions also embed source paths.
$cFlags = foreach ($mapping in $pathMappings) { '"-ffile-prefix-map={0}"' -f $mapping }
$env:CC_SHELL_ESCAPED_FLAGS = '1'
$env:CFLAGS = ($env:CFLAGS, ($cFlags -join ' ') -join ' ').Trim()

Push-Location -LiteralPath $root
try {
    $env:TERRACOTTA_VERSION = (Get-Content -LiteralPath Cargo.toml |
        Select-String '^version = "([^"]+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
    if ($Release) {
        if ($env:GITHUB_REF_NAME -cne "v$env:TERRACOTTA_VERSION" -or
            $env:TERRALINK_RELEASE_PUBLIC_KEY -notmatch '^[0-9a-fA-F]{64}$' -or
            $env:TERRALINK_GITHUB_REPOSITORY -cne $env:GITHUB_REPOSITORY) {
            throw 'Release tag, repository or signing public key failed validation.'
        }
        foreach ($origin in @($env:TERRALINK_RELEASE_ORIGIN, $env:TERRALINK_DOWNLOAD_ORIGIN,
                              $env:TERRALINK_ANNOUNCEMENT_ORIGIN)) {
            if (!$origin -or $origin -notmatch '^https://[A-Za-z0-9.-]+/(?:[A-Za-z0-9._-]+/)*$') {
                throw 'Each public service origin must be a direct HTTPS base URL ending in a slash.'
            }
        }
    }

    python scripts/check-public-tree.py
    if ($LASTEXITCODE -ne 0) { throw 'Public source audit failed.' }
    New-Item -ItemType Directory -Path $buildRoot -Force | Out-Null
    $env:TERRALINK_LICENSES_ARCHIVE = Join-Path $buildRoot 'licenses.zip'
    python scripts/release-feed.py license-bundle $root $env:TERRALINK_LICENSES_ARCHIVE
    if ($LASTEXITCODE -ne 0) { throw 'License bundle failed.' }
    pwsh -NoProfile -File scripts/build-core.ps1 -TargetDir $coreTarget
    if ($LASTEXITCODE -ne 0) { throw 'EasyTier Release build failed.' }
    cargo check --locked --bin lanori
    if ($LASTEXITCODE -ne 0) { throw 'Cargo check failed.' }
    cargo test --locked --bin lanori --config 'profile.dev.panic="unwind"' --config 'profile.dev.debug=false'
    if ($LASTEXITCODE -ne 0) { throw 'Lanori unit tests failed.' }
    cargo build --locked --release --bin lanori
    if ($LASTEXITCODE -ne 0) { throw 'Lanori Release build failed.' }

    $exe = Join-Path $env:CARGO_TARGET_DIR 'release/lanori.exe'
    $versions = (Get-Item -LiteralPath $exe).VersionInfo
    if ($versions.ProductVersion -cne $env:TERRACOTTA_VERSION -or
        $versions.FileVersion -cne $env:TERRACOTTA_VERSION) {
        throw 'The Windows PE version differs from Cargo.toml.'
    }
    $core = Join-Path $env:TERRALINK_ASSETS_DIR 'easytier-core.exe'
    $cli = Join-Path $env:TERRALINK_ASSETS_DIR 'easytier-cli.exe'
    python scripts/check-public-tree.py --release-exe $exe $core $cli $env:TERRALINK_LICENSES_ARCHIVE
    if ($LASTEXITCODE -ne 0) { throw 'Release artifact audit failed.' }
} finally {
    Pop-Location
}
