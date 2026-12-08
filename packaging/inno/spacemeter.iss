#define MyAppName "SpaceMeter"
#ifndef MyAppVersion
  #define MyAppVersion "0.1.2"
#endif
#define MyAppPublisher "SpaceMeter Contributors"
#define MyAppURL "https://github.com/Lelequyngocquy/space-meter"
#define MyAppExeName "spacemeter-ui.exe"
#define MyTrayExeName "spacemeter-tray.exe"
#define MyServiceExeName "spacemeter-service.exe"
#define MyCliExeName "spacemeter-cli.exe"

[Setup]
AppId={{8F64D4A2-7D3A-4C91-9B7E-5D2E41F8A901}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\..\LICENSE
OutputDir=..\..\target\dist
OutputBaseFilename=SpaceMeter-Setup-v{#MyAppVersion}-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add Portable CLI (spacemeter-cli) directory to system PATH"; GroupDescription: "Command Line:"; Flags: unchecked

[Files]
Source: "..\..\target\release\{#MyServiceExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\{#MyTrayExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\{#MyCliExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "Open SpaceMeter Storage Timeline & Root-Cause Analyzer"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKLM; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SpaceMeterTray"; ValueData: """{app}\{#MyTrayExeName}"""; Flags: uninsdeletevalue
Root: HKCR; Subkey: "spacemeter"; ValueType: string; ValueName: ""; ValueData: "URL:SpaceMeter Protocol"; Flags: uninsdeletekey
Root: HKCR; Subkey: "spacemeter"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Flags: uninsdeletekey
Root: HKCR; Subkey: "spacemeter\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyTrayExeName}"" --action ""%1"""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\spacemeter"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\SpaceMeter.Desktop.Monitor"; Flags: dontcreatekey uninsdeletekey

[Run]
Filename: "{app}\{#MyServiceExeName}"; Parameters: "install"; StatusMsg: "Registering SpaceMeterService..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "start SpaceMeterService"; StatusMsg: "Starting SpaceMeterService..."; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyTrayExeName}"; Description: "Start SpaceMeter System Tray Monitor"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM {#MyTrayExeName}"; Flags: runhidden waituntilterminated; RunOnceId: "StopTray"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM {#MyAppExeName}"; Flags: runhidden waituntilterminated; RunOnceId: "StopUi"
Filename: "{sys}\sc.exe"; Parameters: "stop SpaceMeterService"; Flags: runhidden waituntilterminated; RunOnceId: "StopSvc"
Filename: "{app}\{#MyServiceExeName}"; Parameters: "uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallSvc"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#MyTrayExeName}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#MyAppExeName}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\sc.exe'), 'stop SpaceMeterService', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(600);
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    DataDir := ExpandConstant('{commonappdata}\SpaceMeter');
    if DirExists(DataDir) then
    begin
      if SuppressibleMsgBox('Do you also want to remove historical storage deltas and settings in ' + DataDir + '?', mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
