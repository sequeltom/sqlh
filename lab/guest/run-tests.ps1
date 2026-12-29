# In the VM, as SYSTEM, in Windows PowerShell 5.1: the process tests and the live tests, against
# this machine's default instance. The same steps as scripts/certify.ps1's, without its install.
# The whole output goes to $Log; what is written here is a summary. ASCII only.
param(
    # Read and write addresses with a short-lived token in them: never write one out.
    [string]$Payload,
    [string]$Sha256,
    [string]$Log
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$lab = 'C:\lab'
Remove-Item $lab -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$lab\tmp", "$env:USERPROFILE\.sqlh" | Out-Null
Invoke-WebRequest $Payload -OutFile "$lab\payload.zip" -UseBasicParsing
if ((Get-FileHash "$lab\payload.zip" -Algorithm SHA256).Hash -ne $Sha256) { throw 'the files arrived changed' }
Expand-Archive "$lab\payload.zip" $lab

$exe = "$lab\sqlh.exe"
$tests = "$lab\sqlh-live-tests.exe"
$out = "$lab\tests.log"
$env:SQLH_TEST_EXE = $exe
$env:SQLH_TEST_ROOT = "$lab\source"
$env:SQLH_TEST_TMPDIR = "$lab\tmp"
$env:SQLH_TEST_PROFILE = 'lab'
Set-Location "$lab\source"

# cmd redirects: in 5.1 a program's stderr would otherwise become an error and end the script.
# 5.1 puts the outer quotes that /s takes off around the line itself. With -Tests it also needs
# a test to have passed: a filter that matches nothing exits 0 (R102).
function Invoke-Logged([string]$Name, [string]$Line, [switch]$Tests) {
    Add-Content $out "== $Name"
    $before = @(Get-Content $out).Count
    cmd.exe /d /s /c "$Line >> `"$out`" 2>&1"
    $code = $LASTEXITCODE
    $none = $Tests -and -not $code -and
        -not (Get-Content $out | Select-Object -Skip $before | Select-String '^test result: ok\. [1-9]\d* passed;')
    "${Name}: exit $code$(if ($none) { ', but no test ran' })"
    if ($code -or $none) { $failed.Add($Name) }
}

# An object, since a function can add to it whatever scope lab.ps1 runs this in.
$failed = New-Object Collections.Generic.List[string]
try {
    Invoke-Logged 'version' "`"$exe`" --version"
    Invoke-Logged 'process tests' "`"$tests`"" -Tests
    [IO.File]::WriteAllText("$env:USERPROFILE\.sqlh\profiles.toml", "[profiles.lab]`n" +
        "server = `"$env:COMPUTERNAME`"`n" +
        "auth = `"windows`"`n" +
        "trust_server_certificate = true`n" +
        "write_policy = `"flag`"`n")
    Invoke-Logged 'connect' "`"$exe`" --profile lab info"
    Invoke-Logged 'scratch database' "`"$exe`" --profile lab --allow-write -i tests\fixtures\sqlh_test.sql"
    if ($failed -notcontains 'connect' -and $failed -notcontains 'scratch database') {
        Invoke-Logged 'live tests' "`"$tests`" --ignored live" -Tests
    }
}
finally {
    Invoke-WebRequest $Log -Method Put -InFile $out -Headers @{ 'x-ms-blob-type' = 'BlockBlob' } -UseBasicParsing | Out-Null
}
Select-String $out -Pattern '^test result:|^test .* FAILED$' | ForEach-Object Line | Select-Object -Last 30
if ($failed.Count) { throw "failed: $($failed -join ', ')" }
