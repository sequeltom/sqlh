# install-sqlserver.ps1 with the network, setup, the registry and the services replaced, so
# nothing is downloaded or installed, and the shape of sqlserver-builds.psd1. scripts/check.ps1
# runs it in pwsh, as the workflows do. Exits 1 with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'install-sqlserver.ps1')

$wrong = [Collections.Generic.List[string]]::new()
function Expect([string]$name, $actual, $expected) {
    if (($actual -join "`n") -cne ($expected -join "`n")) {
        $wrong.Add("${name}: got`n  $($actual -join "`n  ")`nexpected`n  $($expected -join "`n  ")")
    }
}

# --- The table.

$table = Import-PowerShellDataFile (Join-Path $PSScriptRoot 'sqlserver-builds.psd1')
$sha256 = '\A[0-9a-f]{64}\z'
$hashes = @()
foreach ($version in $table.Keys) {
    $b = $table[$version]
    $names = @($b.Media.Keys | Sort-Object)
    Expect "$version's media" ($names -replace '^SQLServer\d{4}-(STD)?DEV-x64-ENU', '*') @('*.box', '*.exe')
    if (@($names -notlike "SQLServer$version-*").Count) { $wrong.Add("$version has another version's media: $names") }
    $hashes += @($b.Media.Values) + $b.Update.Sha256
    if ($b.ContainsKey('Downloader') -eq $b.ContainsKey('MediaFolder')) { $wrong.Add("$version needs a Downloader or a MediaFolder, not both") }
    $media = if ($b.ContainsKey('Downloader')) { $hashes += $b.Downloader.Sha256; $b.Downloader.Url } else { $b.MediaFolder }
    if ($media -cnotmatch '\Ahttps://download\.microsoft\.com/download/') { $wrong.Add("$version's media isn't Microsoft's: $media") }
    $kb = "\Ahttps://catalog\.s\.download\.windowsupdate\.com/.+/sqlserver$version-kb\d+-x64_[0-9a-f]{40}\.exe\z"
    if ($b.Update.Url -cnotmatch $kb) { $wrong.Add("$version's update isn't its x64 package from the catalog: $($b.Update.Url)") }
    if ([version]$b.Update.Build -le [version]$b.Build -or ([version]$b.Update.Build).Major -ne ([version]$b.Build).Major) {
        $wrong.Add("$version's update, $($b.Update.Build), isn't a later build of $($b.Build)")
    }
}
foreach ($h in $hashes) { if ($h -cnotmatch $sha256) { $wrong.Add("not a lowercase SHA-256: $h") } }
Expect 'no hash twice' @($hashes | Group-Object | Where-Object Count -gt 1 | ForEach-Object Name) @()

# --- The install, against fakes. A downloaded file holds its own name, so its hash is known.

function Hash([string]$text) {
    [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($text))).ToLowerInvariant()
}
$sha1 = '0123456789abcdef0123456789abcdef01234567'
$builds = @{
    '2022' = @{
        MediaFolder = 'https://ms/2022'
        Media       = @{ 'M22.exe' = (Hash 'M22.exe'); 'M22.box' = (Hash 'M22.box') }
        Build       = '16.0.1.1'
        Update      = @{ Url = "https://ms/u22_$sha1.exe"; Sha256 = (Hash "u22_$sha1.exe"); Build = '16.0.2.2' }
    }
    '2025' = @{
        Downloader = @{ Url = 'https://ms/get.exe'; Sha256 = (Hash 'get.exe') }
        Media      = @{ 'M25.exe' = (Hash 'M25.exe'); 'M25.box' = (Hash 'M25.box') }
        Build      = '17.0.1.1'
        Update     = @{ Url = "https://ms/u25_$sha1.exe"; Sha256 = (Hash "u25_$sha1.exe"); Build = '17.0.2.2' }
    }
}

