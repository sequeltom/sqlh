#Requires -Version 7.0
<#
.SYNOPSIS
    Installs one SQL Server build, Developer edition, as a named instance on this machine, and
    leaves it running. For throwaway machines such as GitHub's Windows runners.

.DESCRIPTION
    Knows nothing of sqlh, so that it can move to a repository of its own once a second project
    needs it (PLAN.md, decision 110). Its files are this script and sqlserver-builds.psd1, the
    table of what it installs.

    1. Downloads the version's media, and its update for -Level current, from Microsoft. Each
       file must have the SHA-256 in the table, and each program Microsoft's signature, before
       it runs. A failed download is tried five times over four minutes; a file with
       another hash never again.
       With -MediaFolder the files are kept there and used again, their hashes checked each
       time, so a cache only has to carry the folder: a missing or wrong file in it is
       downloaded. Both levels of a version share its media. -DownloadOnly stops here.
    2. Installs the engine alone, with TCP on, on a dynamic port, and the current account as
       sysadmin. Windows authentication only, so there is no sa password to choose or hide.
       SQL Server can't start on a drive whose physical sectors are over 4 KB, which some of
       GitHub's runners have on C:; it then goes on D:.
    3. Checks that the build it left is the one in the table.
    4. With -MixedMode, lets SQL logins in too: sa stays disabled, with a password nobody has.
    5. Starts SQL Browser, which gives clients the instance's port.

    Any failure is an error, and so is a setup that asks for a restart (exit 3010): a runner
    can't restart. An install writes one object: Server, Instance and Build. It needs an
    elevated session.
    Dot-sourced, it defines its functions and runs nothing (install-sqlserver.tests.ps1).

.PARAMETER Version
    A version in sqlserver-builds.psd1: 2017, 2019, 2022 or 2025.

.PARAMETER Level
    first, the version's first release, or current, the update in the table.

.PARAMETER Instance
    The new instance's name. Named instances only.

.PARAMETER MixedMode
    Allow SQL logins as well as Windows ones.

.PARAMETER MediaFolder
    Keep the downloads in this folder, as <version>\*, and use what it already has. Without
    it they are removed afterward.

.PARAMETER DownloadOnly
    Fill -MediaFolder and install nothing. -Level current gets what both levels need.

.PARAMETER WorkFolder
    Where the unpacked media goes, in a folder that is removed afterward: about 5 GB while it
    runs, downloads included.

.EXAMPLE
    ./install-sqlserver.ps1 -Version 2022 -Level current -Instance SQL2022

.EXAMPLE
    ./install-sqlserver.ps1 -Version 2022 -Level current -MediaFolder sql -DownloadOnly
    ./install-sqlserver.ps1 -Version 2022 -Level first -Instance SQL2022 -MediaFolder sql
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$Level,
    [string]$Instance,
    [switch]$MixedMode,
    [string]$MediaFolder,
    [switch]$DownloadOnly,
    [string]$WorkFolder = ($env:RUNNER_TEMP ? $env:RUNNER_TEMP : [IO.Path]::GetTempPath())
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$InstancesKey = 'HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server'

# --- What touches the network, Windows or SQL Server; the mock test replaces these.

# curl's exit code. Only HTTPS, redirects included.
function Save-Url([string]$Url, [string]$Path) {
    curl.exe -fsSL --proto '=https' --connect-timeout 30 --max-time 900 -o $Path $Url | Out-Host
    $LASTEXITCODE
}

# Start-Process joins the arguments with spaces and quotes nothing: callers quote their values.
function Invoke-Program([string]$Path, [string[]]$Arguments) {
    (Start-Process -FilePath $Path -ArgumentList $Arguments -Wait -PassThru).ExitCode
}

# The instance's registry key, or $null without one.
function Get-InstanceKey([string]$Instance) {
    $names = Get-ItemProperty "$InstancesKey\Instance Names\SQL" -ErrorAction SilentlyContinue
    if ($names -and $names.PSObject.Properties[$Instance]) { "$InstancesKey\$($names.$Instance)" }
}

