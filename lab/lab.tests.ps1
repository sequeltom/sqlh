# lab.ps1 with Azure, GitHub and the build replaced: nothing is made, sent or signed in to. The
# scripts for the machines run here only as far as they touch nothing. Also builds the Bicep
# files, warnings counting as errors. scripts/check.ps1 runs it. Exits 1 with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'lab.ps1')

$wrong = [Collections.Generic.List[string]]::new()
function Expect([string]$name, $actual, $expected) {
    if (($actual -join "`n") -cne ($expected -join "`n")) {
        $wrong.Add("${name}: got`n  $($actual -join "`n  ")`nexpected`n  $($expected -join "`n  ")")
    }
}

$temp = Join-Path ([IO.Path]::GetTempPath()) "lab-tests-$PID"
New-Item -ItemType Directory "$temp/guest" | Out-Null

# --- The verbs. $azure is the group: whether it exists, its stacks and its resources.

$azure = $null
$events = $null
function Start-Sleep { $script:azure.Slept++ ; if ($script:azure.Slept -ge $script:azure.LagsFor) { $script:azure.Lag = @() } }
function Save-Binaries([string]$RunId, [string]$Folder) {
    $script:events.Add("binaries $RunId")
    if ($script:azure.BuildFails) { throw 'the build failed' }
    [IO.File]::WriteAllText("$Folder/sqlh.exe", 'exe')
    'c0ffee'
}
function Save-Source([string]$Commit, [string]$Folder) { $script:events.Add("source $Commit"); New-Item -ItemType Directory $Folder | Out-Null }
function Json($Items) { "[$(@($Items | Where-Object { $_ } | ForEach-Object { ConvertTo-Json $_ -Compress }) -join ',')]" }
function Invoke-Az([string[]]$Arguments) {
    $a = $script:azure
    foreach ($argument in $Arguments) { if ($argument -match '["&|<>^%]') { $wrong.Add("cmd.exe would misread az's argument $argument") } }
    $named = @{}
    for ($i = 0; $i -lt $Arguments.Count - 1; $i++) { if ($Arguments[$i] -like '-*') { $named[$Arguments[$i]] = $Arguments[$i + 1] } }
    $command = @($Arguments | Where-Object { $_ -notlike '-*' })
    switch -Wildcard ($Arguments -join ' ') {
        'group exists*' { return "$($a.Exists)".ToLower() }
        'group create*' { $a.Exists = $true; $script:events.Add("group $($named['-n']) $($named['-l'])"); return '' }
        'deployment group list*' { return Json ($a.Budget ? @{ name = 'budget'; properties = @{ provisioningState = $a.Budget } } : $null) }
        'deployment group create*' { $a.Budget = 'Succeeded'; $script:events.Add('budget'); return '' }
        'resource list*' { return Json (@($a.Resources) + @($a.Lag) | Where-Object { $_ } | ForEach-Object { @{ type = 'T'; name = $_ } }) }
        'stack group list*' { return Json ($a.Stacks | ForEach-Object { @{ name = $_ } }) }
        'stack group create*' {
            $script:events.Add("up $($named['-n']) $($Arguments -like 'scenario=*')")
            if ($Arguments -cnotcontains '--yes') { $wrong.Add('stack create would ask') }
            $a.Stacks = @($named['-n']); $a.Resources = @('vm', 'disk')
            if ($a.UpFails) { throw 'no quota' }
            return ''
        }
        'stack group show*' { return '{"outputs":{"account":{"value":"acct"}}}' }
        'stack group delete*' {
            $script:events.Add("down $($named['-n'])")
            if ($Arguments -cnotcontains '--yes' -or $named['--action-on-unmanage'] -cne 'deleteAll') { $wrong.Add('stack delete would ask, or leave resources') }
            $a.Stacks = @(); $a.Resources = @($a.Leaves); return ''
        }
        'storage blob upload*' { $script:events.Add("send $($named['-n'])"); return '' }
        'storage container generate-sas*' { return 'se=1&sig=SECRET%3D' }
        'storage blob download*' { if ($a.NoLog) { throw 'no such blob' }; [IO.File]::WriteAllText($named['-f'], 'log'); return '' }
        'vm run-command invoke*' {
            $text = [IO.File]::ReadAllText($named['--scripts'].Substring(1))
            $script:events.Add("guest $($named['-n']) $($text.Contains('SECRET%3D') ? 'with' : 'without') a token")
            return ConvertTo-Json @{ value = @(@{ code = 'ComponentStatus/StdOut/succeeded'; message = $a.Says }, @{ code = 'ComponentStatus/StdErr/succeeded'; message = $a.Errs }) }
        }
        default { throw "az $_, which the mock doesn't know" }
    }
}

