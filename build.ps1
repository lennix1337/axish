# Builds axish.exe or runs Blood unit tests: .\build.ps1 [-Out <path\axish.exe>] [-Test]
# Needs Visual C++ (Build Tools are enough), Clang 16+ and, to download the packages the first time, a Git newer than 2.56.0.windows.1. The compiler comes by itself.
param([string]$Out = (Join-Path $PSScriptRoot 'axish.exe'), [switch]$Test)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The compiler: each version breaks the last one, so it is pinned with its checksum.
$version = '0.0.30'
$sum = 'cd2afe5aeeb4a63d72cf7800b27bb349a99b069ddbae7592852778dbf9fddbec'
$toolchain = Join-Path $env:USERPROFILE ".cache\blood\toolchain-$version"
if (-not (Test-Path "$toolchain\bin\blood.exe")) {
    $fresh = "$toolchain.$PID"
    New-Item -ItemType Directory -Force $fresh | Out-Null
    try {
        curl.exe -fsSL -o "$fresh\blood.zip" "https://github.com/anomalyco/blood/releases/download/v$version/blood-$version-windows-x86_64.zip"
        if ($LASTEXITCODE) { throw "Could not download Blood $version." }
        if ((Get-FileHash "$fresh\blood.zip" -Algorithm SHA256).Hash -ne $sum) { throw "The archive of Blood $version has another checksum." }
        Expand-Archive "$fresh\blood.zip" "$fresh\out"
        Move-Item (Get-ChildItem "$fresh\out" -Recurse -Filter blood.exe | Select-Object -First 1).Directory.Parent.FullName $toolchain
    } finally { Remove-Item -Recurse -Force $fresh }
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = if (Test-Path $vswhere) { & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath }
if (-not $vs) { throw 'Visual C++ is missing: install the Visual Studio Build Tools with the C++ workload.' }
# The Clang of Visual Studio fits its C++ library; another one can be too old for it.
$clang = @("$vs\VC\Tools\Llvm\x64\bin", "$env:ProgramFiles\LLVM\bin") | Where-Object { Test-Path "$_\clang.exe" } | Select-Object -First 1
if (-not $clang) { throw 'Clang is missing: install LLVM, or the Clang component of Visual Studio.' }

# Git up to 2.56.0.windows.1 cannot fetch the packages.
$gits = @(@($env:AXISH_GIT) + @(Get-Command git.exe -All -ErrorAction Ignore | ForEach-Object Source) + @("$env:ProgramFiles\Git\cmd\git.exe", "$env:LOCALAPPDATA\Programs\Git\cmd\git.exe") | Where-Object { $_ -and (Test-Path $_) })
$git = $gits | Where-Object { "$(& $_ --version)" -match '(\d+)\.(\d+)\.(\d+)\.windows\.(\d+)' -and [version]"$($Matches[1]).$($Matches[2]).$($Matches[3]).$($Matches[4])" -gt [version]'2.56.0.1' } | Select-Object -First 1
$gitHelp = 'No Git newer than 2.56.0.windows.1 was found (tried: ' + ($gits -join ', ') + '). It is needed when the packages are not in the cache yet: update Git, or set AXISH_GIT to the git.exe of a newer one (MinGit is enough).'

$new = $null
if (-not $Test) {
    $Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
    New-Item -ItemType Directory -Force (Split-Path $Out) | Out-Null
    # Always the same name, because it is in the program and so in its hash.
    $new = "$Out.new.exe"
}
$before = @{ PATH = $env:PATH }
$self = Get-Process -Id $PID
$priority = $self.PriorityClass
try {
    cmd /c "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" >nul 2>nul && set" | ForEach-Object {
        if ($_ -match '^(INCLUDE|LIB|LIBPATH|PATH|VCINSTALLDIR|VCToolsInstallDir)=(.*)$') {
            if (-not $before.ContainsKey($Matches[1])) { $before[$Matches[1]] = [Environment]::GetEnvironmentVariable($Matches[1]) }
            Set-Item "env:$($Matches[1])" $Matches[2]
        }
    }
    $env:PATH = "$toolchain\bin;$clang;$(if ($git) { "$(Split-Path $git);" })$env:PATH"
    # The compiler and the linker inherit it.
    $self.PriorityClass = 'BelowNormal'
    if ($Test) {
        Push-Location $PSScriptRoot
        try { blood test --engine native --release } finally { Pop-Location }
        if ($LASTEXITCODE) { throw "Blood unit tests failed.$(if (-not $git) { " $gitHelp" })" }
        return
    }
    Push-Location $PSScriptRoot
    try { blood build axish.main -o $new } finally { Pop-Location }
    if ($LASTEXITCODE -or -not (Test-Path $new)) { throw "Blood did not build axish.$(if (-not $git) { " $gitHelp" })" }

    # The stamp gives this build its own daemon. It is a hash of the program, so the same program has the same daemon.
    if ((Get-Content -Raw "$PSScriptRoot\app\package.blood") -notmatch '(?m)^\s*version:\s*"([^"]+)"') { throw 'app\package.blood has no version.' }
    $blank = "$($Matches[1])-" + '@' * 16
    $latin = [Text.Encoding]::GetEncoding(28591)
    $bytes = [IO.File]::ReadAllBytes($new)
    $text = $latin.GetString($bytes)
    $at = $text.IndexOf($blank, [StringComparison]::Ordinal)
    if ($at -lt 0 -or $text.IndexOf($blank, $at + 1, [StringComparison]::Ordinal) -ge 0) { throw "The executable must have '$blank' once: BUILD in core\messages.blood and the version in app\package.blood have to agree." }
    $stamp = (Get-FileHash $new -Algorithm SHA256).Hash.Substring(0, 16).ToLowerInvariant()
    $latin.GetBytes($stamp).CopyTo($bytes, $at + $blank.Length - 16)
    [IO.File]::WriteAllBytes($new, $bytes)
    try { Move-Item -Force $new $Out } catch { throw "$Out is in use: end what runs it, or build to another path with -Out. $_" }
    "$Out $($Matches[1])-$stamp"
} finally {
    $self.PriorityClass = $priority
    foreach ($k in $before.Keys) { if ($null -eq $before[$k]) { Remove-Item "env:$k" -ErrorAction Ignore } else { Set-Item "env:$k" $before[$k] } }
    if ($new -and (Test-Path $new)) { Remove-Item -Force $new }
}
