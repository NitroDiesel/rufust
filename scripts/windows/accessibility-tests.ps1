# Regression test for issue #40: AccessKit aborted the app when a dialog
# opened while an assistive technology was reading the window.
#
# Run from the repository root after a build, in an interactive desktop
# session that is not elevated (nothing is written to any disk):
#   powershell -ExecutionPolicy Bypass -File scripts\windows\accessibility-tests.ps1 target\release\rufust.exe
# The window refuses to open with administrator rights, so an elevated shell
# cannot run this.
#
# AccessKit builds its tree only when a UI Automation client asks for it, as
# Narrator does. This script is that client. It reads every node, then opens
# and closes the About and Log dialogs, toggles the Advanced panel (which must
# scroll into view), and chooses from the Boot selection and Theme lists through
# UI Automation patterns, reading the tree after each step. It also checks that a dialog disables the
# workbench behind it and that the whole window fits the screen. The
# dialogs are created on demand and move keyboard focus to their button, as
# the Start confirmation and Windows User Experience dialogs do; with Slint
# 1.9.2 the first one aborted with "Focused id ... is not in the node list".
# It sends no keystrokes, so other windows on the desktop are not affected.

param([Parameter(Mandatory)] [string] $Executable)

$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (([Security.Principal.WindowsPrincipal] $identity).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script from a shell that is not elevated: the window refuses administrator rights.'
}
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms
$automation = [System.Windows.Automation.AutomationElement]
$walker = [System.Windows.Automation.TreeWalker]::RawViewWalker

$logs = Join-Path ([IO.Path]::GetTempPath()) ("rufust-a11y-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $logs | Out-Null
$stderr = Join-Path $logs 'stderr.txt'
# The Advanced and theme choices save preferences: keep them out of the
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
    if ($process.HasExited) { Stop-WithCrash $step }
    return ,$result
}

