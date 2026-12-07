param(
    [string]$AxishExe = "$PSScriptRoot\..\target\release\axish.exe",
    [string]$RepoDir = (Resolve-Path "$PSScriptRoot\..").Path,
    [int]$Runs = 20
)

$ErrorActionPreference = "Stop"

$resolvedExe = (Resolve-Path $AxishExe -ErrorAction SilentlyContinue).Path
if (-not $resolvedExe -or $resolvedExe -match "\\debug\\") {
    throw "Release binary required at $AxishExe (never debug). Run 'cargo build --release' first."
}

function Measure-Runs {
    param([string]$Name, [int]$Count, [scriptblock]$Action)
    & $Action | Out-Null
    $times = for ($i = 0; $i -lt $Count; $i++) {
        (Measure-Command { & $Action | Out-Null }).TotalMilliseconds
    }
    $sorted = $times | Sort-Object
    $p50 = [math]::Round($sorted[[int]($Count * 0.50)], 2)
    $p95 = [math]::Round($sorted[[int]([math]::Min($Count - 1, [math]::Floor($Count * 0.95)))], 2)
    [PSCustomObject]@{ Case = $Name; Runs = $Count; P50_ms = $p50; P95_ms = $p95 }
}

Push-Location $RepoDir
try {
    # 1. Cold start (daemon stopped -> auto-bootstrap on first call)
    & $resolvedExe daemon stop 2>$null | Out-Null
    Start-Sleep -Milliseconds 100
    $coldMs = [math]::Round((Measure-Command { & $resolvedExe -c "echo cold_ok" | Out-Null }).TotalMilliseconds, 2)
    $coldRow = [PSCustomObject]@{ Case = "axish -c echo (COLD auto-start)"; Runs = 1; P50_ms = $coldMs; P95_ms = $coldMs }

    # Allow background Python pool to warm up before warm benchmarks
    Start-Sleep -Milliseconds 300

    # 2. Warm daemon vs baseline tools
    $results = @(
        $coldRow
        (Measure-Runs "pwsh -NoProfile echo" $Runs { pwsh -NoProfile -Command "echo ok" })
        (Measure-Runs "axish -c echo (WARM)" $Runs { & $resolvedExe -c "echo ok" })
        (Measure-Runs "rg.exe cold process" $Runs { rg -n "AxiPolicy" crates })
        (Measure-Runs "axish -c rg -n (WARM)" $Runs { & $resolvedExe -c "rg -n 'AxiPolicy' crates" })
        (Measure-Runs "python.exe cold process" $Runs { python -c "import json, re, pathlib; print('ok')" })
        (Measure-Runs "axish -c python -c (WARM)" $Runs { & $resolvedExe -c "python -c 'import json, re, pathlib; print(1+1)'" })
    )
    $results | Format-Table -AutoSize
} finally {
    Pop-Location
}
