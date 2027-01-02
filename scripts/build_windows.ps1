# QW 多线程下载管理器 — Windows 构建脚本
# 只在 Windows + Flutter SDK + Rust 的机器上跑；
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

# 安装 / 卸载向导和主程序是同一份 Flutter 二进制，按文件名分流：
# QWDownloadManager-Setup.exe / QWDownloadManager-Uninstall.exe
if (-not (Test-Path (Join-Path $Out 'QWDownloadManager.exe'))) {
  throw '找不到 QWDownloadManager.exe，Flutter 产物名可能没改成功'
}
Copy-Item (Join-Path $Out 'QWDownloadManager.exe') (Join-Path $Out 'QWDownloadManager-Setup.exe') -Force
Copy-Item (Join-Path $Out 'QWDownloadManager.exe') (Join-Path $Out 'QWDownloadManager-Uninstall.exe') -Force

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

# aria2c：Motrix 2.7.3 引擎开箱即用，取上游 motrixapp/aria2 fork（1.37.0-motrix.30）
# 与上游 scripts/engine.lock.json 的 win32-x64 archiveSha256 对齐。
try {
  $aria2Zip = Join-Path $env:TEMP 'aria2c-1.37.0-motrix.30-win32-x64.zip'
  $aria2Dir = Join-Path $env:TEMP 'aria2c-motrix-1.37.0-motrix.30'
  $aria2Sha = '50c075d2c222e7d27bd3a6b48fcd8ac6cb057a1c3ddf51790c20858f33a0f5ab'
  Invoke-WebRequest -Uri 'https://github.com/motrixapp/aria2/releases/download/v1.37.0-motrix.30/aria2c-1.37.0-motrix.30-win32-x64.zip' -OutFile $aria2Zip
  $actualSha = (Get-FileHash $aria2Zip -Algorithm SHA256).Hash.ToLower()
  if ($actualSha -ne $aria2Sha) { throw "aria2c 压缩包 SHA256 不匹配: $actualSha" }
  if (Test-Path $aria2Dir) { Remove-Item $aria2Dir -Recurse -Force }
  Expand-Archive -Path $aria2Zip -DestinationPath $aria2Dir -Force
  $aria2Exe = Get-ChildItem $aria2Dir -Recurse -Filter 'aria2c.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
  if ($aria2Exe) {
    Copy-Item $aria2Exe.FullName (Join-Path $Out 'aria2c.exe') -Force
    Write-Host 'aria2c: 已随包带上（Motrix fork 1.37.0-motrix.30）'
  } else {
    Write-Warning 'aria2c 压缩包已下载但未找到 aria2c.exe'
  }
} catch {
  Write-Warning "aria2c 下载失败，Motrix 任务需要用户自行安装 aria2c: $_"
}

Write-Host '== 4.5/6 生成完整性校验清单 manifest.json ==' -ForegroundColor Cyan
# 安装器启动时按 manifest.json 校验每个文件 SHA-256，并拒绝清单外文件。
# 必须放在所有运行时文件（core/mcp/VC 运行库/yt-dlp/aria2c）都拷完之后。
$manifestFiles = @()
Get-ChildItem $Out -Recurse -File | Where-Object {
  $_.Name -ne 'manifest.json' -and $_.Name -ne 'render-backend.txt'
} | Sort-Object FullName | ForEach-Object {
  $rel = $_.FullName.Substring($Out.Length).TrimStart('\').Replace('\', '/')
  $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower()
  $manifestFiles += [pscustomobject]@{ path = $rel; sha256 = $hash; size = $_.Length }
}
$manifestPath = Join-Path $Out 'manifest.json'
$manifestJson = [pscustomobject]@{ version = 1; files = $manifestFiles } | ConvertTo-Json -Depth 5 -Compress
[IO.File]::WriteAllText($manifestPath, $manifestJson, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "manifest.json: $($manifestFiles.Count) 个文件"

Write-Host '== 5/6 单文件安装器（Rust SFX）==' -ForegroundColor Cyan
# 不再套 Inno Setup：qw_setup.exe 末尾直接追加 payload.zip + 24 字节 trailer，
# 双击后解压到临时目录，再拉起 QWDownloadManager.exe --setup。
$dist = Join-Path $Root 'dist'
New-Item -ItemType Directory -Path $dist -Force | Out-Null
$payload = Join-Path $Root 'payload.zip'
if (Test-Path $payload) { Remove-Item $payload -Force }
Compress-Archive -Path "$Out\*" -DestinationPath $payload -CompressionLevel Optimal -Force

$setupOut = Join-Path $dist 'QWDownloadManager-Setup-1.1.0.exe'
Copy-Item 'native/target/release/qw_setup.exe' $setupOut -Force
$payloadBytes = [IO.File]::ReadAllBytes($payload)
$fs = [IO.File]::Open($setupOut, 'Append', 'Write')
$off = [uint64]$fs.Length
$fs.Write($payloadBytes, 0, $payloadBytes.Length)
$tr = New-Object byte[] 24
[BitConverter]::GetBytes([uint64]$off).CopyTo($tr, 0)
[BitConverter]::GetBytes([uint64]$payloadBytes.Length).CopyTo($tr, 8)
[Text.Encoding]::ASCII.GetBytes('QWPAY1!!').CopyTo($tr, 16)
$fs.Write($tr, 0, 24)
$fs.Close()
Remove-Item $payload -Force

Write-Host '== 6/6 完成 ==' -ForegroundColor Green
Compress-Archive -Path 'extension/*' -DestinationPath (Join-Path $Root 'dist/QWDownloadManager-1.1.0-extension.zip') -Force
Get-ChildItem dist | Format-Table Name, Length
