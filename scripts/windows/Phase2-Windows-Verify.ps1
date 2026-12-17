#requires -Version 5.1
<#
.SYNOPSIS
  Rebleach Phase 2（integ/phase2 @ 2380ade，单仓库）Windows 编译与真机联调验证脚本。

.DESCRIPTION
  只读验证：不修改仓库代码；所有产物写到 target\phase2-logs 与录制输出目录。
  integ/phase2 起 server 与 client 在同一仓库：默认只用 -RepoRoot，
  -ServerRepoRoot 仅在需要外部 server 检出时作为可选覆盖。
  阶段：
    preflight  环境预检 + 单仓库契约一致性（server/web/viewer.html、/viewer 路由、
               client/src/webviewer.rs、Incoming.viewer 两端一致、RBF1 常量）
    check      cargo check -p rebleach-client --features desktop --target x86_64-pc-windows-msvc
    test       cargo test --no-default-features --lib
               cargo test --no-default-features --test viewer_ws_mock
    build      cargo build --release -p rebleach-client --bin rebleach-recorder
               另建 rebleach-client.exe（e2e 被控端）与 rebleach-server.exe（单仓库服务端）
    e2e        启动/复用 server → 选被控端 → 建会话 → 签 record/view 票据
               → 打印并可选启动 recorder 与浏览器 viewer → 等回车
    audio      音频降级检查：RBLEACH_AUDIO_SOURCE=off/system/mic 各跑一遍，
               断言“无音频但视频继续”，并核对 agent 日志
    probe      ffprobe 校验 WAV/Ogg/MP4 与 audit.jsonl
    logs       汇总并（可选）打包日志
    all        等价于 preflight,check,test,build（真机联调需手动跑 e2e/audio/probe）

.NOTES
  1) 需 Windows 10/11 x64 + VS Build Tools（C++ 工作负载 + Windows SDK 10.0.26100+）。
     cargo check 也会编译 openh264-sys2 的 C++ 与各类 build script，必须有 link.exe。
  2) integ/phase2 已把 feat/web-viewer 的 server 移植进同一仓库（server/web/viewer.html、
     /viewer 路由、票据、RBF1 扇出、docs/Phase2-WebViewer-协议.md 均在此仓库内）。
  3) 服务端设备 ID 只接受纯数字（见 server 的 validate_device_id）。
  4) 票据一次性、TTL 30 秒：签完必须立刻启动 recorder / 打开 viewer，否则重新签。
  5) 浏览器 viewer 需要安全上下文：用 http://127.0.0.1:8088/viewer（localhost 视为安全），
     直接用 http://<局域网IP>/viewer 时页面会因 !isSecureContext 拒绝连接。
  6) 采集管线互斥（2f6a66a 起）：已有 WebRTC 主控端时 viewer 会被明确拒绝，
     主控端全部断开后自动恢复 RBF1 推流。

.EXAMPLE
  # 单仓库默认用法：预检 + 编译 + 单测（Linux 上不可替代，必须 Windows）
  .\Phase2-Windows-Verify.ps1 -Stage preflight,check,test,build -RepoRoot D:\src\rebleach-core

.EXAMPLE
  # 真机联调：脚本用同一仓库构建的 server/agent/recorder 跑全链路
  .\Phase2-Windows-Verify.ps1 -Stage e2e -RepoRoot D:\src\rebleach-core `
      -AgentId 200000001 -LaunchRecorder -OpenViewer

.EXAMPLE
  # 覆盖：用外部 server 检出（可选，仅特殊场景）
  .\Phase2-Windows-Verify.ps1 -Stage e2e -RepoRoot D:\src\rebleach-core `
      -ServerRepoRoot D:\src\rebleach-webviewer -ServerExe D:\src\rebleach-webviewer\target\release\rebleach-server.exe

.EXAMPLE
  # 录完后校验产物（可在录制端按 Ctrl+C 收尾之后再跑）
  .\Phase2-Windows-Verify.ps1 -Stage probe -RecorderOut D:\src\rebleach-core\recordings
#>
[CmdletBinding()]
param(
    [ValidateSet('preflight', 'check', 'test', 'build', 'e2e', 'audio', 'probe', 'logs', 'all')]
    [string[]]$Stage = @('preflight', 'check', 'test', 'build'),

    # 仓库根（默认脚本所在仓库：<repo>\scripts\windows\..\..）
    [string]$RepoRoot = '',
    [string]$Target = 'x86_64-pc-windows-msvc',
    [string]$ExpectedCommit = '2380ade319c956cf36d70c7b35b999d0f09dc8ce',
    [string]$LogDir = '',
    [switch]$NoLocked,

    # 服务端 / 联调（integ/phase2 起 server 与 client 同仓库，只有需要覆盖时才传 -ServerRepoRoot）
    [string]$ServerAddr = 'http://127.0.0.1:8088',
    [string]$ServerExe = '',
    [string]$ServerRepoRoot = '',
    [string]$AdminUser = 'admin',
    [string]$AdminPass = 'admin',
    [switch]$NoInsecureDefaults,

    # 被控端（agent CLI）
    [string]$AgentId = '',
    [string]$AgentExe = '',
    [string]$AgentLog = '',
    [string]$ControllerExe = '',

    # 录制端
    [string]$RecorderExe = '',
    [string]$RecorderOut = '',
    [int]$SegmentSecs = 300,
    [int]$RunSeconds = 20,
    [switch]$LaunchRecorder,
    [switch]$OpenViewer,
    [switch]$NoBrowser,

    # 其它
    [switch]$WithOpus,
    [string]$Ffprobe = 'ffprobe',
    [string]$Ffmpeg = 'ffmpeg',
    [switch]$AutoContinue,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

# ============================================================
# 基础工具
# ============================================================
$script:Results = New-Object System.Collections.ArrayList
$script:StartedServer = $null
$script:StartedAgent = $null
$script:LogDir = ''

function Write-Head([string]$Text) {
    Write-Host ''
    Write-Host ('=' * 78) -ForegroundColor DarkCyan
    Write-Host $Text -ForegroundColor Cyan
    Write-Host ('=' * 78) -ForegroundColor DarkCyan
}

function Write-Info([string]$Text) { Write-Host "[i] $Text" -ForegroundColor Gray }
function Write-Note([string]$Text) { Write-Host "    $Text" -ForegroundColor DarkGray }

function Add-Result([string]$Item, [string]$Result, [string]$Detail = '') {
    [void]$script:Results.Add([pscustomobject]@{
            Item   = $Item
            Result = $Result
            Detail = $Detail
        })
}

function Write-Ok([string]$Text) {
    Write-Host "[PASS] $Text" -ForegroundColor Green
    Add-Result $Text 'PASS'
}

function Write-Bad([string]$Text) {
    Write-Host "[FAIL] $Text" -ForegroundColor Red
    Add-Result $Text 'FAIL'
}

function Write-Warn([string]$Text) {
    Write-Host "[WARN] $Text" -ForegroundColor Yellow
    Add-Result $Text 'WARN'
}

function Resolve-RepoRoot {
    if (-not [string]::IsNullOrWhiteSpace($RepoRoot)) { return (Resolve-Path $RepoRoot).Path }
    $p = Split-Path -Parent $PSScriptRoot
    $p = Split-Path -Parent $p
    return (Resolve-Path $p).Path
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @(),
        [string]$LogName = 'native.log'
    )
    $display = "$Exe $($Arguments -join ' ')"
    Write-Host ">> $display" -ForegroundColor DarkGray
    if ($DryRun) { return 0 }
    $log = Join-Path $script:LogDir $LogName
    $output = & $Exe @Arguments 2>&1
    $code = $LASTEXITCODE
    if ($null -ne $output) { $output | Tee-Object -FilePath $log -Append | Out-Host }
    return $code
}

