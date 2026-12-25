# ZeroBound Windows 超级屏 (虚拟显示器) 一键安装脚本
# 安装经微软 WHQL 签名的 Parsec Virtual Display Driver (IddCx 1.5, 支持 Windows 10/11 Secure Boot)，
# 并预写入 2K@120 / 4K@120 / 21:9@120 / 1080p@144 自定义分辨率注册表，安装后 ZeroBound 会话期间
# 自动按需热插拔虚拟显示器并在断连时自动卸载回滚。

$ErrorActionPreference = "Stop"

# Ensure Administrator elevation
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    Write-Host "正在请求管理员权限以安装虚拟显示器驱动..." -ForegroundColor Yellow
    Start-Process powershell -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit 0
}

Write-Host "=== ZeroBound 超级屏（微软签名虚拟显示器驱动）安装程序 ===" -ForegroundColor Cyan

# 1. Check if Parsec Virtual Display Adapter is already installed
$existing = Get-PnpDevice -Class Display -ErrorAction SilentlyContinue | Where-Object {
    $_.FriendlyName -match "Parsec Virtual Display" -or $_.InstanceId -match "Parsec\\VDA"
}

if ($existing) {
    Write-Host "[1/2] 已检测到微软签名虚拟屏驱动: $($existing.FriendlyName) ($($existing.Status))" -ForegroundColor Green
} else {
    Write-Host "[1/2] 正在下载并静默安装 Parsec Virtual Display Driver (v0.45 WHQL 微软签名)..." -ForegroundColor Yellow
    $installer = Join-Path $env:TEMP "parsec-vdd-0.45.0.0.exe"
    $urls = @(
        "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe",
        "https://github.com/nomi-san/parsec-vdd/releases/download/v0.45.1/parsec-vdd-0.45.0.0.exe"
    )
    $downloaded = $false
    foreach ($u in $urls) {
        try {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
            Invoke-WebRequest -Uri $u -OutFile $installer -UseBasicParsing -TimeoutSec 30
            if ((Test-Path $installer) -and ((Get-Item $installer).Length -gt 200000)) {
                $downloaded = $true
                break
            }
        } catch {
            Write-Host "镜像 $u 下载失败，尝试备用源..." -ForegroundColor DarkYellow
        }
    }
    if (-not $downloaded) {
        Write-Error "下载虚拟屏驱动失败，请检查网络连接后重试。"
        exit 1
    }

    $proc = Start-Process -FilePath $installer -ArgumentList "/S" -Wait -PassThru
    Start-Sleep -Seconds 2
    Remove-Item -Force -ErrorAction SilentlyContinue $installer
    Write-Host "虚拟屏驱动安装完成 (exit=$($proc.ExitCode))。" -ForegroundColor Green
}

# 2. Pre-register high-refresh 2K / 4K / Ultrawide presets under HKLM\SOFTWARE\Parsec\vdd
Write-Host "[2/2] 正在注册 2K@120 / 4K@120 / 21:9@120 / 1080p@144 超级屏分辨率档位..." -ForegroundColor Yellow
$vddReg = "HKLM:\SOFTWARE\Parsec\vdd"
if (-not (Test-Path $vddReg)) { New-Item -Path $vddReg -Force | Out-Null }

$presets = @(
    @{ Id = "0"; Width = 2560; Height = 1440; Hz = 120 },
    @{ Id = "1"; Width = 3840; Height = 2160; Hz = 120 },
    @{ Id = "2"; Width = 3440; Height = 1440; Hz = 120 },
    @{ Id = "3"; Width = 2560; Height = 1600; Hz = 120 },
    @{ Id = "4"; Width = 1920; Height = 1080; Hz = 144 }
)
foreach ($p in $presets) {
    $sub = Join-Path $vddReg $p.Id
    if (-not (Test-Path $sub)) { New-Item -Path $sub -Force | Out-Null }
    Set-ItemProperty -Path $sub -Name "width"  -Value $p.Width  -Type DWord
    Set-ItemProperty -Path $sub -Name "height" -Value $p.Height -Type DWord
    Set-ItemProperty -Path $sub -Name "hz"     -Value $p.Hz     -Type DWord
}

Write-Host "=== 安装成功！现在重启 ZeroBound 即可自动支持 2K/4K@120Hz 超级屏 ===" -ForegroundColor Green
