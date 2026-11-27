; NurVoice setup for Windows (Inno Setup 6). Installs for the current user
; without administrator rights, as install.ps1 does:
;   - the programs in %LOCALAPPDATA%\Programs\NurVoice
;   - Start menu shortcut NurVoice with the AppUserModelID NurRobin.NurVoice
;     (notifications show under NurVoice only with it)
;   - starts the service with Windows (HKCU Run value NurVoice), on the first
;     installation only: an update keeps what the app's autostart switch says
;   - entry under Settings > Apps with the uninstaller
;
; Command line of the setup (besides Inno Setup's own /SILENT, /VERYSILENT,
; /SUPPRESSMSGBOXES, /DIR=...):
;   /NOSTART   start neither the service nor the app at the end
; Without it, the service and the app start after the installation, silent
; or not; the app's one-click update relies on that.
; Command line of the uninstaller (unins000.exe):
;   /PURGE     also delete the archive, the models, the settings and the
;              stored API keys; a silent uninstall otherwise keeps them
;
; Compiled by packaging/windows/make-setup.ps1 (Windows) or
; scripts/windows-cross.sh (Wine) from the folder make-zip.ps1 stages:
;   ISCC /DVersion=0.1.0 /DStage=<staged folder> /DRoot=<repository> /O<out> nurvoice.iss

#ifndef Version
  #error pass /DVersion=x.y.z
#endif
#ifndef Stage
  #error pass /DStage=<folder with the programs>
#endif
#ifndef Root
  #define Root "..\.."
#endif
; VersionInfoVersion takes digits only: 0.1.0-dev.5+abc -> 0.1.0
#ifdef Suffix
  #define SuffixPart "-" + Suffix
#else
  #define SuffixPart ""
#endif
#define NoBuild (Pos("+", Version) > 0 ? Copy(Version, 1, Pos("+", Version) - 1) : Version)
#define NumVersion (Pos("-", NoBuild) > 0 ? Copy(NoBuild, 1, Pos("-", NoBuild) - 1) : NoBuild)