function Get-CargoArgs([string[]]$Extra) {
    $a = @()
    if (-not $NoLocked) { $a += '--locked' }
    $a += $Extra
    return $a
}

function Get-BasicHeaders {
    $pair = "${AdminUser}:${AdminPass}"
    $b64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($pair))
    return @{ Authorization = "Basic $b64" }
}

function Convert-ToWsUrl([string]$Http) {
    $u = $Http.TrimEnd('/')
    if ($u.StartsWith('https://')) { $u = 'wss://' + $u.Substring(8) }
    elseif ($u.StartsWith('http://')) { $u = 'ws://' + $u.Substring(7) }
    return $u + '/ws'
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [object]$Body = $null,
        [switch]$AllowFail
    )
    $uri = $ServerAddr.TrimEnd('/') + $Path
    $headers = Get-BasicHeaders
    try {
        if ($null -ne $Body) {
            $json = $Body | ConvertTo-Json -Compress -Depth 6
            return Invoke-RestMethod -Method $Method -Uri $uri -Headers $headers -ContentType 'application/json' -Body $json -TimeoutSec 15
        }
        return Invoke-RestMethod -Method $Method -Uri $uri -Headers $headers -TimeoutSec 15
    }
    catch {
        if (-not $AllowFail) {
            Write-Bad "API $Method $Path 失败: $($_.Exception.Message)"
            if ($_.ErrorDetails -and $_.ErrorDetails.Message) {
                Write-Note $_.ErrorDetails.Message
            }
        }
        return $null
    }
}

function Get-LatestFile([string]$Dir, [string]$Filter) {
    if ([string]::IsNullOrWhiteSpace($Dir) -or -not (Test-Path $Dir)) { return $null }
    $f = Get-ChildItem -Path $Dir -Filter $Filter -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if ($null -eq $f) { return $null }
    return $f.FullName
}

function Wait-Until {
    param([scriptblock]$Condition, [int]$TimeoutSec = 25, [int]$IntervalMs = 500)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) { return $true }
        Start-Sleep -Milliseconds $IntervalMs
    }
    return $false
}

function Stop-StartedProcess($Proc) {
    if ($null -eq $Proc) { return }
    try {
        if (-not $Proc.HasExited) {
            Stop-Process -Id $Proc.Id -Force -ErrorAction SilentlyContinue
            Write-Info "已结束进程 $($Proc.Id)（非优雅，仅用于不落盘的 agent/viewer）"
        }
    }
    catch { }
}

# ============================================================
# 路径与默认值
# ============================================================
$RepoRoot = Resolve-RepoRoot
if ([string]::IsNullOrWhiteSpace($LogDir)) { $LogDir = Join-Path $RepoRoot 'target\phase2-logs' }
if ([string]::IsNullOrWhiteSpace($RecorderOut)) { $RecorderOut = Join-Path $RepoRoot 'recordings' }
if ([string]::IsNullOrWhiteSpace($RecorderExe)) { $RecorderExe = Join-Path $RepoRoot 'target\release\rebleach-recorder.exe' }
if ([string]::IsNullOrWhiteSpace($ControllerExe)) { $ControllerExe = Join-Path $RepoRoot 'target\release\rebleach-client.exe' }
if ([string]::IsNullOrWhiteSpace($ServerExe)) { $ServerExe = Join-Path $RepoRoot 'target\release\rebleach-server.exe' }
if ([string]::IsNullOrWhiteSpace($AgentExe)) { $AgentExe = $ControllerExe }
if ([string]::IsNullOrWhiteSpace($AgentLog)) {
    if ($env:ProgramData) { $AgentLog = Join-Path $env:ProgramData 'Rebleach\rebleach.log' }
    else { $AgentLog = Join-Path $RepoRoot 'target\phase2-logs\agent-service.log' }
}

if (-not $DryRun) {
    if (-not (Test-Path $script:LogDir)) { [void](New-Item -ItemType Directory -Path $script:LogDir -Force) }
    if (-not (Test-Path $script:LogDir)) { New-Item -ItemType Directory -Path $script:LogDir -Force | Out-Null }
}
$script:LogDir = $LogDir

if ($Stage -contains 'all') {
    $Stage = @('preflight', 'check', 'test', 'build')
    Write-Info 'all = preflight,check,test,build；e2e/audio/probe 需真机人工介入，请单独指定'
}

