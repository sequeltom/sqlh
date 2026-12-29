#Requires -Version 7.0
<#
.SYNOPSIS
    The Azure lab (docs/azure-lab.md): machines made from code for a special check, tested, and
    removed. Run by hand, after `az login`; never part of a build or a release.

.DESCRIPTION
        lab/lab.ps1 run host2019              # up, test and down; about 20 minutes, about $0.10
        lab/lab.ps1 up|test|down host2019     # one of them

    Everything it makes is in the resource group sqlh-lab, which is empty between runs and costs
    nothing then. It asks nothing: starting it is the go-ahead for the machines.

    up      needs an empty group. Makes the group if there is none, with a budget that mails the
            subscription's owner, then deploys main.bicep as a deployment stack. The machines
            also turn themselves off after four hours.
    test    sends the exe, the tests and the files they read, and runs them in the machine. The
            whole output goes to artifacts/lab/.
    down    removes the stack with everything in it, and fails if the group then holds anything.
    run     all three. Whatever happens, it ends with down, unless -Keep.

    No password: Azure makes up the machines' own, and nothing reads it.

    Scenarios:
      host2019   sqlh on Windows Server 2019, its oldest supported Windows Server, with SQL
                 Server 2019 beside it: the process and live tests (decision 113)

    Dot-sourced, it defines its functions and runs nothing (lab.tests.ps1).

.PARAMETER RunId
    Test a release run's signed exe and tests, by its id on GitHub. Without it, this checkout is
    built and tested, uncommitted changes to tracked files included.

.PARAMETER Keep
    With run: leave the machines for a look at a failure. They cost money until `down`.