# Give a posted action a short turn before walking the changing tree.
# Keep the longer delay for retries when the expected controls aren't ready.
function Wait-ForTreeUpdate([string] $step, [int] $attempt) {
    $delay = if ($attempt -eq 0) { 100 } else { 700 }
    if ($process.WaitForExit($delay)) { Stop-WithCrash $step }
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

# Whether the tree holds this control. Controls scrolled out of view are not in
# the tree, so a total says nothing about which dialog or panel is open.
function Test-Control($nodes, $type, [string] $name) {
    return @($nodes | Where-Object {
        $_.Current.ControlType -eq $type -and $_.Current.Name -eq $name
    }).Count -gt 0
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

function Get-Pattern($element, $pattern, [string] $what) {
    $found = $null
    if (-not $element.TryGetCurrentPattern($pattern, [ref] $found)) { throw "$what is missing a pattern" }
    return $found
}

function Get-Field($window, [string] $name) {
    $field = (Get-Nodes $window) | Where-Object {
        $_.Current.Name -eq $name -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::ComboBox
    } | Select-Object -First 1
    if (-not $field) { throw "no list field named '$name'" }
    return $field
}

# Open a list field, check the options it announces, choose one, and check
# that the list closes and the field reads the choice.
function Select-Option($window, [string] $name, [string[]] $options, [string] $choice) {
    $items = @()
    for ($attempt = 0; $attempt -lt 20 -and $items.Count -eq 0; $attempt++) {
        # A list closes when another window takes the focus, so open it again.
        if ($attempt % 5 -eq 0) {
            Invoke-Step "open $name" {
                (Get-Pattern (Get-Field $window $name) `
                    ([System.Windows.Automation.InvokePattern]::Pattern) $name).Invoke()
            } | Out-Null
        }
        Wait-ForTreeUpdate "open $name" $attempt
        $items = @(Invoke-Step "read $name" { Read-Tree $window "with $name list" } | ForEach-Object { $_ } |
            Where-Object { $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::ListItem })
    }
    $names = @($items | ForEach-Object { $_.Current.Name })
    if (($names -join '|') -ne ($options -join '|')) { throw "$name lists [$($names -join ', ')]" }
    $item = $items | Where-Object { $_.Current.Name -eq $choice } | Select-Object -First 1
    Invoke-Step "choose $choice" {
        (Get-Pattern $item ([System.Windows.Automation.SelectionItemPattern]::Pattern) $choice).Select()
    } | Out-Null
    $left = 1
    for ($attempt = 0; $attempt -lt 20 -and $left -ne 0; $attempt++) {
        Wait-ForTreeUpdate "choose $choice" $attempt
        $nodes = Invoke-Step "read after $name" { Read-Tree $window "after $name = $choice" }
        $left = @($nodes | Where-Object {
            $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::ListItem
        }).Count
    }
    if ($left -ne 0) { throw "the $name list did not close" }
    $value = (Get-Pattern (Get-Field $window $name) `
        ([System.Windows.Automation.ValuePattern]::Pattern) $name).Current.Value
    if ($value -ne $choice) { throw "$name reads '$value' after choosing '$choice'" }
}

# While a dialog is open, none of the workbench's controls may take input. The
# About and Log dialogs have none of these types themselves.
function Assert-WorkbenchBlocked($nodes, [string] $label) {
    $types = [System.Windows.Automation.ControlType]
    $fields = @($nodes | Where-Object {
        $_.Current.ControlType -in $types::ComboBox, $types::CheckBox, $types::Edit
    })
    if ($fields.Count -eq 0) { throw "no workbench control was found behind the $label" }
    foreach ($field in $fields) {
        if ($field.Current.IsEnabled) {
            throw "$($field.Current.Name) is still enabled behind the $label"
        }
    }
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

    # The footer's buttons must be reachable on any screen.
    $bounds = $window.Current.BoundingRectangle
    $handle = [IntPtr] $window.Current.NativeWindowHandle
    $area = [System.Windows.Forms.Screen]::FromHandle($handle).WorkingArea
    if ($bounds.Bottom -gt $area.Bottom + 1 -or $bounds.Top -lt $area.Top - 1) {
        throw "the window ($bounds) does not fit the work area ($area)"
    }

    $boot = @('Disk or ISO image', 'Non bootable', 'FreeDOS', 'Windows To Go')
    Select-Option $window 'Boot selection' $boot 'FreeDOS'
    Select-Option $window 'Boot selection' $boot 'Disk or ISO image'

    # Each step: the button that opens it, the button that closes it, and a
    # control that only it has.
    $types = [System.Windows.Automation.ControlType]
    $steps = @(
        @('About', 'Close', 'About dialog', $types::Group, 'About Rufust'),
        @('Log', 'Close', 'Log dialog', $types::Group, 'Log'),
        @('Advanced', 'Advanced', 'Advanced panel', $types::CheckBox, 'List USB hard drives')
    )
    foreach ($step in $steps) {
        $open, $close, $label, $type, $mark = $step
        Invoke-Step "open $label" { Invoke-Button $window $open } | Out-Null
        $opened = $false
        for ($attempt = 0; $attempt -lt 20 -and -not $opened; $attempt++) {
            Wait-ForTreeUpdate "open $label" $attempt
            $nodes = Invoke-Step "read $label" { Read-Tree $window "with $label" }
            $opened = Test-Control $nodes $type $mark
        }
        if (-not $opened) { throw "the $label did not open" }
        if ($label -like '*dialog') { Assert-WorkbenchBlocked $nodes $label }
        Invoke-Step "close $label" { Invoke-Button $window $close } | Out-Null
        $closed = $false
        for ($attempt = 0; $attempt -lt 20 -and -not $closed; $attempt++) {
            Wait-ForTreeUpdate "close $label" $attempt
            $nodes = Invoke-Step "read after $label" { Read-Tree $window "after $label" }
            $closed = -not (Test-Control $nodes $type $mark)
        }
        if (-not $closed) { throw "the $label did not close" }
    }

    $themes = @('System', 'Light', 'Dark')
    foreach ($theme in 'Light', 'Dark', 'System') { Select-Option $window 'Theme' $themes $theme }
    # Still catch a delayed crash after the last successful tree read.
    if ($process.WaitForExit(700)) { Stop-WithCrash 'final tree read' }
    Write-Host 'accessibility tree stayed consistent through every dialog and list'
} finally {
    if (-not $process.HasExited) { $process.Kill() }
    Remove-Item -Recurse -Force $logs -ErrorAction SilentlyContinue
}
