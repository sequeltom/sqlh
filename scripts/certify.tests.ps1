# certify.ps1 with the install, the instance and the executables replaced: nothing is installed
# and no profile is written. scripts/check.ps1 runs it in pwsh, as the workflow does. Exits 1
# with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'certify.ps1')

$wrong = [Collections.Generic.List[string]]::new()
function Expect([string]$name, $actual, $expected) {
    if (($actual -join "`n") -cne ($expected -join "`n")) {
        $wrong.Add("${name}: got`n  $($actual -join "`n  ")`nexpected`n  $($expected -join "`n  ")")
    }
}

$events = $null
$fake = $null
function Get-AuthenticodeSignature([string]$FilePath) {
    [pscustomobject]@{ Status = $script:fake.Status; SignerCertificate = $(if ($script:fake.Signer) { [pscustomobject]@{ Subject = $script:fake.Signer } }) }
}
function Get-ReportedVersion([string]$Exe) { $script:events.Add('version'); $script:fake.Reported }
function Install-Instance([string]$Sql, [string]$Level, [string]$Instance, [string]$MediaFolder) {
    $script:events.Add("install $Sql $Level $Instance $MediaFolder")
    if ($script:fake.Install) { throw $script:fake.Install }
    [pscustomobject]@{ Server = "PC\$Instance"; Instance = $Instance; Build = '1.2.3.4' }
}
function Test-Instance([string]$Instance, $Exe, $TestsExe, [string]$Config, [string]$Build) {
    $script:events.Add("live $Instance $Build $(Split-Path $Exe -Leaf) $Config")
    if ($script:fake.LiveThrows) { throw $script:fake.LiveThrows }
    [pscustomobject]@{ Failures = $script:fake.Live; Stopped = $true }
}
# Not $tests: dot-sourcing leaves certify.ps1's [string]$Tests here, which would make it text.
$fakeTests = {
    $script:events.Add('process tests')
    'test output, not a result'
    "test result: ok. $($script:fake.Ran) passed; 0 failed"
    $global:LASTEXITCODE = $script:fake.Process
}

$dist = Join-Path ([IO.Path]::GetTempPath()) "certify-tests-$PID"
$testsFile = "$dist-tests\sqlh-live-tests.exe"
function Write-Dist {
    Remove-Item -LiteralPath $dist -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory $dist | Out-Null
    Remove-Item -LiteralPath (Split-Path $testsFile) -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory (Split-Path $testsFile) | Out-Null
    [IO.File]::WriteAllText($testsFile, 'tests')
    [IO.File]::WriteAllText("$dist\sqlh.exe", 'exe')
    [IO.File]::WriteAllText("$dist\sqlh.zip", 'zip')
    Write-Sums
}
function Write-Sums {
    Remove-Item "$dist\SHA256SUMS.txt" -ErrorAction SilentlyContinue
    Get-ChildItem $dist -File | ForEach-Object { "$((Get-FileHash $_.FullName).Hash.ToLower())  $($_.Name)" } |
        Set-Content "$dist\SHA256SUMS.txt"
    # What sign and build would hand over.
    $script:fake.Digests = (Get-ChildItem $dist -File | ForEach-Object { "$((Get-FileHash $_.FullName).Hash.ToLower())  $($_.Name)" }) -join ';'
    $script:fake.TestsDigest = (Get-FileHash $testsFile).Hash.ToLower()
}
function Run([scriptblock]$Change = {}) {
    $script:events = [Collections.Generic.List[string]]::new()
    $script:fake = @{
        Status = 'Valid'; Signer = 'CN=Thomas Willwerth, O=Thomas Willwerth, C=US'; Reported = 'sqlh 1.2.3-dev.4 (mssql-tds 0.5.0)'
        Process = 0; Ran = 125; Earlier = $false; Install = ''; Live = @(); LiveThrows = ''
    }
    Write-Dist
    . $Change
    $run = Invoke-Certification '2022' 'first' '1.2.3-dev.4' $dist $fakeTests 'media' 'profiles.toml' @{
        TestsFile = $testsFile; Digests = $fake.Digests; TestsDigest = $fake.TestsDigest; EarlierRun = $fake.Earlier
    } 6>$null
    $kinds = @($run.Failures | ForEach-Object Kind)
    @($run.Failures | ForEach-Object { "$($_.Kind): $($_.Text)" }) + "advice: $(Get-Advice $kinds)" + "timed: $(@($run.Times.Keys) -join ', ')"
}
$whole = 'version', 'process tests', 'install 2022 first SQL2022 media', 'live SQL2022 1.2.3.4 sqlh.exe profiles.toml'
$timed = 'timed: exe, process tests, install, live tests'
$diagnose = "advice: A test failed: a finding to diagnose. Don't rerun it until it passes."
$stop = "advice: The release's files could not be verified, and no test was run. Find out why before anything else."

