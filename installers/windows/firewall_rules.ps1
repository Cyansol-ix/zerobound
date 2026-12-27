<#
.SYNOPSIS
    Idempotently installs or uninstalls Windows Defender Firewall rules for ZeroBound.

.DESCRIPTION
    Allows only the strictly required ZeroBound UDP ports and signed host binaries:
      - UDP 47988: LAN discovery broadcast fallback and Wake-on-LAN / Wake-on-WAN
      - UDP 47990-48010: Single-port multiplexed media/input/control/P2P hole-punching range
      - Process-scoped UDP rules for zb-service.exe and zb-agent.exe across Domain, Private, and Public profiles
        to prevent Public Wi-Fi silent drops during IPv6 pinhole and STUN/ICE concurrent hole punching.
    Never opens unrelated or high-risk ports (no RDP/SMB/arbitrary TCP).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [ValidateSet('Install', 'Uninstall')]
    [string]$Action = 'Install',

    [Parameter(Mandatory = $false)]
    [string]$InstallDir = "$env:ProgramFiles\ZeroBound"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RuleGroup = 'ZeroBound'
$RuleNames = @(
    'ZeroBound-Discovery-UDP-47988-In',
    'ZeroBound-Discovery-UDP-47988-Out',
    'ZeroBound-Media-P2P-UDP-47990-48010-In',
    'ZeroBound-Media-P2P-UDP-47990-48010-Out',
    'ZeroBound-Service-UDP-In',
    'ZeroBound-Service-UDP-Out',
    'ZeroBound-Agent-UDP-In',
    'ZeroBound-Agent-UDP-Out',
    'ZeroBound-UI-UDP-In',
    'ZeroBound-UI-UDP-Out'
)

function Test-NetSecurityAvailable {
    return $null -ne (Get-Command -Name 'New-NetFirewallRule' -ErrorAction SilentlyContinue)
}

function Remove-ZeroBoundFirewallRules {
    if (Test-NetSecurityAvailable) {
        foreach ($name in $RuleNames) {
            Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue |
                Remove-NetFirewallRule -ErrorAction SilentlyContinue
        }
        Get-NetFirewallRule -Group $RuleGroup -ErrorAction SilentlyContinue |
            Remove-NetFirewallRule -ErrorAction SilentlyContinue
    } else {
        foreach ($name in $RuleNames) {
            & netsh advfirewall firewall delete rule name="$name" | Out-Null
        }
    }
}

function Install-ZeroBoundFirewallRules {
    param([string]$BaseDir)

    $normalizedDir = $BaseDir.TrimEnd('\')
    $serviceExe = Join-Path $normalizedDir 'zb-service.exe'
    $agentExe = Join-Path $normalizedDir 'zb-agent.exe'
    $uiExe = Join-Path $normalizedDir 'ZeroBound.exe'
    if (-not (Test-Path $uiExe)) {
        $legacyUi = Join-Path $normalizedDir 'zb_ui.exe'
        if (Test-Path $legacyUi) { $uiExe = $legacyUi }
    }

    # Idempotency: remove stale rules before creating clean rules
    Remove-ZeroBoundFirewallRules

    if (Test-NetSecurityAvailable) {
        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Discovery-UDP-47988-In' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound LAN discovery broadcast and WoL UDP 47988 inbound.' `
            -Direction Inbound `
            -Action Allow `
            -Protocol UDP `
            -LocalPort 47988 `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Discovery-UDP-47988-Out' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound LAN discovery broadcast and WoL UDP 47988 outbound.' `
            -Direction Outbound `
            -Action Allow `
            -Protocol UDP `
            -RemotePort 47988 `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Media-P2P-UDP-47990-48010-In' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound multiplexed media/input/P2P UDP 47990-48010 inbound.' `
            -Direction Inbound `
            -Action Allow `
            -Protocol UDP `
            -LocalPort '47990-48010' `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Media-P2P-UDP-47990-48010-Out' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound multiplexed media/input/P2P UDP 47990-48010 outbound.' `
            -Direction Outbound `
            -Action Allow `
            -Protocol UDP `
            -LocalPort '47990-48010' `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Service-UDP-In' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBoundService UDP inbound for IPv6 pinhole and STUN/ICE hole punching.' `
            -Direction Inbound `
            -Action Allow `
            -Protocol UDP `
            -Program $serviceExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Service-UDP-Out' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBoundService UDP outbound for IPv6 pinhole and STUN/ICE hole punching.' `
            -Direction Outbound `
            -Action Allow `
            -Protocol UDP `
            -Program $serviceExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Agent-UDP-In' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound Agent UDP inbound for active session transport.' `
            -Direction Inbound `
            -Action Allow `
            -Protocol UDP `
            -Program $agentExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-Agent-UDP-Out' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound Agent UDP outbound for active session transport.' `
            -Direction Outbound `
            -Action Allow `
            -Protocol UDP `
            -Program $agentExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-UI-UDP-In' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound UI (ZeroBound.exe) UDP inbound for cross-network P2P hole punching.' `
            -Direction Inbound `
            -Action Allow `
            -Protocol UDP `
            -Program $uiExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null

        New-NetFirewallRule `
            -DisplayName 'ZeroBound-UI-UDP-Out' `
            -Group $RuleGroup `
            -Description 'Allow ZeroBound UI (ZeroBound.exe) UDP outbound for cross-network P2P hole punching.' `
            -Direction Outbound `
            -Action Allow `
            -Protocol UDP `
            -Program $uiExe `
            -Profile Domain,Private,Public `
            -Enabled True | Out-Null
    } else {
        & netsh advfirewall firewall add rule name="ZeroBound-Discovery-UDP-47988-In" dir=in action=allow protocol=UDP localport=47988 profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Discovery-UDP-47988-Out" dir=out action=allow protocol=UDP remoteport=47988 profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Media-P2P-UDP-47990-48010-In" dir=in action=allow protocol=UDP localport=47990-48010 profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Media-P2P-UDP-47990-48010-Out" dir=out action=allow protocol=UDP localport=47990-48010 profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Service-UDP-In" dir=in action=allow protocol=UDP program="$serviceExe" profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Service-UDP-Out" dir=out action=allow protocol=UDP program="$serviceExe" profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Agent-UDP-In" dir=in action=allow protocol=UDP program="$agentExe" profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-Agent-UDP-Out" dir=out action=allow protocol=UDP program="$agentExe" profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-UI-UDP-In" dir=in action=allow protocol=UDP program="$uiExe" profile=domain,private,public enable=yes | Out-Null
        & netsh advfirewall firewall add rule name="ZeroBound-UI-UDP-Out" dir=out action=allow protocol=UDP program="$uiExe" profile=domain,private,public enable=yes | Out-Null
    }
}

if ($Action -eq 'Install') {
    Install-ZeroBoundFirewallRules -BaseDir $InstallDir
    Write-Output "ZeroBound firewall rules installed for UDP 47988, UDP 47990-48010, and binaries in '$InstallDir'."
} else {
    Remove-ZeroBoundFirewallRules
    Write-Output "ZeroBound firewall rules removed."
}
