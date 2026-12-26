; Tonaria per-user Windows installer (Inno Setup 6).
; Installs to %LOCALAPPDATA%\SolarStub\Tonaria without UAC elevation.
; Preserves config.toml on upgrades; built-in self-updater updates Tonaria.exe in place.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef ExeSource
  #define ExeSource "..\..\dist\Tonaria.exe"
#endif

[Setup]
AppId={{8F5E3B2A-7C41-4D9E-A8B2-6F1D9C3E5A71}
AppName=Tonaria
AppVersion={#AppVersion}
AppVerName=Tonaria {#AppVersion}
AppPublisher=SolarStub
AppPublisherURL=https://github.com/SolarStub/Tonaria
AppSupportURL=https://github.com/SolarStub/Tonaria/issues
AppUpdatesURL=https://github.com/SolarStub/Tonaria/releases
AppCopyright=Copyright (c) 2026 SolarStub (potato2236)
DefaultDirName={localappdata}\SolarStub\Tonaria
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\..\dist
OutputBaseFilename=TonariaSetup
SetupIconFile=..\assets\tonaria.ico
UninstallDisplayIcon={app}\Tonaria.exe
UninstallDisplayName=Tonaria
AppMutex=Local\Tonaria.SingleInstance
CloseApplications=yes
CloseApplicationsFilter=Tonaria.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Files]
Source: "{#ExeSource}"; DestDir: "{app}"; DestName: "Tonaria.exe"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Tonaria"; Filename: "{app}\Tonaria.exe"

[Run]
Filename: "{app}\Tonaria.exe"; Description: "{cm:LaunchProgram,Tonaria}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\Tonaria.old.exe"
Type: files; Name: "{app}\Tonaria.new.exe"
