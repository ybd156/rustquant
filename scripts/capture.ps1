# 开发辅助：自动截取 rustquant-desktop 界面为 PNG。
#
# 默认模式调用程序内置的 --screenshot：自动运行当前页签的数据任务（回测/选股/体检），
# 等页面渲染完成后保存 PNG 并退出，无需人工看着窗口。
# 各页签等待时间：2 数据管理约 5s；1 选股扫描约 25s；0 回测工作台 / 4 运行记录需先跑完一次回测
# （debug 构建约 60–110s，release 约 20–40s）；3 策略库 / 5 设置无需任务，即时出图。
# 用法：
#   pwsh -File scripts/capture.ps1 -Out shot.png                            # 回测工作台（默认页签 0）
#   pwsh -File scripts/capture.ps1 -Out shot.png -ReportTab 1 -Scroll 520   # 每日收益子页签并向下滚动
#   pwsh -File scripts/capture.ps1 -Out shot.png -Tab 1                     # 选股扫描
#   pwsh -File scripts/capture.ps1 -Out shot.png -Tab 2                     # 数据管理
#   pwsh -File scripts/capture.ps1 -Out shot.png -Tab 3                     # 策略库
#   pwsh -File scripts/capture.ps1 -Out shot.png -Tab 4                     # 运行记录（先跑一次回测）
#   pwsh -File scripts/capture.ps1 -Out shot.png -Tab 5                     # 设置
#   pwsh -File scripts/capture.ps1 -Out shot.png -Window -Scroll 8          # 旧模式：抓取已打开的窗口（可滚轮滚动）
#
# 参数：
#   -Out <png>        输出 PNG 路径（相对路径按当前目录解析；父目录不存在会自动创建）
#   -Tab <0..5>       页签：0 回测工作台 / 1 选股扫描 / 2 数据管理 / 3 策略库 / 4 运行记录 / 5 设置
#   -ReportTab <0..3> 回测报告子页签（仅 -Tab 0 生效）：0 交易记录 / 1 每日收益 / 2 个股K线 / 3 绩效分析
#   -Scroll <px>      中央滚动区垂直滚动偏移（egui 逻辑像素，默认 0）
#   -DataRoot <dir>   数据目录；缺省时程序使用 ../行情/quant_data_v2（相对仓库根目录）
#   -Exe <path>       可执行文件；缺省优先 target/release，其次 target/debug
#   -TimeoutSec <n>   内置模式等待秒数（默认 300；debug 构建回测约 60–110 秒）
#   -Window           旧模式：对已打开的 rustquant-desktop 窗口做屏幕抓取
# 输出：成功打印 `OK <绝对路径> (<字节数> bytes)`；退出码非 0、超时或未生成文件时抛错。
param(
  [string]$Out = "shot.png",
  [ValidateRange(0, 5)][int]$Tab = 0,
  [ValidateRange(0, 3)][int]$ReportTab = 0,
  [int]$Scroll = 0,
  [string]$DataRoot = "",
  [string]$Exe = "",
  [int]$TimeoutSec = 300,
  [switch]$Window
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
$outPath = if ([System.IO.Path]::IsPathRooted($Out)) { $Out } else { Join-Path (Get-Location).Path $Out }
$outDir = Split-Path -Parent $outPath
if ($outDir -and -not (Test-Path $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }

function Invoke-WindowCapture {
  param([string]$Path, [int]$Wheel)
  Add-Type -AssemblyName System.Drawing
  Add-Type @"
using System;
using System.Runtime.InteropServices;
public class CapWin {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, int data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  public struct RECT { public int Left, Top, Right, Bottom; }
}
"@
  [CapWin]::SetProcessDPIAware() | Out-Null
  $pr = Get-Process rustquant-desktop -ErrorAction Stop
  $h = $pr.MainWindowHandle
  [CapWin]::ShowWindow($h, 9) | Out-Null
  [CapWin]::SetForegroundWindow($h) | Out-Null
  Start-Sleep -Milliseconds 500
  $r = New-Object CapWin+RECT
  [CapWin]::GetWindowRect($h, [ref]$r) | Out-Null
  $w = $r.Right - $r.Left; $hh = $r.Bottom - $r.Top
  if ($Wheel -ne 0) {
    [CapWin]::SetCursorPos($r.Left + [int]($w * 0.62), $r.Top + [int]($hh * 0.55)) | Out-Null
    Start-Sleep -Milliseconds 200
    for ($i = 0; $i -lt [Math]::Abs($Wheel); $i++) {
      $delta = if ($Wheel -gt 0) { -120 } else { 120 }
      [CapWin]::mouse_event(0x0800, 0, 0, $delta, [UIntPtr]::Zero)
      Start-Sleep -Milliseconds 100
    }
    Start-Sleep -Milliseconds 600
  }
  $bmp = New-Object System.Drawing.Bitmap($w, $hh)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($r.Left, $r.Top, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
  $bmp.Save($Path)
  $g.Dispose(); $bmp.Dispose()
  "rect $($r.Left),$($r.Top) ${w}x${hh} -> $Path"
}

if ($Window) {
  Invoke-WindowCapture -Path $outPath -Wheel $Scroll
  exit 0
}

if (-not $Exe) {
  $release = Join-Path $repo "target/release/rustquant-desktop.exe"
  $debug = Join-Path $repo "target/debug/rustquant-desktop.exe"
  if (Test-Path $release) { $Exe = $release }
  elseif (Test-Path $debug) { $Exe = $debug }
  else {
    throw "找不到 rustquant-desktop.exe，请先运行: cargo build -p qdesk（或 --release）"
  }
}
if (-not (Test-Path $Exe)) { throw "可执行文件不存在: $Exe" }

if (Test-Path $outPath) { Remove-Item $outPath -Force }

$argList = @(
  "--screenshot", "`"$outPath`"",
  "--tab", "$Tab",
  "--report-tab", "$ReportTab",
  "--scroll", "$Scroll"
)
if ($DataRoot -ne "") { $argList += @("--data-root", "`"$DataRoot`"") }

$stdout = [System.IO.Path]::GetTempFileName()
$stderr = [System.IO.Path]::GetTempFileName()
try {
  $p = Start-Process -FilePath $Exe -ArgumentList $argList -WorkingDirectory $repo `
    -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
  if (-not $p.WaitForExit($TimeoutSec * 1000)) {
    try { $p.Kill() } catch { }
    throw "截图超时（${TimeoutSec}s）：$Exe"
  }
  $code = $p.ExitCode
  $errText = (Get-Content $stderr -Raw -ErrorAction SilentlyContinue)
  $outText = (Get-Content $stdout -Raw -ErrorAction SilentlyContinue)
  if ($errText) { Write-Host $errText.TrimEnd() }
  if ($outText) { Write-Host $outText.TrimEnd() }
  if ($code -ne 0) { throw "rustquant-desktop 退出码 $code" }
  if (-not (Test-Path $outPath)) { throw "进程已退出但未生成截图: $outPath" }
  $fi = Get-Item $outPath
  Write-Host ("OK {0} ({1} bytes)" -f $fi.FullName, $fi.Length)
} finally {
  Remove-Item $stdout, $stderr -Force -ErrorAction SilentlyContinue
}
