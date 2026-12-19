[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Launch', 'Cleanup')][string]$Action,
    [Parameter(Mandatory)][string]$Root,
    [string]$Executable = '中文 路径/Lanori Test.exe',
    [string]$Data = 'ui-data'
)
$ErrorActionPreference = 'Stop'
$base = [IO.Path]::GetFullPath((Join-Path ([IO.Path]::GetTempPath()) 'Lanori-Acceptance'))
$rootItem = Get-Item -LiteralPath $Root
if ($rootItem.Parent.FullName -ne $base -or $rootItem.Name -cnotmatch '^release-[0-9a-f]{32}$' -or
    ($rootItem.Parent.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
    ($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw '运行目录不在 Lanori 独立测试根下'
}
$Root = $rootItem.FullName
$marker = Get-Item -LiteralPath (Join-Path $Root 'owner.json')
if ($marker.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw '归属标记是重解析点' }
$owner = Get-Content -LiteralPath $marker.FullName -Raw | ConvertFrom-Json
if ($owner.project -cne 'Lanori' -or $owner.purpose -cne 'release-ui-20261204' -or
    "release-$($owner.id)" -cne $rootItem.Name) {
    throw '测试目录归属标记不匹配'
}

function Get-TestEntries([IO.DirectoryInfo]$Directory) {
    foreach ($entry in Get-ChildItem -LiteralPath $Directory.FullName -Force) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "保留测试目录，发现重解析点 $($entry.FullName)"
        }
        $entry
        if ($entry.PSIsContainer) { Get-TestEntries $entry }
    }
}

if ($Action -eq 'Launch') {
    $exe = [IO.Path]::GetFullPath((Join-Path $Root $Executable))
    $dataDir = [IO.Path]::GetFullPath((Join-Path $Root $Data))
    $tempDir = Join-Path $Root 'temp'
    foreach ($path in $exe, $dataDir, $tempDir) {
        if (!$path.StartsWith("$Root\", [StringComparison]::OrdinalIgnoreCase)) { throw "路径超出测试目录 $path" }
    }
    $null = @(Get-TestEntries $rootItem)
    $feed = Get-Content -LiteralPath (Join-Path $Root 'server.json') -Raw | ConvertFrom-Json
    if (([uri]$feed.origin).Host -ne '127.0.0.1' -or $feed.public_key -cnotmatch '^[a-f0-9]{64}$') {
        throw '仅允许本机签名测试服务'
    }
    $testEnv = @{
        LANORI_DATA_DIR=$dataDir
        TL_TEST_RELEASE_ORIGIN=$feed.origin
        TL_TEST_RELEASE_KEY=$feed.public_key
        TEMP=$tempDir
        TMP=$tempDir
        TERRALINK_SKIN_SCROLL_FIXTURE='1'
    }
    $original = @{}
    try {
        foreach ($name in $testEnv.Keys) {
            $original[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
            [Environment]::SetEnvironmentVariable($name, $testEnv[$name], 'Process')
        }
        $process = Start-Process -FilePath $exe -WorkingDirectory ([IO.Path]::GetDirectoryName($exe)) -PassThru
        @{Id=$process.Id; Executable=$exe; Data=$dataDir; SQLite=(Join-Path $dataDir 'config/lanori.db'); Temp=$tempDir; Arguments=@()} |
            ConvertTo-Json -Compress
    } finally {
        foreach ($name in $original.Keys) { [Environment]::SetEnvironmentVariable($name, $original[$name], 'Process') }
    }
    return
}

function Get-RunProcesses {
    Get-CimInstance Win32_Process | Where-Object {
        ($_.ExecutablePath -and $_.ExecutablePath.StartsWith("$Root\", [StringComparison]::OrdinalIgnoreCase)) -or
        ($_.Name -ieq 'python.exe' -and $_.CommandLine -and $_.CommandLine.Contains('release-fixture.py') -and
            $_.CommandLine.Contains('"' + $Root + '"'))
    }
}
# Stop the test executable before the fixture server, restarted children may spawn during settings refresh
for ($attempt = 0; $attempt -lt 3; $attempt++) {
    $owned = @(Get-RunProcesses)
    if (!$owned.Count) { break }
    foreach ($child in ($owned | Sort-Object { $_.Name -ieq 'python.exe' })) {
        Stop-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
        Wait-Process -Id $child.ProcessId -Timeout 5 -ErrorAction SilentlyContinue
    }
}
if (@(Get-RunProcesses).Count -ne 0) { throw '测试进程仍在运行，保留目录以便复核' }
$entries = @(Get-TestEntries $rootItem)
$files = @($entries | Where-Object { !$_.PSIsContainer })
$bytes = ($files | Measure-Object -Property Length -Sum).Sum
$report = @{Root=$Root; Files=$files.Count; Directories=$entries.Count-$files.Count+1; FileBytes=$bytes}
Remove-Item -LiteralPath $Root -Recurse -Force
$report.Removed = !(Test-Path -LiteralPath $Root)
$report | ConvertTo-Json -Compress
