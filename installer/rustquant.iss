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
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "DataDir"; ValueData: "{code:GetDataDirValue}"
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "Workspace"; ValueData: "{code:GetWorkspaceValue}"
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "DataRoot"; ValueData: "{code:GetDataRootValue}"
Root: HKCU; Subkey: "Software\RustQuant"; ValueType: string; ValueName: "Version"; ValueData: "{#AppVersion}"

[UninstallDelete]
Type: files; Name: "{app}\rustquant.conf"
Type: files; Name: "{app}\*.old-*"

[Code]
var
  DataPage: TInputDirWizardPage;
  GDataDir, GWorkspace, GDataRoot: String;
  GLegacy: Boolean;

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

function ConfValue(const FileName, Key: String): String;
var
  Lines: TArrayOfString;
  I, P: Integer;
  L, K: String;
begin
  Result := '';
  if not FileExists(FileName) then Exit;
  if not LoadStringsFromFile(FileName, Lines) then Exit;
  K := LowerCase(Trim(Key));
  for I := 0 to GetArrayLength(Lines) - 1 do
  begin
    L := Trim(Lines[I]);
    if (L <> '') and (L[1] <> '#') and (L[1] <> ';') and (L[1] <> '[') then
    begin
      P := Pos('=', L);
      if P > 0 then
        if LowerCase(Trim(Copy(L, 1, P - 1))) = K then
        begin
          Result := Trim(Copy(L, P + 1, Length(L) - P));
          if (Length(Result) >= 2) and (Result[1] = '"') and (Result[Length(Result)] = '"') then
            Result := Copy(Result, 2, Length(Result) - 2);
          Exit;
        end;
    end;
  end;
end;

function DefaultDataDir(): String;
begin
  if DirExists('D:\') then
    Result := 'D:\RustQuantData'
  else
    Result := ExpandConstant('{localappdata}\RustQuant\data');
end;

procedure InitializeWizard();
var
  ParamData, ParamWs, ParamDr, Conf, ExistingDd, ExistingWs, ExistingDr: String;
begin
  ParamData := StripTrailingSlash(ExpandConstant('{param:DATADIR|}'));
  ParamWs := StripTrailingSlash(ExpandConstant('{param:WORKSPACE|}'));
  ParamDr := StripTrailingSlash(ExpandConstant('{param:DATAROOT|}'));
  Conf := WithSlash(ExpandConstant('{app}')) + 'rustquant.conf';

  GLegacy := False;
  GWorkspace := '';
  GDataRoot := '';
  GDataDir := '';

  if (ParamWs <> '') or (ParamDr <> '') then
  begin
    // 旧版安装器的静默升级：保留原有 workspace/data_root 布局，不迁移数据。
    GLegacy := True;
    GWorkspace := ParamWs;
    GDataRoot := ParamDr;
  end
  else
  begin
    ExistingDd := ConfValue(Conf, 'data_dir');
    ExistingWs := ConfValue(Conf, 'workspace');
    ExistingDr := ConfValue(Conf, 'data_root');
    if (ExistingDd = '') and ((ExistingWs <> '') or (ExistingDr <> '')) then
    begin
      GLegacy := True;
      GWorkspace := ExistingWs;
      GDataRoot := ExistingDr;
    end
    else if ExistingDd <> '' then
      GDataDir := StripTrailingSlash(ExistingDd)
    else if ParamData <> '' then
      GDataDir := ParamData
    else
      GDataDir := DefaultDataDir();
  end;

  DataPage := CreateInputDirPage(wpSelectDir, '选择数据目录', '以后所有数据都保存在这个目录里', '分片数据库、行情因子、新闻语料、下载文件和回测输出全部放在这个目录内。建议选择空间充足的盘。', False, '');
  DataPage.Add('数据目录：');
  DataPage.Values[0] := GDataDir;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := False;
  if (DataPage <> nil) and (PageID = DataPage.ID) and GLegacy then
    Result := True;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  D: String;
begin
  Result := True;
  if (DataPage <> nil) and (CurPageID = DataPage.ID) and not GLegacy then
  begin
    D := StripTrailingSlash(DataPage.Values[0]);
    if D = '' then
    begin
      MsgBox('请选择数据目录。', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    if Length(D) <= 3 then
    begin
      MsgBox('请选择磁盘下的具体文件夹（例如 D:\RustQuantData），不要直接使用盘符根目录。', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    GDataDir := D;
    DataPage.Values[0] := D;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Conf, Marker: String;
  Lines, MLines: TArrayOfString;
begin
  if CurStep <> ssPostInstall then Exit;
  Conf := WithSlash(ExpandConstant('{app}')) + 'rustquant.conf';
  if GLegacy then
  begin
    SetArrayLength(Lines, 4);
    Lines[0] := '# RustQuant 安装配置（旧版双路径布局，升级保留）';
    Lines[1] := 'workspace=' + GWorkspace;
    Lines[2] := 'data_root=' + GDataRoot;
    Lines[3] := 'version=v{#AppVersion}';
    SaveStringsToUTF8File(Conf, Lines, False);
  end
  else
  begin
    ForceDirectories(GDataDir);
    Marker := WithSlash(GDataDir) + '.db_only';
    if not FileExists(Marker) then
    begin
      SetArrayLength(MLines, 1);
      MLines[0] := '{"schema":"rustquant.db_only.v1","note":"RustQuant 统一数据目录：分片库、行情因子、新闻语料与下载文件都在本目录内"}';
      SaveStringsToUTF8File(Marker, MLines, False);
    end;
    SetArrayLength(Lines, 3);
    Lines[0] := '# RustQuant 安装配置：data_dir 是唯一数据目录（分片库 .cache\db、行情因子、新闻语料都在其中）';
    Lines[1] := 'data_dir=' + GDataDir;
    Lines[2] := 'version=v{#AppVersion}';
    SaveStringsToUTF8File(Conf, Lines, False);
  end;
end;

function GetDataDirValue(Param: String): String;
begin
  Result := GDataDir;
end;

function GetWorkspaceValue(Param: String): String;
begin
  Result := GWorkspace;
end;

function GetDataRootValue(Param: String): String;
begin
  Result := GDataRoot;
end;
