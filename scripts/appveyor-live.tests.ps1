# R59's regression and finding A's wait: appveyor-live.ps1's reading of SQL Browser's
# answers, and its instance loop against mocked services, Browser asks and executables, so no
# service, profile or server is touched. scripts/check.ps1 runs it in
# Windows PowerShell 5.1, which AppVeyor's `ps:` uses. Exits 1 with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'appveyor-live.ps1')

$wrong = @()

# SQL Browser's answers, as Get-BrowserTcpPort reads them.
function Reply([string]$Text, [int]$First = 5, [int]$Short = 0) {
    $data = [Text.Encoding]::ASCII.GetBytes($Text)
    $size = $data.Length + $Short
    [byte[]](@($First, ($size -band 255), ($size -shr 8)) + $data)
}
$answer = 'ServerName;APPVEYOR-VM;InstanceName;SQL2025;IsClustered;No;Version;17.0.1000.7;tcp;49712;np;\\APPVEYOR-VM\pipe\MSSQL$SQL2025\sql\query;;'
$replies = @(
    @{ Case = 'the instance'; Reply = (Reply $answer); Port = 49712 }
    @{ Case = 'the name in another case'; Reply = (Reply ($answer -replace 'SQL2025;Is', 'sql2025;Is')); Port = 49712 }
    @{ Case = 'another instance'; Reply = (Reply ($answer -replace 'SQL2025;Is', 'SQL2022;Is')); Port = $null }
    @{ Case = 'no tcp'; Reply = (Reply ($answer -replace 'tcp;49712;', '')); Port = $null }
    @{ Case = 'a tcp that is not a port'; Reply = (Reply ($answer -replace '49712', '70000')); Port = $null }
    @{ Case = 'not SVR_RESP'; Reply = (Reply $answer -First 4); Port = $null }
    @{ Case = 'shorter than its length'; Reply = (Reply $answer -Short 1); Port = $null }
    @{ Case = 'nothing'; Reply = [byte[]]@(); Port = $null }
)
foreach ($r in $replies) {
    $port = Get-BrowserTcpPort $r.Reply 'SQL2025'
    if ("$port" -cne "$($r.Port)") { $wrong += "Get-BrowserTcpPort, $($r.Case): $port, expected $($r.Port)" }
}

# The real ask, to a fake Browser on a loopback port of its own: a runspace that reads one ask
# and sends $Reply, if any. Returns what Get-InstancePort found, how long it took and the ask
# the fake read.
function Ask-FakeBrowser([string]$Instance, [byte[]]$Reply, [int]$WithinMs = 3000) {
    $browser = New-Object Net.Sockets.UdpClient (New-Object Net.IPEndPoint ([Net.IPAddress]::Loopback, 0))
    $fake = [powershell]::Create().AddScript({
            param($udp, $reply)
            $udp.Client.ReceiveTimeout = 5000
            $from = New-Object Net.IPEndPoint ([Net.IPAddress]::Any, 0)
            $ask = $udp.Receive([ref]$from)
            if ($reply) { [void]$udp.Send($reply, $reply.Length, $from) }
            , $ask
        }).AddArgument($browser).AddArgument($Reply)
    try {
        $running = $fake.BeginInvoke()
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $found = Get-InstancePort $Instance $WithinMs '127.0.0.1' $browser.Client.LocalEndPoint.Port
        $ms = $clock.ElapsedMilliseconds
        $ask = @($fake.EndInvoke($running))
        # As hex: PowerShell's string comparisons are culture-aware and ignore a NUL.
        @{ Port = $found.Port; Cause = $found.Cause; Ms = $ms; Ask = $(if ($ask) { [BitConverter]::ToString($ask[0]) }) }
    }
    finally {
        $fake.Dispose()
        $browser.Close()
    }
}
$listener = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, 0)
$closed = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, 0)
try {
    $listener.Start()
    $closed.Start()
    $open = $listener.LocalEndpoint.Port
    $refused = $closed.LocalEndpoint.Port
    $closed.Stop()
    # Each within its ask's time, so a Cause only where the time allows one: a refused
    # loopback connect takes about 2 s, here within 3.
    $asks = @(
        @{ Case = 'an answer with a listening port'; Reply = (Reply ($answer -replace '49712', $open)); Port = $open; Cause = '' }
        @{ Case = 'an answer with a port that refuses'; Reply = (Reply ($answer -replace '49712', $refused)); Port = $null; Cause = "tcp ${refused}: ConnectionRefused" }
        @{ Case = 'an answer for another instance'; Reply = (Reply ($answer -replace 'SQL2025;Is', 'SQL2022;Is')); Port = $null; Cause = 'SQL Browser answered without the instance on tcp' }
        @{ Case = 'no answer'; Reply = $null; Port = $null; Cause = 'no answer from SQL Browser (TimedOut)'; Within = 400 }
    )
    foreach ($a in $asks) {
        $within = if ($a.ContainsKey('Within')) { $a.Within } else { 3000 }
        $result = Ask-FakeBrowser 'SQL2025' $a.Reply $within
        if ("$($result.Port)" -cne "$($a.Port)") { $wrong += "Get-InstancePort, $($a.Case): $($result.Port), expected $($a.Port)" }
        if ($result.Cause -cne $a.Cause) { $wrong += "Get-InstancePort, $($a.Case): '$($result.Cause)', expected '$($a.Cause)'" }
        # Within its time, give or take the fake's start.
        if ($result.Ms -gt $within + 500) { $wrong += "Get-InstancePort, $($a.Case): $($result.Ms) ms, past its $within" }
        # CLNT_UCAST_INST: 0x04, the name, a NUL.
        if ($result.Ask -cne '04-53-51-4C-32-30-32-35-00') {
            $wrong += "Get-InstancePort, $($a.Case): asked $($result.Ask), not CLNT_UCAST_INST for SQL2025"
        }
    }
    # R73: a connect that never completes is cut at the ask's time, not left to TcpClient.
    $stalled = & {
        function New-TcpClient {
            $client = [pscustomobject]@{ Wait = New-Object Threading.ManualResetEvent $false }
            $client | Add-Member ScriptMethod BeginConnect { [pscustomobject]@{ AsyncWaitHandle = $this.Wait } }
            $client | Add-Member ScriptMethod EndConnect { throw 'EndConnect on a connect that never completed' }
            $client | Add-Member ScriptMethod Close { $this.Wait.Dispose() }
            $client
        }
        Ask-FakeBrowser 'SQL2025' (Reply ($answer -replace '49712', $open)) 600
    }
    if ($null -ne $stalled.Port -or $stalled.Cause -cne "tcp $open didn't take a connection in time" -or $stalled.Ms -gt 1100) {
        $wrong += "Get-InstancePort, a stalled connect: port '$($stalled.Port)', '$($stalled.Cause)', $($stalled.Ms) ms, expected none within 600 ms"
    }
}
finally {
    $listener.Stop()
}

