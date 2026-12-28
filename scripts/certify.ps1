<#
.SYNOPSIS
    Release certification on a GitHub runner (.github/workflows/certify.yml; decisions 108 to
    112; PLAN.md §4, Release certification on GitHub Actions): the release's signed exe and the
    tests built with it, against one SQL Server build installed for this job. For throwaway
    runners only: it installs SQL Server and rewrites the account's profiles file.

.DESCRIPTION
    1. The exe is the release's: a valid signature by its publisher, the hashes in
       SHA256SUMS.txt, and the version asked for.
    2. The process tests, against the signed exe.
    3. install-sqlserver.ps1 installs the build as a named instance, SQL logins allowed (the
       live tests make some of their own).
    4. The instance's checks and the live tests: Test-Instance, dot-sourced from
       appveyor-live.ps1 while both services certify, so the two run the same thing.

    A failed process test doesn't stop the rest. Exits 1 if anything failed, saying which kind
    of failure it was: after a failed install, no live test ran and the job may be rerun; a
    failed test is a finding to diagnose, never rerun until it passes.
    Dot-sourced, it defines its functions and runs nothing (scripts/certify.tests.ps1).

.PARAMETER Sql
    The SQL Server version, such as 2022, and -Level first or current: install-sqlserver.ps1's.

.PARAMETER Version
    The sqlh version the exe must report, such as 0.3.0-dev.25.

.PARAMETER Source
    The commit the exe and tests were built from, checked out: the tests read files from it.

.PARAMETER Dist
    The folder with the signed exe, the zip and SHA256SUMS.txt.

.PARAMETER Tests
    The folder with sqlh-live-tests.exe.

.PARAMETER MediaFolder
    install-sqlserver.ps1's -MediaFolder: SQL Server's files, from the cache if it had them.
#>
[CmdletBinding()]
param(
    [string]$Sql,
    [string]$Level,
    [string]$Version,
    [string]$Source,
    [string]$Dist,
    [string]$Tests,
    [string]$MediaFolder
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'appveyor-live.ps1')

# The checks appveyor-live.ps1 makes of the exe, and that the sums name exactly what's there.
function Assert-Release([string]$Dist, [string]$Version) {
    $exe = Join-Path $Dist 'sqlh.exe'
    $signature = Get-AuthenticodeSignature $exe
    $signer = if ($signature.SignerCertificate) { $signature.SignerCertificate.Subject } else { 'nobody' }
    Write-Host "signature: $($signature.Status), $signer"
    if ("$($signature.Status)" -ne 'Valid' -or $signer -notmatch '(^|, )CN=Thomas Willwerth(,|$)') {
        throw "sqlh.exe isn't validly signed by the release's publisher: $($signature.Status), signed by $signer"
    }
    $listed = @()
    foreach ($line in Get-Content (Join-Path $Dist 'SHA256SUMS.txt')) {
        $hash, $file = $line -split '  ', 2
        $listed += $file
        if ((Get-FileHash (Join-Path $Dist $file) -Algorithm SHA256).Hash.ToLowerInvariant() -cne $hash) {
            throw "$file doesn't match SHA256SUMS.txt"
        }
    }
    $there = @(Get-ChildItem $Dist -File | Where-Object Name -ne 'SHA256SUMS.txt' | ForEach-Object Name)
    if (($listed | Sort-Object) -join '|' -cne (($there | Sort-Object) -join '|')) {
        throw "SHA256SUMS.txt lists $($listed -join ', '), but the release has $($there -join ', ')"
    }
    $reported = Get-ReportedVersion $exe
    Write-Host $reported
    if ($reported -cnotmatch "\Asqlh $([regex]::Escape($Version)) ") { throw "the exe reports '$reported', not $Version" }
}

# Replaced by the mock test.
function Get-ReportedVersion([string]$Exe) { "$(& $Exe --version)" }

function Install-Instance([string]$Sql, [string]$Level, [string]$Instance, [string]$MediaFolder) {
    & (Join-Path $PSScriptRoot 'install-sqlserver.ps1') -Version $Sql -Level $Level -Instance $Instance -MixedMode -MediaFolder $MediaFolder
}