function Get-InstalledBuild([string]$Key) { (Get-ItemProperty "$Key\Setup").PatchLevel }

function Set-MixedLogins([string]$Key) {
    Set-ItemProperty "$Key\MSSQLServer" -Name LoginMode -Value 2 -Type DWord
}

# The larger of the two sizes SQL Server looks at.
function Get-SectorSize([string]$Drive) {
    $sizes = @(fsutil fsinfo sectorinfo $Drive |
        Select-String 'PhysicalBytesPerSectorFor(?:Atomicity|Performance)\s*:\s*(\d+)' |
        ForEach-Object { [int]$_.Matches[0].Groups[1].Value })
    if (-not $sizes) { throw "couldn't read the sector size of $Drive" }
    ($sizes | Measure-Object -Maximum).Maximum
}

function Write-SetupSummary {
    Get-ChildItem "$env:ProgramFiles\Microsoft SQL Server\*\Setup Bootstrap\Log\Summary.txt" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1 |
        ForEach-Object { Get-Content $_.FullName | Out-Host }
}

# ---

# An annotation on GitHub, so that failed attempts can be counted over months.
function Write-Problem([string]$Message) {
    if ($env:GITHUB_ACTIONS) { Write-Host "::warning title=install-sqlserver::$Message" } else { Write-Warning $Message }
}

# Runs $Do, which returns an exit code, until it returns 0; five times at most. The waits grow
# because Microsoft's server fails in bursts: three attempts 15 s apart all got a 500 on
# 2026-12-28, and a minute later every request worked.
function Invoke-Attempts([string]$What, [scriptblock]$Do) {
    $waits = 15, 30, 60, 120
    foreach ($try in 1..5) {
        $code = & $Do
        if ($code -eq 0) { return }
        Write-Problem "${What}: attempt $try of 5 failed, exit $code"
        if ($try -lt 5) { Start-Sleep -Seconds $waits[$try - 1] }
    }
    throw "${What}: five attempts failed, the last with exit $code"
}

function Get-Sha256([string]$Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }

# Moves a downloaded file to where it is kept once its hash is right, so the kept folder never
# gets another file.
function Move-Checked([string]$From, [string]$To, [string]$Sha256) {
    $name = Split-Path $To -Leaf
    if (-not (Test-Path -LiteralPath $From)) { throw "$name wasn't downloaded" }
    $actual = Get-Sha256 $From
    if ($actual -cne $Sha256) {
        throw "$name isn't the file sqlserver-builds.psd1 names: its SHA-256 is $actual, expected $Sha256"
    }
    Move-Item -LiteralPath $From -Destination $To -Force
    Write-Host "$name downloaded, and matches its SHA-256"
}

# Whether a file is already kept, with the right hash. A wrong one is only a bad copy, so it is
# downloaded again rather than failing the install.
function Test-Kept([string]$Path, [string]$Sha256) {
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    $name = Split-Path $Path -Leaf
    if ((Get-Sha256 $Path) -ceq $Sha256) {
        Write-Host "$name was already here, and matches its SHA-256"
        return $true
    }
    Write-Problem "the kept $name has another SHA-256: downloading it"
    $false
}

function Get-File([string]$Url, [string]$Path, [string]$Sha256, [string]$Work) {
    if (Test-Kept $Path $Sha256) { return }
    $name = Split-Path $Path -Leaf
    $part = Join-Path $Work "$name.part"
    Invoke-Attempts "downloading $name" { Save-Url $Url $part }
    Move-Checked $part $Path $Sha256
}

# Leaves only $Names in a kept folder, hidden files included: the unpacker runs from one of
# them, and setup takes any update it finds in the other. A cache may have carried more (R99),
# or an earlier table's files. Ordinal, so that a name that only looks the same goes, but in
# any case, as Windows opens it: a file just checked under another case must stay (R107).
function Remove-Others([string]$Folder, [string[]]$Names) {
    Get-ChildItem -LiteralPath $Folder -Force |
        Where-Object { $file = $_; -not @($Names | Where-Object { [string]::Equals($_, $file.Name, 'OrdinalIgnoreCase') }) } |
        Remove-Item -Recurse -Force
}

