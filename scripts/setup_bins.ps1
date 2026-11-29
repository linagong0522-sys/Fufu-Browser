<#
.SYNOPSIS
  🦊 Fufu Browser 一鍵下載官方選用執行期組件 (FFmpeg / Cloudflared / Chrome for Testing)
.DESCRIPTION
  本腳本直接從各專案官方釋出源下載免安裝可執行檔至 .\bin\ 目錄：
  - bin\ffmpeg.exe      : 啟用 60FPS H.264 硬體編碼串流 (NVENC / libx264)
  - bin\cloudflared.exe : 啟用一鍵免費外網加密通道 (*.trycloudflare.com)
  - bin\chromium\       : 啟用純淨免擴充多開核心與 iGPU/dGPU 雙顯卡分流
#>
param(
  [switch]$SkipChromium,
  [switch]$SkipFfmpeg,
  [switch]$SkipCloudflared
)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$BinDir = Join-Path $Root 'bin'
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

Write-Host "🦊 Fufu Browser 依賴安裝精靈 — 目標目錄: $BinDir" -ForegroundColor Cyan

if (-not $SkipCloudflared) {
  $cfPath = Join-Path $BinDir 'cloudflared.exe'
  if (Test-Path $cfPath) {
    Write-Host "[OK] cloudflared.exe 已存在，略過" -ForegroundColor Green
  } else {
    Write-Host "[1/3] 正在從 Cloudflare 官方下載 cloudflared.exe..." -ForegroundColor Yellow
    $cfUrl = 'https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe'
    Invoke-WebRequest -Uri $cfUrl -OutFile $cfPath -UseBasicParsing
    Write-Host "[OK] 已安裝 $cfPath" -ForegroundColor Green
  }
}

if (-not $SkipFfmpeg) {
  $ffPath = Join-Path $BinDir 'ffmpeg.exe'
  if (Test-Path $ffPath) {
    Write-Host "[OK] ffmpeg.exe 已存在，略過" -ForegroundColor Green
  } else {
    Write-Host "[2/3] 正在從 Gyan.dev 官方釋出源下載 FFmpeg Essentials..." -ForegroundColor Yellow
    $zipPath = Join-Path $env:TEMP 'fufu_ffmpeg.zip'
    $extDir  = Join-Path $env:TEMP 'fufu_ffmpeg_extract'
    Remove-Item $zipPath, $extDir -Recurse -Force -ErrorAction SilentlyContinue
    Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip' -OutFile $zipPath -UseBasicParsing
    Expand-Archive -Path $zipPath -DestinationPath $extDir -Force
    $found = Get-ChildItem -Path $extDir -Filter 'ffmpeg.exe' -Recurse | Select-Object -First 1
    if (-not $found) { throw '解壓後找不到 ffmpeg.exe' }
    Copy-Item $found.FullName $ffPath -Force
    Remove-Item $zipPath, $extDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "[OK] 已安裝 $ffPath" -ForegroundColor Green
  }
}

if (-not $SkipChromium) {
  $crExe = Join-Path $BinDir 'chromium\chrome.exe'
  if (Test-Path $crExe) {
    Write-Host "[OK] bin\chromium\chrome.exe 已存在，略過" -ForegroundColor Green
  } else {
    Write-Host "[3/3] 正在查詢 Google 官方 Chrome for Testing 最新穩定版..." -ForegroundColor Yellow
    $meta = Invoke-RestMethod -Uri 'https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json' -TimeoutSec 20
    $dl = $meta.channels.Stable.downloads.chrome | Where-Object { $_.platform -eq 'win64' } | Select-Object -First 1
    if (-not $dl) { throw '找不到 win64 Chromium 下載網址' }
    $zipPath = Join-Path $env:TEMP 'fufu_chromium.zip'
    $extDir  = Join-Path $env:TEMP 'fufu_chromium_extract'
    Remove-Item $zipPath, $extDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "    下載版本 $($meta.channels.Stable.version)..." -ForegroundColor DarkGray
    Invoke-WebRequest -Uri $dl.url -OutFile $zipPath -UseBasicParsing
    Expand-Archive -Path $zipPath -DestinationPath $extDir -Force
    $inner = Get-ChildItem -Path $extDir -Directory | Select-Object -First 1
    $targetCr = Join-Path $BinDir 'chromium'
    if (Test-Path $targetCr) { Remove-Item $targetCr -Recurse -Force }
    Move-Item $inner.FullName $targetCr
    Remove-Item $zipPath, $extDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "[OK] 已安裝 $crExe" -ForegroundColor Green
  }
}

Write-Host "`n🎉 全部官方組件已就緒！直接雙擊 fufu-browser.exe 即可起飛！" -ForegroundColor Cyan