# ============================================================
# 0. 预检
# ============================================================
function Stage-Preflight {
    Write-Head '0/7 预检（环境 / 仓库 / 单仓库 viewer 契约）'

    Write-Info "仓库根: $RepoRoot"
    Write-Info "日志目录: $script:LogDir"

    if ($env:OS -ne 'Windows_NT') {
        Write-Bad "当前不是 Windows（OS=$env:OS）。本脚本的编译/真机步骤无法在 Linux 沙箱完成"
    }
    else {
        try {
            $osv = (Get-CimInstance Win32_OperatingSystem -ErrorAction Stop).Caption
            Write-Ok "Windows 环境: $osv"
        }
        catch {
            Write-Warn "Windows 版本获取失败（Get-CimInstance 不可用），继续"
        }
    }

    # Rust
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    $rustc = Get-Command rustc -ErrorAction SilentlyContinue
    if ($cargo -and $rustc) {
        $rv = (& rustc --version) 2>&1
        Write-Ok "rustc: $rv"
        if ($rv -match 'rustc (\d+)\.(\d+)') {
            $maj = [int]$Matches[1]; $min = [int]$Matches[2]
            # edition 2024 需要 rustc >= 1.85；Cargo.toml 里 rust-version=1.80 与实际不符
            if ($maj -lt 1 -or ($maj -eq 1 -and $min -lt 85)) {
                Write-Bad "rustc $maj.$min 过低：edition 2024 需要 >= 1.85（workspace 声明 rust-version=1.80 与实际不一致）"
            }
        }
    }
    else {
        Write-Bad '未找到 cargo/rustc（安装 rustup 后重开终端）'
        return
    }

    # target
    if ($DryRun) {
        Write-Info "DryRun: 跳过 rustup target 检查（应为 $Target）"
    }
    else {
        $installed = @(& rustup target list --installed 2>$null)
        if ($installed -contains $Target) {
            Write-Ok "已安装 target: $Target"
        }
        else {
            Write-Info "安装 target: $Target"
            $code = Invoke-Native -Exe 'rustup' -Arguments @('target', 'add', $Target) -LogName 'rustup-target.log'
            if ($code -eq 0) { Write-Ok "rustup target add $Target" } else { Write-Bad "rustup target add $Target 失败（exit=$code）" }
        }
    }

    # MSVC / Windows SDK（cargo check 也要链接 build script）
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
        if ($vsPath) {
            Write-Ok "MSVC Build Tools: $vsPath"
            $link = Get-ChildItem -Path (Join-Path $vsPath 'VC\Tools\MSVC') -Filter link.exe -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($link) { Write-Ok "找到 link.exe: $($link.FullName)" }
            else { Write-Warn '找到 VS 安装但未定位到 link.exe，请在 “x64 Native Tools Command Prompt” 中运行本脚本' }
        }
        else {
            Write-Bad '未找到 VC++ 工具集：需要 VS Build Tools 的 “使用 C++ 的桌面开发”（openh264-sys2 / 各 build script 需链接）'
        }
    }
    else {
        Write-Warn '未找到 vswhere.exe：若 cargo 能在当前终端链接成功可忽略'
    }

    $sdkRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Include'
    if (Test-Path $sdkRoot) {
        $sdk = Get-ChildItem $sdkRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
        Write-Ok "Windows SDK: $($sdk.Name)"
    }
    else {
        Write-Warn '未找到 Windows SDK 10（WGC/WinRT 需要）'
    }

    # ffprobe
    $fp = Get-Command $Ffprobe -ErrorAction SilentlyContinue
    if ($fp) {
        $v = (& $Ffprobe -version) 2>&1 | Select-Object -First 1
        Write-Ok "ffprobe: $v"
    }
    else {
        Write-Warn "未找到 $Ffprobe：probe 阶段无法自动校验，需手动 ffprobe/播放器核对"
    }
    $fm = Get-Command $Ffmpeg -ErrorAction SilentlyContinue
    if (-not $fm) { Write-Warn "未找到 $Ffmpeg：MP4 解码自检将跳过" }

    # 仓库提交与文件
    if (Test-Path (Join-Path $RepoRoot '.git')) {
        $head = [string](& git -C $RepoRoot rev-parse HEAD 2>$null)
        $head = $head.Trim()
        Write-Info "HEAD = $head"
        if ($head -eq $ExpectedCommit) {
            Write-Ok "提交号匹配 $ExpectedCommit"
        }
        else {
            Write-Warn "提交号不是 $ExpectedCommit（脚本针对该提交；若已合并请自行确认差异）"
        }
        $dirty = (& git -C $RepoRoot status --porcelain) 2>&1
        if ($dirty) { Write-Warn "工作区有未提交改动（不影响验证，但结论需注明）" }
    }
    else {
        Write-Bad "不是 git 仓库: $RepoRoot"
    }

    $required = @(
        'client/src/audio_loopback.rs',
        'client/src/webviewer.rs',
        'client/src/rbf1.rs',
        'client/src/audio.rs',
        'client/src/audio_codec.rs',
        'client/src/recorder.rs',
        'client/src/bin/recorder.rs',
        'client/tests/viewer_ws_mock.rs'
    )
    $missing = @()
    foreach ($rel in $required) {
        if (-not (Test-Path (Join-Path $RepoRoot $rel))) { $missing += $rel }
    }
    if ($missing.Count -eq 0) { Write-Ok 'RBF1 / webviewer / recorder 源文件齐全' }
    else { Write-Bad ("缺少文件: " + ($missing -join ', ') + ' —— 当前检出不是 integ/phase2') }

    # 单仓库契约：server 与 client 必须同时具备 viewer 能力，且消息字段一致
    $srvRoot = $RepoRoot
    if (-not [string]::IsNullOrWhiteSpace($ServerRepoRoot)) {
        if (Test-Path $ServerRepoRoot) {
            $srvRoot = (Resolve-Path $ServerRepoRoot).Path
            Write-Info "使用 -ServerRepoRoot 覆盖服务端源码目录: $srvRoot"
        }
        else {
            Write-Bad "-ServerRepoRoot 不存在: $ServerRepoRoot（回退到 -RepoRoot）"
        }
    }
    else {
        Write-Note '未提供 -ServerRepoRoot：按单仓库（integ/phase2）检查 server/'
    }
    Test-ViewerContract -SrvRoot $srvRoot
}

# 单仓库契约检查：文件 / 路由 / 嵌入 / 两端消息字段 / RBF1 常量
function Test-ViewerContract([string]$SrvRoot) {
    $srvMain = Join-Path $SrvRoot 'server\src\main.rs'
    $viewerHtml = Join-Path $SrvRoot 'server\web\viewer.html'
    $doc = Join-Path $RepoRoot 'docs\Phase2-WebViewer-协议.md'
    $webviewer = Join-Path $RepoRoot 'client\src\webviewer.rs'
    $rbf1 = Join-Path $RepoRoot 'client\src\rbf1.rs'
    $proto = Join-Path $RepoRoot 'client\src\protocol.rs'

    foreach ($pair in @(
            @{ Label = 'server/web/viewer.html'; Path = $viewerHtml },
            @{ Label = 'client/src/webviewer.rs'; Path = $webviewer },
            @{ Label = 'client/src/rbf1.rs'; Path = $rbf1 },
            @{ Label = 'client/src/protocol.rs'; Path = $proto },
            @{ Label = 'docs/Phase2-WebViewer-协议.md'; Path = $doc },
            @{ Label = 'server/src/main.rs'; Path = $srvMain }
        )) {
        if (Test-Path $pair.Path) { Write-Ok "存在: $($pair.Label)" }
        else { Write-Bad "缺少: $($pair.Label)（$($pair.Path)）" }
    }
    if (-not (Test-Path $srvMain) -or -not (Test-Path $proto) -or -not (Test-Path $rbf1)) { return }

    $srvText = Get-Content $srvMain -Raw
    $cliText = Get-Content $proto -Raw
    $rbfText = Get-Content $rbf1 -Raw

    # /viewer 路由 + 页面嵌入（include_str! 在 admin_page! 宏里展开）
    if ($srvText -match '\.route\(\s*"/viewer"\s*,\s*get\(') {
        Write-Ok 'server 已注册路由 /viewer'
    }
    else {
        Write-Bad 'server 缺少 .route("/viewer", get(...))'
    }
    if ($srvText -match 'admin_page!\(\s*page_viewer\s*,\s*"\.\./web/viewer\.html"\s*\)') {
        Write-Ok 'server/web/viewer.html 由 include_str! 编入二进制'
    }
    else {
        Write-Bad 'server 未把 ../web/viewer.html 编入（admin_page!/include_str! 缺失）'
    }

    # 票据 / viewer 注册表 / RBF1 扇出
    foreach ($pat in @('prepare_viewer', 'session_tickets', 'viewer_joined', 'MEDIA_HEADER_LEN: usize = 22')) {
        if ($srvText.Contains($pat)) { Write-Ok "server 含契约标记: $pat" }
        else { Write-Bad "server 缺少契约标记: $pat" }
    }

    # Incoming.viewer 两端一致：字段名 + bool 类型 + serde(default) + server 下发 true
    $reField = [regex]'(?s)Incoming\s*\{(?:(?!\}).)*?viewer\s*:\s*bool'
    $reDefault = [regex]'(?s)Incoming\s*\{(?:(?!\}).)*?#\[serde\(default\)\]\s*viewer\s*:\s*bool'
    if ($reField.IsMatch($srvText) -and $reField.IsMatch($cliText)) {
        Write-Ok 'Incoming.viewer: bool 两端字段一致'
    }
    else {
        Write-Bad 'Incoming.viewer: bool 两端不一致（server/client protocol.rs）'
    }
    if ($reDefault.IsMatch($srvText) -and $reDefault.IsMatch($cliText)) {
        Write-Ok 'Incoming.viewer 两端都带 #[serde(default)]（旧端兼容）'
    }
    else {
        Write-Warn 'Incoming.viewer 的 #[serde(default)] 只在一端存在（旧端可能解析失败）'
    }
    if ($srvText -match 'viewer:\s*true') {
        Write-Ok 'server 对票据 viewer 下发 viewer:true'
    }
    else {
        Write-Bad 'server 未下发 viewer:true（被控端不会进入 RBF1 推流）'
    }

    # ViewerControl / ViewerPayload / ViewerLeft 两端都有
    foreach ($name in @('ViewerControl', 'ViewerPayload', 'ViewerLeft')) {
        if ($srvText.Contains($name) -and $cliText.Contains($name)) { Write-Ok "$name 两端都存在" }
        else { Write-Bad "$name 只在一端存在" }
    }

    # RBF1 常量一致：22 字节头 / kind 0..=1 / 256KiB 单帧上限
    if ($rbfText -match 'HEADER_LEN:\s*usize\s*=\s*22' -and $srvText -match 'MEDIA_HEADER_LEN:\s*usize\s*=\s*22') {
        Write-Ok 'RBF1 头长 22 两端一致'
    }
    else {
        Write-Bad 'RBF1 头长两端不一致'
    }
    if ($srvText -match 'bytes\[4\]\s*>\s*1' -and $rbfText -match 'KIND_AUDIO:\s*u8\s*=\s*1') {
        Write-Ok 'RBF1 kind 取值 0/1 两端一致'
    }
    else {
        Write-Warn '未确认 RBF1 kind 校验（server bytes[4] > 1 / client KIND_AUDIO=1）'
    }
    if ($srvText -match 'default_value_t\s*=\s*262_144' -and $rbfText -match 'DEFAULT_MAX_FRAME:\s*usize\s*=\s*256\s*\*\s*1024') {
        Write-Ok '单帧上限 256KiB：client DEFAULT_MAX_FRAME 与 server --ws-max-frame 默认一致'
    }
    else {
        Write-Warn '未确认 256KiB 单帧上限一致性'
    }

    # 上行白名单（viewer 不能注入输入）
    if ($cliText -match '(?s)pub fn viewer_allows\(.*?RequestKeyframe' -and $webviewer -and (Test-Path $webviewer)) {
        Write-Ok 'client viewer_allows 白名单存在（Hello/Ping/MediaFeedback/RequestKeyframe）'
    }
    else {
        Write-Warn '未确认 viewer_allows 白名单'
    }
}

