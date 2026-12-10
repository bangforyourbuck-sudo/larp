# A stand-in for the game (run as a copy of powershell.exe named larp.exe):
# a window, the log line the watcher waits for after 3 seconds, an optional
# second line later, and a clean end when the window is closed.
param([string]$Second = '', [int]$SecondAfter = 6)
Add-Type -AssemblyName System.Windows.Forms
$form = New-Object System.Windows.Forms.Form
$form.Text = 'fake title'
$form.Width = 400
$form.Height = 300
$script:ticks = 0
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 1000
$timer.add_Tick({
    $script:ticks++
    if ($script:ticks -eq 3) {
        [Console]::Out.WriteLine('2026-12-10T00:00:03.000000Z  INFO larp_gpu::dlssfg: DLSS frame generation: feature made picture=3840x2160')
        [Console]::Out.Flush()
    }
    if ($Second -and $script:ticks -eq $SecondAfter) {
        [Console]::Out.WriteLine('2026-12-10T00:00:09.000000Z  INFO larp_gpu::testsize: ' + $Second + ' qpc=1')
        [Console]::Out.Flush()
    }
})
$timer.Start()
$form.add_FormClosed({ [Console]::Out.WriteLine('title exited with 0'); [Console]::Out.Flush() })
[System.Windows.Forms.Application]::Run($form)
