#ifndef AppVersion
  #error "Pass /DAppVersion."
#endif
#ifndef AppExe
  #error "Pass /DAppExe."
#endif
#ifndef UpdaterExe
  #error "Pass /DUpdaterExe."
#endif
#ifndef InstallName
  #define InstallName "RCRemote"
#endif
#ifndef InstallId
  #define InstallId "{{01A24BC1-9389-71B4-AD44-5708DBE4B0CE}"
#endif
#ifdef LegacyMigration
[Setup]
AppId={#InstallId}
AppName={#InstallName}
AppVersion={#AppVersion}
VersionInfoVersion={#AppVersion}
AppPublisher=Computerization
AppPublisherURL=https://github.com/Computerization/RCRemote
DefaultDirName={localappdata}\Programs\{#InstallName}
DefaultGroupName={#InstallName}
UsePreviousAppDir=no
#ifdef LegacyFixture
Uninstallable=no
CreateUninstallRegKey=no
#endif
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
Source: "..\bins\app\native\fsr1\license.txt"; DestDir: "{app}\licenses"; DestName: "AMD-FidelityFX-FSR1.txt"; Flags: ignoreversion

#ifndef LegacyFixture
[Icons]
Name: "{group}\{#InstallName}"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\{#InstallName}"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"; Tasks: desktopicon
#endif

[InstallDelete]
; Normal startup now supports both drag/drop and elevated-window input.
Type: files; Name: "{commonprograms}\{#InstallName} (standard permissions).lnk"

[UninstallDelete]
Type: files; Name: "{app}\rcr-machine-migration"
Type: files; Name: "{app}\rcr-machine-migrated"

[Code]
// Older updaters pass /NOCLOSEAPPLICATIONS and exit only the requesting GUI.
// The legacy helper still verifies and starts the desktop from this path.
#include "desktop-close.iss"

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Stage, Backup: String;
begin
  Result := 'This bridge is for an in-app upgrade. For a fresh installation, use the RCRemote machine Setup.';
  if IsAdminLoggedOn or not WizardSilent or (GetEnv('RCR_UPDATE_DIR') = '') then Exit;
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
  Result := '';
  ClosedCount := 0;
  EnumWindows(CreateCallback(@CheckWindow), 0);
  Log(Format('RCRemote: closed %d additional desktop instances.', [ClosedCount]));
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if (Step = ssInstall) and not SaveStringToFile(ExpandConstant('{app}\rcr-machine-migration'), '1', False) then
    RaiseException('Could not record the RCRemote machine migration.');
end;

#else
#define BridgeScript SourcePath + "secure-desktop.ps1"
#define BridgeHash GetSHA256OfFile(BridgeScript)
#define AppHash GetSHA256OfFile(AppExe)
#define UpdaterHash GetSHA256OfFile(UpdaterExe)

[Setup]
AppId={#InstallId}
AppName={#InstallName}
AppVersion={#AppVersion}
VersionInfoVersion={#AppVersion}
AppPublisher=Computerization
AppPublisherURL=https://github.com/Computerization/RCRemote
DefaultDirName={commonpf64}\{#InstallName}
UsePreviousAppDir=yes
DisableDirPage=auto
AllowUNCPath=no
AllowRootDirectory=no
DefaultGroupName={#InstallName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayIcon={app}\rcr.exe
SetupIconFile=..\bins\app\app.ico
OutputBaseFilename=rcr-windows-x64-machine-setup
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
SetupMutex=Global\{#InstallName}-machine-setup
; Setup replaces the desktop in its own transaction. Do not ask Restart Manager
; to close the same image again after the verified replacement.
CloseApplications=no
RestartApplications=no
SetupLogging=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "ffmpeg"; Description: "Install FFmpeg Essentials for full-chroma video (Gyan, GPLv3+, distributed separately by WinGet)"

[Files]
Source: "{#BridgeScript}"; Flags: dontcopy
; This only ships the pinned package. Installing it requires a separate user action.
Source: "virtual-display\MttVDD.inf"; DestDir: "{app}\virtual-display"; Flags: ignoreversion
Source: "virtual-display\MttVDD.cat"; DestDir: "{app}\virtual-display"; Flags: ignoreversion
Source: "virtual-display\MttVDD.dll"; DestDir: "{app}\virtual-display"; Flags: ignoreversion
Source: "virtual-display\LICENSE.txt"; DestDir: "{app}\licenses"; DestName: "Virtual-Display-Driver.txt"; Flags: ignoreversion
Source: "{#AppExe}"; DestName: "rcr.exe"; Flags: dontcopy
Source: "{#UpdaterExe}"; DestName: "rcr-updater.exe"; Flags: dontcopy
Source: "..\bins\app\native\fsr1\license.txt"; DestDir: "{app}\licenses"; DestName: "AMD-FidelityFX-FSR1.txt"; Flags: ignoreversion

[Icons]
Name: "{commonprograms}\{#InstallName}"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"
Name: "{commondesktop}\{#InstallName}"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\rcr-updater.exe"; Parameters: "--install-ffmpeg"; WorkingDir: "{app}"; StatusMsg: "Checking FFmpeg Essentials for full-chroma video..."; Flags: skipifsilent runasoriginaluser waituntilterminated; Tasks: ffmpeg
Filename: "{app}\rcr-updater.exe"; Parameters: "--launch-installed"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,RCRemote}"; Flags: postinstall skipifsilent runasoriginaluser nowait; Check: CanLaunchOriginalUser

[InstallDelete]
; Normal startup now supports both drag/drop and elevated-window input.
Type: files; Name: "{commonprograms}\{#InstallName} (standard permissions).lnk"

[UninstallDelete]
Type: dirifempty; Name: "{app}"

[Code]
const
  BridgeHash = '{#BridgeHash}';

type
  TSecurityAttributes = record
    Length: Cardinal;
    Descriptor: LongWord;
    Inherit: Integer;
  end;
  TFileInfo = array[0..12] of Cardinal;

var
  ReadyEvent, AcceptEvent, RejectEvent, RollbackEvent, TransactionLock: THandle;
  ScriptPath, UpdateToken, SessionAccount, EnrollSid, UninstallScriptHash: String;
  PendingRollback, InstallFailed: Boolean;
  StagePins: array of THandle;

function ConvertDescriptor(Sddl: String; Revision: Cardinal; var SD: LongWord;
  Size: LongWord): Boolean;
  external 'ConvertStringSecurityDescriptorToSecurityDescriptorW@advapi32.dll stdcall';
function ReleaseMemory(Ptr: LongWord): LongWord;
  external 'LocalFree@kernel32.dll stdcall';
function CreateEvent(var SA: TSecurityAttributes; Manual, Initial: Boolean; Name: String): THandle;
  external 'CreateEventW@kernel32.dll stdcall';
function CreateMutex(var SA: TSecurityAttributes; Initial: Boolean; Name: String): THandle;
  external 'CreateMutexW@kernel32.dll stdcall';
function SignalEvent(Event: THandle): Boolean;
  external 'SetEvent@kernel32.dll stdcall';
function WaitEvents(Count: Cardinal; var Events: THandle; All: Boolean; Timeout: Cardinal): Cardinal;
  external 'WaitForMultipleObjects@kernel32.dll stdcall';
function WaitEvent(Event: THandle; Timeout: Cardinal): Cardinal;
  external 'WaitForSingleObject@kernel32.dll stdcall';
#include "desktop-close.iss"
function OpenPinnedFile(Name: String; Access, Share, SA, Mode, Flags, Template: Cardinal): THandle;
  external 'CreateFileW@kernel32.dll stdcall';
function ReadFileInfo(Handle: THandle; var Info: TFileInfo): Boolean;
  external 'GetFileInformationByHandle@kernel32.dll stdcall';
function GetDriveType(Root: String): Cardinal;
  external 'GetDriveTypeW@kernel32.dll stdcall';
function GetCurrentProcessId: Cardinal;
  external 'GetCurrentProcessId@kernel32.dll stdcall';
function ProcessIdToSessionId(Pid: Cardinal; var Session: Cardinal): Boolean;
  external 'ProcessIdToSessionId@kernel32.dll stdcall';
function WtsQuery(Server, Session, Info: Cardinal; var Buffer: LongWord; var Size: Cardinal): Boolean;
  external 'WTSQuerySessionInformationW@wtsapi32.dll stdcall';
procedure WtsFree(Buffer: LongWord);
  external 'WTSFreeMemory@wtsapi32.dll stdcall';
function CopyWide(Dest: String; Source: LongWord; Count: Integer): LongWord;
  external 'lstrcpynW@kernel32.dll stdcall';

function SwitchValue(Prefix: String): String;
var
  I: Integer;
  Arg: String;
begin
  Result := '';
  for I := 1 to ParamCount do begin
    Arg := ParamStr(I);
    if CompareText(Copy(Arg, 1, Length(Prefix)), Prefix) = 0 then
      Result := Copy(Arg, Length(Prefix) + 1, Length(Arg));
  end;
end;

var
  TasksShown: Boolean;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID <> wpSelectTasks) or TasksShown then Exit;
  TasksShown := True;
  // An old unchecked choice must not clear the interactive FFmpeg default.
  // Leave unattended upgrades and explicit task selections alone.
  if not WizardSilent and (SwitchValue('/TASKS=') = '') and
     (SwitchValue('/MERGETASKS=') = '') and (SwitchValue('/LOADINF=') = '') then
    WizardSelectTasks('ffmpeg');
end;

function HasOnly(Value, Alphabet: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to Length(Value) do
    if Pos(Value[I], Alphabet) = 0 then Exit;
  Result := True;
end;

function WtsString(Session, Info: Cardinal): String;
var
  Buffer, Size: Cardinal;
begin
  Result := '';
  if not WtsQuery(0, Session, Info, Buffer, Size) then Exit;
  try
    if (Size >= 2) and (Size <= 1024) then begin
      SetLength(Result, Size div 2);
      CopyWide(Result, Buffer, Size div 2);
      SetLength(Result, Size div 2 - 1);
    end;
  finally
    WtsFree(Buffer);
  end;
end;

function AccountInSession: String;
var
  Session: Cardinal;
  Account, Domain: String;
begin
  Result := '';
  if not ProcessIdToSessionId(GetCurrentProcessId, Session) or (Session = 0) then Exit;
  Account := WtsString(Session, 5);
  Domain := WtsString(Session, 7);
  if Account <> '' then begin
    Result := Account;
    if Domain <> '' then Result := Domain + '\' + Account;
  end;
end;

function NewEvent(Suffix: String): THandle;
var
  SA: TSecurityAttributes;
  AlreadyExists: Boolean;
  VoteRights: String;
begin
  // Local session only. The events carry readiness votes, never paths or commands.
  SA.Length := SizeOf(SA);
  SA.Inherit := 0;
  VoteRights := '0x100000';
  if (Suffix = '-accept') or (Suffix = '-reject') then VoteRights := '0x100002';
  if not ConvertDescriptor('O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;' +
    VoteRights + ';;;IU)S:(ML;;NW;;;ME)', 1, SA.Descriptor, 0) then
    RaiseException('Could not allocate the update event descriptor.');
  try
    Result := CreateEvent(SA, True, False, 'Local\RCRemote-update-' + UpdateToken + Suffix);
    AlreadyExists := DLLGetLastError = 183;
    if AlreadyExists and (Result <> 0) then begin
      CloseHandle(Result);
      Result := 0;
    end;
    if Result = 0 then RaiseException('Could not create a new update event.');
  finally
    ReleaseMemory(SA.Descriptor);
  end;
end;

procedure LockTransaction;
var
  SA: TSecurityAttributes;
  AlreadyExists: Boolean;
begin
  if TransactionLock <> 0 then Exit;
  SA.Length := SizeOf(SA);
  SA.Inherit := 0;
  if not ConvertDescriptor('O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)', 1, SA.Descriptor, 0) then
    RaiseException('Could not allocate the setup lock descriptor.');
  try
    TransactionLock := CreateMutex(SA, False, 'Global\{#InstallName}-machine-transaction');
    AlreadyExists := DLLGetLastError = 183;
    if AlreadyExists and (TransactionLock <> 0) then begin
      CloseHandle(TransactionLock);
      TransactionLock := 0;
    end;
    if TransactionLock = 0 then RaiseException('Another RCRemote setup operation holds the lock.');
  finally
    ReleaseMemory(SA.Descriptor);
  end;
end;

function HexArgument(Value: String): String;
var
  I: Integer;
begin
  Result := '';
  for I := 1 to Length(Value) do
    Result := Result + Format('%.4x', [Ord(Value[I])]);
end;

function PinPath(Path: String; Directory: Boolean): THandle;
var
  Info: TFileInfo;
  Flags, Share: Cardinal;
begin
  Flags := $00200000; // FILE_FLAG_OPEN_REPARSE_POINT
  Share := 1;
  if Directory then begin
    Flags := Flags or $02000000; // FILE_FLAG_BACKUP_SEMANTICS
    Share := 3;
  end;
  Result := OpenPinnedFile(Path, $80000000, Share, 0, 3, Flags, 0);
  if Result = $FFFFFFFF then RaiseException('Could not pin the RCRemote Setup resource: ' + Path);
  if not ReadFileInfo(Result, Info) or ((Info[0] and $400) <> 0) or
    (((Info[0] and $10) <> 0) <> Directory) or (not Directory and (Info[10] <> 1)) then begin
    CloseHandle(Result);
    RaiseException('Unexpected reparse point or resource type: ' + Path);
  end;
end;

procedure PinStagePath;
var
  Root, Stage: String;
  Size: Integer;
begin
  if GetArrayLength(StagePins) <> 0 then Exit;
  Stage := ExpandConstant('{tmp}');
  Root := ExtractFileDrive(Stage) + '\';
  if (Length(Root) <> 3) or (GetDriveType(Root) <> 3) then
    RaiseException('RCRemote Setup needs a local fixed-disk temporary directory.');
  while True do begin
    Size := GetArrayLength(StagePins);
    SetArrayLength(StagePins, Size + 1);
    StagePins[Size] := PinPath(Stage, True);
    if CompareText(Stage, Root) = 0 then Break;
    Stage := ExtractFileDir(Stage);
    if Stage = '' then RaiseException('Could not resolve the RCRemote Setup temporary directory.');
  end;
end;

procedure CloseStagePins;
var
  I: Integer;
begin
  for I := 0 to GetArrayLength(StagePins) - 1 do
    if StagePins[I] <> 0 then CloseHandle(StagePins[I]);
end;

function BundledBridgeForUninstall: String;
var
  Body: AnsiString;
begin
  Body := '';
#define BridgeInput
#define BridgeLine
#sub EmitBridgeLine
  #define BridgeLine FileRead(BridgeInput)
  #emit "  Body := Body + '" + StringChange(BridgeLine, "'", "''") + "' + #13#10;"
#endsub
#for {BridgeInput = FileOpen(BridgeScript); BridgeInput && !FileEof(BridgeInput); ""} EmitBridgeLine
#if BridgeInput
  #expr FileClose(BridgeInput)
#endif
  Result := ExpandConstant('{tmp}\uninstall-bridge.ps1');
  UninstallScriptHash := GetSHA256OfString(Body);
  if not SaveStringToFile(Result, Body, False) then
    RaiseException('Could not extract the bundled bridge uninstaller.');
end;

function RunBridge(Action, Script: String): Boolean;
var
  Args, Line: String;
  ExitCode, I: Integer;
  Output: TExecOutput;
  ScriptPin: THandle;
begin
  Result := False;
  if not FileExists(Script) then Exit;
  ScriptPin := PinPath(Script, False);
  try
    if Action = 'Uninstall' then begin
      if CompareText(GetSHA256OfFile(Script), UninstallScriptHash) <> 0 then Exit;
    end else if CompareText(GetSHA256OfFile(Script), BridgeHash) <> 0 then Exit;
    Args := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + Script +
      '" -Action ' + Action + ' -InstallName "{#InstallName}"' +
      ' -InstallDirHex ' + HexArgument(ExpandConstant('{app}'));
    if Action = 'Install' then begin
      Args := Args + ' -PayloadDir "' + ExpandConstant('{tmp}') + '"';
      Line := HexArgument(SessionAccount);
      if Line <> '' then Args := Args + ' -AccountHex ' + Line;
      if EnrollSid <> '' then Args := Args + ' -UserSid ' + EnrollSid;
    end;
    if not ExecAndCaptureOutput(ExpandConstant('{sysnative}\WindowsPowerShell\v1.0\powershell.exe'),
      Args, ExpandConstant('{sysnative}'), SW_HIDE, ewWaitUntilTerminated, ExitCode, Output) then Exit;
    for I := 0 to GetArrayLength(Output.StdOut) - 1 do Log(Output.StdOut[I]);
    for I := 0 to GetArrayLength(Output.StdErr) - 1 do Log(Output.StdErr[I]);
    Result := (ExitCode = 0) and not Output.Error;
  finally
    CloseHandle(ScriptPin);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  PreviousDir, Root, ExpectedHash, InstalledExe: String;
begin
  Result := 'Choose a folder on a local fixed drive, for example D:\RCRemote.';
  Root := ExtractFileDrive(WizardDirValue) + '\';
  if (Length(Root) <> 3) or (GetDriveType(Root) <> 3) or
     (Length(WizardDirValue) <= Length(Root)) then Exit;
  LockTransaction;
  // /DIR overrides Inno's previous directory even when the page is hidden.
  if RegQueryStringValue(HKLM64, ExpandConstant(
    'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#InstallId}_is1'),
    'InstallLocation', PreviousDir) and
    (CompareText(RemoveBackslashUnlessRoot(PreviousDir), WizardDirValue) <> 0) then begin
    Result := 'Upgrade RCRemote in ' + PreviousDir + ' or uninstall it before choosing a different folder.';
    Exit;
  end;
  ExpectedHash := SwitchValue('/RCREXPECTEDSHA256=');
  if ExpectedHash <> '' then begin
    InstalledExe := AddBackslash(WizardDirValue) + 'rcr.exe';
    Result := 'The installed RCRemote changed before the background update.';
    if (Length(ExpectedHash) <> 64) or not HasOnly(ExpectedHash, '0123456789abcdefABCDEF') or
       not FileExists(InstalledExe) or (CompareText(GetSHA256OfFile(InstalledExe), ExpectedHash) <> 0) then Exit;
  end;
  PinStagePath;
  Result := 'RCRemote could not validate the installation. For a new install, choose a new folder ' +
    'directly on a local fixed drive (for example D:\RCRemote) or under Program Files. See the Setup log.';
  ExtractTemporaryFile('secure-desktop.ps1');
  ScriptPath := ExpandConstant('{tmp}\secure-desktop.ps1');
  if not RunBridge('Prepare', ScriptPath) then Exit;
  UpdateToken := SwitchValue('/RCRUPDATE=');
  if UpdateToken <> '' then begin
    if (Length(UpdateToken) <> 14) or (UpdateToken[5] <> '-') or (UpdateToken[10] <> '-') or
       not HasOnly(UpdateToken, '23456789ABCDEFGHJKLMNPQRSTUVWXYZ-') then
      RaiseException('Invalid RCRemote update token.');
    ReadyEvent := NewEvent('-ready');
    AcceptEvent := NewEvent('-accept');
    RejectEvent := NewEvent('-reject');
    RollbackEvent := NewEvent('-rollback');
  end;
  SessionAccount := AccountInSession;
  EnrollSid := SwitchValue('/RCRUSERSID=');
  if (EnrollSid <> '') and not HasOnly(EnrollSid, 'S-0123456789') then
    RaiseException('Invalid RCRemote enrollment SID.');
  Result := '';
end;

procedure CurStepChanged(Step: TSetupStep);
var
  Votes: array[0..1] of THandle;
  Verdict, WaitError: Cardinal;
  Accepted: Boolean;
  DesktopPin, UpdaterPin: THandle;
begin
  if Step = ssInstall then begin
    ExtractTemporaryFile('rcr.exe');
    ExtractTemporaryFile('rcr-updater.exe');
    DesktopPin := PinPath(ExpandConstant('{tmp}\rcr.exe'), False);
    try
      UpdaterPin := PinPath(ExpandConstant('{tmp}\rcr-updater.exe'), False);
      try
        if CompareText(GetSHA256OfFile(ExpandConstant('{tmp}\rcr.exe')), '{#AppHash}') <> 0 then
          RaiseException('The bundled RCRemote desktop did not match its build checksum.');
        if CompareText(GetSHA256OfFile(ExpandConstant('{tmp}\rcr-updater.exe')), '{#UpdaterHash}') <> 0 then
          RaiseException('The bundled RCRemote updater did not match its build checksum.');
        CloseInstalledDesktop(ExpandConstant('{app}\rcr.exe'));
        PendingRollback := True;
        if not RunBridge('Install', ScriptPath) then RaiseException('RCRemote machine installation failed.');
      finally
        CloseHandle(UpdaterPin);
      end;
    finally
      CloseHandle(DesktopPin);
    end;
  end;
  if Step <> ssPostInstall then Exit;
  Accepted := False;
  try
    if ReadyEvent <> 0 then begin
      Votes[0] := AcceptEvent;
      Votes[1] := RejectEvent;
      if not SignalEvent(ReadyEvent) then
        RaiseException(Format('Could not signal RCRemote desktop startup readiness (Windows error %d).', [DLLGetLastError]));
      Log('RCRemote is waiting for a desktop startup vote.');
      Verdict := WaitEvents(2, Votes[0], False, 120000);
      WaitError := DLLGetLastError;
      case Verdict of
        0: Log('RCRemote desktop startup vote accepted.');
        1: RaiseException('RCRemote desktop startup vote rejected. Restoring the previous installation.');
        258: RaiseException('Timed out waiting for the RCRemote desktop startup vote. Restoring the previous installation.');
        $FFFFFFFF: RaiseException(Format('The RCRemote desktop startup vote wait failed (Windows error %d).', [WaitError]));
      else
        RaiseException(Format('Unexpected RCRemote desktop startup vote wait result (%d).', [Verdict]));
      end;
      Accepted := True;
    end;
    if not RunBridge('Commit', ScriptPath) then RaiseException('RCRemote could not commit the installation.');
    PendingRollback := False;
  except
    InstallFailed := True;
    if Accepted and SignalEvent(RollbackEvent) then WaitEvent(RejectEvent, 20000);
    PendingRollback := not RunBridge('Rollback', ScriptPath);
    if PendingRollback then Log('RCRemote rollback is pending.')
    else Log('RCRemote rollback completed.');
    RaiseException(GetExceptionMessage);
  end;
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if InstallFailed then Result := 20;
end;

function CanLaunchOriginalUser: Boolean;
begin
  Result := (UpdateToken = '') and not InstallFailed;
end;

procedure DeinitializeSetup;
begin
  if PendingRollback and not RunBridge('Rollback', ScriptPath) then
    Log('Automatic rollback is pending. The next Setup will retry from the protected backup.');
  if ReadyEvent <> 0 then CloseHandle(ReadyEvent);
  if AcceptEvent <> 0 then CloseHandle(AcceptEvent);
  if RejectEvent <> 0 then CloseHandle(RejectEvent);
  if RollbackEvent <> 0 then CloseHandle(RollbackEvent);
  if TransactionLock <> 0 then CloseHandle(TransactionLock);
  CloseStagePins;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step <> usUninstall then Exit;
  LockTransaction;
  PinStagePath;
  if not RunBridge('Uninstall', BundledBridgeForUninstall) then
    RaiseException('RCRemote could not remove the machine installation. Close RCRemote and retry.');
end;

procedure DeinitializeUninstall;
begin
  if TransactionLock <> 0 then CloseHandle(TransactionLock);
  CloseStagePins;
end;
#endif