$script:events = New-Object System.Collections.Generic.List[string]
$script:startFails = @('MSSQL$SQLA')
$script:stopFails = @('MSSQL$SQLC')
$script:liveExit = @{ ci_sqlb = 1 }
$script:ran = 94
# What the server a profile reaches says it is.
$script:running = @{ ci_sqlb = 'SQLB 16.0.1.1'; ci_sqlc = 'SQLC 15.0.1.1'; ci_sqld = 'SQLD 17.0.1.1' }

# Functions take precedence over the cmdlets of the same name.
function Start-Service([string]$Name) {
    $script:events.Add("start $Name")
    if ($script:startFails -contains $Name) { throw "cannot start $Name" }
}
function Stop-Service([string]$Name, [switch]$Force) {
    $script:events.Add("stop $Name")
    if ($script:stopFails -contains $Name) { throw "cannot stop $Name" }
}
function Get-Service([string]$Name) { [pscustomobject]@{ Status = 'Stopped' } }
# A fake clock: each ask takes up to a second of its time, and a pause the time asked for, so
# the budget is checked without waiting. SQLD is reported on its third ask; SQLR never is.
$script:asks = @{}
$script:now = 0.0
$ReadySeconds = 5
function Get-Monotonic { $script:now }
function Get-InstancePort([string]$Instance, [int]$WithinMs) {
    $script:asks[$Instance] = 1 + [int]$script:asks[$Instance]
    $script:events.Add("ask $Instance $WithinMs")
    # SQLR's asks take 0.7 s, so its last ask and pause are cut to what is left.
    $script:now += [Math]::Min($(if ($Instance -eq 'SQLR') { 700 } else { 1000 }), $WithinMs)
    if ($Instance -eq 'SQLR' -or ($Instance -eq 'SQLD' -and $script:asks[$Instance] -lt 3)) {
        return [pscustomobject]@{ Port = $null; Cause = 'no answer from SQL Browser (TimedOut)' }
    }
    [pscustomobject]@{ Port = 1433; Cause = '' }
}
function Start-Sleep([int]$Milliseconds) {
    $script:events.Add("sleep $Milliseconds")
    $script:now += $Milliseconds
}

$exe = {
    $script:events.Add("sqlh $($args[1])")
    'sqlh output, not a result'
    if ($args[3] -like '*InstanceName*') { $script:running[$args[1]] }
    $global:LASTEXITCODE = 0
}
$tests = {
    $script:events.Add("tests $env:SQLH_TEST_PROFILE")
    'test output, not a result'
    "test result: ok. $($script:ran) passed; 0 failed"
    $code = $script:liveExit[$env:SQLH_TEST_PROFILE]
    $global:LASTEXITCODE = if ($code) { $code } else { 0 }
}

