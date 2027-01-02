# Runs zeroemu's x86_64 test guests on a Windows PC, for the Windows Hypervisor Platform
# backend, and says what the PC has. Works in the PowerShell that comes with Windows.
#
#   powershell -ExecutionPolicy Bypass -File scripts\test-windows.ps1
#
# -Exe and -Guests say where zeroemu.exe and the guests are. -UnitTests takes the unit
# tests' own .exe too. What each one printed is kept in -Logs. -Only names the guests to
# run, all of them if left out, and -AtOnce says how many run at a time.
param(
    [string]$Exe = "target\release\zeroemu.exe",
    [string]$Guests = "target\guest",
    [string]$UnitTests = "",
    [string]$Logs = "windows-test-logs",
    [string[]]$Only = @(),
    [ValidateRange(1, 64)][int]$AtOnce = 4,
    [int]$TimeoutSeconds = 180
)
$ErrorActionPreference = "Stop"
foreach ($p in @($Exe, $Guests) + @($UnitTests | Where-Object { $_ })) {
    if (-not (Test-Path $p)) { Write-Host "$p isn't there"; exit 2 }
}
$Exe = (Resolve-Path $Exe).Path
New-Item -ItemType Directory -Force $Logs | Out-Null
$Logs = (Resolve-Path $Logs).Path

# What the PC has: the first thing to ask about when something fails. From the registry,
# as a standard account may not ask WMI over SSH.
$cpu = Get-ItemProperty "HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0" -ErrorAction SilentlyContinue
if ($cpu) { Write-Host "$([Environment]::OSVersion.VersionString), $($cpu.ProcessorNameString.Trim()), $([Environment]::ProcessorCount) threads" }

# Each test: its name, the program, its arguments, and what it prints when it passes.
$passed = "all checks passed"
$tests = @(@{ Name = "hello"; File = $Exe; Arguments = @("hello_x86_64"); Expect = "hello from a Linux x86_64 binary" })
# threads first: its two million interrupted system calls take a minute.
$names = "threads x86 smoke m2 xattr m3 shm binder binder_nested binder_refs binder_unwind mounts creds sock selinux pty bpf drm locks ashmem heap memfd inotify tun openrace clonefiles timers misc_syscalls cow uffd inet loop ifcfg mapfile regress perm execcreds fuse retarget sigmasks"
foreach ($t in $names.Split(" ")) {
    if ($Only -and $Only -notcontains $t) { continue }
    $tests += @{ Name = $t; File = $Exe; Arguments = @("${t}_x86_64", "alpha", "beta"); Expect = $passed }
}
if ($UnitTests) {
    $tests += @{ Name = "unit-tests"; File = (Resolve-Path $UnitTests).Path; Arguments = @("--test-threads=4"); Expect = "test result: ok" }
}

# Some at a time: each has a VM of its own, and some of them time what they do.
$env:ZEROEMU_GPU = "fake"
function Finish($t) {
    $t.How = ""
    $left = [Math]::Max(1, $TimeoutSeconds * 1000 - $t.Clock.ElapsedMilliseconds)
    if ($t.Process.WaitForExit([int]$left)) {
        $t.Process.WaitForExit() # for its output to be complete
        if ($t.Process.ExitCode -ne 0) { $t.How = "exit code $($t.Process.ExitCode)" }
    } else {
        $t.Process.Kill()
        $t.Process.WaitForExit()
        $t.How = "still running after $TimeoutSeconds s"
    }
    $t.Done = $true
}
foreach ($t in $tests) {
    while ($true) {
        $running = @($tests | Where-Object { $_.Process -and -not $_.Done })
        foreach ($r in $running) { if ($r.Process.HasExited -or $r.Clock.ElapsedMilliseconds -ge $TimeoutSeconds * 1000) { Finish $r } }
        if (@($running | Where-Object { -not $_.Done }).Count -lt $AtOnce) { break }
        Start-Sleep -Milliseconds 20
    }
    # Only this one sees the network interface, which the others don't expect.
    $env:ZEROEMU_NET = if ($t.Name -eq "ifcfg") { "1" } else { "0" }
    $t.Out = Join-Path $Logs "$($t.Name).out.txt"
    $t.Err = Join-Path $Logs "$($t.Name).err.txt"
    $t.Clock = [Diagnostics.Stopwatch]::StartNew()
    $t.Process = Start-Process -FilePath $t.File -ArgumentList $t.Arguments -WorkingDirectory $Guests -NoNewWindow -PassThru `
        -RedirectStandardOutput $t.Out -RedirectStandardError $t.Err
    $null = $t.Process.Handle # or ExitCode stays empty
}
$bad = 0
foreach ($t in $tests) {
    if (-not $t.Done) { Finish $t }
    $how = $t.How
    $said = @(Get-Content $t.Out) + @(Get-Content $t.Err)
    if (-not $how -and -not ($said -match [regex]::Escape($t.Expect))) { $how = "didn't print '$($t.Expect)'" }
    if (-not $how -and ($said -match "^FAIL|internal error|panicked") -and $t.Name -ne "unit-tests") { $how = "a check failed" }
    if (-not $how) { Write-Host ("{0,-12} ok" -f $t.Name); continue }
    $bad++
    Write-Host ("{0,-12} FAILED: {1}" -f $t.Name, $how)
    $lines = @($said -match "^FAIL|\.\.\. FAILED|panicked|internal error|^zeroemu:|^\[zeroemu\]|^  fix:")
    if (-not $lines) { $lines = @($said | Select-Object -Last 15) }
    $lines | Select-Object -First 30 | ForEach-Object { Write-Host "    $_" }
}
Write-Host "output kept in $Logs"
if ($bad) { Write-Host "$bad of $($tests.Count) failed"; exit 1 }
Write-Host "all $($tests.Count) passed"
