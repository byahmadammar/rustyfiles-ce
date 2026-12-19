; RustyFiles CE Stable — Inno Setup Installer Script (Stage 1 Draft / Uncompiled until ISCC.exe Stage 2 Gate)
; Per-user non-elevated installation strictly isolated from Upstream RustyFiles and Portable CE copies.
; Zero SmartScreen bypass instructions; all 6 actual shipped executable targets included.

#define MyAppName "RustyFiles CE"
#define MyAppVersion "1.3.0"
#define MyAppPublisher "byahmadammar"
#define MyAppURL "https://github.com/byahmadammar/rustyfiles-ce"
#define MyAppExeName "rustyfiles.exe"
#define MyAppAUMID "ByAhmadAmmar.RustyFilesCE"
#define BuildDir "..\..\target\release"

[Setup]
AppId={{8D6E4A21-7C39-4F0B-9B42-C1E8A7F53D90}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={localappdata}\RustyFilesCE\app
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline
OutputDir=..\..\packaging\inno\output
OutputBaseFilename=RustyFilesCE-{#MyAppVersion}-Setup-x64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "arabic"; MessagesFile: "compiler:Languages\Arabic.isl"

[CustomMessages]
english.KeepDataTitle=Keep User Data?
english.KeepDataPrompt=Do you want to delete RustyFiles CE settings and caches under %LOCALAPPDATA%\RustyFilesCE?%n%nNote: Unresolved transfer recovery journals in Recovery\ are ALWAYS protected and will never be deleted silently.
arabic.KeepDataTitle=الاحتفاظ ببيانات المستخدم؟
arabic.KeepDataPrompt=هل تريد حذف إعدادات وذاكرة RustyFiles CE المؤقتة داخل %LOCALAPPDATA%\RustyFilesCE؟%n%nملاحظة: سجلات الاسترداد غير المحلولة في مجلد Recovery محمية دائماً ولن يتم حذفها بصمت.
english.RecoveryProtected=Unresolved copy/move/rename recovery records were detected in:%n%1%n%nThe Recovery\ folder has been preserved so no in-flight user data is lost.
arabic.RecoveryProtected=تم العثور على سجلات استرداد غير محلولة في:%n%1%n%nتم الحفاظ على مجلد Recovery لحماية بياناتك من الفقدان.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Exact 6 shipped executable targets (including rustyfiles_dialog.dll)
Source: "{#BuildDir}\rustyfiles.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\directlook.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\rustyfiles-launcher.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\rustyfiles-elevated.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\rustyfiles-shellguard.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\rustyfiles_dialog.dll"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; AppUserModelID: "{#MyAppAUMID}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon; AppUserModelID: "{#MyAppAUMID}"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  EXIT_UNRESOLVED_RECOVERY = 20;

function RunCeHook(const ExePath, Arg: string; var ExitCode: Integer): Boolean;
begin
  Result := False;
  ExitCode := -1;
  if not FileExists(ExePath) then Exit;
  Result := Exec(ExePath, Arg, '', SW_HIDE, ewWaitUntilTerminated, ExitCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExistingExe: string;
  Code: Integer;
begin
  Result := '';
  ExistingExe := ExpandConstant('{app}\{#MyAppExeName}');
  if FileExists(ExistingExe) then
  begin
    RunCeHook(ExistingExe, '--ce-quit-running', Code);
    RunCeHook(ExistingExe, '--ce-backup-settings', Code);
    Sleep(400);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  InstalledExe, DataRoot, RecoveryDir: string;
  HookCode, RecCode: Integer;
  HasUnresolved: Boolean;
begin
  InstalledExe := ExpandConstant('{app}\{#MyAppExeName}');
  DataRoot := ExpandConstant('{localappdata}\RustyFilesCE');
  RecoveryDir := DataRoot + '\Recovery';

  if CurUninstallStep = usUninstall then
  begin
    HasUnresolved := False;
    if FileExists(InstalledExe) then
    begin
      RunCeHook(InstalledExe, '--ce-before-uninstall', HookCode);
      if RunCeHook(InstalledExe, '--ce-check-unresolved-recovery', RecCode) then
        HasUnresolved := (RecCode = EXIT_UNRESOLVED_RECOVERY)
      else if HookCode = EXIT_UNRESOLVED_RECOVERY then
        HasUnresolved := True;
    end;

    if not UninstallSilent then
    begin
      if MsgBox(ExpandConstant('{cm:KeepDataPrompt}'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        if HasUnresolved then
        begin
          MsgBox(FmtMessage(ExpandConstant('{cm:RecoveryProtected}'), [RecoveryDir]), mbInformation, MB_OK);
          { Delete disposable caches/settings only; NEVER delete Recovery\ }
          DelTree(DataRoot + '\cache', True, True, True);
          DelTree(DataRoot + '\index', True, True, True);
          DelTree(DataRoot + '\bench', True, True, True);
          DeleteFile(DataRoot + '\settings.toml');
        end
        else
        begin
          DelTree(DataRoot, True, True, True);
        end;
      end;
    end;
  end;
end;
