; RustQuant Windows 安装包（Inno Setup 6）
; 构建：ISCC.exe /DAppVersion=0.1.138 installer\rustquant.iss
; 产物：dist\RustQuant-Setup-v0.1.138.exe
#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#define AppDisplayName "RustQuant 量化研究平台"
#define AppPublisher "RustQuant"
#define AppURL "https://github.com/ybd156/rustquant"
#define AppExe "rustquant-desktop.exe"

[Setup]
AppId={{B7E6F3A2-9C4D-4E8A-9F1B-2D7C6A5E4F30}
AppName={#AppDisplayName}
AppVersion={#AppVersion}
AppVerName={#AppDisplayName} v{#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={localappdata}\Programs\RustQuant
DefaultGroupName=RustQuant
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=RustQuant-Setup-v{#AppVersion}
SetupIconFile=rustquant.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppDisplayName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
AllowNoIcons=yes
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName={#AppDisplayName}
VersionInfoProductVersion={#AppVersion}
VersionInfoDescription={#AppDisplayName} 安装程序

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式(&D)"; GroupDescription: "附加任务:"; Flags: checkedonce

[Files]
Source: "..\dist\rustquant-desktop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rustquant.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\qupstream.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\duckdb.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "rustquant.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "使用说明.txt"; DestDir: "{app}"; Flags: ignoreversion isreadme

[Icons]
Name: "{group}\{#AppDisplayName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; IconFilename: "{app}\rustquant.ico"
Name: "{group}\卸载 {#AppDisplayName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppDisplayName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; IconFilename: "{app}\rustquant.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "启动 {#AppDisplayName}"; Flags: nowait postinstall skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "InstallDir"; ValueData: "{app}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "Workspace"; ValueData: "{code:GetWorkspaceValue}"
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "DataRoot"; ValueData: "{code:GetDataRootValue}"
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "Version"; ValueData: "{#AppVersion}"

[UninstallDelete]
Type: files; Name: "{app}\rustquant.conf"
Type: files; Name: "{app}\*.old-*"

[Code]
var
  WorkspacePage: TInputDirWizardPage;
  GWorkspace, GDataRoot: String;

function WithSlash(const S: String): String;
begin
  if (S <> '') and (S[Length(S)] <> '\') then
    Result := S + '\'
  else
    Result := S;
end;

function StripTrailingSlash(const S: String): String;
begin
  Result := Trim(S);
  while (Length(Result) > 3) and (Result[Length(Result)] = '\') do
    Result := Copy(Result, 1, Length(Result) - 1);
end;

function IsWorkspaceDir(const Dir: String): Boolean;
begin
  Result := (Dir <> '') and
    (FileExists(WithSlash(Dir) + 'Cargo.toml') or DirExists(WithSlash(Dir) + '.cache'));
end;

function IsDataRootDir(const Dir: String): Boolean;
begin
  Result := (Dir <> '') and
    (FileExists(WithSlash(Dir) + '.db_only') or
     (FileExists(WithSlash(Dir) + 'manifest.json') and DirExists(WithSlash(Dir) + 'stock')));
end;

function NormalizeWorkspace(const Dir: String): String;
var
  D, Sub: String;
begin
  D := StripTrailingSlash(Dir);
  if D = '' then
  begin
    Result := '';
    Exit;
  end;
  if not IsWorkspaceDir(D) then
  begin
    Sub := WithSlash(D) + 'rustquant';
    if DirExists(Sub) and IsWorkspaceDir(Sub) then
      D := Sub;
  end;
  Result := D;
end;

function FindDataRoot(const WS: String): String;
var
  C, Parent: String;
begin
  Result := '';
  if IsDataRootDir(WS) then
  begin
    Result := ExpandFileName(WS);
    Exit;
  end;
  C := WithSlash(WS) + '行情\quant_data_v2';
  if IsDataRootDir(C) then
  begin
    Result := ExpandFileName(C);
    Exit;
  end;
  C := WithSlash(WS) + 'quant_data_v2';
  if IsDataRootDir(C) then
  begin
    Result := ExpandFileName(C);
    Exit;
  end;
  Parent := ExtractFileDir(StripTrailingSlash(WS));
  if Parent <> '' then
  begin
    C := WithSlash(Parent) + '行情\quant_data_v2';
    if IsDataRootDir(C) then
    begin
      Result := ExpandFileName(C);
      Exit;
    end;
    C := WithSlash(Parent) + 'quant_data_v2';
    if IsDataRootDir(C) then
    begin
      Result := ExpandFileName(C);
      Exit;
    end;
  end;
end;

function DetectWorkspace(): String;
var
  P, ExeDir, Drive: String;
  I: Integer;
begin
  Result := '';
  if RegQueryStringValue(HKCU, 'Software\RustQuant', 'Workspace', P) then
  begin
    P := NormalizeWorkspace(P);
    if IsWorkspaceDir(P) then
    begin
      Result := P;
      Exit;
    end;
  end;
  P := ExpandConstant('{userdocs}\量化学习\rustquant');
  if IsWorkspaceDir(P) then
  begin
    Result := P;
    Exit;
  end;
  P := ExpandConstant('{userdocs}\rustquant');
  if IsWorkspaceDir(P) then
  begin
    Result := P;
    Exit;
  end;
  ExeDir := ExtractFileDir(ExpandConstant('{srcexe}'));
  P := ExpandFileName(WithSlash(ExeDir) + '..\rustquant');
  if IsWorkspaceDir(P) then
  begin
    Result := P;
    Exit;
  end;
  P := ExpandFileName(WithSlash(ExeDir) + '..\..\rustquant');
  if IsWorkspaceDir(P) then
  begin
    Result := P;
    Exit;
  end;
  for I := Ord('C') to Ord('Z') do
  begin
    Drive := Chr(I) + ':\';
    P := Drive + 'Documents\量化学习\rustquant';
    if IsWorkspaceDir(P) then
    begin
      Result := P;
      Exit;
    end;
    P := Drive + '量化学习\rustquant';
    if IsWorkspaceDir(P) then
    begin
      Result := P;
      Exit;
    end;
    P := Drive + 'rustquant';
    if IsWorkspaceDir(P) then
    begin
      Result := P;
      Exit;
    end;
  end;
  Result := ExpandConstant('{userdocs}\量化学习\rustquant');
end;

function GetWorkspaceValue(Param: String): String;
begin
  Result := GWorkspace;
end;

function GetDataRootValue(Param: String): String;
begin
  Result := GDataRoot;
end;

procedure InitializeWizard();
var
  ParamWs, ParamData: String;
begin
  WorkspacePage := CreateInputDirPage(wpSelectDir,
    '选择数据工作区',
    '请选择已有的 RustQuant 工作区目录（包含 .cache\db 与 docs 等）',
    '安装程序不会复制或修改你的数据，只在程序目录写入 rustquant.conf 指向所选目录；' +
    '行情数据目录（.db_only 或原始 quant_data_v2）通常位于工作区的上级目录下的 行情\quant_data_v2。',
    False, '');
  WorkspacePage.Add('RustQuant 工作区目录（程序目录，例如 D:\Documents\量化学习\rustquant）：');
  WorkspacePage.Add('行情数据根目录（DB-only 目录，或含 manifest.json 与 stock 的 quant_data_v2）：');
  ParamWs := ExpandConstant('{param:WORKSPACE|}');
  if ParamWs <> '' then
    GWorkspace := NormalizeWorkspace(ParamWs)
  else
    GWorkspace := NormalizeWorkspace(DetectWorkspace());
  ParamData := ExpandConstant('{param:DATAROOT|}');
  if ParamData <> '' then
    GDataRoot := StripTrailingSlash(ParamData)
  else
    GDataRoot := FindDataRoot(GWorkspace);
  WorkspacePage.Values[0] := GWorkspace;
  WorkspacePage.Values[1] := GDataRoot;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  W, D: String;
begin
  Result := True;
  if (WorkspacePage <> nil) and (CurPageID = WorkspacePage.ID) then
  begin
    W := NormalizeWorkspace(WorkspacePage.Values[0]);
    if W = '' then
    begin
      MsgBox('请填写 RustQuant 工作区目录。', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    WorkspacePage.Values[0] := W;
    if not IsWorkspaceDir(W) then
    begin
      if MsgBox('目录 "' + W + '" 不是已初始化的 RustQuant 工作区（未找到 Cargo.toml 或 .cache）。' + #13#10 +
                '仍然继续安装？', mbConfirmation, MB_YESNO) <> IDYES then
      begin
        Result := False;
        Exit;
      end;
    end;
    D := StripTrailingSlash(WorkspacePage.Values[1]);
    if D = '' then
      D := FindDataRoot(W);
    if D = '' then
    begin
      MsgBox('请填写行情数据根目录（含 .db_only，或 manifest.json 与 stock 的 quant_data_v2）。', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    D := StripTrailingSlash(D);
    WorkspacePage.Values[1] := D;
    if not IsDataRootDir(D) then
    begin
      if MsgBox('目录 "' + D + '" 中没有找到行情数据标记（.db_only，或 manifest.json + stock）。' + #13#10 +
                '仍然继续安装？程序启动后可能提示未找到数据。', mbConfirmation, MB_YESNO) <> IDYES then
      begin
        Result := False;
        Exit;
      end;
    end;
    GWorkspace := W;
    GDataRoot := D;
  end;
end;

procedure WriteInstallConfig();
var
  Path, S: String;
  FS: TFileStream;
  I: Integer;
  B, Lo, Hi: Byte;
begin
  Path := WithSlash(ExpandConstant('{app}')) + 'rustquant.conf';
  S := '# RustQuant 安装配置（安装程序生成；自动更新不会覆盖）' + #13#10 +
       'workspace=' + GWorkspace + #13#10 +
       'data_root=' + GDataRoot + #13#10 +
       'version=v{#AppVersion}' + #13#10;
  { qcore 的配置解析支持 UTF-16 LE；这里按 UTF-16 LE + BOM 写入，保证中文路径无损。 }
  try
    FS := TFileStream.Create(Path, fmCreate);
    try
      B := $FF; FS.WriteBuffer(@B, 1);
      B := $FE; FS.WriteBuffer(@B, 1);
      for I := 1 to Length(S) do
      begin
        Lo := Ord(S[I]) and $FF;
        Hi := (Ord(S[I]) shr 8) and $FF;
        FS.WriteBuffer(@Lo, 1);
        FS.WriteBuffer(@Hi, 1);
      end;
    finally
      FS.Free;
    end;
  except
    MsgBox('写入配置文件失败：' + Path + #13#10 + '请检查目录权限，或手动创建该文件。', mbError, MB_OK);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    WriteInstallConfig;
end;