#>
[CmdletBinding()]
param(
    [string]$Verb,
    [string]$Scenario,
    [string]$RunId,
    [switch]$Keep
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Group = 'sqlh-lab'
$Region = 'eastus2'
$Root = Split-Path -Parent $PSScriptRoot
$Guest = Join-Path $PSScriptRoot 'guest'

# --- What touches Azure, GitHub or the build; the mock test replaces these.

# az's output, without its closing line break. az is a .cmd: no argument here may hold a quote,
# & or |, so queries are made in PowerShell and tokens never passed.
function Invoke-Az([string[]]$Arguments) {
    $out = az @Arguments --only-show-errors
    if ($LASTEXITCODE) { throw "az $($Arguments[0..2] -join ' ') failed, exit $LASTEXITCODE" }
    $out -join "`n"
}

# sqlh.exe and sqlh-live-tests.exe into $Folder. Returns the commit whose files the tests read.
function Save-Binaries([string]$RunId, [string]$Folder) {
    if ($RunId) {
        $run = gh api "repos/sequeltom/sqlh/actions/runs/$RunId" | ConvertFrom-Json
        if ($LASTEXITCODE -or $run.path -cne '.github/workflows/release.yml') { throw "$RunId isn't a release run" }
        $parts = Join-Path $Folder 'parts'
        gh run download $RunId --repo sequeltom/sqlh --dir $parts | Out-Host
        if ($LASTEXITCODE) { throw "downloading run $RunId's files failed" }
        $exe = @(Get-Item "$parts\sqlh-[0-9]*\sqlh.exe")
        if ($exe.Count -ne 1) { throw "run $RunId has $($exe.Count) signed exes, not 1" }
        Move-Item $exe[0] $Folder
        Move-Item "$parts\sqlh-live-tests\sqlh-live-tests.exe" $Folder
        Remove-Item $parts -Recurse
        return $run.head_sha
    }
    # One build, so the two match.
    $built = @(cargo test --locked --release --test cli --no-run --message-format=json |
            ForEach-Object { $_ | ConvertFrom-Json } | Where-Object reason -eq 'compiler-artifact' |
            Where-Object executable)
    if ($LASTEXITCODE) { throw 'the build failed' }
    foreach ($file in @{ 'sqlh.exe' = 'bin'; 'sqlh-live-tests.exe' = 'test' }.GetEnumerator()) {
        $one = @($built | Where-Object { $_.target.kind -contains $file.Value -and $_.target.name -in 'sqlh', 'cli' })
        if ($one.Count -ne 1) { throw "the build made $($one.Count) of $($file.Key), not 1" }
        Copy-Item $one[0].executable (Join-Path $Folder $file.Key)
    }
    # A commit of the tracked files as they are now, on no branch; nothing when they are clean.
    $commit = git stash create
    if ($commit) { $commit } else { git rev-parse HEAD }
}

function Save-Source([string]$Commit, [string]$Folder) {
    $tar = "$Folder.tar"
    git archive --output $tar $Commit
    if ($LASTEXITCODE) { throw "commit $Commit isn't in this clone: git fetch first" }
    New-Item -ItemType Directory $Folder | Out-Null
    tar -xf $tar -C $Folder
    if ($LASTEXITCODE) { throw 'unpacking the source failed' }
    Remove-Item $tar
}

# ---

function Write-Step([string]$Text) { Write-Host "== $Text" -ForegroundColor Cyan }

function Get-Leftovers {
    @(Invoke-Az @('resource', 'list', '-g', $Group, '-o', 'json') | ConvertFrom-Json | ForEach-Object { "$($_.type)/$($_.name)" })
}

function Test-Group { (Invoke-Az @('group', 'exists', '-n', $Group)) -eq 'true' }

function Initialize-Group {
    if (-not (Test-Group)) {
        Write-Step "making the resource group $Group in $Region"
        [void](Invoke-Az @('group', 'create', '-n', $Group, '-l', $Region, '-o', 'none'))
    }
    # By the deployment's own record, so that a group whose budget failed gets it next time.
    $done = @(Invoke-Az @('deployment', 'group', 'list', '-g', $Group, '-o', 'json') | ConvertFrom-Json |
            Where-Object { $_.name -eq 'budget' -and $_.properties.provisioningState -eq 'Succeeded' })
    if (-not $done) {
        [void](Invoke-Az @('deployment', 'group', 'create', '-g', $Group, '-n', 'budget', '-f', (Join-Path $PSScriptRoot 'budget.bicep'), '-o', 'none'))
    }
}

# Apart from Start-Lab, so that `run`, refused here, doesn't take down what someone kept.
function Assert-Ready {
    Initialize-Group
    $there = Get-Leftovers
    if ($there) { throw "$Group isn't empty; take the last scenario down first. It holds: $($there -join ', ')" }
}

function Start-Lab([string]$Scenario) {
    $off = [DateTime]::UtcNow.AddHours(4).ToString('HHmm')
    Write-Step "$Scenario up (about 10 minutes; off by itself at $off UTC)"
    [void](Invoke-Az @('stack', 'group', 'create', '-g', $Group, '-n', $Scenario, '-f', (Join-Path $PSScriptRoot 'main.bicep'),
            '--parameters', "scenario=$Scenario", "shutdownTime=$off",
            '--action-on-unmanage', 'deleteAll', '--deny-settings-mode', 'none', '--yes', '-o', 'none'))
}

function Stop-Lab([string]$Scenario) {
    if (-not (Test-Group)) { Write-Host "there is no $Group"; return }
    $stacks = @(Invoke-Az @('stack', 'group', 'list', '-g', $Group, '-o', 'json') | ConvertFrom-Json | ForEach-Object name)
    if ($stacks -contains $Scenario) {
        Write-Step "$Scenario down (about 5 minutes)"
        [void](Invoke-Az @('stack', 'group', 'delete', '-g', $Group, '-n', $Scenario, '--action-on-unmanage', 'deleteAll', '--yes', '-o', 'none'))
    }
    # Azure's list can show what is gone for a little while.
    foreach ($try in 1..10) {
        $left = Get-Leftovers
        if (-not $left) { Write-Host "$Group is empty"; return }
        if ($try -lt 10) { Start-Sleep -Seconds 15 }
    }
    throw "$Group still holds, and may cost: $($left -join ', ')"
}

# Runs a guest script in a machine as SYSTEM and shows what it wrote. Run Command reports no
# exit code and cuts the output to its last 4 KB, so the wrapper ends it with how it went.
function Invoke-Guest([string]$Machine, [string]$Script, [Collections.IDictionary]$With = @{}) {
    $values = @($With.Keys | Sort-Object | ForEach-Object { "-$_ '$("$($With[$_])" -replace "'", "''")'" }) -join ' '
    $body = "try { & {`n$(Get-Content (Join-Path $Guest $Script) -Raw)`n} $values; '##done' }`ncatch { `"##failed `$_`" }`n"
    # By file: the text has quotes, and tokens that belong on no command line.
    $file = Join-Path ([IO.Path]::GetTempPath()) "sqlh-lab-$([guid]::NewGuid()).ps1"
    [IO.File]::WriteAllText($file, $body)
    try {
        $result = Invoke-Az @('vm', 'run-command', 'invoke', '-g', $Group, '-n', $Machine, '--command-id', 'RunPowerShellScript', '--scripts', "@$file", '-o', 'json') | ConvertFrom-Json
    }
    finally { Remove-Item -LiteralPath $file }
    # An error can quote the script's own text, and with it a token.
    $out, $err = foreach ($stream in '*StdOut*', '*StdErr*') {
        "$(($result.value | Where-Object code -like $stream).message)".Trim() -replace '\bsig=[^&\s''"]+', 'sig=...'
    }
    $last = @($out -split '\r?\n')[-1]
    $shown = ($out -replace '(?ms)^##(done|failed).*\z', '').TrimEnd()
    if ($shown) { Write-Host $shown }
    if ($last -cne '##done') {
        throw "$Script on ${Machine}: $(if ($out -match '(?ms)^##failed (.*)\z') { $Matches[1] } else { "it didn't finish. $err" })"
    }
}

function Test-Lab([string]$Scenario, [string]$RunId) {
    $account = (Invoke-Az @('stack', 'group', 'show', '-g', $Group, '-n', $Scenario, '-o', 'json') | ConvertFrom-Json).outputs.account.value
    $results = Join-Path $Root "artifacts\lab\$(Get-Date -Format 'yyyyMMdd-HHmmss')-$Scenario"
    $payload = Join-Path $results 'payload'
    New-Item -ItemType Directory $payload | Out-Null
    try {
        Write-Step "the files to send$(if ($RunId) { ", from release run $RunId" } else { ', built here' })"
        $commit = Save-Binaries $RunId $payload
        # To hold against what a release run's build and sign jobs logged (R100).
        Get-ChildItem $payload -Filter *.exe | ForEach-Object { Write-Host "$((Get-FileHash $_ -Algorithm SHA256).Hash.ToLower())  $($_.Name)" }
        Save-Source $commit (Join-Path $payload 'source')
        $zip = Join-Path $results 'payload.zip'
        Compress-Archive (Join-Path $payload '*') $zip
        $hash = (Get-FileHash $zip -Algorithm SHA256).Hash
        [void](Invoke-Az @('storage', 'blob', 'upload', '--account-name', $account, '--auth-mode', 'key', '-c', 'lab', '-n', 'payload.zip', '-f', $zip, '--overwrite', '-o', 'none'))
        $until = [DateTime]::UtcNow.AddHours(3).ToString("yyyy-MM-dd'T'HH:mm'Z'")
        $token = Invoke-Az @('storage', 'container', 'generate-sas', '--account-name', $account, '--auth-mode', 'key', '-n', 'lab', '--permissions', 'rcw', '--expiry', $until, '--https-only', '-o', 'tsv')
        $blobs = "https://$account.blob.core.windows.net/lab"

        # A function for each scenario once there is a second.
        Write-Step 'SQL Server'
        Invoke-Guest $Scenario 'sql-server.ps1'
        Write-Step "the tests, on commit $commit (about 10 minutes)"
        $log = Join-Path $results 'tests.log'
        try { Invoke-Guest $Scenario 'run-tests.ps1' @{ Payload = "$blobs/payload.zip?$token"; Sha256 = $hash; Log = "$blobs/tests.log?$token" } }
        finally {
            # Not there if the script ended before the tests: that error says more than this one.
            try {
                [void](Invoke-Az @('storage', 'blob', 'download', '--account-name', $account, '--auth-mode', 'key', '-c', 'lab', '-n', 'tests.log', '-f', $log, '-o', 'none'))
                Write-Host "whole output: $log"
            }
            catch { Write-Host "no log came back: $_" }
        }
    }
    finally {
        Remove-Item -LiteralPath $payload, (Join-Path $results 'payload.zip') -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Invoke-Lab([string]$Verb, [string]$Scenario, [string]$RunId, [bool]$Keep) {
    if ($Scenario -cnotin 'host2019') { throw "no scenario '$Scenario'; there is host2019" }
    if ($RunId -and $RunId -cnotmatch '\A[0-9]+\z') { throw "not a run id: $RunId" }
    switch -CaseSensitive ($Verb) {
        'up' { Assert-Ready; Start-Lab $Scenario }
        'test' { Test-Lab $Scenario $RunId }
        'down' { Stop-Lab $Scenario }
        'run' {
            Assert-Ready
            $failed = @()
            # finally, so that Ctrl+C takes the machines down too.
            try {
                try {
                    Start-Lab $Scenario
                    Test-Lab $Scenario $RunId
                }
                catch { $failed += "$_" }
            }
            finally {
                if ($Keep) { Write-Host "kept, and costing money until: lab/lab.ps1 down $Scenario" -ForegroundColor Yellow }
                else { try { Stop-Lab $Scenario } catch { $failed += "$_" } }
            }
            if ($failed) { throw $failed -join "`n" }
        }
        default { throw "'$Verb' isn't up, test, down or run" }
    }
}

if ($MyInvocation.InvocationName -eq '.') { return }

Set-Location $Root
try { Invoke-Lab $Verb $Scenario $RunId $Keep }
catch {
    Write-Host "failed: $_" -ForegroundColor Red
    exit 1
}
Write-Host "$Verb $Scenario`: done" -ForegroundColor Green
exit 0
