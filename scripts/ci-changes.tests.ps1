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

# What a change runs.
$cases = @(
    @{ Case = 'the plan alone'; Files = @('docs/PLAN.md'); Needs = $false }
    @{ Case = 'every listed file and a note'; Files = @('AGENTS.md', 'CLAUDE.md', 'README.md', 'CONTRIBUTING.md', 'SECURITY.md', '.github/copilot-instructions.md', 'docs/PLAN.md', 'docs/VISION.md', 'docs/agent-features.md', 'docs/history/plan-history.md', 'docs/notes/driver-0.5.0.md'); Needs = $false }
    @{ Case = 'a doc and code'; Files = @('docs/PLAN.md', 'src/schema.rs'); Needs = $true }
    @{ Case = 'schema-commands.md, which tests read'; Files = @('docs/schema-commands.md'); Needs = $true }
    @{ Case = 'DESIGN.md'; Files = @('docs/DESIGN.md'); Needs = $true }
    @{ Case = 'the workflow itself'; Files = @('.github/workflows/ci.yml'); Needs = $true }
    @{ Case = 'this script'; Files = @('scripts/ci-changes.ps1'); Needs = $true }
    @{ Case = 'a listed name in another folder'; Files = @('src/README.md'); Needs = $true }
    @{ Case = 'another case'; Files = @('docs/plan.md'); Needs = $true }
    @{ Case = 'a name that only starts like a listed folder'; Files = @('docs/notes-old.md'); Needs = $true }
    @{ Case = 'a backslash path'; Files = @('docs\PLAN.md'); Needs = $true }
    @{ Case = 'nothing'; Files = @(); Needs = $true }
)
foreach ($c in $cases) { Expect "Test-NeedsCheck, $($c.Case)" (Test-NeedsCheck $c.Files) $c.Needs }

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
Expect 'docs only' (Decide $a $b @('docs/PLAN.md')) $false
Expect 'git asked for both sides of renames, from the merge base' $script:gitArgs "diff --name-only --no-renames $a...$b"
Expect 'code' (Decide $a $b @('docs/PLAN.md', 'src/main.rs')) $true
Expect 'git failed' (Decide $a $b @('docs/PLAN.md') 128) $true
Expect 'nothing changed' (Decide $a $b @()) $true
Expect "a new branch's push" (Decide ('0' * 40) $b @('docs/PLAN.md')) $true
Expect 'git not asked for a new branch' "$script:gitArgs" ''
Expect 'no base' (Decide '' $b @('docs/PLAN.md')) $true
Expect 'a base that is not a commit id' (Decide 'main; rm -rf /' $b @('docs/PLAN.md')) $true
Expect 'git not asked for it' "$script:gitArgs" ''
Expect 'an uppercase commit id' (Decide $a ('B' * 40) @('docs/PLAN.md')) $true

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
