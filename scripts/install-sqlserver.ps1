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
       it runs. A failed download is tried three times; a file with another hash never again.
    2. Installs the engine alone, with TCP on, on a dynamic port, and the current account as
       sysadmin. Windows authentication only, so there is no sa password to choose or hide.
       SQL Server can't start on a drive whose physical sectors are over 4 KB, which some of
       GitHub's runners have on C:; it then goes on D:.
    3. Checks that the build it left is the one in the table.
    4. With -MixedMode, lets SQL logins in too: sa stays disabled, with a password nobody has.
    5. Starts SQL Browser, which gives clients the instance's port.

    Any failure is an error, and so is a setup that asks for a restart (exit 3010): a runner
    can't restart. Writes one object: Server, Instance and Build. Needs an elevated session.
    Dot-sourced, it defines its functions and runs nothing (install-sqlserver.tests.ps1).

.PARAMETER Version
    A version in sqlserver-builds.psd1: 2017, 2019, 2022 or 2025.

.PARAMETER Level
    first, the version's first release, or current, the update in the table.

.PARAMETER Instance
    The new instance's name. Named instances only.

.PARAMETER MixedMode
    Allow SQL logins as well as Windows ones.

.PARAMETER WorkFolder
    Where the downloads go, in a folder that is removed afterward: about 5 GB while it runs.

.EXAMPLE
    ./install-sqlserver.ps1 -Version 2022 -Level current -Instance SQL2022
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$Level,
    [string]$Instance,
    [switch]$MixedMode,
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

# Runs $Do, which returns an exit code, until it returns 0; three times at most.
function Invoke-Attempts([string]$What, [scriptblock]$Do) {
    foreach ($try in 1..3) {
        $code = & $Do
        if ($code -eq 0) { return }
        Write-Problem "${What}: attempt $try of 3 failed, exit $code"
        if ($try -lt 3) { Start-Sleep -Seconds 15 }
    }
    throw "${What}: three attempts failed, the last with exit $code"
}

function Assert-Hash([string]$Path, [string]$Sha256) {
    $name = Split-Path $Path -Leaf
    if (-not (Test-Path -LiteralPath $Path)) { throw "$name wasn't downloaded" }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -cne $Sha256) {
        throw "$name isn't the file sqlserver-builds.psd1 names: its SHA-256 is $actual, expected $Sha256"
    }
    Write-Host "$name matches its SHA-256"
}

function Get-File([string]$Url, [string]$Path, [string]$Sha256) {
    Invoke-Attempts "downloading $(Split-Path $Path -Leaf)" { Save-Url $Url $Path }
    Assert-Hash $Path $Sha256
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
        $downloader = Join-Path $Work 'downloader.exe'
        Get-File $Build.Downloader.Url $downloader $Build.Downloader.Sha256
        Assert-Microsoft $downloader
        Invoke-Attempts "Microsoft's downloader" {
            Invoke-Program $downloader @('/Action=Download', "/MediaPath=`"$Folder`"", '/MediaType=CAB', '/Quiet', '/Language=en-US')
        }
        foreach ($name in $Build.Media.Keys) { Assert-Hash (Join-Path $Folder $name) $Build.Media[$name] }
    }
    else {
        foreach ($name in $Build.Media.Keys) {
            Get-File "$($Build.MediaFolder)/$name" (Join-Path $Folder $name) $Build.Media[$name]
        }
    }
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
        [Parameter(Mandatory)][string]$Instance,
        [Parameter(Mandatory)][string]$WorkFolder,
        [switch]$MixedMode
    )
    if (-not $Builds.ContainsKey($Version)) {
        throw "no SQL Server $Version in sqlserver-builds.psd1, which has $(($Builds.Keys | Sort-Object) -join ', ')"
    }
    # SQL Server's own limit is 16 characters. The default instance has other service and
    # registry names, which nothing here has been run with.
    if ($Instance -notmatch '\A[A-Za-z][A-Za-z0-9_]{0,15}\z' -or $Instance -in 'MSSQLSERVER', 'DEFAULT') {
        throw "'$Instance' isn't a name for a named instance: a letter, then up to 15 letters, digits or underscores"
    }
    if (Get-InstanceKey $Instance) { throw "this machine already has an instance named $Instance" }

    $build = $Builds[$Version]
    $expected = if ($Level -eq 'current') { $build.Update.Build } else { $build.Build }
    $work = Join-Path $WorkFolder "install-sqlserver-$PID"
    $media = Join-Path $work 'media'
    $unpacked = Join-Path $work 'setup'
    $updates = Join-Path $work 'updates'
    New-Item -ItemType Directory -Force $media, $unpacked, $updates | Out-Null
    try {
        $program = Get-Media $build $media $work
        if ($Level -eq 'current') {
            $update = Join-Path $updates ((Split-Path $build.Update.Url -Leaf) -replace '_[0-9a-f]{40}(?=\.exe$)', '')
            Get-File $build.Update.Url $update $build.Update.Sha256
            Assert-Microsoft $update
        }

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
Install-SqlServer -Builds $builds -Version $Version -Level $Level -Instance $Instance -WorkFolder $WorkFolder -MixedMode:$MixedMode
