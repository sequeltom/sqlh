# ci-changes.ps1's decisions (decision 104), with git replaced, and a guard that nothing in the
# repository reads a file it lets CI skip. scripts/check.ps1 runs it in pwsh, as the workflow
# does. Exits 1 with what differed.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'ci-changes.ps1')

$wrong = [Collections.Generic.List[string]]::new()
function Expect([string]$name, $actual, $expected) {
    if ("$actual" -cne "$expected") { $wrong.Add("${name}: got '$actual', expected '$expected'") }
}

# What a change runs: `git diff --name-status` lines, an edit (`M`) unless a case says.
function M([string[]]$paths) { $paths | ForEach-Object { "M`t$_" } }
$cases = @(
    @{ Case = 'the plan alone'; Changes = @(M 'docs/PLAN.md'); Needs = $false }
    @{ Case = 'every listed file and a note'; Changes = @(M 'AGENTS.md', 'CLAUDE.md', 'README.md', 'CONTRIBUTING.md', 'SECURITY.md', '.github/copilot-instructions.md', 'docs/PLAN.md', 'docs/VISION.md', 'docs/agent-features.md', 'docs/history/plan-history.md', 'docs/notes/driver-0.5.0.md'); Needs = $false }
    @{ Case = 'a doc and code'; Changes = @(M 'docs/PLAN.md', 'src/schema.rs'); Needs = $true }
    @{ Case = 'schema-commands.md, which tests read'; Changes = @(M 'docs/schema-commands.md'); Needs = $true }
    @{ Case = 'DESIGN.md'; Changes = @(M 'docs/DESIGN.md'); Needs = $true }
    @{ Case = 'the workflow itself'; Changes = @(M '.github/workflows/ci.yml'); Needs = $true }
    @{ Case = 'this script'; Changes = @(M 'scripts/ci-changes.ps1'); Needs = $true }
    @{ Case = 'a listed name in another folder'; Changes = @(M 'src/README.md'); Needs = $true }
    @{ Case = 'another case'; Changes = @(M 'docs/plan.md'); Needs = $true }
    @{ Case = 'a name that only starts like a listed folder'; Changes = @(M 'docs/notes-old.md'); Needs = $true }
    @{ Case = 'a backslash path'; Changes = @(M 'docs\PLAN.md'); Needs = $true }
    @{ Case = 'nothing'; Changes = @(); Needs = $true }
    # R79: a skip skips the Windows checkout too, so a new or vanished path runs the check.
    @{ Case = 'a note added'; Changes = @("A`tdocs/notes/new.md"); Needs = $true }
    @{ Case = 'a note with a name Windows reserves'; Changes = @("A`tdocs/notes/aux.md"); Needs = $true }
    @{ Case = 'a listed file deleted'; Changes = @("D`tdocs/VISION.md"); Needs = $true }
    @{ Case = 'a listed file turned into a link'; Changes = @("T`tREADME.md"); Needs = $true }
    @{ Case = 'a rename within the notes, as --no-renames lists it'; Changes = @("D`tdocs/notes/a.md", "A`tdocs/notes/b.md"); Needs = $true }
    @{ Case = 'an edit and an addition'; Changes = @((M 'docs/PLAN.md') + "A`tdocs/history/x.md"); Needs = $true }
    @{ Case = 'a status git may add'; Changes = @("X`tdocs/PLAN.md"); Needs = $true }
    @{ Case = 'a line with no path'; Changes = @('M'); Needs = $true }
    @{ Case = 'a line with no tab'; Changes = @('M docs/PLAN.md'); Needs = $true }
)
foreach ($c in $cases) { Expect "Test-NeedsCheck, $($c.Case)" (Test-NeedsCheck $c.Changes) $c.Needs }

