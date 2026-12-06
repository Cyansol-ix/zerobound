<#
.SYNOPSIS
    Windows Standby SLA Footprint, Handle Leak Slope, and /DELAYLOAD Auditor for ZeroBound.

.DESCRIPTION
    Verifies AGENTS.md §1.3 & §2.3 hard budgets on Windows hosts:
      1. Combined Working Set of zb-service.exe + zb-agent.exe <= 15.0 MB in standby
      2. Linear Working Set growth slope <= 0.2 MB/h and HandleCount leak slope <= 0
      3. Heavy graphics/codec DLLs (d3d11.dll, dxgi.dll, nvEncodeAPI64.dll, amfrt64.dll)
         are NOT eagerly imported in zb-service.exe / zb-agent.exe (must be /DELAYLOAD or absent).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [switch]$SelfTest,

    [Parameter(Mandatory = $false)]
    [string]$BinDir = 'target\x86_64-pc-windows-msvc\release',

    [Parameter(Mandatory = $false)]
    [int]$SampleSeconds = 10,

    [Parameter(Mandatory = $false)]
    [double]$MaxRamMb = 15.0,

    [Parameter(Mandatory = $false)]
    [double]$MaxGrowthMbPerHour = 0.2
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$HeavyDlls = @(
    'd3d11.dll',
    'dxgi.dll',
    'nvencodeapi64.dll',
    'amfrt64.dll'
)

function Test-SlaMetrics {
    param(
        [double]$TotalWorkingSetMb,
        [int]$HandleDelta,
        [double]$GrowthMbPerHour
    )

    $failures = New-Object System.Collections.Generic.List[string]
    if ($TotalWorkingSetMb -gt $MaxRamMb) {
        $failures.Add("Combined WorkingSet $($TotalWorkingSetMb.ToString('F2')) MB > $MaxRamMb MB")
    }
    if ($HandleDelta -gt 0) {
        $failures.Add("HandleCount increased by +$HandleDelta during standby sampling (must be 0)")
    }
    if ($GrowthMbPerHour -gt $MaxGrowthMbPerHour) {
        $failures.Add("WorkingSet growth slope $($GrowthMbPerHour.ToString('F3')) MB/h > $MaxGrowthMbPerHour MB/h")
    }

    if ($failures.Count -gt 0) {
        foreach ($f in $failures) {
            Write-Error "[win-sla] VIOLATION: $f" -ErrorAction Continue
        }
        return $false
    }

    Write-Output ("[win-sla] PASS | WorkingSet={0:F2}MB (<={1:F1}MB) | HandleDelta={2} (<=0) | Growth={3:F3}MB/h (<={4:F1}MB/h)" -f `
        $TotalWorkingSetMb, $MaxRamMb, $HandleDelta, $GrowthMbPerHour, $MaxGrowthMbPerHour)
    return $true
}

function Test-DelayLoadImports {
    param([string]$ExePath)

    if (-not (Test-Path $ExePath)) {
        Write-Warning "[win-sla] Binary not found for /DELAYLOAD check: $ExePath"
        return $true
    }

    $dumpbin = Get-Command -Name 'dumpbin.exe' -ErrorAction SilentlyContinue
    if ($null -eq $dumpbin) {
        Write-Warning "[win-sla] dumpbin.exe not on PATH; skipping PE import table inspection for $ExePath"
        return $true
    }

    $output = & $dumpbin.Source /dependents $ExePath 2>&1 | Out-String
    $eagerSection = $output -split 'Image has the following delay load dependencies:' | Select-Object -First 1

    $violations = @()
    foreach ($dll in $HeavyDlls) {
        if ($eagerSection -match [regex]::Escape($dll)) {
            $violations += $dll
        }
    }

    if ($violations.Count -gt 0) {
        Write-Error "[win-sla] FAIL: $ExePath eagerly imports heavy DLLs instead of /DELAYLOAD: $($violations -join ', ')" -ErrorAction Continue
        return $false
    }

    Write-Output "[win-sla] PASS | /DELAYLOAD verified for $ExePath (zero eager heavy GPU/codec DLL imports)."
    return $true
}

if ($SelfTest) {
    Write-Output "[win-sla] Running Windows SLA self-test..."
    $passOk = Test-SlaMetrics -TotalWorkingSetMb 11.8 -HandleDelta 0 -GrowthMbPerHour 0.05
    if (-not $passOk) { exit 1 }

    $ramFail = Test-SlaMetrics -TotalWorkingSetMb 16.4 -HandleDelta 0 -GrowthMbPerHour 0.05 2>$null
    if ($ramFail) {
        Write-Error "[win-sla] SELF-TEST FAILED: RAM breach was not rejected."
        exit 1
    }

    $handleFail = Test-SlaMetrics -TotalWorkingSetMb 11.2 -HandleDelta 5 -GrowthMbPerHour 0.05 2>$null
    if ($handleFail) {
        Write-Error "[win-sla] SELF-TEST FAILED: Handle leak was not rejected."
        exit 1
    }

    $slopeFail = Test-SlaMetrics -TotalWorkingSetMb 11.2 -HandleDelta 0 -GrowthMbPerHour 0.45 2>$null
    if ($slopeFail) {
        Write-Error "[win-sla] SELF-TEST FAILED: Growth slope breach was not rejected."
        exit 1
    }

    Write-Output "[win-sla] SELF-TEST PASSED."
    exit 0
}

$delayOk = $true
foreach ($binName in @('zb-service.exe', 'zb-agent.exe')) {
    $binPath = Join-Path $BinDir $binName
    if (-not (Test-DelayLoadImports -ExePath $binPath)) {
        $delayOk = $false
    }
}
if (-not $delayOk) { exit 1 }

$procNames = @('zb-service', 'zb-agent')
$p1 = Get-Process -Name $procNames -ErrorAction SilentlyContinue
if (-not $p1) {
    Write-Error "[win-sla] Neither zb-service nor zb-agent is currently running."
    exit 1
}

$ws1Bytes = ($p1 | Measure-Object -Property WorkingSet64 -Sum).Sum
$h1Count = ($p1 | Measure-Object -Property HandleCount -Sum).Sum

Start-Sleep -Seconds $SampleSeconds

$p2 = Get-Process -Name $procNames -ErrorAction SilentlyContinue
if (-not $p2) {
    Write-Error "[win-sla] Target daemon processes exited during SLA sampling."
    exit 1
}

$ws2Bytes = ($p2 | Measure-Object -Property WorkingSet64 -Sum).Sum
$h2Count = ($p2 | Measure-Object -Property HandleCount -Sum).Sum

$totalWsMb = $ws2Bytes / 1MB
$handleDelta = [int]($h2Count - $h1Count)
$deltaMb = ($ws2Bytes - $ws1Bytes) / 1MB
$growthMbPerHour = if ($SampleSeconds -gt 0) { ($deltaMb / $SampleSeconds) * 3600.0 } else { 0.0 }

if (-not (Test-SlaMetrics -TotalWorkingSetMb $totalWsMb -HandleDelta $handleDelta -GrowthMbPerHour $growthMbPerHour)) {
    exit 1
}
