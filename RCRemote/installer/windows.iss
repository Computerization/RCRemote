#ifndef AppVersion
  #error "Pass the RCRemote release version with /DAppVersion."
#endif
#ifndef AppExe
  #error "Pass the portable release executable's absolute path with /DAppExe."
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

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "rcr.exe"; Flags: ignoreversion

[Icons]
Name: "{group}\RCRemote"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\RCRemote"; Filename: "{app}\rcr.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\rcr.exe"; Description: "{cm:LaunchProgram,RCRemote}"; Flags: nowait postinstall skipifsilent