# Runs the stages. Returns what failed, each as Kind (exe, tests or install) and Text, and how
# long each stage took.
function Invoke-Certification([string]$Sql, [string]$Level, [string]$Version, [string]$Dist, $TestsExe, [string]$MediaFolder, [string]$Config) {
    $failures = @()
    $times = [ordered]@{}
    $stage = $null
    $clock = [Diagnostics.Stopwatch]::StartNew()
    # The exe first: nothing runs a file that isn't the release's.
    try {
        $stage = 'exe'
        Write-Host '== the exe' -ForegroundColor Cyan
        Assert-Release $Dist $Version
        $times[$stage] = $clock.Elapsed; $clock.Restart()

        $stage = 'process tests'
        Write-Host "== $stage" -ForegroundColor Cyan
        & $TestsExe | Out-Host
        if ($LASTEXITCODE) { $failures += [pscustomobject]@{ Kind = 'tests'; Text = "process tests: exit $LASTEXITCODE" } }
        $times[$stage] = $clock.Elapsed; $clock.Restart()

        $stage = 'install'
        Write-Host "== SQL Server $Sql, $Level" -ForegroundColor Cyan
        $installed = Install-Instance $Sql $Level "SQL$Sql" $MediaFolder
        Write-Host "$($installed.Server) is build $($installed.Build)"
        $times[$stage] = $clock.Elapsed; $clock.Restart()

        $stage = 'live tests'
        Write-Host "== $stage" -ForegroundColor Cyan
        $result = Test-Instance $installed.Instance (Join-Path $Dist 'sqlh.exe') $TestsExe $Config
        foreach ($text in $result.Failures) { $failures += [pscustomobject]@{ Kind = 'tests'; Text = $text } }
        $times[$stage] = $clock.Elapsed
    }
    catch {
        $kind = if ($stage -in 'exe', 'install') { $stage } else { 'tests' }
        $failures += [pscustomobject]@{ Kind = $kind; Text = "${stage}: $($_.Exception.Message)" }
        $times[$stage] = $clock.Elapsed
    }
    [pscustomobject]@{ Failures = $failures; Times = $times }
}

function Get-Advice([string[]]$Kinds) {
    if ($Kinds -contains 'exe') { return "The exe isn't this release's: nothing was run. Find out why before anything else." }
    if ($Kinds -contains 'tests') { return "A test failed: a finding to diagnose. Don't rerun it until it passes." }
    if ($Kinds -contains 'install') { return 'SQL Server was not installed, and no live test ran. This job may be rerun.' }
}

if ($MyInvocation.InvocationName -eq '.') { return }

if (-not $env:GITHUB_ACTIONS) { throw 'for GitHub runners only: it installs SQL Server and rewrites this account''s sqlh profiles' }
$Source = (Resolve-Path $Source).Path
$Dist = (Resolve-Path $Dist).Path
$testsExe = Join-Path (Resolve-Path $Tests).Path 'sqlh-live-tests.exe'
# Not there yet when the cache had nothing.
$MediaFolder = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($MediaFolder)
# Test-Instance reads the scratch database's script from the working directory.
Set-Location $Source
$env:SQLH_TEST_EXE = Join-Path $Dist 'sqlh.exe'
$env:SQLH_TEST_ROOT = $Source
$env:SQLH_TEST_TMPDIR = Join-Path $env:RUNNER_TEMP 'sqlh-tests'
$config = Join-Path $env:USERPROFILE '.sqlh\profiles.toml'
New-Item -ItemType Directory -Force $env:SQLH_TEST_TMPDIR, (Split-Path $config) | Out-Null

$run = Invoke-Certification $Sql $Level $Version $Dist $testsExe $MediaFolder $config
$took = ($run.Times.GetEnumerator() | ForEach-Object { "$($_.Key) $([int]$_.Value.TotalSeconds) s" }) -join ', '
$failed = @($run.Failures)
$line = "sqlh $Version, SQL Server $Sql ${Level}: $(if ($failed) { 'FAILED' } else { 'passed' }) ($took)"
Write-Host $line -ForegroundColor $(if ($failed) { 'Red' } else { 'Green' })
$summary = @($line)
if ($failed) {
    $advice = Get-Advice $failed.Kind
    foreach ($f in $failed) { Write-Host "::error title=SQL Server $Sql ${Level}::$($f.Text -replace '\r?\n', ' ')" }
    Write-Host $advice -ForegroundColor Red
    $summary += @($failed | ForEach-Object { "- $($_.Text)" }) + $advice
}
if ($env:GITHUB_STEP_SUMMARY) { ($summary -join "`n`n") + "`n" | Add-Content $env:GITHUB_STEP_SUMMARY }
exit $(if ($failed) { 1 } else { 0 })