# The whole decision, with git replaced. It records its arguments, and answers with the
# files and exit code a case sets.
$script:gitArgs = $null
$script:gitFiles = @()
$script:gitExit = 0
$a = 'a' * 40
$b = 'b' * 40
function Decide([string]$base, [string]$head, [string[]]$files = @(), [int]$exit = 0) {
    $script:gitArgs = $null
    $script:gitFiles = $files
    $script:gitExit = $exit
    & {
        function git {
            $script:gitArgs = $args -join ' '
            $global:LASTEXITCODE = $script:gitExit
            $script:gitFiles
        }
        Get-NeedsCheck $base $head 6>$null
    }
}
Expect 'docs only' (Decide $a $b @(M 'docs/PLAN.md')) $false
Expect 'git asked for statuses and both sides of renames, between the two commits (R78)' $script:gitArgs "diff --name-status --no-renames $a $b"
Expect 'code' (Decide $a $b @(M 'docs/PLAN.md', 'src/main.rs')) $true
Expect 'a doc added' (Decide $a $b @("A`tdocs/notes/new.md")) $true
Expect 'git failed' (Decide $a $b @(M 'docs/PLAN.md') 128) $true
Expect 'nothing changed' (Decide $a $b @()) $true
Expect "a new branch's push" (Decide ('0' * 40) $b @(M 'docs/PLAN.md')) $true
Expect 'git not asked for a new branch' "$script:gitArgs" ''
Expect 'no base' (Decide '' $b @(M 'docs/PLAN.md')) $true
Expect 'a base that is not a commit id' (Decide 'main; rm -rf /' $b @(M 'docs/PLAN.md')) $true
Expect 'git not asked for it' "$script:gitArgs" ''
Expect 'an uppercase commit id' (Decide $a ('B' * 40) @(M 'docs/PLAN.md')) $true

