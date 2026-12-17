// Only the desktop window of the exact installation being replaced qualifies.
// EnumWindows includes hidden tray windows, but not service processes.
var
  UpdateImage: String;
  ClosedCount: Integer;
  ExitMessage: Cardinal;
  CloseFailed: Boolean;

function DesktopMessage(Name: String): Cardinal;
  external 'RegisterWindowMessageW@user32.dll stdcall';
function RequestDesktopExit(Wnd: HWND; Msg, WP, LP: Cardinal): Boolean;
  external 'PostMessageW@user32.dll stdcall';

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
    // A normal close may ask the user or just hide the window. New clients
    // handle a dedicated request exactly like Exit from the tray menu.
    if (ExitMessage <> 0) and RequestDesktopExit(Wnd, ExitMessage, 0, 0) then begin
      if WaitForProcess(Process, 2500) = 0 then begin
        ClosedCount := ClosedCount + 1;
        Log('RCRemote: desktop exited normally for Setup.');
        Exit;
      end;
    end;
    // Older clients do not know the message. Keep the original process
    // handle throughout, including if the window disappeared during exit.
    if WaitForProcess(Process, 0) <> 0 then begin
      Log('RCRemote: closing an older or unresponsive desktop for Setup.');
      if not StopInstance(Process, 0) then
        Log(Format('RCRemote: desktop stop returned Windows error %d.', [DLLGetLastError]));
    end;
    if WaitForProcess(Process, 5000) = 0 then
      ClosedCount := ClosedCount + 1
    else begin
      Log('RCRemote: timed out waiting for the desktop instance.');
      CloseFailed := True;
    end;
  finally
    CloseHandle(Process);
  end;
end;

#ifndef LegacyMigration
procedure CloseInstalledDesktop(Path: String);
begin
  if not FileExists(Path) then Exit;
  UpdateImage := FullName(Path);
  ClosedCount := 0;
  CloseFailed := False;
  ExitMessage := DesktopMessage('RCRemote.QuitForSetup.v1');
  if not EnumWindows(CreateCallback(@CheckWindow), 0) or CloseFailed then
    RaiseException('RCRemote could not close the installed desktop. No files were replaced.');
  Log(Format('RCRemote: closed %d installed desktop instances before replacement.', [ClosedCount]));
end;
#endif