# What a case changes; Run resets it.
$fake = $null
$events = $null
$keep = $null
function Reset {
    $script:events = [Collections.Generic.List[string]]::new()
    $script:fake = @{
        Taken = @(); Installed = @(); Build = '16.0.2.2'; Setup = 0; Unpack = 0; Sectors = @{ 'C:' = 4096; 'D:' = 4096 }
        FailedDownloads = 0; FailedDownloaderRuns = 0; Tampered = ''; Unsigned = ''; NotFetched = ''; StopsAt = ''
    }
}
function Write-Content([string]$Path, [string]$Name) {
    [IO.File]::WriteAllText($Path, $(if ($script:fake.Tampered -eq $Name) { 'another file' } else { $Name }))
}
function Save-Url([string]$Url, [string]$Path) {
    $name = Split-Path $Url -Leaf
    $script:events.Add("get $name")
    if ($script:fake.FailedDownloads -gt 0) { $script:fake.FailedDownloads--; return 22 }
    Write-Content $Path $name
    0
}
function Invoke-Program([string]$Path, [string[]]$Arguments) {
    $name = Split-Path $Path -Leaf
    # The work folder and the account differ by machine.
    $line = "$Arguments".Replace("$script:keep", '<keep>').Replace($script:folder, '<work>') -replace "install-sqlserver-$PID", 'n' -replace '(?<=ACCOUNTS=")[^"]+', '<me>'
    $script:events.Add("run $name $line")
    if ($name -eq 'downloader.exe') {
        if ($script:fake.FailedDownloaderRuns -gt 0) { $script:fake.FailedDownloaderRuns--; return 5 }
        $to = [regex]::Match("$Arguments", '/MediaPath="([^"]+)"').Groups[1].Value
        foreach ($m in 'M25.exe', 'M25.box') { if ($m -ne $script:fake.NotFetched) { Write-Content (Join-Path $to $m) $m } }
        return 0
    }
    if ($name -eq 'setup.exe') {
        if ($script:fake.Setup -eq 0) { $script:fake.Installed += [regex]::Match("$Arguments", '/INSTANCENAME=(\S+)').Groups[1].Value }
        return $script:fake.Setup
    }
    if ($script:fake.Unpack -eq 0) { Write-Content (Join-Path ([regex]::Match("$Arguments", '/x:"([^"]+)"').Groups[1].Value) 'setup.exe') 'setup.exe' }
    $script:fake.Unpack
}
function Get-InstanceKey([string]$Instance) { if ($Instance -in ($script:fake.Taken + $script:fake.Installed)) { "key:$Instance" } }
function Get-InstalledBuild([string]$Key) { $script:fake.Build }
function Set-MixedLogins([string]$Key) { $script:events.Add("mixed logins $Key") }
function Get-SectorSize([string]$Drive) { $script:fake.Sectors[$Drive] }
function Write-SetupSummary { $script:events.Add('summary') }
function Write-Problem([string]$Message) { $script:events.Add("warn $Message") }
function Start-Sleep([int]$Seconds) { $script:events.Add("sleep $Seconds") }
function Get-AuthenticodeSignature([string]$LiteralPath) {
    $name = Split-Path $LiteralPath -Leaf
    $script:events.Add("signature $name")
    $who = if ($script:fake.Unsigned -eq $name) { 'CN=Someone, O=Not Microsoft Corporation, C=US' } else { 'CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US' }
    [pscustomobject]@{ Status = 'Valid'; SignerCertificate = [pscustomobject]@{ Subject = $who } }
}
function Service([string]$What) {
    $script:events.Add($What)
    if ($script:fake.StopsAt -eq $What) { throw "no: $What" }
}
function Start-Service([string]$Name) { Service "start $Name" }
function Restart-Service([string]$Name, [switch]$Force) { Service "restart $Name" }
function Set-Service([string]$Name, [string]$StartupType) { Service "set $Name $StartupType" }

$folder = Join-Path ([IO.Path]::GetTempPath()) "install-sqlserver-tests-$PID"
$keep = "$folder-keep"
New-Item -ItemType Directory -Force $folder, $keep | Out-Null

