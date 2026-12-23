#define AppName "PhotoLite Viewer"
#define AppVersion "0.1.0"
#define AppExe "photolite.exe"

[Setup]
AppId={{4FCFF8C8-674C-4E8E-9F23-19A73B509AA4}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=PhotoLite
DefaultDirName={autopf}\PhotoLite Viewer
DefaultGroupName=PhotoLite Viewer
PrivilegesRequired=lowest
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
DisableProgramGroupPage=yes
OutputDir=..\target\installer
OutputBaseFilename=PhotoLite-Setup-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#AppExe}

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional shortcuts:"; Flags: unchecked
Name: "default-settings"; Description: "Open Windows Default apps so you can choose PhotoLite as your photo viewer"; Flags: checkedonce

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\PhotoLite Viewer"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\PhotoLite Viewer"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; Register a per-user ProgID and advertise formats to Windows Settings / Open With.
Root: HKCU; Subkey: "Software\Classes\PhotoLite.Image"; ValueType: string; ValueName: ""; ValueData: "PhotoLite image"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\PhotoLite.Image\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"
Root: HKCU; Subkey: "Software\Classes\PhotoLite.Image\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Player"; Flags: uninsdeletevalue

Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".jpg"; ValueData: ""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".jpeg"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".png"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".webp"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".bmp"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExe}\SupportedTypes"; ValueType: string; ValueName: ".qoi"; ValueData: ""

Root: HKCU; Subkey: "Software\PhotoLite\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "PhotoLite Viewer"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "A small native Windows photo viewer"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\{#AppExe},0"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".jpg"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".jpeg"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".png"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webp"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".bmp"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\PhotoLite\Capabilities\FileAssociations"; ValueType: string; ValueName: ".qoi"; ValueData: "PhotoLite.Image"
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "PhotoLite Viewer"; ValueData: "Software\PhotoLite\Capabilities"; Flags: uninsdeletevalue

; Add Open With entries but do not modify Windows 10's protected UserChoice defaults.
Root: HKCU; Subkey: "Software\Classes\.jpg\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.jpeg\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.png\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.webp\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.bmp\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.qoi\OpenWithProgids"; ValueType: string; ValueName: "PhotoLite.Image"; ValueData: ""; Flags: uninsdeletevalue

[Run]
Filename: "{sys}\explorer.exe"; Parameters: "ms-settings:defaultapps"; Description: "Choose PhotoLite in Windows Default apps"; Flags: postinstall shellexec skipifsilent; Tasks: default-settings
