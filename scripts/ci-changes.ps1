<#
.SYNOPSIS
    Whether CI's check has to run for a change (decision 104): `true` unless every changed file
    is one nothing in the build, the tests or the scripts reads.

.DESCRIPTION
    .github/workflows/ci.yml runs it first, on Linux, and skips the Windows `check` job when it
    answers `false`; GitHub counts a job skipped by its condition as passed, so branch
    protection's required `check` still reports. Everything else runs the check: a file not
    on the list below, a rename (both sides are listed), a base or head that isn't a commit id
    (a new branch's push), and any failure of git. A file leaves the list the moment anything
    reads it; scripts/ci-changes.tests.ps1, run by scripts/check.ps1, fails if a listed file is
    read in the usual ways. docs/schema-commands.md is not on it: two tests compare its SQL
    with the code.

    Writes `code=true` or `code=false` to $GITHUB_OUTPUT when set. Dot-sourced, it defines its
    functions and runs nothing.

.PARAMETER Base
    The commit to compare from: the pull request's base, or the push's `before`.

.PARAMETER Head
    The commit to compare to: the pull request's head, or the push's commit.
#>
[CmdletBinding()]
param(
    [string]$Base = $env:CI_BASE,
    [string]$Head = $env:CI_HEAD
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Read by nothing that check.ps1 runs: a change to these alone can't change its result.
$script:Unread = @(
    'AGENTS.md', 'CLAUDE.md', 'README.md', 'CONTRIBUTING.md', 'SECURITY.md',
    '.github/copilot-instructions.md',
    'docs/PLAN.md', 'docs/VISION.md', 'docs/agent-features.md'
)
$script:UnreadDirs = @('docs/history/', 'docs/notes/')

# Paths as git prints them, with forward slashes; compared exactly, as git's are.
function Test-NeedsCheck([string[]]$Files) {
    # Nothing listed isn't a change to trust.
    if (-not $Files) { return $true }
    foreach ($file in $Files) {
        if ($script:Unread -ccontains $file) { continue }
        if (@($script:UnreadDirs | Where-Object { $file.StartsWith($_, [StringComparison]::Ordinal) }).Count) { continue }
        return $true
    }
    $false
}

function Get-NeedsCheck([string]$Base, [string]$Head) {
    $commit = '\A[0-9a-f]{40}\z'
    # A new branch's push has an all-zero `before`.
    if ($Base -cnotmatch $commit -or $Head -cnotmatch $commit -or $Base -ceq ('0' * 40)) {
        Write-Host "no base to compare with ('$Base'...'$Head'): the check runs"
        return $true
    }
    # --no-renames lists both sides of a rename, so a file moved out of src/ still counts.
    $files = @(git diff --name-only --no-renames "$Base...$Head" 2>$null)
    if ($LASTEXITCODE) {
        Write-Host "git diff failed (exit $LASTEXITCODE): the check runs"
        return $true
    }
    $needs = Test-NeedsCheck $files
    Write-Host "$($files.Count) changed file(s): $($files -join ', ')"
    Write-Host $(if ($needs) { 'something the check reads changed: the check runs' } else { 'only files nothing reads changed: the check is skipped' })
    $needs
}

if ($MyInvocation.InvocationName -eq '.') { return }

$needs = Get-NeedsCheck $Base $Head
if ($env:GITHUB_OUTPUT) {
    "code=$(if ($needs) { 'true' } else { 'false' })" | Out-File -Append -Encoding utf8 $env:GITHUB_OUTPUT
}
exit 0