# Runs one install after `$Change` has set its fakes: its result or `error: ...`, and its
# events. Whatever happens, the work folder must be gone.
function Run([string]$Version, [string]$Level, [scriptblock]$Change = {}, [string]$Instance = 'SQLX', [switch]$MixedMode, [string]$MediaFolder, [switch]$DownloadOnly) {
    Reset
    . $Change
    $result = try {
        $o = Install-SqlServer -Builds $builds -Version $Version -Level $Level -Instance $Instance -WorkFolder $folder -MediaFolder $MediaFolder -MixedMode:$MixedMode -DownloadOnly:$DownloadOnly 6>$null
        if ($null -eq $o) { 'nothing' } else { "$($o.Instance) $($o.Build) $($o.Server -eq "$env:COMPUTERNAME\$Instance")" }
    }
    catch { "error: $($_.Exception.Message)" }
    if (Get-ChildItem $folder) { $wrong.Add("$Version ${Level}: files left in the work folder") }
    $result
}
# The events of a good install, up to the services.
$common = '/q /ACTION=Install /FEATURES=SQLEngine /INSTANCENAME=SQLX /SQLSYSADMINACCOUNTS="<me>" /TCPENABLED=1 /NPENABLED=0 /SQLSVCSTARTUPTYPE=Automatic /SQLCOLLATION=SQL_Latin1_General_CP1_CI_AS /IACCEPTSQLSERVERLICENSETERMS'
$work = '<work>\n'
$browser = 'set SQLBrowser Automatic', 'start SQLBrowser'
function Sorted { @($script:events | Where-Object { $_ -like 'get M*' } | Sort-Object) + @($script:events | Where-Object { $_ -notlike 'get M*' }) }

