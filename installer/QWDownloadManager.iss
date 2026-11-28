; QW 多线程下载管理器 —— 安装包外壳（Inno Setup）
;
; Inno 不再负责“安装”，只做两件事：
;   1. 把 Flutter Release 整套程序释放到临时目录（当作单文件容器）
;   2. 拉起 QWDownloadManager-Setup.exe —— Rust + Flutter 写的安装向导本体
;
; 真正的选目录、复制、快捷方式、注册表、卸载登记全部由 Rust 执行；
; 界面动画由 Flutter 渲染，和主程序完全一致。

#define MyAppName "QW 多线程下载管理器"
#define MyAppVersion "1.0.0"
#define MyAppPublisher "QW"
#define MyAppExeName "QWDownloadManager.exe"
#define MySetupExeName "QWDownloadManager-Setup.exe"

[Setup]
AppId={{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\QWDownloadManager
; 这个值只给 Inno 内部占位，用户看不到；真正路径在 Flutter 向导里选
UninstallDisplayName={#MyAppName}
UninstallDisplayIcon={app}\{#MyAppExeName}
OutputDir=..\dist
OutputBaseFilename=QWDownloadManager-Setup-{#MyAppVersion}
SetupIconFile=..\app\assets\app_icon.ico
Compression=lzma2/normal
SolidCompression=no
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
DisableWelcomePage=yes
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableFinishedPage=yes
CloseApplications=no
RestartApplications=no
; 外壳不写卸载项，卸载项由 Rust 安装时登记（中文名、带图标）
Uninstallable=no
ShowLanguageDialog=no
LanguageDetectionMethod=none

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Files]
Source: "..\app\build\windows\x64\runner\Release\*"; DestDir: "{tmp}\qwpayload"; Flags: recursesubdirs createallsubdirs

[Code]
procedure CurStepChanged(CurStep: TSetupStep);
var
  RCode: Integer;
  SetupExe: String;
begin
  if CurStep = ssPostInstall then
  begin
    SetupExe := ExpandConstant('{tmp}\qwpayload\{#MySetupExeName}');
    if not FileExists(SetupExe) then
    begin
      MsgBox('安装包内部缺少安装向导文件，请重新下载安装包。', mbError, MB_OK);
      Exit;
    end;
    if not Exec(SetupExe, '', ExpandConstant('{tmp}\qwpayload'), SW_SHOW, ewWaitUntilTerminated, RCode) then
      MsgBox('无法启动安装向导，请确认杀毒软件没有拦截。', mbError, MB_OK)
    else if RCode <> 0 then
      MsgBox('安装向导未完成安装（退出码 ' + IntToStr(RCode) + '）。', mbError, MB_OK);
  end;
end;