function Assert-Microsoft([string]$Path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    $signer = if ($signature.SignerCertificate) { $signature.SignerCertificate.Subject } else { 'nobody' }
    if ("$($signature.Status)" -ne 'Valid' -or $signer -notmatch '(^|, )O=Microsoft Corporation(,|$)') {
        throw "$(Split-Path $Path -Leaf) isn't validly signed by Microsoft: $($signature.Status), signed by $signer"
    }
}

# The version's media into $Folder: the path of the program that unpacks it.
function Get-Media($Build, [string]$Folder, [string]$Work) {
    if ($Build.ContainsKey('Downloader')) {
        $missing = @($Build.Media.Keys | Where-Object { -not (Test-Kept (Join-Path $Folder $_) $Build.Media[$_]) })
        if ($missing) {
            $downloader = Join-Path $Work 'downloader.exe'
            Get-File $Build.Downloader.Url $downloader $Build.Downloader.Sha256 $Work
            Assert-Microsoft $downloader
            $fetched = Join-Path $Work 'fetched'
            New-Item -ItemType Directory -Force $fetched | Out-Null
            Invoke-Attempts "Microsoft's downloader" {
                Invoke-Program $downloader @('/Action=Download', "/MediaPath=`"$fetched`"", '/MediaType=CAB', '/Quiet', '/Language=en-US')
            }
            foreach ($name in $missing) { Move-Checked (Join-Path $fetched $name) (Join-Path $Folder $name) $Build.Media[$name] }
        }
    }
    else {
        foreach ($name in $Build.Media.Keys) {
            Get-File "$($Build.MediaFolder)/$name" (Join-Path $Folder $name) $Build.Media[$name] $Work
        }
    }
    Remove-Others $Folder @($Build.Media.Keys)
    $name = @($Build.Media.Keys -like '*.exe')[0]
    $program = Join-Path $Folder $name
    Assert-Microsoft $program
    $program
}

function Install-SqlServer {
    param(
        [Parameter(Mandatory)][hashtable]$Builds,
        [Parameter(Mandatory)][string]$Version,
        [Parameter(Mandatory)][ValidateSet('first', 'current')][string]$Level,
        [string]$Instance,
        [Parameter(Mandatory)][string]$WorkFolder,
        [string]$MediaFolder,
        [switch]$MixedMode,
        [switch]$DownloadOnly
    )
    if (-not $Builds.ContainsKey($Version)) {
        throw "no SQL Server $Version in sqlserver-builds.psd1, which has $(($Builds.Keys | Sort-Object) -join ', ')"
    }
    if ($DownloadOnly) {
        if (-not $MediaFolder) { throw '-DownloadOnly needs -MediaFolder, where the files are kept' }
        if ($Instance -or $MixedMode) { throw '-DownloadOnly installs nothing: leave -Instance and -MixedMode out' }
    }
    # SQL Server's own limit is 16 characters. The default instance has other service and
    # registry names, which nothing here has been run with.
    elseif ($Instance -notmatch '\A[A-Za-z][A-Za-z0-9_]{0,15}\z' -or $Instance -in 'MSSQLSERVER', 'DEFAULT') {
        throw "'$Instance' isn't a name for a named instance: a letter, then up to 15 letters, digits or underscores"
    }
    elseif (Get-InstanceKey $Instance) { throw "this machine already has an instance named $Instance" }

    $build = $Builds[$Version]
    $expected = if ($Level -eq 'current') { $build.Update.Build } else { $build.Build }
    $work = Join-Path $WorkFolder "install-sqlserver-$PID"
    # Resolved, since setup is given these paths and has a working folder of its own.
    $kept = if ($MediaFolder) { Join-Path $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($MediaFolder) $Version } else { Join-Path $work 'kept' }
    $media = Join-Path $kept 'media'
    $updates = Join-Path $kept 'update'
    $unpacked = Join-Path $work 'setup'
    New-Item -ItemType Directory -Force $media, $updates, $unpacked | Out-Null
    try {
        $program = Get-Media $build $media $work
        if ($Level -eq 'current') {
            $update = Join-Path $updates ((Split-Path $build.Update.Url -Leaf) -replace '_[0-9a-f]{40}(?=\.exe$)', '')
            Get-File $build.Update.Url $update $build.Update.Sha256 $work
            Assert-Microsoft $update
            Remove-Others $updates (Split-Path $update -Leaf)
        }
        if ($DownloadOnly) { return }

        $code = Invoke-Program $program @('/qs', "/x:`"$unpacked`"")
        $setup = Join-Path $unpacked 'setup.exe'
        if ($code -ne 0 -or -not (Test-Path -LiteralPath $setup)) { throw "unpacking the media failed, exit $code" }
        Assert-Microsoft $setup

        $account = [Security.Principal.WindowsIdentity]::GetCurrent().Name
        $arguments = @(
            '/q', '/ACTION=Install', '/FEATURES=SQLEngine', "/INSTANCENAME=$Instance",
            "/SQLSYSADMINACCOUNTS=`"$account`"", '/TCPENABLED=1', '/NPENABLED=0',
            '/SQLSVCSTARTUPTYPE=Automatic', '/SQLCOLLATION=SQL_Latin1_General_CP1_CI_AS',
            '/IACCEPTSQLSERVERLICENSETERMS'
        )
        # Off for a first release, or setup would look for updates by itself.
        $arguments += if ($Level -eq 'current') { '/UPDATEENABLED=1', "/UPDATESOURCE=`"$updates`"" } else { '/UPDATEENABLED=0' }
        $sector = Get-SectorSize 'C:'
        if ($sector -gt 4096) {
            if ((Get-SectorSize 'D:') -gt 4096) { throw 'SQL Server needs a drive with physical sectors of 4 KB or less; C: and D: have larger ones' }
            Write-Host "C: has $sector-byte sectors: installing on D:"
            # Both move: the first holds the resource database, the second the other system ones.
            $arguments += '/INSTANCEDIR=D:\MSSQL', '/INSTALLSQLDATADIR=D:\MSSQL'
        }
        Write-Host "installing SQL Server $Version, build $expected, as $Instance"
        $code = Invoke-Program $setup $arguments
        if ($code -ne 0) {
            Write-SetupSummary
            throw $(if ($code -eq 3010) { 'setup asked for a restart (exit 3010)' } else { "setup failed, exit $code" })
        }
    }
    finally {
        # Not worth failing an install over, nor hiding why one failed.
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }

    $key = Get-InstanceKey $Instance
    if (-not $key) { throw "setup succeeded, but there is no instance named $Instance" }
    $found = Get-InstalledBuild $key
    if ($found -cne $expected) { throw "setup installed build $found, not $expected" }

    # The instance reads its login mode when it starts.
    $service = "MSSQL`$$Instance"
    if ($MixedMode) {
        Set-MixedLogins $key
        Restart-Service $service -Force
    }
    else { Start-Service $service }
    # Setup may leave SQL Browser disabled.
    Set-Service SQLBrowser -StartupType Automatic
    Start-Service SQLBrowser
    [pscustomobject]@{ Server = "$env:COMPUTERNAME\$Instance"; Instance = $Instance; Build = $found }
}

if ($MyInvocation.InvocationName -eq '.') { return }

$builds = Import-PowerShellDataFile (Join-Path $PSScriptRoot 'sqlserver-builds.psd1')
Install-SqlServer -Builds $builds -Version $Version -Level $Level -Instance $Instance -WorkFolder $WorkFolder -MediaFolder $MediaFolder -MixedMode:$MixedMode -DownloadOnly:$DownloadOnly
