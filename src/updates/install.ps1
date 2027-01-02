# Embedded in the executable. The paths are data, never part of a command.
$ErrorActionPreference = 'Stop'
$ready = $false
$keepBackup = $false
$stage = $null
try {
    $parent = [Diagnostics.Process]::GetProcessById([int]$env:ZEROEMU_UPDATE_PARENT)
    $exe = $env:ZEROEMU_UPDATE_APP
    $zip = $env:ZEROEMU_UPDATE_ZIP
    $dest = [IO.Path]::GetDirectoryName($exe)
    $stage = Join-Path $dest ('.zeroemu-' + [guid]::NewGuid())
    [void][IO.Directory]::CreateDirectory($stage)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    Add-Type -AssemblyName System.IO.Compression
    # Extract only the five files owned by the Windows release. The user
    # may have extracted the original ZIP into a folder with other files.
    $files = @('README.txt', 'LICENSE.txt', 'NOTICE.txt', 'LICENSE-MinGW-w64-runtime.txt', 'zeroemu.exe')
    $stream = [IO.File]::OpenRead($zip)
    try {
        $hash = [Security.Cryptography.SHA256]::Create()
        try {
            $actual = [BitConverter]::ToString($hash.ComputeHash($stream)).Replace('-', '')
        } finally {
            $hash.Dispose()
        }
        if ($actual -ne $env:ZEROEMU_UPDATE_HASH) { throw 'The downloaded update failed its SHA-256 check.' }
        $stream.Position = 0
        $archive = [IO.Compression.ZipArchive]::new($stream)
        try {
            foreach ($name in $files) {
                $entry = $archive.GetEntry($name)
                if (!$entry) { throw ('Missing file in update: ' + $name) }
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $stage $name))
            }
        } finally {
            $archive.Dispose()
        }
    } finally {
        $stream.Dispose()
    }
    $info = [Diagnostics.FileVersionInfo]::GetVersionInfo((Join-Path $stage 'zeroemu.exe'))
    if ($info.ProductName -ne 'zeroemu' -or $info.ProductVersion -ne $env:ZEROEMU_UPDATE_VERSION) {
        throw 'The downloaded program has an unexpected name or version.'
    }
    [Console]::WriteLine('ready')
    $ready = $true
    if (!$parent.WaitForExit(30000)) { throw 'zeroemu did not quit in time.' }
    $added = @()
    try {
        foreach ($name in $files) {
            $file = Join-Path $dest $name
            $new = Join-Path $stage $name
            if ([IO.File]::Exists($file)) {
                [IO.File]::Replace($new, $file, ($new + '.old'))
            } else {
                [IO.File]::Move($new, $file)
                $added += $name
            }
        }
        $start = [Diagnostics.ProcessStartInfo]::new($exe)
        $start.UseShellExecute = $true
        [void][Diagnostics.Process]::Start($start)
    } catch {
        $keepBackup = $true
        # ReplaceFile can move the original to the backup even on failure.
        foreach ($name in $files) {
            $file = Join-Path $dest $name
            $old = Join-Path $stage ($name + '.old')
            if ([IO.File]::Exists($old)) {
                if ([IO.File]::Exists($file)) { [IO.File]::Replace($old, $file, ($old + '.failed')) }
                else { [IO.File]::Move($old, $file) }
            } elseif ($added -contains $name) { [IO.File]::Delete($file) }
        }
        $keepBackup = $false
        throw
    }
    Remove-Item -LiteralPath $zip -ErrorAction SilentlyContinue
} catch {
    $reason = $_.Exception.Message
    if (!$ready) {
        [Console]::WriteLine($reason)
    } else {
        if ($keepBackup) { $reason += ' Backup folder: ' + $stage }
        Add-Type -AssemblyName System.Windows.Forms
        [void][Windows.Forms.MessageBox]::Show($reason, 'Could not update zeroemu')
    }
    exit 1
} finally {
    if ($stage -and !$keepBackup) { Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue }
}