# ============================================================
# 1. cargo check
# ============================================================
function Stage-Check {
    Write-Head '1/7 cargo check（desktop + MSVC）'

    $cargoArgs = Get-CargoArgs @('check', '-p', 'rebleach-client', '--features', 'desktop', '--target', $Target)
    $code = Invoke-Native -Exe 'cargo' -Arguments $cargoArgs -LogName 'cargo-check-desktop.log'
    if ($code -eq 0) { Write-Ok 'cargo check -p rebleach-client --features desktop --target' }
    else { Write-Bad "cargo check（desktop/$Target）失败 exit=$code（见 target\phase2-logs\cargo-check-desktop.log）" }

    # 额外：证明无 desktop 的 recorder 也能编译（平台中立）
    $args2 = Get-CargoArgs @('check', '-p', 'rebleach-client', '--no-default-features', '--bin', 'rebleach-recorder')
    $code2 = Invoke-Native -Exe 'cargo' -Arguments $args2 -LogName 'cargo-check-recorder-lean.log'
    if ($code2 -eq 0) { Write-Ok 'cargo check --no-default-features --bin rebleach-recorder' }
    else { Write-Warn "recorder 瘦构建检查失败 exit=$code2（说明 recorder 混入了 desktop 依赖）" }

    if ($WithOpus) {
        Write-Info 'Opus 路径需要 opus.lib（LIB 路径）+ 运行时 opus.dll；未准备时此步会链接失败'
        $args3 = Get-CargoArgs @('check', '-p', 'rebleach-client', '--features', 'desktop,opus', '--target', $Target)
        $code3 = Invoke-Native -Exe 'cargo' -Arguments $args3 -LogName 'cargo-check-opus.log'
        if ($code3 -eq 0) { Write-Ok 'cargo check --features desktop,opus' }
        else { Write-Warn "opus feature 检查失败 exit=$code3（缺 libopus 时属预期，记录为未验证）" }
    }
}

# ============================================================
# 2. 单元/集成测试
# ============================================================
function Stage-Test {
    Write-Head '2/7 cargo test（平台中立：RBF1 / recorder / audio_codec）'

    $cargoArgs = Get-CargoArgs @('test', '-p', 'rebleach-client', '--no-default-features', '--lib')
    $code = Invoke-Native -Exe 'cargo' -Arguments $cargoArgs -LogName 'cargo-test-lib.log'
    if ($code -eq 0) { Write-Ok 'cargo test --no-default-features --lib' }
    else { Write-Bad "cargo test --lib 失败 exit=$code" }

    $args2 = Get-CargoArgs @('test', '-p', 'rebleach-client', '--no-default-features', '--test', 'viewer_ws_mock')
    $code2 = Invoke-Native -Exe 'cargo' -Arguments $args2 -LogName 'cargo-test-viewer-mock.log'
    if ($code2 -eq 0) { Write-Ok 'cargo test --no-default-features --test viewer_ws_mock' }
    else { Write-Bad "viewer_ws_mock 失败 exit=$code2（MP4 封装 / RBF1 重组 / WAV 头）" }
}

# ============================================================
# 3. release 构建
# ============================================================
function Stage-Build {
    Write-Head '3/7 cargo build（recorder + 被控端 CLI）'

    $cargoArgs = Get-CargoArgs @('build', '--release', '-p', 'rebleach-client', '--bin', 'rebleach-recorder')
    $code = Invoke-Native -Exe 'cargo' -Arguments $cargoArgs -LogName 'cargo-build-recorder.log'
    if ($code -eq 0 -and (Test-Path $RecorderExe)) {
        $size = (Get-Item $RecorderExe).Length
        Write-Ok "rebleach-recorder.exe 构建成功（$([math]::Round($size / 1MB, 1)) MB）"
    }
    elseif ($code -eq 0) {
        Write-Warn "cargo build 成功但未找到 $RecorderExe"
    }
    else {
        Write-Bad "cargo build --bin rebleach-recorder 失败 exit=$code"
    }

    # e2e 需要一个可当被控端的可执行文件
    $args2 = Get-CargoArgs @('build', '--release', '-p', 'rebleach-client', '--bin', 'rebleach-client')
    $code2 = Invoke-Native -Exe 'cargo' -Arguments $args2 -LogName 'cargo-build-client.log'
    if ($code2 -eq 0 -and (Test-Path $ControllerExe)) {
        Write-Ok 'rebleach-client.exe 构建成功（e2e 被控端/主控端）'
    }
    else {
        Write-Warn "rebleach-client.exe 构建失败 exit=$code2（e2e 需改用已构建的 Tauri agent）"
    }

    # 单仓库：服务端同仓构建（票据 / viewer / RBF1 扇出都在 server/src/main.rs）
    $argsSrv = Get-CargoArgs @('build', '--release', '-p', 'rebleach-server')
    $codeSrv = Invoke-Native -Exe 'cargo' -Arguments $argsSrv -LogName 'cargo-build-server.log'
    if ($codeSrv -eq 0 -and (Test-Path $ServerExe)) {
        $srvSize = (Get-Item $ServerExe).Length
        Write-Ok "rebleach-server.exe 构建成功（$([math]::Round($srvSize / 1MB, 1)) MB，含 viewer/ticket）"
    }
    elseif ($codeSrv -eq 0) {
        Write-Warn "cargo build 成功但未找到 $ServerExe"
    }
    else {
        Write-Bad "cargo build -p rebleach-server 失败 exit=$codeSrv"
    }

    if ($WithOpus) {
        $args3 = Get-CargoArgs @('build', '--release', '-p', 'rebleach-client', '--bin', 'rebleach-recorder', '--features', 'opus')
        $code3 = Invoke-Native -Exe 'cargo' -Arguments $args3 -LogName 'cargo-build-recorder-opus.log'
        if ($code3 -eq 0) { Write-Ok 'recorder（opus）构建成功 → 音频应落 Ogg' }
        else { Write-Warn "recorder（opus）构建失败 exit=$code3" }
    }
}

