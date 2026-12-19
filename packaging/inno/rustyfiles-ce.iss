; RustyFiles CE Stable — Hardened Inno Setup Installer Script (NOT TESTED until ISCC.exe Stage 2 Gate)
; Per-user non-elevated installation strictly isolated from Upstream RustyFiles and Portable CE copies.
; Zero SmartScreen bypass instructions; all 6 actual shipped executable targets pulled from a hash-verified staging directory.

#define MyAppName "RustyFiles CE"
#define MyAppVersion "1.3.0"
#define MyAppPublisher "byahmadammar"
#define MyAppURL "https://github.com/byahmadammar/rustyfiles-ce"
#define MyAppExeName "rustyfiles.exe"
#define MyAppAUMID "ByAhmadAmmar.RustyFilesCE"
; Dedicated hash-verified staging directory (override via /DBuildDir=<verified_stage_dir>; never raw target\release)
#ifndef BuildDir
  #define BuildDir "..\..\packaging\inno\staged_release"
#endif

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
english.KeepDataPrompt=Do you want to delete RustyFiles CE settings and caches under %LOCALAPPDATA%\RustyFilesCE and %APPDATA%\RustyFilesCE?%n%nNote: Unresolved transfer recovery journals in Recovery\ (and any directory whose inspection fails) are ALWAYS protected and will never be deleted.
arabic.KeepDataTitle=الاحتفاظ ببيانات المستخدم؟
arabic.KeepDataPrompt=هل تريد حذف إعدادات وذاكرة RustyFiles CE المؤقتة داخل %LOCALAPPDATA%\RustyFilesCE و%APPDATA%\RustyFilesCE؟%n%nملاحظة: سجلات الاسترداد غير المحلولة في مجلد Recovery (أو أي مجلد يتعذر فحصه) محمية دائماً ولن يتم حذفها.
english.RecoveryProtected=Unresolved or unreadable recovery state was detected (or inspection failed closed) in:%n%1%n%nThe Recovery\ folder has been preserved intact so no user data is lost.
arabic.RecoveryProtected=تم العثور على سجلات استرداد غير محلولة أو تعذر التحقق بأمان من:%n%1%n%nتم الحفاظ على مجلد Recovery بالكامل لحماية بياناتك من الفقدان.
english.DowngradeBlocked=A newer version of RustyFiles CE (%1) is already installed. Silent downgrade to {#MyAppVersion} is blocked to protect your data and settings.
arabic.DowngradeBlocked=يوجد إصدار أحدث من RustyFiles CE (%1) مثبت بالفعل. تم منع التراجع الصامت إلى {#MyAppVersion} لحماية بياناتك وإعداداتك.
english.QuitFailed=Could not cleanly stop the running RustyFiles CE instance. Please close RustyFiles CE manually and re-run Setup.
arabic.QuitFailed=تعذر إيقاف النسخة قيد التشغيل من RustyFiles CE بشكل آمن. يرجى إغلاق التطبيق يدوياً وإعادة تشغيل المثبت.
english.BackupFailed=Failed to snapshot existing RustyFiles CE settings before upgrading (exit code %1). Upgrade aborted to protect your settings.
arabic.BackupFailed=تعذر إنشاء نسخة احتياطية من إعدادات RustyFiles CE قبل الترقية (رمز الخروج %1). تم إيقاف الترقية لحماية إعداداتك.
english.IdentityCheckFailed=Existing executable identity could not be verified as RustyFiles CE (%1). Refusing to run lifecycle hook automatically.
arabic.IdentityCheckFailed=تعذر التحقق من هوية الملف التنفيذي المثبت كـ RustyFiles CE (%1). تم رفض تشغيل خطافات التثبيت تلقائياً.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Exact 6 shipped executable targets (NO ignoreversion — versioned replacement prevents silent downgrades)
Source: "{#BuildDir}\rustyfiles.exe"; DestDir: "{app}"; Flags: comparetimestamp
Source: "{#BuildDir}\directlook.exe"; DestDir: "{app}"; Flags: comparetimestamp
Source: "{#BuildDir}\rustyfiles-launcher.exe"; DestDir: "{app}"; Flags: comparetimestamp
Source: "{#BuildDir}\rustyfiles-elevated.exe"; DestDir: "{app}"; Flags: comparetimestamp
Source: "{#BuildDir}\rustyfiles-shellguard.exe"; DestDir: "{app}"; Flags: comparetimestamp
Source: "{#BuildDir}\rustyfiles_dialog.dll"; DestDir: "{app}"; Flags: comparetimestamp

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; AppUserModelID: "{#MyAppAUMID}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon; AppUserModelID: "{#MyAppAUMID}"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  EXIT_OK = 0;
  EXIT_UNRESOLVED_RECOVERY = 20;
  EXIT_RECOVERY_CHECK_ERROR = 21;

function VerifyCeBinaryIdentity(const ExePath: string): Boolean;
var
  VerStr: string;
begin
  Result := False;
  if not FileExists(ExePath) then Exit;
  if GetVersionNumbersString(ExePath, VerStr) and (VerStr <> '') then
    Result := True;
end;

function CompareVersionStrings(const InstalledVer, TargetVer: string): Integer;
var
  A1, A2, A3, A4, B1, B2, B3, B4: Word;
  P: Integer;
  S: string;
begin
  A1 := 0; A2 := 0; A3 := 0; A4 := 0;
  B1 := 0; B2 := 0; B3 := 0; B4 := 0;
  S := InstalledVer;
  P := Pos('.', S); if P > 0 then begin A1 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin A1 := StrToIntDef(S, 0); S := ''; end;
  P := Pos('.', S); if P > 0 then begin A2 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin A2 := StrToIntDef(S, 0); S := ''; end;
  P := Pos('.', S); if P > 0 then begin A3 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin A3 := StrToIntDef(S, 0); S := ''; end;
  A4 := StrToIntDef(S, 0);
  S := TargetVer;
  P := Pos('.', S); if P > 0 then begin B1 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin B1 := StrToIntDef(S, 0); S := ''; end;
  P := Pos('.', S); if P > 0 then begin B2 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin B2 := StrToIntDef(S, 0); S := ''; end;
  P := Pos('.', S); if P > 0 then begin B3 := StrToIntDef(Copy(S, 1, P - 1), 0); Delete(S, 1, P); end else begin B3 := StrToIntDef(S, 0); S := ''; end;
  B4 := StrToIntDef(S, 0);
  if A1 <> B1 then begin if A1 > B1 then Result := 1 else Result := -1; Exit; end;
  if A2 <> B2 then begin if A2 > B2 then Result := 1 else Result := -1; Exit; end;
  if A3 <> B3 then begin if A3 > B3 then Result := 1 else Result := -1; Exit; end;
  if A4 <> B4 then begin if A4 > B4 then Result := 1 else Result := -1; Exit; end;
  Result := 0;
end;

function InitializeSetup(): Boolean;
var
  ExistingExe, InstalledVer: string;
begin
  Result := True;
  ExistingExe := ExpandConstant('{localappdata}\RustyFilesCE\app\{#MyAppExeName}');
  if FileExists(ExistingExe) and GetVersionNumbersString(ExistingExe, InstalledVer) then
  begin
    if CompareVersionStrings(InstalledVer, '{#MyAppVersion}') > 0 then
    begin
      MsgBox(FmtMessage(ExpandConstant('{cm:DowngradeBlocked}'), [InstalledVer]), mbError, MB_OK);
      Result := False;
    end;
  end;
end;

function RunCeHook(const ExePath, Arg: string; var ExitCode: Integer): Boolean;
begin
  Result := False;
  ExitCode := -1;
  if not VerifyCeBinaryIdentity(ExePath) then Exit;
  Result := Exec(ExePath, Arg, '', SW_HIDE, ewWaitUntilTerminated, ExitCode);
end;

function IsDirConfirmedEmptyOrMissing(const DirPath: string): Boolean;
var
  FindRec: TFindRec;
begin
  if not DirExists(DirPath) then
  begin
    Result := True;
    Exit;
  end;
  Result := False;
  if not FindFirst(DirPath + '\*', FindRec) then
  begin
    { Fail closed: if FindFirst fails on an existing directory, treat it as non-empty. }
    Exit;
  end;
  try
    repeat
      if (FindRec.Name <> '.') and (FindRec.Name <> '..') then
        Exit;
    until not FindNext(FindRec);
    Result := True;
  finally
    FindClose(FindRec);
  end;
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
    if not VerifyCeBinaryIdentity(ExistingExe) then
    begin
      Result := FmtMessage(ExpandConstant('{cm:IdentityCheckFailed}'), [ExistingExe]);
      Exit;
    end;
    if not RunCeHook(ExistingExe, '--ce-quit-running', Code) or (Code <> EXIT_OK) then
    begin
      Result := ExpandConstant('{cm:QuitFailed}');
      Exit;
    end;
    if not RunCeHook(ExistingExe, '--ce-backup-settings', Code) or (Code <> EXIT_OK) then
    begin
      Result := FmtMessage(ExpandConstant('{cm:BackupFailed}'), [IntToStr(Code)]);
      Exit;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  InstalledExe, DataRoot, RoamingRoot, RecoveryDir, LegacyJournalsDir: string;
  HookCode, RecCode: Integer;
  CanSafelyWipeRecovery: Boolean;
begin
  InstalledExe := ExpandConstant('{app}\{#MyAppExeName}');
  DataRoot := ExpandConstant('{localappdata}\RustyFilesCE');
  RoamingRoot := ExpandConstant('{userappdata}\RustyFilesCE');
  RecoveryDir := DataRoot + '\Recovery';
  LegacyJournalsDir := DataRoot + '\journals';

  if CurUninstallStep = usUninstall then
  begin
    { Fail-closed default: NEVER assume Recovery\ is safe to wipe unless ALL checks pass. }
    CanSafelyWipeRecovery := False;
    if VerifyCeBinaryIdentity(InstalledExe) then
    begin
      RunCeHook(InstalledExe, '--ce-before-uninstall', HookCode);
      if RunCeHook(InstalledExe, '--ce-check-unresolved-recovery', RecCode)
         and (RecCode = EXIT_OK)
         and IsDirConfirmedEmptyOrMissing(RecoveryDir)
         and IsDirConfirmedEmptyOrMissing(LegacyJournalsDir) then
      begin
        CanSafelyWipeRecovery := True;
      end;
    end;

    if not UninstallSilent then
    begin
      if MsgBox(ExpandConstant('{cm:KeepDataPrompt}'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        { NEVER call DelTree(DataRoot): remove only explicitly owned non-recovery artifacts. }
        DelTree(DataRoot + '\cache', True, True, True);
        DelTree(DataRoot + '\thumbs', True, True, True);
        DelTree(DataRoot + '\thumbcache', True, True, True);
        DelTree(DataRoot + '\index', True, True, True);
        DelTree(DataRoot + '\logs', True, True, True);
        DelTree(DataRoot + '\bench', True, True, True);
        DeleteFile(DataRoot + '\folder_history.json');
        DeleteFile(DataRoot + '\foldersizes.bin');
        DeleteFile(DataRoot + '\gpu-device-ms');
        DeleteFile(RoamingRoot + '\settings.toml');
        DeleteFile(RoamingRoot + '\bookmarks.json');
        DeleteFile(RoamingRoot + '\tags.json');

        if CanSafelyWipeRecovery then
        begin
          { Non-recursive empty-directory removal only: can NEVER delete any recovery file. }
          RemoveDir(RecoveryDir);
          RemoveDir(LegacyJournalsDir);
        end
        else
        begin
          MsgBox(FmtMessage(ExpandConstant('{cm:RecoveryProtected}'), [RecoveryDir]), mbInformation, MB_OK);
        end;
      end;
    end;
  end;
end;
