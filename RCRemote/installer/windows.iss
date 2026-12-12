#ifndef AppVersion
  #error "Pass the RCRemote release version with /DAppVersion."
#endif
#ifndef AppExe
  #error "Pass the desktop executable's absolute path with /DAppExe."
#endif

#ifndef UpdaterExe
  #error "Pass the native update helper path with /DUpdaterExe."
#endif

[Setup]
AppId={{01A24BC1-9389-71B4-AD44-5708DBE4B0CE}
AppName=RCRemote
AppVersion={#AppVersion}
VersionInfoVersion={#AppVersion}
AppPublisher=Computerization
AppPublisherURL=https://github.com/Computerization/RCRemote
DefaultDirName={localappdata}\Programs\RCRemote
DefaultGroupName=RCRemote
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayIcon={app}\rcr.exe
SetupIconFile=..\bins\app\app.ico
OutputBaseFilename=rcr-windows-x64-setup
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
CloseApplicationsFilter=rcr.exe
RestartApplications=no
SetupLogging=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#UpdaterExe}"; DestDir: "{app}"; DestName: "rcr-updater.exe"; Flags: ignoreversion
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "rcr.exe"; Flags: ignoreversion

[Icons]
Name: "{group}\RCRemote"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\RCRemote"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\rcr.exe"; Description: "{cm:LaunchProgram,RCRemote}"; Flags: nowait postinstall skipifsilent

[Code]
// Older updaters pass /NOCLOSEAPPLICATIONS and exit only the requesting GUI.
// Limit cleanup to other RCRemote GUI windows on this interactive desktop,
// at this exact install path, during a verified per-user update transaction.
var
  UpdateImage: String;
  ClosedCount: Integer;

function EnumWindows(Callback: LongWord; Param: LongWord): Boolean;
  external 'EnumWindows@user32.dll stdcall';
function GetWindowThreadProcessId(Wnd: HWND; var Pid: Cardinal): Cardinal;
  external 'GetWindowThreadProcessId@user32.dll stdcall';
function WindowText(Wnd: HWND; Text: String; Count: Integer): Integer;
  external 'GetWindowTextW@user32.dll stdcall';
function OpenProcess(Access: Cardinal; Inherit: Boolean; Pid: Cardinal): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function ImageName(Process: THandle; Flags: Cardinal; Name: String; var Size: Cardinal): Boolean;
  external 'QueryFullProcessImageNameW@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';
function StopInstance(Process: THandle; ExitCode: Cardinal): Boolean;
  external 'TerminateProcess@kernel32.dll stdcall';
function WaitForProcess(Process: THandle; Milliseconds: Cardinal): Cardinal;
  external 'WaitForSingleObject@kernel32.dll stdcall';

function GetLongPath(Input, Output: String; Size: Cardinal): Cardinal;
  external 'GetLongPathNameW@kernel32.dll stdcall';

function FullName(Path: String): String;
var
  N: Cardinal;
begin
  SetLength(Result, 32768);
  N := GetLongPath(Path, Result, Length(Result));
  if (N > 0) and (N < 32768) then SetLength(Result, N)
  else Result := Path;
end;

function CheckWindow(Wnd: HWND; Param: LongWord): Integer;
var
  Title, Image: String;
  Pid, CheckPid, Size: Cardinal;
  Process: THandle;
  N: Integer;
begin
  Result := 1;
  SetLength(Title, 64);
  N := WindowText(Wnd, Title, Length(Title));
  SetLength(Title, N);
  if Title <> 'RCRemote' then Exit;
  if GetWindowThreadProcessId(Wnd, Pid) = 0 then Exit;
  // Query and act on one handle so a recycled PID cannot change the target.
  Process := OpenProcess($00101001, False, Pid);
  if Process = 0 then Exit;
  try
    Size := 32768;
    SetLength(Image, Size);
    if not ImageName(Process, 0, Image, Size) then Exit;
    SetLength(Image, Size);
    if CompareText(FullName(Image), UpdateImage) <> 0 then Exit;
    if (GetWindowThreadProcessId(Wnd, CheckPid) = 0) or (CheckPid <> Pid) then Exit;
    if StopInstance(Process, 0) then begin
      if WaitForProcess(Process, 5000) = 0 then
        ClosedCount := ClosedCount + 1
      else Log('RCRemote: timed out waiting for the desktop instance.');
    end;
  finally
    CloseHandle(Process);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Stage, Backup: String;
begin
  Result := '';
  if not WizardSilent or (GetEnv('RCR_UPDATE_DIR') = '') then Exit;
  UpdateImage := FullName(ExpandConstant('{app}\rcr.exe'));
  Stage := FullName(GetEnv('RCR_UPDATE_DIR'));
  Backup := FullName(GetEnv('RCR_UPDATE_BACKUP'));
  if (CompareText(FullName(GetEnv('RCR_UPDATE_CURRENT')), UpdateImage) <> 0) or
     (CompareText(ExtractFileDir(Stage), ExtractFileDir(UpdateImage)) <> 0) or
     (Pos('.rcr-update-', ExtractFileName(Stage)) <> 1) or
     (CompareText(Backup, Stage + '.exe') <> 0) or
     (CompareText(FullName(ExpandConstant('{srcexe}')), Stage + '\rcr-windows-x64-setup.exe') <> 0) or
     not FileExists(Stage + '\armed') or not FileExists(Backup) or not FileExists(UpdateImage) then Exit;
  if CompareText(GetSHA256OfFile(Backup), GetSHA256OfFile(UpdateImage)) <> 0 then begin
    Result := 'RCRemote changed after update preparation. Please retry.';
    Exit;
  end;
  ClosedCount := 0;
  EnumWindows(CreateCallback(@CheckWindow), 0);
  Log(Format('RCRemote: closed %d additional desktop instances.', [ClosedCount]));
end;
