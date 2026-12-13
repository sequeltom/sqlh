<#
.SYNOPSIS
    Whether CI's check has to run for a change (decision 104): `true` unless every changed file
    is one nothing in the build, the tests or the scripts reads.

.DESCRIPTION
    .github/workflows/ci.yml runs it first, on Linux, and skips the Windows `check` job when it
    answers `false`; GitHub counts a job skipped by its condition as passed, so branch
    protection's required `check` still reports. Only edits to existing listed files skip
    (R79): a skipped run also skips the Windows checkout, so a file added, deleted or turned
    into another type, even a listed one, runs the check, since a new name Windows can't check
    out would otherwise pass. Everything else runs it too: a file not on the list below, a
    rename (both sides are listed, an addition and a deletion), a base or head that isn't a
    commit id (a new branch's push), and any failure of git. The two commits are compared as
    they are, not from their merge base (R78): a push that isn't a fast-forward then lists
    what the old tip had and the new one lacks. For a pull request the head is the merge
    commit GitHub tests, `github.sha`, not the branch's head (R82): what it lists is then how
    the tested tree differs from the base, neither the base's own later changes nor a change
    both sides made. If the base moved on before GitHub made the merge, the comparison is still
    of the two trees: git lists every file in which they differ, and the check is skipped only
    when that list is not empty and each file in it is an edit (M) to a file on the list below
    (R91, R96). A file leaves the list the moment anything
    reads it; scripts/ci-changes.tests.ps1, run by scripts/check.ps1, fails if a listed file is
    read in the usual ways. docs/schema-commands.md is not on it: two tests compare its SQL
    with the code.

    Writes `code=true` or `code=false` to $GITHUB_OUTPUT when set. Dot-sourced, it defines its
    functions and runs nothing.

.PARAMETER Base
    The commit to compare from: the pull request's base, or the push's `before`.

.PARAMETER Head
    The commit to compare to: the merge GitHub made of the pull request, or the push's commit;
    `github.sha` for both.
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

# `git diff --name-status` lines, `<status><TAB><path>`, paths with forward slashes, compared
# exactly, as git's are. Only `M` skips; `A`, `D`, `T` and anything git may add run the check.
function Test-NeedsCheck([string[]]$Changes) {
    # Nothing listed isn't a change to trust.
    if (-not $Changes) { return $true }
    foreach ($change in $Changes) {
        $status, $file = $change -split "`t", 2
        if ($status -cne 'M' -or -not $file) { return $true }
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
    # --no-renames lists both sides of a rename, so a file moved out of src/ still counts. Two
    # endpoints, not `Base...Head` (R78).
    $changes = @(git diff --name-status --no-renames $Base $Head 2>$null)
    if ($LASTEXITCODE) {
        Write-Host "git diff failed (exit $LASTEXITCODE): the check runs"
        return $true
    }
    $needs = Test-NeedsCheck $changes
    Write-Host "$($changes.Count) changed file(s): $(($changes -replace "`t", ' ') -join ', ')"
    Write-Host $(if ($needs) { 'something the check reads changed: the check runs' } else { 'only files nothing reads changed: the check is skipped' })
    $needs
}

if ($MyInvocation.InvocationName -eq '.') { return }

$needs = Get-NeedsCheck $Base $Head
if ($env:GITHUB_OUTPUT) {
    "code=$(if ($needs) { 'true' } else { 'false' })" | Out-File -Append -Encoding utf8 $env:GITHUB_OUTPUT
}
exit 0