# ============================================================
# 4. e2e：服务端 / 被控端 / 票据 / recorder / 浏览器
# ============================================================
function Ensure-Server {
    try {
        $h = Invoke-WebRequest -Uri ($ServerAddr.TrimEnd('/') + '/health') -UseBasicParsing -TimeoutSec 3
        if ($h.StatusCode -eq 200) {
            Write-Ok "服务端在线: $ServerAddr"
            return $true
        }
    }
    catch { }

    if ([string]::IsNullOrWhiteSpace($ServerExe) -or -not (Test-Path $ServerExe)) {
        Write-Bad "服务端未运行且未找到可执行文件：$ServerExe"
        Write-Note '单仓库默认用 target\release\rebleach-server.exe；先跑 -Stage build，或用 -ServerExe 指定路径'
        return $false
    }

    $db = Join-Path $script:LogDir 'rebleach.db'
    $argLine = "--addr 0.0.0.0:8088 --db `"$db`""
    if (-not $NoInsecureDefaults) { $argLine += ' --allow-insecure-defaults' }
    Write-Host ">> Start-Process $ServerExe $argLine" -ForegroundColor DarkGray
    if ($DryRun) { return $true }

    $script:StartedServer = Start-Process -FilePath $ServerExe -ArgumentList $argLine -PassThru `
        -RedirectStandardOutput (Join-Path $script:LogDir 'server.out.log') `
        -RedirectStandardError (Join-Path $script:LogDir 'server.err.log')
    $ok = Wait-Until -TimeoutSec 25 -Condition {
        try {
            $r = Invoke-WebRequest -Uri ($ServerAddr.TrimEnd('/') + '/health') -UseBasicParsing -TimeoutSec 2
            return ($r.StatusCode -eq 200)
        }
        catch { return $false }
    }
    if ($ok) { Write-Ok '服务端已启动' } else { Write-Bad '服务端启动后 /health 不可用' }
    return $ok
}

function Get-AgentDeviceId {
    if (-not [string]::IsNullOrWhiteSpace($AgentId)) {
        if ($AgentId -notmatch '^\d+$') {
            Write-Bad "-AgentId 必须是纯数字（服务端 validate_device_id 只接受数字）: $AgentId"
            return $null
        }
        return $AgentId
    }
    $devices = Invoke-Api -Path '/api/v1/devices' -AllowFail
    if ($null -eq $devices) { return $null }
    $list = @($devices.data)
    $controlled = @($list | Where-Object { $_.role -eq 'controlled' })
    if ($controlled.Count -eq 1) {
        Write-Ok "自动选中唯一被控端: $($controlled[0].id)（$($controlled[0].hostname)）"
        return [string]$controlled[0].id
    }
    Write-Bad "无法唯一确定被控端（controlled=$($controlled.Count)），请显式指定 -AgentId <纯数字设备ID>"
    return $null
}

function Start-AgentCli([string]$Id) {
    if (-not (Test-Path $AgentExe)) {
        Write-Bad "未找到被控端可执行文件: $AgentExe"
        return $null
    }
    $ws = Convert-ToWsUrl $ServerAddr
    $argLine = "--server `"$ws`" --id $Id --role controlled --fps 30"
    Write-Host ">> Start-Process $AgentExe $argLine" -ForegroundColor DarkGray
    if ($DryRun) { return $null }
    $out = Join-Path $script:LogDir ("agent-$Id.out.log")
    $err = Join-Path $script:LogDir ("agent-$Id.err.log")
    $p = Start-Process -FilePath $AgentExe -ArgumentList $argLine -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    Write-Info "被控端日志: $out / $err"
    return $p
}

function New-SessionAndTickets([string]$DeviceId, [string]$Kind = 'phase2-rbf1') {
    $sess = Invoke-Api -Method POST -Path '/api/v1/sessions' -Body @{ device_id = $DeviceId; kind = $Kind }
    if ($null -eq $sess -or -not $sess.data) { return $null }
    $sid = [string]$sess.data.id
    Write-Ok "会话已创建: $sid"

    $rec = Invoke-Api -Method POST -Path "/api/v1/sessions/$sid/ticket" -Body @{ mode = 'record' }
    if ($null -eq $rec) { return $null }
    Write-Ok "record 票据已签发（TTL=$($rec.ttl_secs)s, ws=$($rec.ws_url)）"

    $view = Invoke-Api -Method POST -Path "/api/v1/sessions/$sid/ticket" -Body @{ mode = 'view' }
    if ($null -ne $view) { Write-Ok 'view 票据已签发' }

    return [pscustomobject]@{
        SessionId = $sid
        RecTicket = [string]$rec.ticket
        ViewTicket = if ($null -ne $view) { [string]$view.ticket } else { '' }
        WsUrl = [string]$rec.ws_url
    }
}

