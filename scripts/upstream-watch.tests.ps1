# upstream-watch.ps1's decisions against fixed inputs, and the whole watch with crates.io and
# gh replaced: no network, no real gh, nothing filed.
# scripts/check.ps1 runs it in pwsh, as the workflow does. Exits 1 with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'upstream-watch.ps1')

$wrong = [Collections.Generic.List[string]]::new()
function Expect([string]$name, $actual, $expected) {
    if (($actual -join '|') -cne ($expected -join '|')) {
        $wrong.Add("${name}: got '$($actual -join '|')', expected '$($expected -join '|')'")
    }
}
function Expect-Throw([string]$name, [scriptblock]$block) {
    try { & $block; $wrong.Add("${name}: no error") } catch { }
}
function Index([string[]]$entries) {
    ($entries | ForEach-Object {
            $vers, $yanked = $_ -split ':'
            "{`"name`":`"mssql-tds`",`"vers`":`"$vers`",`"deps`":[],`"yanked`":$yanked}"
        }) -join "`n"
}
function Titles([string]$pinned, [string[]]$entries) {
    @(Get-Findings $pinned @(Read-IndexVersions (Index $entries)) | ForEach-Object Title)
}

Expect 'pin' (Get-PinnedVersion "[dependencies]`r`nmssql-tds = `"=0.4.0`"`r`ntokio = `"1`"") '0.4.0'
Expect 'pin with a comment' (Get-PinnedVersion "mssql-tds = `"=0.4.0`" # exact") '0.4.0'
Expect-Throw 'a caret requirement' { Get-PinnedVersion 'mssql-tds = "0.4.0"' }
Expect-Throw 'no pin' { Get-PinnedVersion 'tokio = "1"' }
Expect-Throw 'two pins' { Get-PinnedVersion "mssql-tds = `"=0.4.0`"`nmssql-tds = `"=0.5.0`"" }

Expect 'current' (Titles '0.5.0' @('0.4.0:false', '0.5.0:false')) @()
Expect 'newer' (Titles '0.4.0' @('0.3.0:false', '0.4.0:false', '0.5.0:false')) @('mssql-tds 0.5.0 published')
Expect 'only the newest' (Titles '0.4.0' @('0.4.0:false', '0.5.0:false', '0.10.0:false', '0.6.0:false')) @('mssql-tds 0.10.0 published')
Expect 'a yanked newer' (Titles '0.4.0' @('0.4.0:false', '0.5.0:true')) @()
Expect 'a prerelease' (Titles '0.4.0' @('0.4.0:false', '0.5.0-beta.1:false')) @()
Expect 'an older one only' (Titles '0.4.0' @('0.3.0:false', '0.4.0:false')) @()
Expect 'the pin yanked' (Titles '0.4.0' @('0.4.0:true', '0.4.1:false')) @(
    'mssql-tds 0.4.0, the pinned driver, was yanked', 'mssql-tds 0.4.1 published')
Expect-Throw 'the pin missing' { Titles '0.4.0' @('0.5.0:false') }
# R75: a version with a final newline, or a digit outside ASCII, is not a release.
Expect 'a final newline' (Titles '0.4.0' @('0.4.0:false', '0.5.0\n:false')) @()
Expect 'a final carriage return' (Titles '0.4.0' @('0.4.0:false', '0.5.0\r:false')) @()
Expect 'a non-ASCII digit' (Titles '0.4.0' @('0.4.0:false', "0.$([char]0x0665).0:false")) @()
Expect 'a space' (Titles '0.4.0' @('0.4.0:false', '0.5.0 :false')) @()
Expect-Throw 'a pin with a non-ASCII digit' { Get-PinnedVersion "mssql-tds = `"=0.$([char]0x0664).0`"" }
Expect-Throw 'a malformed line' { Read-IndexVersions '{"vers":' }

$old = 'a04e22742' + ('0' * 31)
$new = '6a4b88d25' + ('1' * 31)
$lines = @(
    "$new`tBump released TDS crates to 0.5.0 (#878)",
    ('2b2718ae6' + ('2' * 31) + "`tRead resident Data Classification strings in one run (#851)"),
    (('3' * 40) + "`tBump released TDS crates to 0.4.01 (#1)"),
    "$old`tBump released TDS crates to 0.4.0 (#784)",
    "not-a-sha`tBump released TDS crates to 0.3.0 (#700)",
    (('A' * 40) + "`tBump released TDS crates to 0.3.0 (#701)")
)
Expect 'bump commit' (Find-BumpCommit $lines '0.5.0') $new
Expect 'no prefix match' (Find-BumpCommit $lines '0.4.0') $old
Expect 'no bad sha' (Find-BumpCommit $lines '0.3.0') @()
Expect 'compare link' ((Get-CommitsLink $lines '0.4.0' '0.5.0') -split ' ', 2)[0] "https://github.com/microsoft/mssql-rs/compare/$old...$new"
Expect 'history link' ((Get-CommitsLink $lines '0.3.0' '0.5.0') -split ' ', 2)[0] 'https://github.com/microsoft/mssql-rs/commits/main/mssql-tds'

$published = [pscustomobject]@{ Kind = 'published'; Version = '0.5.0'; Title = 'x' }
$body = New-IssueBody $published '0.4.0' 'LINK'
foreach ($part in 'https://diff.rs/mssql-tds/0.4.0/0.5.0', 'Upstream commits: LINK',
    'docs/notes/driver-0.5.0.md', 'branch `driver-0.5.0`', 'sqlh pins 0.4.0 (`Cargo.toml`, `=0.4.0`)') {
    if (-not $body.Contains($part)) { $wrong.Add("published body lacks: $part") }
}
$yanked = New-IssueBody ([pscustomobject]@{ Kind = 'yanked'; Version = '0.4.0'; Title = 'x' }) '0.4.0' ''
if (-not $yanked.Contains('yanked mssql-tds 0.4.0')) { $wrong.Add('yanked body lacks its version') }

# R74: the whole watch, with crates.io and gh replaced. GitHub lists issues newest first; the
# matching issue, closed long ago, is the 1,001st. A capped list would miss it and file it
# again. gh here honors a --limit as the real one does.
$root = Join-Path ([IO.Path]::GetTempPath()) "sqlh-watch-mock-$PID"
New-Item -ItemType Directory -Force $root | Out-Null
Set-Content (Join-Path $root 'Cargo.toml') "[dependencies]`nmssql-tds = `"=0.4.0`"`n"
$script:indexText = Index @('0.4.0:false', '0.5.0:false')
$script:calls = [Collections.Generic.List[object]]::new()
function Watch([string[]]$titles) {
    $script:titles = $titles
    $script:calls.Clear()
    & {
        function Invoke-WebRequest { [pscustomobject]@{ Content = $script:indexText } }
        function gh {
            $script:calls.Add(@($args))
            $global:LASTEXITCODE = 0
            if ($args[0] -eq 'api' -and $args -contains '--paginate') { return $script:titles }
            if ($args[0] -eq 'issue' -and $args[1] -eq 'list') {
                $limit = [int]$args[[array]::IndexOf($args, '--limit') + 1]
                return $script:titles[0..($limit - 1)]
            }
            if ($args[0] -eq 'api' -or ($args[0] -eq 'issue' -and $args[1] -eq 'create')) { return }
            $global:LASTEXITCODE = 1
        }
        Invoke-Watch -Root $root 6>$null
    }
    @($script:calls | Where-Object { $_[0] -eq 'issue' -and $_[1] -eq 'create' })
}
try {
    $others = @(1..1000 | ForEach-Object { "Some other issue $_" })
    $creates = @(Watch ($others + 'mssql-tds 0.5.0 published'))
    Expect 'filed beyond the first 1,000' $creates.Count 0
    $creates = @(Watch $others)
    Expect 'not filed yet: one issue' $creates.Count 1
    # The title is one argument of its own and the body goes by file.
    Expect 'its arguments' ($creates[0][0..3] + $creates[0][6..7]) @('issue', 'create', '--title', 'mssql-tds 0.5.0 published', '--label', 'dependencies')
    Expect 'its body by file' $creates[0][4] '--body-file'
}
finally {
    Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
}

if ($wrong.Count) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host 'upstream-watch.ps1: pins, newest releases, yanks, bump commits and every filed title read as expected'
exit 0