try {
    Expect 'current' (Run '2022' 'current') 'SQLX 16.0.2.2 True'
    Expect 'current, events' (Sorted) (@(
            'get M22.box', 'get M22.exe', 'signature M22.exe', "get u22_$sha1.exe", 'signature u22.exe'
            "run M22.exe /qs /x:`"$work\setup`"", 'signature setup.exe'
            "run setup.exe $common /UPDATEENABLED=1 /UPDATESOURCE=`"$work\kept\update`"", 'start MSSQL$SQLX') + $browser)

    Expect 'first, by the downloader, mixed' (Run '2025' 'first' { $fake.Build = '17.0.1.1' } -MixedMode) 'SQLX 17.0.1.1 True'
    Expect 'first, events' $events (@(
            'get get.exe', 'signature downloader.exe'
            "run downloader.exe /Action=Download /MediaPath=`"$work\fetched`" /MediaType=CAB /Quiet /Language=en-US"
            'signature M25.exe', "run M25.exe /qs /x:`"$work\setup`"", 'signature setup.exe'
            "run setup.exe $common /UPDATEENABLED=0", 'mixed logins key:SQLX', 'restart MSSQL$SQLX') + $browser)

    Expect 'large sectors on C:' (Run '2022' 'current' { $fake.Sectors['C:'] = 8192 }) 'SQLX 16.0.2.2 True'
    Expect 'large sectors, setup' @($events -like 'run setup.exe *') "run setup.exe $common /UPDATEENABLED=1 /UPDATESOURCE=`"$work\kept\update`" /INSTANCEDIR=D:\MSSQL /INSTALLSQLDATADIR=D:\MSSQL"

    # Two failed attempts, then a good one, and five failures; for a file and the downloader.
    Expect 'a download that fails twice' (Run '2022' 'current' { $fake.FailedDownloads = 2 }) 'SQLX 16.0.2.2 True'
    Expect 'a download that fails twice, waits' @($events -like 'sleep *') @('sleep 15', 'sleep 30')
    $r = Run '2025' 'first' { $fake.FailedDownloads = 5 }
    Expect 'a download that fails' $r 'error: downloading downloader.exe: five attempts failed, the last with exit 22'
    Expect 'a download that fails, events' $events @(
        'get get.exe', 'warn downloading downloader.exe: attempt 1 of 5 failed, exit 22', 'sleep 15'
        'get get.exe', 'warn downloading downloader.exe: attempt 2 of 5 failed, exit 22', 'sleep 30'
        'get get.exe', 'warn downloading downloader.exe: attempt 3 of 5 failed, exit 22', 'sleep 60'
        'get get.exe', 'warn downloading downloader.exe: attempt 4 of 5 failed, exit 22', 'sleep 120'
        'get get.exe', 'warn downloading downloader.exe: attempt 5 of 5 failed, exit 22')
    Expect 'a downloader that fails once' (Run '2025' 'current' { $fake.Build = '17.0.2.2'; $fake.FailedDownloaderRuns = 1 }) 'SQLX 17.0.2.2 True'

    # A wrong file: an error naming both hashes, no second download, and never run.
    $other = Hash 'another file'
    foreach ($t in @(
            @{ Version = '2022'; Url = "u22_$sha1.exe"; File = 'u22.exe' }
            @{ Version = '2022'; Url = 'M22.box'; File = 'M22.box' }
            @{ Version = '2025'; Url = 'get.exe'; File = 'downloader.exe' }
            @{ Version = '2025'; Url = 'M25.box'; File = 'M25.box' })) {
        $r = Run $t.Version 'current' { $fake.Tampered = $t.Url }
        Expect "another $($t.File)" $r "error: $($t.File) isn't the file sqlserver-builds.psd1 names: its SHA-256 is $other, expected $(Hash $t.Url)"
        Expect "another $($t.File), run" @($events -like 'run *' -notlike 'run downloader.exe *') @()
        if (@($events -eq "get $($t.Url)").Count -gt 1) { $wrong.Add("another $($t.File) was downloaded again") }
    }
    Expect 'the downloader leaves a file out' (Run '2025' 'first' { $fake.NotFetched = 'M25.box' }) "error: M25.box wasn't downloaded"
    foreach ($unsigned in 'M22.exe', 'u22.exe', 'setup.exe') {
        $r = Run '2022' 'current' { $fake.Unsigned = $unsigned }
        Expect "$unsigned signed by another" $r "error: $unsigned isn't validly signed by Microsoft: Valid, signed by CN=Someone, O=Not Microsoft Corporation, C=US"
        Expect "$unsigned signed by another, run" @($events -like "run $unsigned *") @()
    }

    Expect 'an unpacking that fails' (Run '2022' 'first' { $fake.Unpack = 7 }) 'error: unpacking the media failed, exit 7'
    Expect 'a setup that fails' (Run '2022' 'current' { $fake.Setup = 1603 }) 'error: setup failed, exit 1603'
    Expect 'a setup that fails, last' $events[-1] 'summary'
    Expect 'a restart' (Run '2022' 'current' { $fake.Setup = 3010 }) 'error: setup asked for a restart (exit 3010)'
    Expect 'another build' (Run '2022' 'first') 'error: setup installed build 16.0.2.2, not 16.0.1.1'
    Expect 'another build, services' @($events -like '*start *') @()
    Expect 'sectors too large everywhere' (Run '2022' 'current' { $fake.Sectors = @{ 'C:' = 8192; 'D:' = 8192 } }) 'error: SQL Server needs a drive with physical sectors of 4 KB or less; C: and D: have larger ones'
    Expect 'a service that does not start' (Run '2022' 'current' { $fake.StopsAt = 'start MSSQL$SQLX' }) 'error: no: start MSSQL$SQLX'

    # One download for both levels, each file checked every time it is used.
    $got = { @($events -like 'get *' | Sort-Object) }
    Expect 'download only' (Run '2022' 'current' -Instance '' -MediaFolder $keep -DownloadOnly) 'nothing'
    Expect 'download only, gets' (& $got) @('get M22.box', 'get M22.exe', "get u22_$sha1.exe")
    Expect 'download only, runs nothing' @($events -match '^(run|start|restart|set) ') @()
    Expect 'download only, keeps' @(Get-ChildItem $keep -Recurse -File | ForEach-Object { [IO.Path]::GetRelativePath($keep, $_.FullName) } | Sort-Object) @('2022\media\M22.box', '2022\media\M22.exe', '2022\update\u22.exe')
    Expect 'first, from the kept files' (Run '2022' 'first' { $fake.Build = '16.0.1.1' } -MediaFolder $keep) 'SQLX 16.0.1.1 True'
    Expect 'first, from the kept files, gets' (& $got) @()
    Expect 'first ignores the kept update' @($events -like 'run setup.exe *') "run setup.exe $common /UPDATEENABLED=0"
    # A folder given from here reaches setup whole.
    Push-Location $folder
    try { Expect 'current, from the kept files' (Run '2022' 'current' -MediaFolder "..\$(Split-Path $keep -Leaf)") 'SQLX 16.0.2.2 True' } finally { Pop-Location }
    Expect 'current, from the kept files, gets' (& $got) @()
    Expect 'current, from the kept files, setup' @($events -like 'run setup.exe *') "run setup.exe $common /UPDATEENABLED=1 /UPDATESOURCE=`"<keep>\2022\update`""
    Expect 'kept programs are still checked' @($events -like 'signature *') @('signature M22.exe', 'signature u22.exe', 'signature setup.exe')
    # A bad copy is replaced, an update of an earlier table goes, and a wrong download isn't kept.
    [IO.File]::WriteAllText("$keep\2022\media\M22.box", 'damaged')
    # Anything else goes too, before a program runs beside it (R99).
    $more = "$keep\2022\update\u21.exe", "$keep\2022\update\hidden.exe", "$keep\2022\media\hidden.dll", "$keep\2022\media\M22$([char]0x200B).exe"
    foreach ($path in $more) { [IO.File]::WriteAllText($path, 'not in the table') }
    New-Item -ItemType Directory "$keep\2022\media\folder" | Out-Null
    foreach ($path in $more -like '*hidden*') { (Get-Item -LiteralPath $path).Attributes = 'Hidden' }
    Expect 'a damaged copy' (Run '2022' 'current' -MediaFolder $keep) 'SQLX 16.0.2.2 True'
    Expect 'a damaged copy, events' @($events -match '^(get|warn) ') @('warn the kept M22.box has another SHA-256: downloading it', 'get M22.box')
    Expect 'only what the table names' @(Get-ChildItem "$keep\2022\media", "$keep\2022\update" -Force | ForEach-Object Name | Sort-Object) @('M22.box', 'M22.exe', 'u22.exe')
    # Windows finds a kept file under another case, so it is used and must not go (R107).
    Rename-Item "$keep\2022\media\M22.box" 'm22.BOX'
    Rename-Item "$keep\2022\update\u22.exe" 'U22.exe'
    Expect 'another case' (Run '2022' 'current' -MediaFolder $keep) 'SQLX 16.0.2.2 True'
    Expect 'another case, gets' (& $got) @()
    Expect 'another case, stays' @(Get-ChildItem "$keep\2022\media", "$keep\2022\update" -Force | ForEach-Object Name | Sort-Object) @('m22.BOX', 'M22.exe', 'U22.exe')
    Remove-Item "$keep\2022\media\M22.box"
    [void](Run '2022' 'current' { $fake.Tampered = 'M22.box' } -MediaFolder $keep)
    Expect 'a wrong download is not kept' (Test-Path "$keep\2022\media\M22.box") $false
    Expect 'by the downloader, kept' (Run '2025' 'current' -Instance '' -MediaFolder $keep -DownloadOnly) 'nothing'
    Expect 'by the downloader, from the kept files' (Run '2025' 'first' { $fake.Build = '17.0.1.1' } -MediaFolder $keep) 'SQLX 17.0.1.1 True'
    Expect 'by the downloader, from the kept files, runs' @($events -match '^(get|run downloader)') @()

    # Refused before anything is downloaded.
    Expect 'download only, nowhere' (Run '2022' 'current' -Instance '' -DownloadOnly) 'error: -DownloadOnly needs -MediaFolder, where the files are kept'
    Expect 'download only, an instance' (Run '2022' 'current' -MediaFolder $keep -DownloadOnly) 'error: -DownloadOnly installs nothing: leave -Instance and -MixedMode out'
    Expect 'download only, an instance, events' $events @()
    Expect 'an unknown version' (Run '2016' 'current') 'error: no SQL Server 2016 in sqlserver-builds.psd1, which has 2022, 2025'
    Expect 'an unknown version, events' $events @()
    Expect 'a taken name' (Run '2022' 'current' { $fake.Taken = @('SQLX') }) 'error: this machine already has an instance named SQLX'
    Expect 'a taken name, events' $events @()
    foreach ($bad in '', 'MSSQLSERVER', 'Default', '2022', 'A B', 'A"B', "SQL`n", 'ABCDEFGHIJKLMNOPQ') {
        $r = Run '2022' 'current' -Instance $bad
        if ($r -notlike "error: *isn't a name for a named instance*" -or $events.Count) { $wrong.Add("the name '$bad': $r") }
    }
    Expect 'a level that is not one' ((Run '2022' 'latest') -like 'error: *first,current*') $true
}
finally { Remove-Item -LiteralPath $folder, $keep -Recurse -Force -ErrorAction SilentlyContinue }

if ($wrong.Count) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host 'install-sqlserver.ps1: files pinned and signed before they run, failed downloads tried again, kept files used again, setup and build checked, services started; the table of builds holds'
exit 0