try {
    Expect 'all well' (Run) @('advice: ', $timed)
    Expect 'all well, events' $events $whole

    # A failed process test doesn't stop the rest, and both kinds of test failure are kept.
    Expect 'failed tests' (Run { $fake.Process = 101; $fake.Live = @('SQL2022 (live tests): exit 101') }) @(
        'tests: process tests: exit 101', 'tests: SQL2022 (live tests): exit 101', $diagnose, $timed)
    Expect 'failed tests, events' $events $whole
    Expect 'no process test ran' (Run { $fake.Ran = 0 }) @('tests: process tests: exit 0, but no test ran', $diagnose, $timed)
    Expect 'an install that fails' (Run { $fake.Install = 'setup failed, exit 1603' }) @(
        'install: install: setup failed, exit 1603'
        'advice: The process tests passed, but SQL Server could not be made ready, so no live test ran. This job may be rerun.', 'timed: exe, process tests, install')
    Expect 'an install that fails, events' $events $whole[0..2]
    # The test's failure decides the advice: a rerun would hide it.
    Expect 'an install and a test' (Run { $fake.Process = 101; $fake.Install = 'no' })[2] $diagnose
    Expect 'an error in the live stage' (Run { $fake.LiveThrows = 'lost' }) @('tests: live tests: lost', $diagnose, $timed)

    # An exe that isn't the release's is never run.
    $bad = @(
        @{ Case = 'another signer'; Change = { $fake.Signer = 'CN=Not Thomas Willwerth, C=US' }; Text = "sqlh.exe isn't validly signed by the release's publisher: Valid, signed by CN=Not Thomas Willwerth, C=US" }
        @{ Case = 'a broken signature'; Change = { $fake.Status = 'HashMismatch' }; Text = "sqlh.exe isn't validly signed by the release's publisher: HashMismatch, signed by $('CN=Thomas Willwerth, O=Thomas Willwerth, C=US')" }
        @{ Case = 'no signature'; Change = { $fake.Status = 'NotSigned'; $fake.Signer = '' }; Text = "sqlh.exe isn't validly signed by the release's publisher: NotSigned, signed by nobody" }
        # Replaced as a whole, sums and all, with files that agree with each other.
        @{ Case = 'another package'; Change = { $d = $fake.Digests; [IO.File]::WriteAllText("$dist\sqlh.exe", 'other'); Write-Sums; $fake.Digests = $d }; Text = "the files aren't the ones sign made: *" }
        @{ Case = 'other tests'; Change = { [IO.File]::WriteAllText($testsFile, 'other') }; Text = "the tests aren't the ones build made: *" }
        @{ Case = 'a file beside the tests'; Change = { [IO.File]::WriteAllText("$(Split-Path $testsFile)\version.dll", 'dll'); (Get-Item "$(Split-Path $testsFile)\version.dll").Attributes = 'Hidden' }; Text = "the tests aren't the ones build made: *" }
        @{ Case = 'a folder beside the tests'; Change = { New-Item -ItemType Directory "$(Split-Path $testsFile)\more" | Out-Null; [IO.File]::WriteAllText("$(Split-Path $testsFile)\more\a.dll", 'dll') }; Text = "the tests aren't the ones build made: *" }
        @{ Case = 'no hashes for the exe'; Change = { $fake.Digests = '' }; Text = 'no hashes were handed over for the exe and the tests' }
        @{ Case = 'no hash for the tests'; Change = { $fake.TestsDigest = '' }; Text = 'no hashes were handed over for the exe and the tests' }
        @{ Case = 'an extra file'; Change = { [IO.File]::WriteAllText("$dist\more.exe", 'more') }; Text = "the files aren't the ones sign made: *" }
        @{ Case = 'a name that only looks the same'; Change = { Move-Item "$dist\sqlh.zip" "$dist\sqlh$([char]0x200B).zip" }; Text = "the files aren't the ones sign made: *" }
        # An earlier run has only its own sums.
        @{ Case = 'earlier, another exe'; Change = { $fake.Earlier = $true; [IO.File]::WriteAllText("$dist\sqlh.exe", 'other') }; Text = "SHA256SUMS.txt doesn't list exactly these files: *" }
        @{ Case = 'earlier, an extra file'; Change = { $fake.Earlier = $true; [IO.File]::WriteAllText("$dist\more.exe", 'more') }; Text = "SHA256SUMS.txt doesn't list exactly these files: *" }
        @{ Case = 'earlier, empty sums'; Change = { $fake.Earlier = $true; [IO.File]::WriteAllText("$dist\SHA256SUMS.txt", '') }; Text = "SHA256SUMS.txt doesn't list exactly these files: *" }
    )
    Expect 'an earlier run' (Run { $fake.Earlier = $true; $fake.Digests = ''; $fake.TestsDigest = '' }) @('advice: ', $timed)
    foreach ($b in $bad) {
        # The hashes vary: only what comes before them is compared.
        $got = @(Run $b.Change)
        if ($b.Text.EndsWith('*') -and $got[0].Contains($b.Text.TrimEnd('*'))) { $got[0] = "exe: exe: $($b.Text)" }
        Expect $b.Case $got @("exe: exe: $($b.Text)", $stop, 'timed: exe')
        Expect "$($b.Case), events" $events @()
    }
    Expect 'another version' (Run { $fake.Reported = 'sqlh 1.2.3-dev.40 (mssql-tds 0.5.0)' })[0] "exe: exe: the exe reports 'sqlh 1.2.3-dev.40 (mssql-tds 0.5.0)', not 1.2.3-dev.4"
    Expect 'another version, events' $events @('version')
}
finally { Remove-Item -LiteralPath $dist, (Split-Path $testsFile) -Recurse -Force -ErrorAction SilentlyContinue }

if ($wrong.Count) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host "certify.ps1: only the release's own files are run, every stage reported, a failed install told from a failed test"
exit 0
