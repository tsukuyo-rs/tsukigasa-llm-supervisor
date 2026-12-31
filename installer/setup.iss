; Tsukigasa LLM Supervisor（月暈） - Inno Setup インストーラー定義スクリプト
; ISCC.exe (Inno Setup 6) でコンパイルすると TsukigasaLlmSupervisor-Setup-0.1.0.exe を生成します。

#define MyAppName "Tsukigasa LLM Supervisor"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "Tsukuyomi Japan Code Lab"
#define MyAppExeName "tsukigasa-llm-supervisor-tray.exe"
#define MyCoreExeName "tsukigasa-llm-supervisor.exe"

[Setup]
AppId={{7E8B2D4A-4C91-4B2E-9F60-8B9E5C1D2A3F}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\TsukigasaLlmSupervisor
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=TsukigasaLlmSupervisor-Setup-{#MyAppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\LICENSE
UninstallDisplayIcon={app}\{#MyAppExeName}

[Languages]
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "デスクトップにショートカットを作成する"; GroupDescription: "追加アイコン:"
Name: "autostart"; Description: "Windows 起動時にタスクトレイへ自動常駐する"; GroupDescription: "自動起動:"

[Files]
Source: "..\target\release\{#MyCoreExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\tsukigasa-llm-supervisor-{#MyAppVersion}.vsix"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\{#MyAppName} をアンインストール"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "TsukigasaLlmSupervisor"; ValueData: """{app}\{#MyAppExeName}"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{#MyAppName} を今すぐ起動する"; Flags: nowait postinstall skipifsilent
