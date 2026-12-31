param(
    [string]$AxishExe = "$PSScriptRoot\..\axish.exe",
    [int]$Runs = 40,
    [int]$LargeRepoFiles = 10000
)

$ErrorActionPreference = "Stop"

$resolvedExe = (Resolve-Path $AxishExe -ErrorAction SilentlyContinue).Path
if (-not $resolvedExe) {
    throw "axish executable not found at $AxishExe. Run './build.ps1' first."
}

function Get-Percentile {
    param([double[]]$Values, [double]$P)
    $sorted = $Values | Sort-Object
    $idx = [int][math]::Min($sorted.Length - 1, [math]::Floor($sorted.Length * $P))
    [math]::Round($sorted[$idx], 2)
}

function New-FakeRepo {
    param([string]$Path, [int]$Count, [string]$Prefix)
    New-Item -ItemType Directory -Force (Join-Path $Path ".git") | Out-Null
    for ($i = 0; $i -lt $Count; $i++) {
        $dir = Join-Path $Path ("d" + ($i % 50))
        if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force $dir | Out-Null }
        [IO.File]::WriteAllText((Join-Path $dir "${Prefix}_${i}.txt"), "${Prefix}_needle_${i}`n")
    }
}

$scratch = Join-Path ([IO.Path]::GetTempPath()) ("axish-concurrent-bench-" + $PID)
$repoA = Join-Path $scratch "repo_a"
$repoB = Join-Path $scratch "repo_b"
$largeRepo = Join-Path $scratch "repo_large"

try {
    New-FakeRepo -Path $repoA -Count 200 -Prefix "alpha"
    New-FakeRepo -Path $repoB -Count 200 -Prefix "beta"
    New-FakeRepo -Path $largeRepo -Count $LargeRepoFiles -Prefix "large"

    # Warm repo A and large repo
    Push-Location $repoA
    & $resolvedExe -c "rg -n alpha_needle_42" | Out-Null
    Pop-Location
    Push-Location $largeRepo
    & $resolvedExe -c "rg -n large_needle_9999" | Out-Null
    Pop-Location

    # Start background churn in repo B (continuous file writes + cold repo opens)
    $stopFile = Join-Path $scratch "stop.flag"
    $churnJob = Start-Job -ScriptBlock {
        param($Exe, $RepoB, $Scratch, $StopFile)
        $iter = 0
        while (-not (Test-Path $StopFile)) {
            $iter++
            $f = Join-Path $RepoB ("d0\beta_" + ($iter % 20) + ".txt")
            [IO.File]::WriteAllText($f, "beta_churn_${iter}`n")
            Push-Location $RepoB
            & $Exe -c "rg -n beta_churn_${iter}" | Out-Null
            Pop-Location
            if ($iter % 5 -eq 0) {
                $cold = Join-Path $Scratch ("cold_" + $iter)
                New-Item -ItemType Directory -Force (Join-Path $cold ".git") | Out-Null
                [IO.File]::WriteAllText((Join-Path $cold "c.txt"), "cold_${iter}`n")
                Push-Location $cold
                & $Exe -c "rg -n cold_${iter}" | Out-Null
                Pop-Location
            }
        }
    } -ArgumentList $resolvedExe, $repoB, $scratch, $stopFile

    Start-Sleep -Milliseconds 300

    # Measure repo A search latency under concurrent repo B churn
    $concurrentTimes = New-Object System.Collections.Generic.List[double]
    Push-Location $repoA
    try {
        for ($i = 0; $i -lt $Runs; $i++) {
            $ms = (Measure-Command { & $resolvedExe -c "rg -n alpha_needle_42" | Out-Null }).TotalMilliseconds
            $concurrentTimes.Add($ms)
        }
    } finally {
        Pop-Location
    }

    New-Item -ItemType File -Force $stopFile | Out-Null
    Wait-Job $churnJob | Out-Null
    Receive-Job $churnJob | Out-Null
    Remove-Job $churnJob

    # Measure invalidation latency after touching a file in the 10,000-file repository
    $invTimes = New-Object System.Collections.Generic.List[double]
    $touchTarget = Join-Path $largeRepo "d49\large_9999.txt"
    Push-Location $largeRepo
    try {
        for ($i = 0; $i -lt 10; $i++) {
            [IO.File]::WriteAllText($touchTarget, "large_needle_9999_v${i}`n")
            $ms = (Measure-Command { & $resolvedExe -c "rg -n large_needle_9999_v${i}" | Out-Null }).TotalMilliseconds
            $invTimes.Add($ms)
        }
    } finally {
        Pop-Location
    }

    @(
        [PSCustomObject]@{
            Case = "repo A rg (WARM) under repo B churn + cold opens"
            Runs = $Runs
            P50_ms = Get-Percentile $concurrentTimes.ToArray() 0.50
            P95_ms = Get-Percentile $concurrentTimes.ToArray() 0.95
        }
        [PSCustomObject]@{
            Case = "large repo ($LargeRepoFiles files) touch + rg invalidation"
            Runs = 10
            P50_ms = Get-Percentile $invTimes.ToArray() 0.50
            P95_ms = Get-Percentile $invTimes.ToArray() 0.95
        }
    ) | Format-Table -AutoSize
} finally {
    if (Test-Path $scratch) { Remove-Item -Recurse -Force $scratch -ErrorAction Ignore }
}
