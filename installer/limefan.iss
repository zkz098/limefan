; SPDX-License-Identifier: GPL-3.0-or-later
; Inno Setup script for limefan (Windows x64)
;
; Build locally (from repo root):
;   iscc /DAppVersion=0.1.0 /DStagingDir=..\dist\staging installer\limefan.iss

#ifndef AppVersion
  #define AppVersion "0.1.3"
#endif

#ifndef StagingDir
  #define StagingDir "..\dist\staging"
#endif

#define AppName "limefan"
#define AppPublisher "The limefan contributors"
#define AppURL "https://github.com/limefan/limefan"
#define AppExeName "limefan-ui.exe"

[Setup]
; NOTE: AppId uniquely identifies this application. Do not change it across versions.
AppId={{8B6E4A2D-5C1F-4E9A-9D3B-7A1C2E4F6B80}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
AllowNoIcons=yes
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=limefan-setup-{#AppVersion}
SetupIconFile=..\crates\limefan-ui\assets\limefan.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Install scheduled task to start limefan-service at logon (highest privileges, no UAC prompt)"; GroupDescription: "Service & Startup:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add limefan CLI to system PATH"; GroupDescription: "System Integration:"; Flags: unchecked

[Files]
Source: "{#StagingDir}\*"; DestDir: "{app}"; Excludes: "*.pdb"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Registry]
; Optional: append {app} to system PATH when "addtopath" task is selected
Root: HKLM; Subkey: "SYSTEM\CurrentControlSet\Control\Session Manager\Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Tasks: addtopath; Check: NeedsAddPath(ExpandConstant('{app}'))

[Run]
; Register and immediately start the elevated scheduled task via limefan CLI
Filename: "{app}\limefan.exe"; Parameters: "service install --start"; Tasks: autostart; Flags: runhidden waituntilterminated
; Start the non-elevated UI as the original logged-in user
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
; Remove the scheduled task on uninstall
Filename: "{app}\limefan.exe"; Parameters: "service uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallLimeFanTask"

[Code]
function NeedsAddPath(Param: string): Boolean;
var
  OrigPath: string;
begin
  if not RegQueryStringValue(
    HKEY_LOCAL_MACHINE,
    'SYSTEM\CurrentControlSet\Control\Session Manager\Environment',
    'Path',
    OrigPath
  ) then
  begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + Uppercase(Param) + ';', ';' + Uppercase(OrigPath) + ';') = 0;
end;

procedure StopRunningLimefanProcesses();
var
  ResultCode: Integer;
begin
  { Stop scheduled task if running }
  Exec('schtasks.exe', '/End /TN LimeFan', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  { Try graceful close first so limefan-service can restore firmware control }
  Exec('taskkill.exe', '/IM limefan-ui.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/IM limefan-service.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(1500);

  { Force-kill any remaining processes if still locked }
  Exec('taskkill.exe', '/F /IM limefan-ui.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM limefan-service.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM lhm-sidecar.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningLimefanProcesses();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningLimefanProcesses();
  Result := True;
end;

function IsPawnIOInstalled(): Boolean;
begin
  Result :=
    RegKeyExists(HKLM64, 'SOFTWARE\PawnIO') or
    RegKeyExists(HKLM32, 'SOFTWARE\PawnIO') or
    RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\PawnIO');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ErrorCode: Integer;
begin
  if (CurStep = ssPostInstall) and (not WizardSilent) then
  begin
    if not IsPawnIOInstalled() then
    begin
      if MsgBox(
        'PawnIO driver was not detected on this system.'#13#10#13#10 +
        'limefan requires PawnIO to read motherboard sensors and control fans.'#13#10 +
        'Would you like to open https://pawnio.eu to download and install it now?',
        mbConfirmation,
        MB_YESNO
      ) = IDYES then
      begin
        ShellExec('open', 'https://pawnio.eu', '', '', SW_SHOW, ewNoWait, ErrorCode);
      end;
    end;
  end;
end;
