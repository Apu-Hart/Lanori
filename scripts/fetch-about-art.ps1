# Refresh About page artwork locally, see assets/about/README.md for sources and licenses
param([string]$EasyTierRoot = (Join-Path $PSScriptRoot '..' 'easytier-candidate'),
      [string]$IcedSource)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Net.Http
$artDir = Join-Path $PSScriptRoot '../assets/about'
$handler = [Net.Http.HttpClientHandler]::new()
$handler.AllowAutoRedirect = $false
$client = [Net.Http.HttpClient]::new($handler)
$client.Timeout = [TimeSpan]::FromSeconds(12)
$client.MaxResponseContentBufferSize = 1MB
$client.DefaultRequestHeaders.UserAgent.ParseAdd('Lanori-about-assets/1')

function Save-AboutPng([string]$Name, [byte[]]$Bytes, [bool]$Round) {
    if ($Bytes.Length -lt 33 -or $Bytes.Length -gt 1MB -or
        [Convert]::ToHexString($Bytes, 0, 16) -cne '89504E470D0A1A0A0000000D49484452') {
        throw '素材不是受支持的 PNG'
    }
    $width = ([int]$Bytes[16] -shl 24) -bor ([int]$Bytes[17] -shl 16) -bor ([int]$Bytes[18] -shl 8) -bor $Bytes[19]
    $height = ([int]$Bytes[20] -shl 24) -bor ([int]$Bytes[21] -shl 16) -bor ([int]$Bytes[22] -shl 8) -bor $Bytes[23]
    if ($width -lt 1 -or $height -lt 1 -or $width -gt 2048 -or $height -gt 2048) {
        throw 'PNG 尺寸超限'
    }
    $inputStream = [IO.MemoryStream]::new($Bytes, $false)
    $inputImage = $null
    $bitmap = $null
    $graphics = $null
    $mask = $null
    $output = [IO.MemoryStream]::new()
    try {
        $inputImage = [Drawing.Image]::FromStream($inputStream, $false, $true)
        $bitmap = [Drawing.Bitmap]::new(128, 128, [Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $graphics = [Drawing.Graphics]::FromImage($bitmap)
        $graphics.Clear([Drawing.Color]::Transparent)
        $graphics.InterpolationMode = [Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $scale = 128.0 / [Math]::Max($width, $height)
        $rect = [Drawing.RectangleF]::new((128 - $width * $scale) / 2, (128 - $height * $scale) / 2, $width * $scale, $height * $scale)
        if ($Round) {
            $mask = [Drawing.Drawing2D.GraphicsPath]::new()
            $mask.AddEllipse(0, 0, 128, 128)
            $graphics.SetClip($mask)
        }
        $graphics.DrawImage($inputImage, $rect)
        $bitmap.Save($output, [Drawing.Imaging.ImageFormat]::Png)
        [IO.File]::WriteAllBytes((Join-Path $artDir "$Name.png"), $output.ToArray())
        Write-Output "$Name.png"
    } finally {
        foreach ($item in $mask, $graphics, $bitmap, $inputImage, $inputStream, $output) {
            if ($null -ne $item) { $item.Dispose() }
        }
    }
}

try {
    try {
        $bytes = $client.GetByteArrayAsync('https://avatars.githubusercontent.com/u/123639856?v=4&s=128').GetAwaiter().GetResult()
        Save-AboutPng 'Apu-Hart' $bytes $true
    } catch { Write-Warning "Apu-Hart：$($_.Exception.Message)" }
    try {
        $icon = Get-Item -LiteralPath (Join-Path $EasyTierRoot 'easytier-gui/src-tauri/icons/icon.png')
        if ($icon.Length -gt 1MB) { throw 'PNG 文件过大' }
        Save-AboutPng 'EasyTier' ([IO.File]::ReadAllBytes($icon.FullName)) $false
    } catch { Write-Warning "EasyTier：$($_.Exception.Message)" }
    if ($IcedSource) {
        try {
            $icon = Get-Item -LiteralPath (Join-Path $IcedSource 'docs/logo.svg')
            if ($icon.Length -gt 128KB) { throw 'SVG 文件过大' }
            $svg = [IO.File]::ReadAllText($icon.FullName)
            if ($svg -match '(?i)<!DOCTYPE|<!ENTITY|<script|<foreignObject|\bhref\s*=') { throw 'SVG 含外部或主动内容' }
            [IO.File]::WriteAllText((Join-Path $artDir 'Iced.svg'), $svg)
            Write-Output 'Iced.svg'
        } catch { Write-Warning "Iced：$($_.Exception.Message)" }
    }
} finally {
    $client.Dispose()
}
