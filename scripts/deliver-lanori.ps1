<#
.SYNOPSIS
    Safe, fail-closed user-side delivery and Windows Mandatory Integrity Control (MIC)
    preflight verification for Lanori packages.

.DESCRIPTION
    Read-only inspects the Windows Mandatory Integrity Label of the target delivery
    directory and final EXE. Refuses to deliver or mark as ready when the target path
    inherits Low Mandatory Level (S-1-16-4096) or Untrusted Mandatory Level (S-1-16-0),
    such as directories under a sandboxed low-integrity workspace.

    Never modifies drive ACLs, directory integrity labels, AppData permissions, UAC,
    or Windows Defender settings. Always performs a fresh file copy (never a same-volume
    NTFS move) so the copied executable receives the destination directory's normal
    user-controlled Medium/default security descriptor.
#>
[CmdletBinding()]
param(
    [string]$StagingDir = (Join-Path $PSScriptRoot '../delivery'),
    [string]$TargetDir = (Join-Path $env:LOCALAPPDATA 'Programs\Lanori-0.4.8'),
    [string]$Version = '0.4.8',
    [switch]$CheckOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-MandatoryLabelStatus {
    param([Parameter(Mandatory = $true)][string]$Path)

    $probe = $Path
    while (-not (Test-Path -LiteralPath $probe)) {
        $parent = Split-Path -Path $probe -Parent
        if ([string]::IsNullOrWhiteSpace($parent) -or $parent -eq $probe) {
            break
        }
        $probe = $parent
    }

    if (-not (Test-Path -LiteralPath $probe)) {
        return [pscustomobject]@{
            ProbedPath = $probe
            Level      = 'Unknown'
            RawLabel   = '<path not found>'
            IsLow      = $true
        }
    }

    $lines = & icacls.exe $probe 2>&1 | ForEach-Object { $_.ToString() }
    if ($LASTEXITCODE -ne 0) {
        throw "Cannot read Windows integrity label on '$probe'"
    }
    $labelLines = @($lines | Where-Object { $_ -match 'Mandatory Label\\' })
    $raw = if ($labelLines.Count -gt 0) {
        ($labelLines | ForEach-Object { $_.Trim() }) -join '; '
    } else {
        '<None / Default Medium>'
    }

    if ($raw -match 'Untrusted Mandatory Level|S-1-16-0\b') {
        return [pscustomobject]@{ ProbedPath = $probe; Level = 'Untrusted'; RawLabel = $raw; IsLow = $true }
    }
    if ($raw -match 'Low Mandatory Level|S-1-16-4096\b') {
        return [pscustomobject]@{ ProbedPath = $probe; Level = 'Low'; RawLabel = $raw; IsLow = $true }
    }
    if ($raw -match 'High Mandatory Level|S-1-16-12288\b') {
        return [pscustomobject]@{ ProbedPath = $probe; Level = 'High'; RawLabel = $raw; IsLow = $false }
    }
    return [pscustomobject]@{ ProbedPath = $probe; Level = 'Medium/Default'; RawLabel = $raw; IsLow = $false }
}

function Test-PeManifestHygiene {
    param([Parameter(Mandatory = $true)][string]$ExePath)

    $bytes = [System.IO.File]::ReadAllBytes($ExePath)
    $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
    return [pscustomobject]@{
        HasAsInvoker     = $ascii.Contains('asInvoker')
        HasPerMonitorV2  = $ascii.Contains('PerMonitorV2')
        HasRequireAdmin  = $ascii.Contains('requireAdministrator')
    }
}

$installerBrand = if ($Version -eq '0.4.9') { 'TerraLink' } else { 'Lanori' }
$exeName  = "$installerBrand-$Version-win-x64.exe"
$zipName  = "Lanori-$Version-source.zip"
$sumsName = "Lanori-$Version-SHA256SUMS.txt"

if ($CheckOnly) {
    $checkPath = $TargetDir
    if (-not $PSBoundParameters.ContainsKey('TargetDir')) {
        $checkPath = $StagingDir
    }
    $dirMic = Get-MandatoryLabelStatus -Path $checkPath
    $exePath = Join-Path $checkPath $exeName
    Write-Output "CHECK_DIR=$checkPath"
    Write-Output "DIR_MIC_LEVEL=$($dirMic.Level) RAW=$($dirMic.RawLabel)"

    $failed = $false
    if ($dirMic.IsLow) {
        Write-Error "FAIL_LOW_MANDATORY_LABEL: Directory '$checkPath' has $($dirMic.Level) Mandatory Level ($($dirMic.RawLabel)). Windows TOKEN_MANDATORY_POLICY_NEW_PROCESS_MIN will downgrade any EXE launched here to Low IL (S-1-16-4096), causing os error 5 on %APPDATA%\Lanori."
        $failed = $true
    }
    if (Test-Path -LiteralPath $exePath) {
        $exeMic = Get-MandatoryLabelStatus -Path $exePath
        $zone = Get-Item -LiteralPath $exePath -Stream 'Zone.Identifier' -ErrorAction SilentlyContinue
        $pe = Test-PeManifestHygiene -ExePath $exePath
        Write-Output "EXE_MIC_LEVEL=$($exeMic.Level) RAW=$($exeMic.RawLabel) ZONE_ADS=$($null -ne $zone)"
        Write-Output "PE_MANIFEST: asInvoker=$($pe.HasAsInvoker) PerMonitorV2=$($pe.HasPerMonitorV2) requireAdmin=$($pe.HasRequireAdmin)"
        if ($exeMic.IsLow) {
            Write-Error "FAIL_LOW_MANDATORY_LABEL: Executable '$exePath' carries $($exeMic.Level) Mandatory Level and is NOT valid for double-click delivery."
            $failed = $true
        }
        if (-not $pe.HasAsInvoker -or -not $pe.HasPerMonitorV2 -or $pe.HasRequireAdmin) {
            Write-Error "FAIL_PE_MANIFEST: Executable manifest must keep asInvoker and PerMonitorV2 without administrator privileges."
            $failed = $true
        }
    }
    if ($failed) {
        exit 10
    }
    Write-Output "MIC_PREFLIGHT=PASS"
    exit 0
}

# 1. Fail-closed check on destination directory BEFORE copying anything
$targetMic = Get-MandatoryLabelStatus -Path $TargetDir
Write-Output "TARGET_DIR=$TargetDir"
Write-Output "TARGET_MIC_LEVEL=$($targetMic.Level) PROBED=$($targetMic.ProbedPath) RAW=$($targetMic.RawLabel)"
if ($targetMic.IsLow) {
    Write-Error "ABORTED (exit 10): Target directory '$TargetDir' inherits $($targetMic.Level) Mandatory Level. Choose a normal user-controlled folder outside the low-integrity workspace (for example: $env:LOCALAPPDATA\Programs\Lanori-$Version or $env:USERPROFILE\Desktop\Lanori-$Version). No ACLs were modified."
    exit 10
}

# 2. Verify staging source files exist
$srcExe  = Join-Path $StagingDir $exeName
$srcZip  = Join-Path $StagingDir $zipName
$srcSums = Join-Path $StagingDir $sumsName
foreach ($f in @($srcExe, $srcZip, $srcSums)) {
    if (-not (Test-Path -LiteralPath $f)) {
        Write-Error "Missing staging artifact: $f"
        exit 2
    }
}

# 3. Create target directory and perform FRESH FILE COPIES (never Move-Item!)
New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
$dstExe  = Join-Path $TargetDir $exeName
$dstZip  = Join-Path $TargetDir $zipName
$dstSums = Join-Path $TargetDir $sumsName

foreach ($file in @($dstExe, $dstZip, $dstSums)) {
    if (Test-Path -LiteralPath $file) { throw "Delivery file already exists: $file" }
}
[System.IO.File]::Copy($srcExe,  $dstExe,  $false)
[System.IO.File]::Copy($srcZip,  $dstZip,  $false)
[System.IO.File]::Copy($srcSums, $dstSums, $false)

# 4. Verify SHA-256 checksums against the release checksum manifest
$expectedText = [System.IO.File]::ReadAllText($dstSums)
$exeHash = (Get-FileHash -LiteralPath $dstExe -Algorithm SHA256).Hash.ToLowerInvariant()
$zipHash = (Get-FileHash -LiteralPath $dstZip -Algorithm SHA256).Hash.ToLowerInvariant()
if (-not ($expectedText.ToLowerInvariant().Contains($exeHash) -and $expectedText.ToLowerInvariant().Contains($zipHash))) {
    Write-Error "SHA-256 verification failed after copy."
    exit 3
}

# 5. Post-copy read-only MIC + PE manifest verification on final delivered EXE
$finalMic = Get-MandatoryLabelStatus -Path $dstExe
$zoneAds = Get-Item -LiteralPath $dstExe -Stream 'Zone.Identifier' -ErrorAction SilentlyContinue
$pe = Test-PeManifestHygiene -ExePath $dstExe

Write-Output "DELIVERED_EXE=$dstExe"
Write-Output "DELIVERED_EXE_SHA256=$exeHash"
Write-Output "DELIVERED_EXE_MIC=$($finalMic.Level) RAW=$($finalMic.RawLabel) ZONE_ADS=$($null -ne $zoneAds)"
Write-Output "PE_MANIFEST: asInvoker=$($pe.HasAsInvoker) PerMonitorV2=$($pe.HasPerMonitorV2) requireAdmin=$($pe.HasRequireAdmin)"

if ($finalMic.IsLow) {
    Write-Error "FAIL_LOW_MANDATORY_LABEL: Delivered executable still has $($finalMic.Level) Mandatory Level ($($finalMic.RawLabel)). Do NOT accept this delivery."
    exit 10
}
if (-not $pe.HasAsInvoker -or -not $pe.HasPerMonitorV2 -or $pe.HasRequireAdmin) {
    Write-Error "FAIL_PE_MANIFEST: Expected asInvoker and PerMonitorV2 without requireAdministrator."
    exit 11
}

Write-Output "DELIVERY_PREFLIGHT=READY_FOR_MANUAL_DOUBLE_CLICK"
Write-Output "Next step: Double-click '$dstExe' in Explorer as a normal user (no Run as Administrator) to complete manual acceptance."
exit 0