# Runs $Body in a new folder at $Path and removes it after: only a folder this call made, so a
# stale one of the same name stays (R81), and the location goes back only if it was entered.
function Invoke-InNewFolder([string]$Path, [scriptblock]$Body) {
    New-Item -ItemType Directory -Path $Path | Out-Null
    try {
        # Literal: a temporary root like build[1] is otherwise a wildcard, which can enter or
        # remove a sibling such as build1 (R90).
        Push-Location -LiteralPath $Path
        try { & $Body } finally { Pop-Location }
    }
    finally {
        Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# A temporary root with brackets, beside a sibling its wildcard would match: the call works in
# its own folder, removes it, and leaves the sibling alone (R90).
$tag = [guid]::NewGuid().ToString('N')
$bracketed = Join-Path ([IO.Path]::GetTempPath()) "sqlh-ci-changes-$tag-[1]"
$sibling = Join-Path ([IO.Path]::GetTempPath()) "sqlh-ci-changes-$tag-1"
New-Item -ItemType Directory -Path $bracketed, (Join-Path $sibling 'scratch') | Out-Null
try {
    Set-Content -LiteralPath (Join-Path $sibling 'scratch\keep.txt') 'keep'
    $inside = $null
    Invoke-InNewFolder (Join-Path $bracketed 'scratch') { $script:inside = (Get-Location).Path }
    Expect 'a bracketed root: the body runs in its own folder' $inside (Join-Path $bracketed 'scratch')
    Expect 'a bracketed root: its folder is removed' (Test-Path -LiteralPath (Join-Path $bracketed 'scratch')) $false
    Expect 'a bracketed root: the sibling is kept' (Test-Path -LiteralPath (Join-Path $sibling 'scratch\keep.txt')) $true
}
finally {
    Remove-Item -LiteralPath $bracketed, $sibling -Recurse -Force -ErrorAction SilentlyContinue
}

# A folder already there: the call fails, and the folder, its file and the location are kept.
$stale = Join-Path ([IO.Path]::GetTempPath()) "sqlh-ci-changes-stale-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $stale | Out-Null
try {
    Set-Content -LiteralPath (Join-Path $stale 'keep.txt') 'keep'
    $here = (Get-Location).Path
    $ran = $false
    $failed = $false
    try { Invoke-InNewFolder $stale { $script:ran = $true } } catch { $failed = $true }
    Expect 'a folder already there: the call fails' $failed $true
    Expect 'a folder already there: the body never runs' $ran $false
    Expect 'a folder already there: it is kept' (Test-Path -LiteralPath (Join-Path $stale 'keep.txt')) $true
    Expect 'a folder already there: the location is kept' (Get-Location).Path $here
}
finally {
    Remove-Item -LiteralPath $stale -Recurse -Force -ErrorAction SilentlyContinue
}

# Real git, in a repository of its own: two tips that diverged from one base, one with a code
# change and one with an edit to the plan. A push from the code tip to the docs tip (not a
# fast-forward) loses the code: from the merge base it would list only the plan and skip
# (R78). Also what git's own statuses do to the decision (R79), and a pull request as CI
# compares it, its base with the merge commit GitHub tests (R82).
$repo = Join-Path ([IO.Path]::GetTempPath()) "sqlh-ci-changes-$PID-$([guid]::NewGuid().ToString('N'))"
Invoke-InNewFolder $repo {
    function Commit([string]$message) {
        git add -A
        git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -q -m $message
        (git rev-parse HEAD).Trim()
    }
    function Merge([string]$into, [string]$from) {
        git checkout -q $into
        git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false merge -q --no-ff --no-edit $from | Out-Null
        (git rev-parse HEAD).Trim()
    }
    git init -q
    New-Item -ItemType Directory docs, src | Out-Null
    Set-Content docs/PLAN.md 'plan'
    Set-Content src/a.rs 'fn a() {}'
    $base = Commit 'base'
    Set-Content src/a.rs 'fn a() { 1; }'
    $codeTip = Commit 'code'
    git checkout -q $base
    Set-Content docs/PLAN.md 'plan, edited'
    $docsTip = Commit 'docs'
    New-Item -ItemType Directory docs/notes | Out-Null
    Set-Content docs/notes/new.md 'note'
    $noteTip = Commit 'a new note'
    Expect 'git: an edit to the plan' (Get-NeedsCheck $base $docsTip 6>$null) $false
    Expect 'git: a push that rewinds code away' (Get-NeedsCheck $codeTip $docsTip 6>$null) $true
    Expect 'git: a new note' (Get-NeedsCheck $docsTip $noteTip 6>$null) $true

    # A pull request of the plan's edit, opened before `main` (the code tip) moved on: its
    # head lacks main's code, so head against base lists the code and runs; the merge GitHub
    # tests differs from main only in the plan, and skips.
    $merged = Merge $codeTip $docsTip
    Expect 'git: a pull request behind its base, against its head' (Get-NeedsCheck $codeTip $docsTip 6>$null) $true
    Expect 'git: a pull request behind its base, against its merge' (Get-NeedsCheck $codeTip $merged 6>$null) $false
    # The same code change on both sides and the plan on the pull request's: from the merge
    # base the code is listed; the merge differs from main only in the plan.
    git checkout -q $base
    Set-Content src/a.rs 'fn a() { 1; }'
    Commit 'the same code' | Out-Null
    Set-Content docs/PLAN.md 'plan, edited again'
    $sameTip = Commit 'the plan'
    $sameMerged = Merge $codeTip $sameTip
    Expect 'git: the same code on both sides, against the merge' (Get-NeedsCheck $codeTip $sameMerged 6>$null) $false
    # A pull request with code of its own still runs against its merge.
    git checkout -q $docsTip
    Set-Content src/b.rs 'fn b() {}'
    $codePr = Commit 'code in the pull request'
    $codeMerged = Merge $codeTip $codePr
    Expect 'git: a pull request with code, against its merge' (Get-NeedsCheck $codeTip $codeMerged 6>$null) $true
}

# The guard: nothing check.ps1 runs reads a listed file or folder, in the usual ways. A quoted
# file name in code, tests, the build or the scripts; a folder joined or included in Rust; a
# folder opened by a script. Comments that only cite a note don't count.
$root = Split-Path $PSScriptRoot -Parent
$sources = @(
    Get-ChildItem -Recurse -File (Join-Path $root 'src'), (Join-Path $root 'tests') -Include *.rs
    Get-Item (Join-Path $root 'build.rs'), (Join-Path $root 'Cargo.toml')
    Get-ChildItem -File (Join-Path $root 'scripts') -Filter *.ps1 | Where-Object Name -notlike 'ci-changes*'
    Get-ChildItem -File (Join-Path $root '.github/workflows') -Filter *.yml
)
$patterns = @($script:Unread | ForEach-Object {
        "[`"'/\\]$([regex]::Escape((Split-Path $_ -Leaf)))[`"']"
    }) + @(
    'join\("(history|notes)"\)'
    'include_(str|bytes)!\("[^"]*docs/(history|notes)/'
    '(Join-Path|Get-Content|ReadAll\w*)[^\r\n]*docs[/\\](history|notes)'
)
foreach ($file in $sources) {
    $text = [IO.File]::ReadAllText($file.FullName)
    foreach ($pattern in $patterns) {
        foreach ($m in [regex]::Matches($text, $pattern)) {
            $wrong.Add("$($file.FullName.Substring($root.Length + 1)) reads a file CI may skip: '$($m.Value)' ($pattern)")
        }
    }
}
# The guard itself must see the ways the repository does read docs today.
$seen = [IO.File]::ReadAllText((Join-Path $root 'src/schema.rs'))
if ($seen -notmatch 'include_str!\("\.\./docs/schema-commands\.md"\)') {
    $wrong.Add("the guard's sample, schema.rs's include_str! of schema-commands.md, is gone: recheck the patterns")
}

if ($wrong.Count) {
    Write-Host ($wrong -join "`n") -ForegroundColor Red
    exit 1
}
Write-Host 'ci-changes.ps1: changes decided as expected, and nothing reads a file CI may skip'
exit 0