$config = Join-Path ([IO.Path]::GetTempPath()) "sqlh-appveyor-mock-$PID.toml"
try {
    $failures = @(Invoke-Instances @('SQLA', 'SQLB', 'SQLMISSING', 'SQLD', 'SQLR', 'SQLC', 'SQLE') `
            @('SQLA', 'SQLB', 'SQLC', 'SQLD', 'SQLE', 'SQLR') $exe $tests $config 6>$null)
}
finally {
    Remove-Item $config -ErrorAction SilentlyContinue
}

$expectedFailures = @(
    'SQLA (start): cannot start MSSQL$SQLA'
    'SQLB (live tests): exit 1'
    'SQLMISSING (not installed)'
    "SQLR (ready): SQL Browser didn't report it on a port that takes a connection within 5 s; the last ask: no answer from SQL Browser (TimedOut)"
    'SQLC (stop): cannot stop MSSQL$SQLC'
    "SQLE (skipped): SQLC didn't stop, and every instance listens on 1433"
)
# A startup failure still tries the stop; a test failure stops its instance and goes on; a
# missing instance is skipped; nothing connects before Browser reports the instance; every
# ask and pause fits the 5 s budget (SQLR: 0.7 + 1 + 0.7 + 1 + 0.7 + 0.9, its last ask given
# 1.6 s and its last pause 0.9), and an instance never reported is stopped, reporting its last
# ask's cause; after a failed stop nothing else is started.
$expectedEvents = @(
    'start MSSQL$SQLA', 'stop MSSQL$SQLA'
    'start MSSQL$SQLB', 'ask SQLB 3000', 'sqlh ci_sqlb', 'sqlh ci_sqlb', 'sqlh ci_sqlb', 'tests ci_sqlb', 'stop MSSQL$SQLB'
    'start MSSQL$SQLD', 'ask SQLD 3000', 'sleep 1000', 'ask SQLD 3000', 'sleep 1000', 'ask SQLD 1000'
    'sqlh ci_sqld', 'sqlh ci_sqld', 'sqlh ci_sqld', 'tests ci_sqld', 'stop MSSQL$SQLD'
    'start MSSQL$SQLR', 'ask SQLR 3000', 'sleep 1000', 'ask SQLR 3000', 'sleep 1000', 'ask SQLR 1600', 'sleep 900'
    'stop MSSQL$SQLR'
    'start MSSQL$SQLC', 'ask SQLC 3000', 'sqlh ci_sqlc', 'sqlh ci_sqlc', 'sqlh ci_sqlc', 'tests ci_sqlc', 'stop MSSQL$SQLC'
)

if (($failures -join "`n") -cne ($expectedFailures -join "`n")) {
    $wrong += "failures:`n  $($failures -join "`n  ")`nexpected:`n  $($expectedFailures -join "`n  ")"
}
if (($script:events -join "`n") -cne ($expectedEvents -join "`n")) {
    $wrong += "events:`n  $($script:events -join "`n  ")`nexpected:`n  $($expectedEvents -join "`n  ")"
}

# The server that answers has to be the instance, on its build, before anything is written
# (R101); and a run of no tests isn't a pass (R102).
$other = "the profile reaches another server than SQLB"
$identities = @(
    @{ Case = 'its build'; Says = 'SQLB 16.0.1.1'; Build = '16.0.1.1'; Failure = ''; Runs = $true }
    @{ Case = 'another build'; Says = 'SQLB 16.0.1.10'; Build = '16.0.1.1'; Failure = "SQLB (identity): $other 16.0.1.1" }
    @{ Case = 'another instance'; Says = 'SQLBB 16.0.1.1'; Build = '16.0.1.1'; Failure = "SQLB (identity): $other 16.0.1.1" }
    @{ Case = 'a longer name'; Says = 'ASQLB 16.0.1.1'; Build = '16.0.1.1'; Failure = "SQLB (identity): $other 16.0.1.1" }
    @{ Case = 'a default instance'; Says = ' 16.0.1.1'; Build = ''; Failure = "SQLB (identity): $other " }
    @{ Case = 'no answer'; Says = $null; Build = ''; Failure = "SQLB (identity): $other " }
    @{ Case = 'no tests'; Says = 'SQLB 16.0.1.1'; Build = ''; Ran = 0; Failure = 'SQLB (live tests): exit 0, but no test ran'; Runs = $true }
)
$script:liveExit = @{}
try {
    foreach ($i in $identities) {
        $script:events.Clear()
        $script:running['ci_sqlb'] = $i.Says
        $script:ran = if ($i.ContainsKey('Ran')) { $i.Ran } else { 94 }
        $result = Test-Instance 'SQLB' $exe $tests $config $i.Build 6>$null
        if (($result.Failures -join '; ') -cne $i.Failure) { $wrong += "identity, $($i.Case): '$($result.Failures -join '; ')', expected '$($i.Failure)'" }
        # Two asks of the server, then the scratch database's script only if it is the one.
        $calls = @($script:events | Where-Object { $_ -like 'sqlh *' }).Count
        $expected = if ($i.ContainsKey('Runs')) { 3 } else { 2 }
        if ($calls -ne $expected) { $wrong += "identity, $($i.Case): sqlh ran $calls times, expected $expected" }
    }
}
finally { Remove-Item $config -ErrorAction SilentlyContinue }

if ($wrong) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host 'appveyor-live.ps1: Browser answers read, connects wait for Browser within the budget, the right server checked before a write, instance failures collected, stops tried, conflicts skipped'
exit 0
