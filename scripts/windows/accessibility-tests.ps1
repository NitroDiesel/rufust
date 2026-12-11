# Regression test for issue #40: AccessKit aborted the app when a dialog
# opened while an assistive technology was reading the window.
#
# Run from the repository root after a build, in an interactive desktop
# session (no elevation needed; nothing is written to any disk):
#   powershell -ExecutionPolicy Bypass -File scripts\windows\accessibility-tests.ps1 target\release\rufust.exe
#
# AccessKit builds its tree only when a UI Automation client asks for it, as
# Narrator does. This script is that client. It reads every node, then opens
# and closes the About and Log dialogs and toggles the Advanced panel and the
# theme through UI Automation patterns, reading the tree after each step. The
# dialogs are created on demand and move keyboard focus to their button, as
# the Start confirmation and Windows User Experience dialogs do; with Slint
# 1.9.2 the first one aborted with "Focused id ... is not in the node list".
# It sends no keystrokes, so other windows on the desktop are not affected.

param([Parameter(Mandatory)] [string] $Executable)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$automation = [System.Windows.Automation.AutomationElement]
$walker = [System.Windows.Automation.TreeWalker]::RawViewWalker

$logs = Join-Path ([IO.Path]::GetTempPath()) ("rufust-a11y-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $logs | Out-Null
$stderr = Join-Path $logs 'stderr.txt'
# The Advanced and theme toggles save preferences: keep them out of the
# user's own %APPDATA%\Rufust.
$env:APPDATA = $logs
$process = Start-Process -FilePath (Resolve-Path $Executable) -PassThru `
    -RedirectStandardError $stderr -RedirectStandardOutput (Join-Path $logs 'stdout.txt')

function Stop-WithCrash([string] $step) {
    $process.WaitForExit()
    Write-Host "rufust exited during: $step"
    if (Test-Path $stderr) {
        Get-Content $stderr | Select-Object -First 20 | ForEach-Object { Write-Host $_ }
    }
    Remove-Item -Recurse -Force $logs -ErrorAction SilentlyContinue
    exit 1
}

# Run one UI Automation step. A provider error from a process that has
# exited is the crash being tested for; any other error is a script failure.
function Invoke-Step([string] $step, [scriptblock] $action) {
    try {
        $result = & $action
    } catch {
        Start-Sleep -Milliseconds 500
        if ($process.HasExited) { Stop-WithCrash $step }
        throw
    }
    Start-Sleep -Milliseconds 700
    if ($process.HasExited) { Stop-WithCrash $step }
    return ,$result
}

function Get-Nodes($root) {
    $nodes = New-Object System.Collections.Generic.List[object]
    $pending = New-Object System.Collections.Stack
    $pending.Push($root)
    while ($pending.Count -gt 0) {
        $child = $walker.GetFirstChild($pending.Pop())
        while ($null -ne $child) {
            $nodes.Add($child)
            $pending.Push($child)
            $child = $walker.GetNextSibling($child)
        }
    }
    return ,$nodes
}

# Read every property a screen reader reads, so the provider resolves each node.
function Read-Tree($window, [string] $label) {
    $nodes = Get-Nodes $window
    $buttons = @($nodes | Where-Object {
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | ForEach-Object { $_.Current.Name })
    $focused = @($nodes | Where-Object { $_.Current.HasKeyboardFocus } |
        ForEach-Object { $_.Current.Name })
    Write-Host ("  {0}: {1} nodes; focused [{2}]; buttons [{3}]" -f
        $label, $nodes.Count, ($focused -join ', '), ($buttons -join ', '))
    return ,$nodes
}

function Count-Buttons($nodes) {
    return @($nodes | Where-Object {
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    }).Count
}

# The last button with this name: a dialog's buttons follow the workbench's.
function Invoke-Button($window, [string] $name) {
    $button = (Get-Nodes $window) | Where-Object {
        $_.Current.Name -eq $name -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -Last 1
    if (-not $button) { throw "no button named '$name'" }
    $pattern = $null
    if (-not $button.TryGetCurrentPattern(
            [System.Windows.Automation.InvokePattern]::Pattern, [ref] $pattern)) {
        throw "button '$name' cannot be invoked"
    }
    $pattern.Invoke()
}

try {
    # AccessKit answers the first request with a placeholder and asks the app
    # for its tree, so poll until the workbench's controls appear.
    $byProcess = New-Object System.Windows.Automation.PropertyCondition(
        $automation::ProcessIdProperty, $process.Id)
    $window = $null
    $nodes = @()
    for ($attempt = 0; $attempt -lt 80 -and $nodes.Count -le 5; $attempt++) {
        Start-Sleep -Milliseconds 250
        if ($process.HasExited) { Stop-WithCrash 'startup' }
        $window = $automation::RootElement.FindAll(
            [System.Windows.Automation.TreeScope]::Children, $byProcess) |
            Where-Object { $_.Current.Name -eq 'Rufust' } | Select-Object -First 1
        if ($window) { $nodes = Invoke-Step 'first tree read' { Read-Tree $window 'workbench' } }
    }
    if ($nodes.Count -le 5) { throw 'the accessibility tree did not appear' }

    # Each step: the button that opens it, the button that closes it, and how
    # many buttons the window has while it is open (a dialog adds its own).
    $workbenchButtons = Count-Buttons $nodes
    $steps = @(
        @('About', 'Close', 'About dialog', ($workbenchButtons + 1)),
        @('Log', 'Close', 'Log dialog', ($workbenchButtons + 2)),
        @('Advanced', 'Advanced', 'Advanced panel', $workbenchButtons),
        @('Switch theme', 'Switch theme', 'theme', $workbenchButtons)
    )
    foreach ($step in $steps) {
        $open, $close, $label, $expected = $step
        Invoke-Step "open $label" { Invoke-Button $window $open } | Out-Null
        $opened = $false
        for ($attempt = 0; $attempt -lt 20 -and -not $opened; $attempt++) {
            $nodes = Invoke-Step "read $label" { Read-Tree $window "with $label" }
            $opened = (Count-Buttons $nodes) -eq $expected
        }
        if (-not $opened) { throw "the $label did not open" }
        Invoke-Step "close $label" { Invoke-Button $window $close } | Out-Null
        $nodes = Invoke-Step "read after $label" { Read-Tree $window "after $label" }
        if ((Count-Buttons $nodes) -ne $workbenchButtons) { throw "the $label did not close" }
    }
    Write-Host 'accessibility tree stayed consistent through every dialog'
} finally {
    if (-not $process.HasExited) { $process.Kill() }
    Remove-Item -Recurse -Force $logs -ErrorAction SilentlyContinue
}
