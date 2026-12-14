$ErrorActionPreference = 'Stop'
$runner = Join-Path $PSScriptRoot 'browser_windows_roadmap_qualification.ps1'
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($runner, [ref]$null, [ref]$errors)
if ($errors) { throw $errors }
$drain = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Wait-PlainChromeDrain' }, $false)
if (-not $drain) { throw 'Missing plain Chrome cleanup gate' }
. ([scriptblock]::Create($drain.Extent.Text))

$created = [DateTime]'2026-12-13T23:51:52Z'
$root = 'browser-control-fixture'
$emptyScan = $false
function New-Receipt {
    $script:clock = @{ ElapsedMilliseconds = 0L }
    $script:scans = 0
    return @{
        root = $root; root_exit_confirmed = $true; leftovers = @(); root_associated_alive = @()
        descendants = @(foreach ($id in 836, 7532) { @{ pid = $id; created = $created.ToUniversalTime().ToString('o') } })
    }
}
function Start-Sleep([int]$Milliseconds) {
    if ($Milliseconds -le 0 -or $Milliseconds -gt 2000) { throw 'Invalid observation interval' }
    $script:clock.ElapsedMilliseconds += $Milliseconds
}
function Get-CimInstance {
    $script:scans++
    if ($script:scans -gt 50) { throw 'Unbounded drain' }
    if ($emptyScan) { return }
    [pscustomobject]@{ ProcessId = 1; CommandLine = 'unrelated' }
    & $snapshot
}
function FixtureProcess($id, $time, $command) {
    [pscustomobject]@{ ProcessId = $id; ParentProcessId = 1344; CreationDate = $time; Name = 'chrome.exe'; CommandLine = $command }
}

$r = New-Receipt
$snapshot = {
    if ($clock.ElapsedMilliseconds -lt 3250) { FixtureProcess 836 $created $root }
    if ($clock.ElapsedMilliseconds -lt 2500) { FixtureProcess 7532 $created $root }
}
Wait-PlainChromeDrain $r $clock
if ($clock.ElapsedMilliseconds -lt 3250 -or $clock.ElapsedMilliseconds -gt 3500 -or $r.leftovers.Count -or $r.root_associated_alive.Count) { throw 'Delayed exit misclassified' }

$r = New-Receipt
$snapshot = { FixtureProcess 836 ($created.AddSeconds(1)) 'unrelated' }
Wait-PlainChromeDrain $r $clock
if ($scans -ne 1 -or $r.drain_ms -ne 2000 -or $r.leftovers.Count -or $r.root_associated_alive.Count) { throw 'Reused PID mistaken for child' }

$r = New-Receipt
$snapshot = {
    FixtureProcess 836 $created $null
    if ($scans -gt 1) { FixtureProcess 9000 $created $root }
}
Wait-PlainChromeDrain $r $clock
if ($clock.ElapsedMilliseconds -ne 10000 -or $r.leftovers.Count -ne 1 -or $r.leftovers[0].pid -ne 836 -or
    $r.root_associated_alive.Count -ne 1 -or $r.root_associated_alive[0].pid -ne 9000) { throw 'Survivors lost or given separate deadlines' }

$r = New-Receipt
$snapshot = {
    if ($clock.ElapsedMilliseconds -ge 1500) {
        FixtureProcess 9000 $created $(if ($scans -eq 1) { $root })
    }
}
Wait-PlainChromeDrain $r $clock
if ($r.drain_ms -ne 10000 -or $r.leftovers.Count -or $r.root_associated_alive.Count -ne 1 -or
    $r.root_associated_alive[0].pid -ne 9000) { throw 'Late profile owner lost when its command line disappeared' }

$r = New-Receipt
$snapshot = {
    if ($scans -eq 1) { FixtureProcess 9000 $created $root }
    else { FixtureProcess 9000 ($created.AddSeconds(1)) 'unrelated' }
}
Wait-PlainChromeDrain $r $clock
if ($scans -ne 2 -or $r.leftovers.Count -or $r.root_associated_alive.Count) { throw 'Reused profile PID mistaken for owner' }

$r = New-Receipt
$r.root_exit_confirmed = $false
$snapshot = { FixtureProcess 836 $created $root }
Wait-PlainChromeDrain $r $clock
if ($scans -ne 1 -or $r.leftovers.Count -ne 1) { throw 'Unconfirmed root exit must retain evidence without waiting' }

$faults = @{
    identity = 'Cannot inspect process identity 836'
    inspection = 'CIM failed'
    empty = 'Empty process snapshot'
}
foreach ($fault in $faults.Keys) {
    $emptyScan = $fault -eq 'empty'
    $r = New-Receipt
    $snapshot = { if ($fault -eq 'inspection') { throw 'CIM failed' }; FixtureProcess 836 $null $null }
    $failure = $null
    try { Wait-PlainChromeDrain $r $clock } catch { $failure = $_.Exception.Message }
    if ($scans -ne 1 -or $failure -ne $faults[$fault]) { throw "Unexpected $fault handling: $failure" }
}
Write-Host 'Plain Chrome drain checks passed'
