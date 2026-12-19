param([Parameter(Mandatory)][string]$MsysRoot)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).ProviderPath
$openssl = Join-Path $MsysRoot 'mingw64/bin/openssl.exe'
if ($env:GITHUB_REF_NAME -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+$' -or
    $env:TERRALINK_MIN_WINDOWS_BUILD -notmatch '^[1-9][0-9]{3,5}$' -or
    !$env:TERRALINK_SIGNING_KEY_PEM) {
    throw 'A formal tag, minimum Windows build and protected signing key are required.'
}
$version = $env:GITHUB_REF_NAME.Substring(1)
if ($version -eq '0.4.8') { throw 'The original 0.4.8 release is immutable.' }
$exeName = python (Join-Path $root 'scripts/release-feed.py') installer-name $version
if ($LASTEXITCODE -ne 0) { throw 'Invalid release filename.' }
$buildRoot = Join-Path $env:RUNNER_TEMP 'lanori-build'
$out = Join-Path $env:RUNNER_TEMP 'lanori-release'
$notes = Join-Path $buildRoot 'release-notes.txt'
$notesText = if ($env:TERRALINK_RELEASE_NOTES) {
    $env:TERRALINK_RELEASE_NOTES.Trim()
} else {
    ((git -C $root tag -l --format='%(contents)' $env:GITHUB_REF_NAME) -join "`n").Trim()
}
if (-not $notesText) {
    $notesText = "Lanori $($env:GITHUB_REF_NAME)`nhttps://github.com/$($env:GITHUB_REPOSITORY)/releases/tag/$($env:GITHUB_REF_NAME)"
}
New-Item -ItemType Directory -Path $buildRoot -Force | Out-Null
[IO.File]::WriteAllText($notes, $notesText, [Text.UTF8Encoding]::new($false))
$feed = Join-Path $root 'scripts/release-feed.py'
$exe = Join-Path $out $exeName
$envelope = Join-Path $out 'update.json'
$payload = Join-Path $buildRoot 'update-payload.json'
$zip = Join-Path $out "Lanori-$version-source.zip"
$licenses = Join-Path $out "Lanori-$version-licenses.zip"
$commit = git -C $root rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or $commit -notmatch '^[a-f0-9]{40}$' -or
    $env:SOURCE_DATE_EPOCH -notmatch '^[1-9][0-9]+$') { throw 'Invalid source commit or timestamp.' }
$keyFile = Join-Path $env:RUNNER_TEMP ("lanori-sign-" + [guid]::NewGuid() + '.pem')

New-Item -ItemType Directory -Path $out | Out-Null
Copy-Item -LiteralPath (Join-Path $buildRoot 'desktop/release/lanori.exe') -Destination $exe
Copy-Item -LiteralPath (Join-Path $buildRoot 'licenses.zip') -Destination $licenses
git -C $root archive --format=zip --prefix="Lanori-$version-source/" -o $zip $commit
if ($LASTEXITCODE -ne 0) { throw 'Corresponding source archive failed.' }
$uri = "https://github.com/$env:GITHUB_REPOSITORY/releases/download/$env:GITHUB_REF_NAME/$exeName"
$mirrorOrigin = python $feed mirror-origin $version $env:TERRALINK_DOWNLOAD_ORIGIN
if ($LASTEXITCODE -ne 0) { throw 'Download origin validation failed.' }
$mirror = $mirrorOrigin.TrimEnd('/') + "/$version/$exeName"
$signingKey = $env:TERRALINK_SIGNING_KEY_PEM
Remove-Item Env:TERRALINK_SIGNING_KEY_PEM
try {
    $metadataArgs = @($exe, $notes, $payload, '--download', $uri, '--mirror', $mirror,
                      '--level', 'normal', '--min-windows-build', $env:TERRALINK_MIN_WINDOWS_BUILD,
                      '--published-at', $env:SOURCE_DATE_EPOCH, '--commit', $commit,
                      '--source-zip', $zip, '--licenses-zip', $licenses)
    python $feed update-payload @metadataArgs
    if ($LASTEXITCODE -ne 0) { throw 'Invalid PE or update metadata.' }

    [IO.File]::WriteAllText($keyFile, $signingKey)
    $signingKey = $null
    python $feed --openssl $openssl sign $keyFile $payload $envelope
    if ($LASTEXITCODE -ne 0) { throw 'Signing failed.' }
} finally {
    if (Test-Path -LiteralPath $keyFile) { Remove-Item -LiteralPath $keyFile }
}
python $feed --openssl $openssl verify $env:TERRALINK_RELEASE_PUBLIC_KEY $envelope | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Signature verification failed.' }
$hexSignature = (Get-Content -LiteralPath $envelope -Raw | ConvertFrom-Json).signature
[IO.File]::WriteAllBytes((Join-Path $out 'update.sig'), [Convert]::FromHexString($hexSignature))

Get-ChildItem -LiteralPath $out -File | Sort-Object Name | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.Name
} | Set-Content -LiteralPath (Join-Path $out "Lanori-$version-SHA256SUMS.txt") -Encoding utf8NoBOM
python $feed --openssl $openssl check-bundle $env:TERRALINK_RELEASE_PUBLIC_KEY $version $commit $uri $mirror $out
if ($LASTEXITCODE -ne 0) { throw 'Signed release bundle validation failed.' }
python $feed --openssl $openssl github-notes $env:TERRALINK_RELEASE_PUBLIC_KEY $envelope (Join-Path $buildRoot 'github-release-body.txt') --download-origin $env:TERRALINK_DOWNLOAD_ORIGIN
if ($LASTEXITCODE -ne 0) { throw 'GitHub release body validation failed.' }