function Stage-E2E {
    Write-Head '4/7 真机联调：server / agent / 票据 / recorder / 浏览器'

    if (-not (Ensure-Server)) { return }
    if ($DryRun) { Write-Info 'DryRun：e2e 需要真实 server/agent，跳过 HTTP 与票据调用'; return }

    # 单仓库契约探测：/viewer 页面必须存在（server/web/viewer.html 由 include_str! 编入）
    try {
        $v = Invoke-WebRequest -Uri ($ServerAddr.TrimEnd('/') + '/viewer') -UseBasicParsing -TimeoutSec 5
        if ($v.StatusCode -eq 200) { Write-Ok '/viewer 页面可访问（单仓库 server 已包含 viewer）' }
    }
    catch {
        Write-Bad '/viewer 不可访问：当前 server 不是 integ/phase2（缺 viewer 路由/页面）'
    }
    Write-Note '采集管线互斥：若有 WebRTC 主控端在线，viewer 会被拒绝并在页面显示“主控端已接入”；断开主控端后自动恢复'

    $dev = Get-AgentDeviceId
    if (-not $dev) { return }

    # 设备“在线”判定：注册行存在且 last_seen 在 120s 内（仅注册过但进程没起会拿到 409）
    $devices = Invoke-Api -Path '/api/v1/devices' -AllowFail
    $online = $false
    if ($null -ne $devices) {
        $nowEpoch = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        $row = $devices.data | Where-Object { $_.id -eq $dev } | Select-Object -First 1
        if ($null -ne $row -and $null -ne $row.last_seen) {
            if ([int64]$row.last_seen -gt ($nowEpoch - 120)) { $online = $true }
        }
    }
    if (-not $online) {
        Write-Info "设备 $dev 不在线（未注册或 last_seen 过期），尝试启动被控端 CLI"
        $script:StartedAgent = Start-AgentCli $dev
        $ok = Wait-Until -TimeoutSec 25 -Condition {
            $d = Invoke-Api -Path '/api/v1/devices' -AllowFail
            if ($null -eq $d) { return $false }
            $r = $d.data | Where-Object { $_.id -eq $dev } | Select-Object -First 1
            if ($null -eq $r -or $null -eq $r.last_seen) { return $false }
            return ([int64]$r.last_seen -gt ([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - 120))
        }
        if ($ok) { Write-Ok "被控端 $dev 已在线" } else { Write-Bad "被控端 $dev 未上线（检查 agent 日志/服务端地址）" }
    }
    else {
        Write-Ok "被控端 $dev 已在线"
    }

    $t = New-SessionAndTickets $dev
    if ($null -eq $t) { return }

    $outDir = $RecorderOut
    if (-not $DryRun -and -not (Test-Path $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }

    $recArgs = "--server `"$($t.WsUrl)`" --target $dev --ticket `"$($t.RecTicket)`" --out `"$outDir`" --segment-secs $SegmentSecs"
    Write-Head '待执行命令（占位已填当前值）'
    Write-Host "# 1) 录制端（票据一次性、TTL 30s，请立即执行）" -ForegroundColor Yellow
    Write-Host "& `"$RecorderExe`" $recArgs"
    Write-Host ''
    Write-Host "# 2) 浏览器 viewer（必须 localhost 或 https，否则非安全上下文会拒绝连接）" -ForegroundColor Yellow
    Write-Host "$($ServerAddr.TrimEnd('/'))/viewer?ticket=$($t.ViewTicket)"
    Write-Host ''
    Write-Host "# 3) 被控端（若已由 app/服务托管则无需重复启动）" -ForegroundColor Yellow
    Write-Host "& `"$AgentExe`" --server $(Convert-ToWsUrl $ServerAddr) --id $dev --role controlled --fps 30"
    Write-Host ''
    Write-Note '收尾：在录制端控制台按 Ctrl+C（不要直接杀进程，否则 WAV 头/MP4 moov 不会回填）'

    if ($LaunchRecorder -and -not $DryRun) {
        Start-Process -FilePath $RecorderExe -ArgumentList $recArgs -WorkingDirectory $RepoRoot | Out-Null
        Write-Info '录制端已在新控制台启动'
    }

    if ($OpenViewer -and -not $NoBrowser -and -not $DryRun -and $t.ViewTicket) {
        $url = "$($ServerAddr.TrimEnd('/'))/viewer?ticket=$($t.ViewTicket)"
        try {
            Start-Process $url
            Write-Info "已打开浏览器: $url"
        }
        catch { Write-Warn "无法自动打开浏览器: $url" }
    }

    if (-not $AutoContinue) {
        Write-Host ''
        Read-Host '完成一段录制（建议 >=30s，包含画面变化与声音）后，在录制端按 Ctrl+C，再回车继续校验' | Out-Null
    }
    Stage-Probe
}

# ============================================================
# 5. ffprobe 校验
# ============================================================
function Get-Probe([string]$Path) {
    $raw = & $Ffprobe -v error -print_format json -show_format -show_streams -count_frames $Path 2>&1
    if ($LASTEXITCODE -ne 0) { return $null }
    $txt = ($raw -join "`n")
    try { return ($txt | ConvertFrom-Json) } catch { return $null }
}

function Stage-Probe {
    Write-Head '5/7 ffprobe 校验录制产物'

    if (-not (Test-Path $RecorderOut)) {
        Write-Bad "录制目录不存在: $RecorderOut"
        return
    }

    $mp4 = Get-LatestFile $RecorderOut '*.mp4'
    $wav = Get-LatestFile $RecorderOut '*.wav'
    $ogg = Get-LatestFile $RecorderOut '*.ogg'

    Write-Info "MP4: $mp4"
    Write-Info "WAV: $wav"
    Write-Info "OGG: $ogg"

    $mp4Dur = $null
    $audioDur = $null

    # ---- MP4（契约：仅视频轨，H.264 直封，不转码）----
    if ($null -eq $mp4) {
        Write-Bad '未找到 MP4（首帧必须是关键帧；检查 agent 是否发出 IDR / 票据是否被拒）'
    }
    else {
        $size = (Get-Item $mp4).Length
        if ($size -gt 1024) { Write-Ok "MP4 大小 $([math]::Round($size / 1024, 1)) KB" }
        else { Write-Bad "MP4 过小（$size B）：可能未收到关键帧或被硬杀" }

        $p = Get-Probe $mp4
        if ($null -eq $p) {
            Write-Bad 'ffprobe 无法解析 MP4（常见原因：录制端被强杀，moov 未回填）'
        }
        else {
            $streams = @($p.streams)
            $video = $streams | Where-Object { $_.codec_type -eq 'video' } | Select-Object -First 1
            $audio = @($streams | Where-Object { $_.codec_type -eq 'audio' })

            if ($streams.Count -eq 1 -and $null -ne $video) { Write-Ok 'MP4 仅含 1 条视频轨（音频独立成文件，符合契约）' }
            else { Write-Bad "MP4 流数量异常: $($streams.Count)（期望仅视频轨）" }

            if ($null -ne $video -and $video.codec_name -eq 'h264') { Write-Ok 'MP4 视频编码 = h264（无转码）' }
            else { Write-Bad "MP4 视频编码不是 h264: $($video.codec_name)" }

            if ($null -ne $video -and [int]$video.width -gt 0 -and [int]$video.height -gt 0) {
                Write-Ok "MP4 分辨率 $($video.width)x$($video.height)"
                if (([int]$video.width % 2) -eq 0 -and ([int]$video.height % 2) -eq 0) {
                    Write-Ok 'MP4 宽高为偶数（yuv420p 要求）'
                }
                else { Write-Bad 'MP4 宽高非偶数，部分解码器会花屏' }
            }
            else { Write-Bad 'MP4 分辨率无效（SPS 解析失败？）' }

            if ($audio.Count -eq 0) { Write-Ok 'MP4 内无音频轨（符合“音频独立文件”设计）' }
            else { Write-Warn "MP4 内出现 $($audio.Count) 条音频轨，与契约不符" }

            $mp4Dur = [double]$p.format.duration
            if ($mp4Dur -gt 0.5) { Write-Ok "MP4 时长 $([math]::Round($mp4Dur, 2))s" }
            else { Write-Bad "MP4 时长异常: $mp4Dur" }

            if ($null -ne $video -and $null -ne $video.nb_read_frames) {
                if ([int]$video.nb_read_frames -gt 0) { Write-Ok "MP4 帧数 $($video.nb_read_frames)" }
                else { Write-Bad 'MP4 帧数为 0' }
            }

            # 解码自检
            if (Get-Command $Ffmpeg -ErrorAction SilentlyContinue) {
                $nullSink = 'NUL'
                $dec = & $Ffmpeg -v error -i $mp4 -f null $nullSink 2>&1
                if ($LASTEXITCODE -eq 0 -and -not $dec) { Write-Ok 'MP4 完整解码通过（无错误输出）' }
                elseif ($LASTEXITCODE -eq 0) { Write-Warn "MP4 可解码但有告警: $($dec | Select-Object -First 3)" }
                else { Write-Bad "MP4 解码失败: $($dec | Select-Object -First 3)" }
            }
        }
    }

    # ---- WAV（无 opus feature 时 RBF1 音频落盘格式）----
    if ($null -ne $wav) {
        $p = Get-Probe $wav
        if ($null -eq $p) {
            Write-Bad 'ffprobe 无法解析 WAV（WAV 头未回填：录制端被强杀）'
        }
        else {
            $s = @($p.streams)[0]
            if ($s.codec_name -eq 'pcm_s16le') { Write-Ok 'WAV 编码 = pcm_s16le' } else { Write-Bad "WAV 编码异常: $($s.codec_name)" }
            if ([int]$s.sample_rate -eq 48000) { Write-Ok 'WAV 采样率 48000' } else { Write-Bad "WAV 采样率异常: $($s.sample_rate)" }
            if ([int]$s.channels -eq 2) { Write-Ok 'WAV 声道数 2' } else { Write-Bad "WAV 声道数异常: $($s.channels)" }
            $audioDur = [double]$p.format.duration
            if ($audioDur -gt 0.5) { Write-Ok "WAV 时长 $([math]::Round($audioDur, 2))s" } else { Write-Bad "WAV 时长异常: $audioDur" }
        }
    }
    elseif ($null -eq $ogg) {
        Write-Warn '未找到 WAV/OGG：若期望有系统声音，说明音频采集未启用（见 audio 阶段）'
    }

    # ---- Ogg Opus（仅 --features opus 构建）----
    if ($null -ne $ogg) {
        $p = Get-Probe $ogg
        if ($null -eq $p) {
            Write-Bad 'ffprobe 无法解析 Ogg（页未收尾）'
        }
        else {
            $s = @($p.streams)[0]
            if ($s.codec_name -eq 'opus') { Write-Ok 'Ogg 编码 = opus' } else { Write-Bad "Ogg 编码异常: $($s.codec_name)" }
            if ([int]$s.sample_rate -eq 48000) { Write-Ok 'Ogg 采样率 48000' } else { Write-Warn "Ogg 采样率: $($s.sample_rate)（Opus 恒定 48k 输出）" }
            if ([int]$s.channels -eq 2) { Write-Ok 'Ogg 声道数 2' } else { Write-Bad "Ogg 声道数异常: $($s.channels)" }
            $audioDur = [double]$p.format.duration
            if ($audioDur -gt 0.5) { Write-Ok "Ogg 时长 $([math]::Round($audioDur, 2))s" } else { Write-Bad "Ogg 时长异常: $audioDur" }
        }
    }

    # ---- 音视频时长一致性（同一段应接近）----
    if ($null -ne $mp4Dur -and $null -ne $audioDur) {
        $delta = [math]::Abs($mp4Dur - $audioDur)
        if ($delta -le 2.0) { Write-Ok "音视频时长差 $([math]::Round($delta, 2))s（<=2s）" }
        else { Write-Warn "音视频时长差 $([math]::Round($delta, 2))s（>2s，检查掉帧/时间戳回退）" }
    }

    # ---- 审计日志 ----
    $audit = Join-Path $RecorderOut 'audit.jsonl'
    if (Test-Path $audit) {
        Write-Ok "审计日志存在: $audit"
        foreach ($ev in @('recorder_start', 'segment_open', 'segment_close', 'recorder_stop')) {
            if (Select-String -Path $audit -SimpleMatch -Pattern $ev -Quiet) { Write-Ok "audit 含 $ev" }
            else { Write-Warn "audit 缺少 $ev（若录制端被强杀，recorder_stop 缺失属预期）" }
        }
    }
    else {
        Write-Warn "未找到 audit.jsonl（$RecorderOut）"
    }
}

# ============================================================
# 6. 音频降级检查
# ============================================================
function Stage-Audio {
    Write-Head '6/7 音频不可用降级检查（RBLEACH_AUDIO_SOURCE=off/system/mic）'

    if (-not (Ensure-Server)) { return }
    if ($DryRun) { Write-Info 'DryRun：跳过音频阶段（需要真实声卡与真实进程）'; return }
    if (-not (Test-Path $AgentExe)) { Write-Bad "未找到被控端: $AgentExe"; return }
    if (-not (Test-Path $RecorderExe)) { Write-Bad "未找到录制端: $RecorderExe"; return }

    $modes = @('off', 'system', 'mic')
    $summary = New-Object System.Collections.ArrayList

    foreach ($mode in $modes) {
        $id = $AgentId
        if ([string]::IsNullOrWhiteSpace($id)) { $id = Get-AgentDeviceId }
        if ($id -notmatch '^\d+$') { Write-Bad "音频阶段需要纯数字 -AgentId"; return }

        $outDir = Join-Path $RecorderOut ("audio-$mode")
        if (-not $DryRun) {
            if (Test-Path $outDir) { Remove-Item $outDir -Recurse -Force -ErrorAction SilentlyContinue }
            New-Item -ItemType Directory -Path $outDir -Force | Out-Null
        }

        $agentOut = Join-Path $script:LogDir ("agent-audio-$mode.out.log")
        $agentErr = Join-Path $script:LogDir ("agent-audio-$mode.err.log")
        $ws = Convert-ToWsUrl $ServerAddr

        Write-Info "=== 模式 $mode：启动被控端（RBLEACH_AUDIO_SOURCE=$mode）==="
        $old = $env:RBLEACH_AUDIO_SOURCE
        $env:RBLEACH_AUDIO_SOURCE = $mode
        $agentArgs = "--server `"$ws`" --id $id --role controlled --fps 30"
        $agent = $null
        if (-not $DryRun) {
            $agent = Start-Process -FilePath $AgentExe -ArgumentList $agentArgs -PassThru `
                -RedirectStandardOutput $agentOut -RedirectStandardError $agentErr
        }
        $env:RBLEACH_AUDIO_SOURCE = $old

        $registered = Wait-Until -TimeoutSec 20 -Condition {
            $d = Invoke-Api -Path '/api/v1/devices' -AllowFail
            if ($null -eq $d) { return $false }
            return (@($d.data | Where-Object { $_.id -eq $id }).Count -gt 0)
        }
        if (-not $registered) { Write-Bad "[$mode] 被控端未注册"; Stop-StartedProcess $agent; continue }

        $t = New-SessionAndTickets $id ("audio-$mode")
        if ($null -eq $t) { Stop-StartedProcess $agent; continue }

        $recArgs = "--server `"$($t.WsUrl)`" --target $id --ticket `"$($t.RecTicket)`" --out `"$outDir`" --segment-secs 5"
        $rec = $null
        if (-not $DryRun) {
            $rec = Start-Process -FilePath $RecorderExe -ArgumentList $recArgs -PassThru -WorkingDirectory $RepoRoot `
                -RedirectStandardOutput (Join-Path $script:LogDir "recorder-audio-$mode.out.log") `
                -RedirectStandardError (Join-Path $script:LogDir "recorder-audio-$mode.err.log")
        }
        Start-Sleep -Seconds $RunSeconds
        Stop-StartedProcess $rec
        Stop-StartedProcess $agent

        # 断言 1：视频仍然出片（音频失败不应中断视频）
        $mp4 = Get-LatestFile $outDir '*.mp4'
        $videoOk = $false
        if ($null -ne $mp4 -and (Get-Item $mp4).Length -gt 1024) { $videoOk = $true }
        if ($videoOk) { Write-Ok "[$mode] 视频继续产出 MP4" } else { Write-Bad "[$mode] 无视频产物（音频失败影响了主链路？）" }

        # 断言 2：无音频模式不应有音频文件
        $hasAudio = ($null -ne (Get-LatestFile $outDir '*.wav')) -or ($null -ne (Get-LatestFile $outDir '*.ogg'))
        if ($mode -eq 'off') {
            if (-not $hasAudio) { Write-Ok '[off] 无音频文件（按预期关闭）' }
            else { Write-Bad '[off] 仍产生音频文件：RBLEACH_AUDIO_SOURCE=off 未生效' }
        }
        else {
            if ($hasAudio) { Write-Ok "[$mode] 产生音频文件（采集成功）" }
            else { Write-Warn "[$mode] 无音频文件（设备/服务不可用，属可接受降级）" }
        }

        # 断言 3：日志应出现明确的启用或降级原因（不允许静默失败）
        $logText = ''
        foreach ($lf in @($agentOut, $agentErr)) {
            if (Test-Path $lf) { $logText += (Get-Content $lf -Raw -ErrorAction SilentlyContinue) }
        }
        if ($logText -match 'RBF1 音频已启用') { Write-Ok "[$mode] 日志确认 RBF1 音频已启用" }
        elseif ($logText -match 'RBF1 音频不可用') {
            if ($mode -eq 'off') { Write-Ok '[off] 日志确认“RBF1 音频不可用，仅推视频”' }
            else { Write-Warn "[$mode] 日志显示音频不可用（需人工确认设备原因）" }
        }
        else { Write-Warn "[$mode] 日志未出现音频启用/降级标记（可能 viewer 未在 20s 内接入）" }

        if ($logText -match '系统声音采集已启动') { Write-Ok "[$mode] WASAPI loopback 已启动" }
        if ($logText -match '回退麦克风') { Write-Warn "[$mode] 系统声音不可用，已回退麦克风（注意语义/隐私变化）" }

        [void]$summary.Add([pscustomobject]@{ Mode = $mode; Video = $videoOk; Audio = $hasAudio })
    }

    Write-Head '音频模式汇总'
    $summary | Format-Table -AutoSize | Out-String | Write-Host
    Write-Note '期望：off = 仅视频；system = 系统声音（失败则回退 mic）；mic = 仅麦克风；三种模式视频都不能中断'
}

# ============================================================
# 7. 日志汇总
# ============================================================
function Stage-Logs {
    Write-Head '7/7 日志与产物位置'

    $items = New-Object System.Collections.ArrayList
    [void]$items.Add([pscustomobject]@{ Label = '脚本日志'; Path = $script:LogDir })
    [void]$items.Add([pscustomobject]@{ Label = '录制产物'; Path = $RecorderOut })
    if ($env:ProgramData) {
        [void]$items.Add([pscustomobject]@{ Label = 'Agent 日志（Tauri）'; Path = (Join-Path $env:ProgramData 'Rebleach\rebleach.log') })
        [void]$items.Add([pscustomobject]@{ Label = 'Agent 崩溃'; Path = (Join-Path $env:ProgramData 'Rebleach\panic.log') })
        [void]$items.Add([pscustomobject]@{ Label = 'Agent 身份'; Path = (Join-Path $env:ProgramData 'Rebleach\identity.json') })
    }
    if ($env:APPDATA) {
        [void]$items.Add([pscustomobject]@{ Label = '主控端日志'; Path = (Join-Path $env:APPDATA 'rebleach-controller\controller.log') })
        [void]$items.Add([pscustomobject]@{ Label = 'CLI 身份'; Path = (Join-Path $env:APPDATA 'rebleach\identity.json') })
        [void]$items.Add([pscustomobject]@{ Label = 'TOFU 记录'; Path = (Join-Path $env:APPDATA 'rebleach\known_peers.json') })
    }

    foreach ($it in $items) {
        if (Test-Path $it.Path) {
            $obj = Get-Item $it.Path
            if ($obj.PSIsContainer) {
                $n = @(Get-ChildItem $it.Path -File -ErrorAction SilentlyContinue).Count
                Write-Ok "$($it.Label): $($it.Path)（$n 个文件）"
            }
            else {
                Write-Ok "$($it.Label): $($it.Path)（$([math]::Round($obj.Length / 1KB, 1)) KB）"
            }
        }
        else {
            Write-Note "$($it.Label) 不存在: $($it.Path)"
        }
    }

    if (Test-Path $RecorderOut) {
        $audit = Join-Path $RecorderOut 'audit.jsonl'
        if (Test-Path $audit) {
            Write-Head 'audit.jsonl 末尾 10 行'
            Get-Content $audit -Tail 10 | ForEach-Object { Write-Host "    $_" }
        }
    }

    if (-not $DryRun) {
        # 只打包日志与审计（不含 MP4/WAV，避免几个 GB 的压缩）
        # 压缩包放在日志目录的上一级，避免把自身打进包内
        $parent = Split-Path -Parent $script:LogDir
        if ([string]::IsNullOrWhiteSpace($parent) -or -not (Test-Path $parent)) { $parent = $RepoRoot }
        $zip = Join-Path $parent ("phase2-logs-" + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.zip')
        $toZip = @()
        if (Test-Path $script:LogDir) { $toZip += $script:LogDir }
        $audit = Join-Path $RecorderOut 'audit.jsonl'
        if (Test-Path $audit) { $toZip += $audit }
        if ($toZip.Count -gt 0) {
            try {
                Compress-Archive -Path $toZip -DestinationPath $zip -Force -ErrorAction Stop
                Write-Ok "日志已打包: $zip"
            }
            catch {
                Write-Warn "打包失败（文件被占用属正常）: $($_.Exception.Message)"
            }
        }
    }
}

# ============================================================
# 主流程
# ============================================================
try {
    if ($Stage -contains 'preflight') { Stage-Preflight }
    if ($Stage -contains 'check') { Stage-Check }
    if ($Stage -contains 'test') { Stage-Test }
    if ($Stage -contains 'build') { Stage-Build }
    if ($Stage -contains 'e2e') { Stage-E2E }
    if ($Stage -contains 'audio') { Stage-Audio }
    if ($Stage -contains 'probe') { Stage-Probe }
    if ($Stage -contains 'logs') { Stage-Logs }
}
finally {
    if ($null -ne $script:StartedAgent) { Stop-StartedProcess $script:StartedAgent }
    if ($null -ne $script:StartedServer) { Stop-StartedProcess $script:StartedServer }
}

Write-Head '结果汇总'
if ($script:Results.Count -eq 0) {
    Write-Warn '没有产生任何检查结果（是否 Stage 参数为空？）'
}
else {
    $script:Results | Format-Table -AutoSize | Out-String | Write-Host
}

$failed = @($script:Results | Where-Object { $_.Result -eq 'FAIL' }).Count
$warned = @($script:Results | Where-Object { $_.Result -eq 'WARN' }).Count
Write-Host ''
Write-Host "FAIL=$failed  WARN=$warned" -ForegroundColor $(if ($failed -gt 0) { 'Red' } else { 'Green' })
Write-Note '本脚本只做验证与取证；结论须附“静态审查 / Windows 真机”标签，不能把未跑过的步骤写成已通过。'

if ($failed -gt 0) { exit 1 }
exit 0