$Root = Join-Path $temp 'root'
function Run([string]$Verb, [scriptblock]$Change = {}, [string]$Scenario = 'host2019', [string]$RunId, [switch]$Keep) {
    $script:events = [Collections.Generic.List[string]]::new()
    $script:azure = @{
        Exists = $true; Budget = 'Succeeded'; Stacks = @(); Resources = @(); Lag = @(); LagsFor = 1; Slept = 0; Leaves = @()
        UpFails = $false; BuildFails = $false; NoLog = $false; Says = "well`n##done"; Errs = ''
    }
    . $Change
    try { Invoke-Lab $Verb $Scenario $RunId $Keep *>&1 | ForEach-Object { "$_" } | Set-Variable shown -Scope Script; 'ok' }
    catch { "error: $_" }
}
$up = 'up host2019 scenario=host2019'
$test = 'binaries ', 'source c0ffee', 'send payload.zip', 'guest host2019 without a token', 'guest host2019 with a token'
$down = 'down host2019'

try {
    Expect 'run' (Run 'run') 'ok'
    Expect 'run, events' $events (@($up) + $test + $down)
    Expect 'run, left behind here' @(Get-ChildItem $Root -Recurse -File | ForEach-Object Name) 'tests.log'
    Expect 'run, what was sent' @($shown -like '*  sqlh.exe') "$((Get-FileHash -InputStream ([IO.MemoryStream]::new([byte[]][char[]]'exe'))).Hash.ToLower())  sqlh.exe"
    Expect 'the first run ever' (Run 'run' { $azure.Exists = $false; $azure.Budget = '' }) 'ok'
    Expect 'the first run ever, events' @($events)[0..2] @('group sqlh-lab eastus2', 'budget', $up)
    Expect 'a budget that failed before' (Run 'up' { $azure.Budget = 'Failed' }) 'ok'
    Expect 'a budget that failed before, events' $events @('budget', $up)
    Expect 'a release run' (Run 'test' -RunId '123') 'ok'
    Expect 'a release run, events' @($events)[0] 'binaries 123'

    # Whatever fails, the machines go; and what failed is said, both when two things did.
    Expect 'up fails' (Run 'run' { $azure.UpFails = $true }) 'error: no quota'
    Expect 'up fails, events' $events @($up, $down)
    Expect 'the build fails' (Run 'run' { $azure.BuildFails = $true }) 'error: the build failed'
    Expect 'the build fails, events' $events @($up, 'binaries ', $down)
    Expect 'a test fails' (Run 'run' { $azure.Says = "test result: FAILED`n##failed failed: live tests" }) 'error: sql-server.ps1 on host2019: failed: live tests'
    Expect 'a test fails, events' @($events)[-1] $down
    Expect 'something stays' (Run 'run' { $azure.UpFails = $true; $azure.Leaves = 'disk' }) "error: no quota`nsqlh-lab still holds, and may cost: T/disk"
    Expect 'something stays, asks' $azure.Slept 9
    Expect 'Azure lists what is gone' (Run 'down' { $azure.Stacks = @('host2019'); $azure.Lag = @('vm'); $azure.LagsFor = 3 }) 'ok'
    Expect 'kept' (Run 'run' { $azure.UpFails = $true } -Keep) 'error: no quota'
    Expect 'kept, events' $events $up

    # What is already there isn't this run's to remove.
    $busy = "error: sqlh-lab isn't empty; take the last scenario down first. It holds: T/vm"
    Expect 'run on kept machines' (Run 'run' { $azure.Stacks = @('host2019'); $azure.Resources = @('vm') }) $busy
    Expect 'run on kept machines, events' $events @()
    Expect 'up on kept machines' (Run 'up' { $azure.Resources = @('vm') }) $busy
    Expect 'down, someone else''s resource' (Run 'down' { $azure.Resources = @('vm') }) 'error: sqlh-lab still holds, and may cost: T/vm'
    Expect 'down, someone else''s resource, events' $events @()
    Expect 'down with no group' (Run 'down' { $azure.Exists = $false }) 'ok'

    Expect 'another verb' (Run 'delete') "error: 'delete' isn't up, test, down or run"
    Expect 'another scenario' (Run 'run' -Scenario 'ag') "error: no scenario 'ag'; there is host2019"
    Expect 'another id' (Run 'run' -RunId '1/2') 'error: not a run id: 1/2'

    # --- What a machine answers.

    Expect 'an unfinished script' (Run 'test' { $azure.Says = 'half'; $azure.Errs = "at 'https://x?se=1&sig=SECRET%3D'" }) `
        "error: sql-server.ps1 on host2019: it didn't finish. at 'https://x?se=1&sig=...'"
    Expect 'no log' (Run 'test' { $azure.NoLog = $true }) 'ok'
    Expect 'no log, said' @($shown -like 'no log*') 'no log came back: no such blob'
    Expect 'tokens shown' @($shown -match 'SECRET').Count 0

    # --- The wrapper, for real, in Windows PowerShell 5.1 as Run Command runs it.

    $Guest = "$temp/guest"
    function Invoke-Az([string[]]$Arguments) {
        $file = $Arguments[$Arguments.IndexOf('--scripts') + 1].Substring(1)
        $out = powershell.exe -NoProfile -ExecutionPolicy Bypass -File $file 2>$null
        ConvertTo-Json @{ value = @(@{ code = 'x/StdOut/x'; message = $out -join "`n" }, @{ code = 'x/StdErr/x'; message = '' }) }
    }
    [IO.File]::WriteAllText("$Guest/a.ps1", "# A comment first.`nparam([string]`$One, [string]`$Two)`n`$ErrorActionPreference = 'Stop'`n`"[`$One][`$Two]`"`nif (`$Two) { throw `"two`nlines`" }`n")
    Expect 'values arrive whole' (Invoke-Guest 'm' 'a.ps1' @{ One = "it's `$x & `"q`"" } 6>&1 | ForEach-Object { "$_" }) "[it's `$x & `"q`"][]"
    Expect 'a throw' $(try { Invoke-Guest 'm' 'a.ps1' @{ Two = 'x' } 6>$null; 'ok' } catch { "$_" }) "a.ps1 on m: two`nlines"

    # run-tests.ps1's own runner, in the same: exit codes kept, stderr in the log and no error,
    # and a test run needs a passed test of its own, not an earlier one's.
    $runTests = Join-Path $PSScriptRoot 'guest/run-tests.ps1'
    $ast = [Management.Automation.Language.Parser]::ParseFile($runTests, [ref]$null, [ref]$null)
    $runner = $ast.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Invoke-Logged' }, $true).Extent.Text
    [IO.File]::WriteAllText("$Guest/a b.cmd", "@echo out %1`r`n@echo err 1>&2`r`n@exit /b %2`r`n")
    [IO.File]::WriteAllText("$Guest/t.cmd", "@echo test result: %1. %2 passed; 0 failed`r`n@exit /b %3`r`n")
    [IO.File]::WriteAllText("$Guest/b.ps1", @"
param([string]`$At)
`$ErrorActionPreference = 'Stop'
`$out = "`$At\log 1"
`$failed = New-Object Collections.Generic.List[string]
$runner
Invoke-Logged 'good' "```"`$At\a b.cmd```" one 0"
Invoke-Logged 'bad' "```"`$At\a b.cmd```" two 3"
Invoke-Logged 'some' "```"`$At\t.cmd```" ok 94 0" -Tests
Invoke-Logged 'none' "```"`$At\t.cmd```" ok 0 0" -Tests
Invoke-Logged 'one' "```"`$At\t.cmd```" FAILED 93 101" -Tests
"failed: `$(`$failed -join ', ')"
"@)
    Expect 'the runner' (Invoke-Guest 'm' 'b.ps1' @{ At = $Guest } 6>&1 | ForEach-Object { "$_" }) "good: exit 0`nbad: exit 3`nsome: exit 0`nnone: exit 0, but no test ran`none: exit 101`nfailed: bad, none, one"
    Expect 'its log' @(Get-Content "$Guest/log 1" | ForEach-Object Trim) @('== good', 'out one', 'err', '== bad', 'out two', 'err'
        '== some', 'test result: ok. 94 passed; 0 failed', '== none', 'test result: ok. 0 passed; 0 failed', '== one', 'test result: FAILED. 93 passed; 0 failed')
}
finally { Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue }

foreach ($file in Get-ChildItem (Join-Path $PSScriptRoot 'guest') -Filter *.ps1) {
    if ([IO.File]::ReadAllText($file.FullName) -match '[^\x00-\x7f]') { $wrong.Add("$($file.Name) isn't ASCII, and 5.1 would misread it") }
}

# --- The templates.

$bicep = @(Get-Command bicep.exe -ErrorAction SilentlyContinue | ForEach-Object Source) + "$env:USERPROFILE\.azure\bin\bicep.exe" |
    Where-Object { Test-Path $_ } | Select-Object -First 1
$checked = 'its templates build'
if ($bicep) {
    foreach ($name in 'main', 'budget') {
        $said = & $bicep build (Join-Path $PSScriptRoot "$name.bicep") --stdout 2>&1 | Where-Object { $_ -is [Management.Automation.ErrorRecord] }
        if ($LASTEXITCODE -or $said) { $wrong.Add("$name.bicep: $($said -join "`n")") }
    }
}
elseif ($env:GITHUB_ACTIONS) { $wrong.Add('no Bicep on this runner: the templates weren''t checked') }
else { $checked = 'its templates NOT checked: no Bicep here (az bicep install)' }

if ($wrong.Count) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host "lab.ps1: a run always takes its own machines down and no one else's, no token shown; $checked"
exit 0