[Setup]
AppId=NurVoice
AppName=NurVoice
AppVersion={#Version}
AppVerName=NurVoice {#Version}
AppPublisher=NurVoice
AppPublisherURL=https://github.com/NurRobin/NurVoice
VersionInfoVersion={#NumVersion}
VersionInfoProductVersion={#NumVersion}
VersionInfoProductTextVersion={#Version}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=
DefaultDirName={userpf}\NurVoice
DisableDirPage=auto
DisableProgramGroupPage=yes
DisableReadyPage=no
UsePreviousAppDir=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile={#Root}\LICENSE
SetupIconFile={#Root}\packaging\windows\nurvoice.ico
UninstallDisplayIcon={app}\nurvoice-ui.exe
UninstallDisplayName=NurVoice
; the setup stops NurVoice itself (PrepareToInstall), by the service's own
; shutdown first; the Restart Manager would ask about the window instead
CloseApplications=no
RestartApplications=no
WizardStyle=modern
ShowLanguageDialog=auto
Compression=lzma2/max
SolidCompression=yes
; build metadata (+sha) stays out of file names, as in the zip
OutputBaseFilename=NurVoice-{#NoBuild}{#SuffixPart}-Setup
SetupLogging=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "de"; MessagesFile: "compiler:Languages\German.isl"

[CustomMessages]
en.StartNurVoice=Start NurVoice
de.StartNurVoice=NurVoice starten
en.ForeignFolder=%1 already holds other files. Removing NurVoice later deletes its whole folder, so choose an empty or a new one.
de.ForeignFolder=%1 enthält schon andere Dateien. Beim Entfernen von NurVoice wird der ganze Ordner gelöscht, wähle deshalb einen leeren oder neuen.
en.AskArchive=Also delete the archive (recordings, transcripts, notes) in %1?
de.AskArchive=Auch das Archiv (Aufnahmen, Transkripte, Notizen) in %1 löschen?
en.AskModels=Also delete the downloaded speech models in %1?
de.AskModels=Auch die heruntergeladenen Sprachmodelle in %1 löschen?
en.AskSettings=Also delete the settings in %1 and the stored AI API keys?
de.AskSettings=Auch die Einstellungen in %1 und die gespeicherten KI-API-Schlüssel löschen?

[Files]
; install.ps1 and uninstall.ps1 belong to the zip; the setup has its own uninstaller
Source: "{#Stage}\*"; DestDir: "{app}"; Excludes: "install.ps1,uninstall.ps1"; Flags: ignoreversion recursesubdirs

[InstallDelete]
; left by an installation through install.ps1
Type: files; Name: "{app}\install.ps1"
Type: files; Name: "{app}\uninstall.ps1"

[Icons]
Name: "{autoprograms}\NurVoice"; Filename: "{app}\nurvoice-ui.exe"; WorkingDir: "{app}"; AppUserModelID: "NurRobin.NurVoice"

[Registry]
; the quoted path, as the app's own autostart switch writes it
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "NurVoice"; ValueData: """{app}\nurvoiced.exe"""; Flags: uninsdeletevalue; Check: FirstInstall
; the Apps entry install.ps1 made; the setup's own is NurVoice_is1
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Uninstall\NurVoice"; ValueType: none; Flags: deletekey

[Run]
Filename: "{app}\nurvoiced.exe"; WorkingDir: "{app}"; Flags: nowait runasoriginaluser; Check: MayStart
Filename: "{app}\nurvoice-ui.exe"; WorkingDir: "{app}"; Description: "{cm:StartNurVoice}"; Flags: postinstall nowait runasoriginaluser; Check: MayStart

[UninstallDelete]
Type: filesandordirs; Name: "{app}"

[Code]
var
  Upgrade: Boolean;

function FirstInstall: Boolean;
begin
  Result := not Upgrade;
end;

function CmdLineHasSwitch(const Name: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), Name) = 0 then
      Result := True;
end;

function MayStart: Boolean;
begin
  Result := not CmdLineHasSwitch('/NOSTART');
end;

{ Asks the running service to quit (it finishes its work first), then ends
  whatever of NurVoice still runs, so its files can be replaced. }
procedure StopNurVoice(const Dir: String);
var
  Code: Integer;
begin
  if FileExists(Dir + '\nurvoicectl.exe') then
  begin
    Exec(Dir + '\nurvoicectl.exe', 'shutdown', Dir, SW_HIDE, ewWaitUntilTerminated, Code);
    Sleep(1500);
  end;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM nurvoice-ui.exe /IM nurvoiced.exe /IM nurvoice-asr.exe /IM nurvoice-asr-vulkan.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(500);
end;

function InitializeSetup: Boolean;
begin
  Upgrade := RegKeyExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\NurVoice_is1')
    or RegKeyExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\NurVoice');
  Result := True;
end;

{ The uninstaller removes the program folder with everything in it. So the
  setup only goes into a folder that is new, empty or NurVoice's already:
  never into one that holds someone's own files (the folder page, /DIR=). }
function ForeignFolder(const Dir: String): Boolean;
var
  Rec: TFindRec;
begin
  Result := False;
  if FileExists(Dir + '\nurvoiced.exe') or FileExists(Dir + '\nurvoice-ui.exe') then
    Exit;
  if FindFirst(Dir + '\*', Rec) then
  begin
    try
      repeat
        if (Rec.Name <> '.') and (Rec.Name <> '..') then
          Result := True;
      until Result or not FindNext(Rec);
    finally
      FindClose(Rec);
    end;
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  { a silent setup has nobody to answer a message: PrepareToInstall ends it instead }
  if (CurPageID = wpSelectDir) and not WizardSilent and ForeignFolder(WizardDirValue) then
  begin
    MsgBox(FmtMessage(CustomMessage('ForeignFolder'), [WizardDirValue]), mbError, MB_OK);
    Result := False;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  if ForeignFolder(ExpandConstant('{app}')) then
  begin
    Result := FmtMessage(CustomMessage('ForeignFolder'), [ExpandConstant('{app}')]);
    Exit;
  end;
  StopNurVoice(ExpandConstant('{app}'));
  Result := '';
end;

function InitializeUninstall: Boolean;
begin
  StopNurVoice(ExpandConstant('{app}'));
  Result := True;
end;

function Purge: Boolean;
begin
  Result := CmdLineHasSwitch('/PURGE');
end;

{ The answer that keeps the data is the default; a silent uninstall keeps it
  unless /PURGE was given. }
function Confirm(const Question: String): Boolean;
begin
  if Purge then
    Result := True
  else if UninstallSilent then
    Result := False
  else
    Result := MsgBox(Question, mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
end;

procedure DeleteArchive(const Data: String);
var
  Rec: TFindRec;
begin
  if FindFirst(Data + '\*', Rec) then
  begin
    try
      repeat
        if (Rec.Name <> '.') and (Rec.Name <> '..') and (Rec.Name <> 'models') and (Rec.Name <> 'models-bench') then
        begin
          if Rec.Attributes and FILE_ATTRIBUTE_DIRECTORY <> 0 then
            DelTree(Data + '\' + Rec.Name, True, True, True)
          else
            DeleteFile(Data + '\' + Rec.Name);
        end;
      until not FindNext(Rec);
    finally
      FindClose(Rec);
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data, Config: String;
  Code: Integer;
begin
  if CurUninstallStep <> usPostUninstall then
    exit;
  Data := ExpandConstant('{localappdata}\NurVoice');
  Config := ExpandConstant('{userappdata}\NurVoice');
  if DirExists(Data) then
  begin
    if Confirm(FmtMessage(CustomMessage('AskArchive'), [Data])) then
      DeleteArchive(Data);
    if DirExists(Data + '\models') and Confirm(FmtMessage(CustomMessage('AskModels'), [Data + '\models'])) then
    begin
      DelTree(Data + '\models', True, True, True);
      DelTree(Data + '\models-bench', True, True, True);
    end;
    { only removed when empty }
    RemoveDir(Data);
  end;
  if DirExists(Config) and Confirm(FmtMessage(CustomMessage('AskSettings'), [Config])) then
  begin
    DelTree(Config, True, True, True);
    { API keys are generic credentials of the service "nurvoice" (target name.nurvoice) }
    Exec(ExpandConstant('{cmd}'), '/C for /f "tokens=2" %t in (''cmdkey /list ^| findstr /e ".nurvoice"'') do @cmdkey /delete:%t',
      '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;
