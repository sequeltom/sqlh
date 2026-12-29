# In the VM, as SYSTEM, in Windows PowerShell 5.1: readies the image's SQL Server (a default
# instance) for the live tests. SYSTEM becomes sysadmin, SQL logins are let in (the tests make
# some of their own; sa stays disabled) and TCP is on. ASCII only: 5.1 reads it as ANSI.
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The image finishes SQL Server's setup on the first start.
$until = (Get-Date).AddMinutes(10)
while (-not ($service = Get-Service MSSQLSERVER -ErrorAction SilentlyContinue) -or $service.Status -ne 'Running') {
    if ((Get-Date) -gt $until) { throw 'SQL Server was not running after 10 minutes' }
    Start-Sleep -Seconds 10
}

$root = 'HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server'
$key = "$root\$((Get-ItemProperty "$root\Instance Names\SQL").MSSQLSERVER)\MSSQLServer"
Set-ItemProperty $key -Name LoginMode -Value 2 -Type DWord
Set-ItemProperty "$key\SuperSocketNetLib\Tcp" -Name Enabled -Value 1 -Type DWord

function Invoke-Sql([string]$Sql) {
    $connection = New-Object Data.SqlClient.SqlConnection 'Server=.;Integrated Security=SSPI;Application Name=lab;Connect Timeout=60'
    try {
        $connection.Open()
        $command = $connection.CreateCommand()
        $command.CommandText = $Sql
        $command.ExecuteScalar()
    }
    finally { $connection.Dispose() }
}

# Single-user mode lets a local administrator, which SYSTEM is, in as sysadmin; /mlab keeps the
# one connection for this script.
Stop-Service MSSQLSERVER -Force
net.exe start MSSQLSERVER /mlab | Out-Null
if ($LASTEXITCODE) { throw "starting SQL Server in single-user mode failed, exit $LASTEXITCODE" }
Invoke-Sql "IF SUSER_ID(N'NT AUTHORITY\SYSTEM') IS NULL CREATE LOGIN [NT AUTHORITY\SYSTEM] FROM WINDOWS;
ALTER SERVER ROLE sysadmin ADD MEMBER [NT AUTHORITY\SYSTEM];"
[Data.SqlClient.SqlConnection]::ClearAllPools()
Stop-Service MSSQLSERVER -Force
Start-Service MSSQLSERVER

if ((Invoke-Sql "SELECT IS_SRVROLEMEMBER('sysadmin')") -ne 1) { throw 'SYSTEM is not sysadmin' }
"$((Get-CimInstance Win32_OperatingSystem).Caption), SQL Server $(Invoke-Sql "SELECT CONVERT(nvarchar(40), SERVERPROPERTY('ProductVersion'))")"
