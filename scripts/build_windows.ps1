# QW 多线程下载管理器 — Windows 构建脚本
# 只在 Windows + Flutter SDK + Rust + Inno Setup 6 的机器上跑；
# 正常走 GitHub Actions，本地不需要执行。

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

Write-Host '== 1/6 Flutter Windows runner ==' -ForegroundColor Cyan
if (-not (Test-Path 'app/windows/CMakeLists.txt')) {
  Push-Location app
  flutter create --platforms=windows --project-name qwdownloadmanager .
  Pop-Location
}
# 模板会用 pubspec 的 name 作为 exe 名，这里统一改成 QWDownloadManager
Get-ChildItem app/windows -Recurse -Include *.txt,*.cpp,*.h,*.rc | ForEach-Object {
  (Get-Content $_.FullName -Raw) -replace 'qwdownloadmanager', 'QWDownloadManager' | Set-Content $_.FullName -NoNewline
}
Copy-Item app/assets/app_icon.ico app/windows/runner/resources/app_icon.ico -Force

Write-Host '== 2/6 Rust 核心 ==' -ForegroundColor Cyan
Push-Location native
cargo build --release
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
Pop-Location

Write-Host '== 3/6 Flutter release ==' -ForegroundColor Cyan
Push-Location app
flutter pub get
flutter build windows --release
if ($LASTEXITCODE -ne 0) { throw 'flutter build failed' }
Pop-Location

$Out = Join-Path $Root 'app/build/windows/x64/runner/Release'
if (-not (Test-Path $Out)) { throw "找不到构建产物: $Out" }

Write-Host '== 4/6 组装运行时 ==' -ForegroundColor Cyan
Copy-Item native/target/release/qwget_core.dll $Out -Force
Copy-Item native/target/release/qwget_mcp.exe $Out -Force

# VC++ 运行库：目标机器不一定装过，随包带上最稳
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
  $vs = & $vswhere -latest -products * -property installationPath
  $redistRoot = Join-Path $vs 'VC/Redist/MSVC'
  if (Test-Path $redistRoot) {
    # VS2022 是 VC\Redist\MSVC\14.xx\x64\Microsoft.VC143.CRT，
    # VS2026 换成 VC\Redist\v145 布局，不能假设层级。直接按 x64 的
    # msvcp140.dll 定位，找到哪个目录就整目录拷哪个。
    $dll = Get-ChildItem $redistRoot -Recurse -Filter 'msvcp140.dll' -ErrorAction SilentlyContinue |
      Where-Object { $_.FullName -match '\\x64\\' } | Select-Object -First 1
    if (-not $dll) {
      $dll = Get-ChildItem (Join-Path $vs 'VC\Tools\MSVC') -Recurse -Filter 'msvcp140.dll' -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match '\\x64\\' } | Select-Object -First 1
    }
    if ($dll) {
      Copy-Item (Join-Path $dll.DirectoryName '*.dll') $Out -Force
      Write-Host "VC 运行库: $($dll.DirectoryName)"
    } else {
      Write-Warning '未找到 VC++ 运行库，目标机可能需要安装 VC++ 2015-2022 Redistributable'
    }
  }
}

# yt-dlp：视频任务开箱即用，构建时取最新版
try {
  Invoke-WebRequest -Uri 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe' -OutFile (Join-Path $Out 'yt-dlp.exe')
} catch {
  Write-Warning 'yt-dlp 下载失败，视频功能需要用户自行安装 yt-dlp'
}

Write-Host '== 5/6 安装包 ==' -ForegroundColor Cyan
$iscc = @(
  "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
  "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw '未找到 Inno Setup 6 的 ISCC.exe' }
& $iscc installer/QWDownloadManager.iss
if ($LASTEXITCODE -ne 0) { throw 'ISCC failed' }

Write-Host '== 6/6 完成 ==' -ForegroundColor Green
Compress-Archive -Path "$Out/*" -DestinationPath (Join-Path $Root 'dist/QWDownloadManager-1.0.0-portable.zip') -Force
Compress-Archive -Path 'extension/*' -DestinationPath (Join-Path $Root 'dist/QWDownloadManager-1.0.0-extension.zip') -Force
Get-ChildItem dist | Format-Table Name, Length
