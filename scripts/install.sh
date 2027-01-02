#!/bin/bash
# Standalone app installer for Apple Silicon Macs and Git Bash on Windows.
set -euo pipefail
unset CDPATH

die() { echo "zeroemu: $*" >&2; exit 1; }

usage="Usage: bash install.sh [--no-path] [applications-directory]"
add_path=1
case ${1:-} in
    -h|--help) echo "$usage"; exit 0 ;;
    --no-path) add_path=0; shift ;;
esac
[[ $# -le 1 && ${1:-} != -* ]] || die "$usage"

# Git Bash includes cygpath. Let Windows handle its own paths, ZIP and SHA-256.
install_windows() {
    local ps
    ps=$(cygpath -u "${SYSTEMROOT:?}")/System32/WindowsPowerShell/v1.0/powershell.exe
    if [[ $# == 1 ]]; then
        ZEROEMU_DEST=$(cygpath -aw "$1")
    else
        ZEROEMU_DEST="${LOCALAPPDATA:?}\\Programs"
    fi
    export ZEROEMU_DEST
    export ZEROEMU_ADD_PATH=$add_path
    unset PSModulePath
    # shellcheck disable=SC2016 # PowerShell expands these variables.
    MSYS2_ARG_CONV_EXCL='*' "$ps" -NoProfile -NonInteractive -Command '
        $ErrorActionPreference = "Stop"
        $ProgressPreference = "SilentlyContinue"
        $arch = $env:PROCESSOR_ARCHITEW6432
        if (!$arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
        if ($arch -ne "AMD64") { throw "zeroemu requires a 64-bit Intel or AMD PC." }
        $dest = Join-Path $env:ZEROEMU_DEST "zeroemu"
        if ($env:ZEROEMU_ADD_PATH -eq "1" -and $dest.Contains(";")) { throw "Cannot add a folder containing a semicolon to PATH." }
        if (Test-Path -LiteralPath $dest) { throw "$dest already exists. Quit zeroemu and move that folder aside first." }

        Write-Host "Checking GitHub for the latest zeroemu Windows app..."
        $releases = Invoke-RestMethod -UseBasicParsing -Uri "https://api.github.com/repos/zeroemu/zeroemu/releases?per_page=100" -TimeoutSec 30
        $app = $null
        foreach ($r in ($releases | Sort-Object published_at -Descending)) {
            if ($r.draft -or !$r.published_at -or $r.tag_name -cnotmatch "^v([0-9]+\.[0-9]+\.[0-9]+)\z") { continue }
            $version = $Matches[1]
            $zip = "zeroemu-$version-x86_64-pc-windows.zip"
            $app = $r.assets | Where-Object { $_.name -ceq $zip }
            if ($app) { break }
        }
        if (!$app) { throw "No Windows app has been published yet." }
        if ($app.digest -cnotmatch "^sha256:([a-f0-9]{64})\z") { throw "Missing or invalid SHA-256 for $zip." }
        $sha = $Matches[1]
        $stage = Join-Path $env:ZEROEMU_DEST (".zeroemu-" + [guid]::NewGuid())
        [void][IO.Directory]::CreateDirectory($stage)
        try {
            Write-Host "Downloading zeroemu $version..."
            $file = Join-Path $stage $zip
            $url = "https://github.com/zeroemu/zeroemu/releases/download/v$version/$zip"
            Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file -TimeoutSec 180
            # Use .NET directly so no PowerShell script modules need to load.
            $hash = [Security.Cryptography.SHA256]::Create()
            $stream = [IO.File]::OpenRead($file)
            try {
                $actual = [BitConverter]::ToString($hash.ComputeHash($stream)).Replace("-", "")
            } finally {
                $stream.Dispose()
                $hash.Dispose()
            }
            if ($actual -ne $sha) { throw "SHA-256 mismatch for $zip." }
            $folder = Join-Path $stage "app"
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            [IO.Compression.ZipFile]::ExtractToDirectory($file, $folder)
            $exe = Join-Path $folder "zeroemu.exe"
            if (!(Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Missing zeroemu.exe." }
            [IO.Directory]::Move($folder, $dest)
            Write-Host "Installed zeroemu $version. Open $dest\zeroemu.exe"
            if ($env:ZEROEMU_ADD_PATH -eq "1") {
                # Preserve expandable entries such as %USERPROFILE% and the registry type.
                $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
                try {
                    $raw = $key.GetValue("Path", $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                    $entries = @([Environment]::ExpandEnvironmentVariables([string]$raw) -split ";" | ForEach-Object { $_.TrimEnd("\") })
                    if ($entries -notcontains $dest.TrimEnd("\")) {
                        $kind = if ($null -eq $raw) { [Microsoft.Win32.RegistryValueKind]::ExpandString } else { $key.GetValueKind("Path") }
                        $new = if ($raw) { $raw.TrimEnd(";") + ";" + $dest } else { $dest }
                        $key.SetValue("Path", $new, $kind)
                        Add-Type -Namespace Zeroemu -Name Native -MemberDefinition "[System.Runtime.InteropServices.DllImport(`"user32.dll`", CharSet=System.Runtime.InteropServices.CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr window, uint msg, UIntPtr wp, string lp, uint flags, uint timeout, out UIntPtr result);"
                        $result = [UIntPtr]::Zero
                        [void][Zeroemu.Native]::SendMessageTimeout([IntPtr]65535, 26, [UIntPtr]::Zero, "Environment", 2, 2000, [ref]$result)
                    }
                } finally {
                    $key.Dispose()
                }
                Write-Host "Open a new terminal to run zeroemu --version."
            }
        } finally {
            Remove-Item -LiteralPath $stage -Recurse -Force
        }
    '
}

case $(uname -s) in
    MINGW*|MSYS*) install_windows "$@"; exit ;;
    Darwin) [[ $(uname -m) == arm64 ]] || die "Run this in a native terminal on an Apple Silicon Mac." ;;
    *) die "Use Terminal on an Apple Silicon Mac or Git Bash on a Windows PC." ;;
esac
original_path=$PATH
PATH=/usr/bin:/bin:/usr/sbin:/sbin

check_destination() {
    if [[ -e $1/zeroemu.app || -L $1/zeroemu.app ]]; then
        die "$1/zeroemu.app already exists. Quit zeroemu and move the old app aside first. For a Homebrew install, use brew upgrade --cask zeroemu/tap/zeroemu-app."
    fi
}

if [[ $# == 0 ]]; then
    # Two copies with the same bundle ID can open the wrong one from the Dock.
    check_destination /Applications
    check_destination "$HOME/Applications"
    dest=/Applications
    [[ -w $dest ]] || dest=$HOME/Applications
else
    dest=$1
    check_destination "$dest"
fi
mkdir -p -- "$dest"
cd -- "$dest"

# Stage on the destination volume so the verified bundle moves into place in one rename.
stage=$(mktemp -d ./.zeroemu.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT

# GitHub's /latest excludes developer previews. Take the version and digest
# from the same release, using the system Perl that also runs shasum.
echo "Checking GitHub for the latest zeroemu Mac app..."
curl -qfsSL --proto '=https' -o "$stage/releases.json" \
    'https://api.github.com/repos/zeroemu/zeroemu/releases?per_page=100' \
    || die "Could not fetch releases from GitHub. Try again later."
release=$(perl -MJSON::PP -0777 -e '
    my $releases = decode_json(<>);
    my @published = grep { !$_->{draft} && $_->{published_at} } @$releases;
    for my $r (sort { $b->{published_at} cmp $a->{published_at} } @published) {
        my ($version) = $r->{tag_name} =~ /\Av([0-9]+\.[0-9]+\.[0-9]+)\z/ or next;
        my $zip = "zeroemu-$version-aarch64-apple-darwin.app.zip";
        my ($app) = grep { $_->{name} eq $zip } @{$r->{assets}} or next;
        my ($sha) = $app->{digest} =~ /\Asha256:([a-f0-9]{64})\z/
            or die "zeroemu: missing or invalid SHA-256 for $zip\n";
        print "$version $sha\n";
        exit 0;
    }
    die "zeroemu: no published Apple Silicon app found\n";
' "$stage/releases.json")
read -r version sha256 <<< "$release"

zip=zeroemu-$version-aarch64-apple-darwin.app.zip
echo "Downloading zeroemu $version..."
curl -qfsSL --proto '=https' -o "$stage/$zip" \
    "https://github.com/zeroemu/zeroemu/releases/download/v$version/$zip"
echo "$sha256  $stage/$zip" | shasum -a 256 -c -
ditto -x -k "$stage/$zip" "$stage"
app=$stage/zeroemu.app
codesign --verify --strict "$app"
codesign -d --entitlements - "$app" 2>/dev/null | grep -F com.apple.security.hypervisor >/dev/null \
    || die "Missing hypervisor entitlement."

check_destination "$PWD"
mv "$app" ./zeroemu.app
echo "Installed zeroemu $version at $PWD/zeroemu.app"
if [[ $add_path == 1 ]]; then
    bin=$HOME/.local/bin
    cli=$PWD/zeroemu.app/Contents/MacOS/zeroemu
    mkdir -p "$bin"
    if [[ -L $bin/zeroemu && ! -e $bin/zeroemu && $(readlink "$bin/zeroemu") == */zeroemu.app/Contents/MacOS/zeroemu ]]; then
        rm "$bin/zeroemu"
    fi
    if [[ -e $bin/zeroemu || -L $bin/zeroemu ]]; then
        [[ $bin/zeroemu -ef $cli ]] || die "Kept the existing $bin/zeroemu. The app is installed."
    else
        ln -s "$cli" "$bin/zeroemu"
    fi
    if [[ :$original_path: != *":$bin:"* ]]; then
        # Expand HOME in the new shell, not in the installer.
        # shellcheck disable=SC2016
        line='export PATH="$HOME/.local/bin:$PATH"'
        shell=${SHELL:-/bin/zsh}
        case ${shell##*/} in
            bash)
                profile=$HOME/.bash_profile
                for file in .bash_profile .bash_login .profile; do
                    if [[ -f $HOME/$file ]]; then profile=$HOME/$file; break; fi
                done ;;
            fish)
                profile=${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish
                mkdir -p "$(dirname "$profile")"
                # shellcheck disable=SC2016
                line='fish_add_path "$HOME/.local/bin"' ;;
            *) profile=${ZDOTDIR:-$HOME}/.zshrc ;;
        esac
        grep -Fqx "$line" "$profile" 2>/dev/null || printf '\n%s\n' "$line" >> "$profile"
    fi
    echo "Open a new terminal to run zeroemu --version."
fi
if xattr -p com.apple.quarantine ./zeroemu.app >/dev/null 2>&1; then
    echo "macOS may block this download on first open. See https://support.apple.com/en-us/102445"
fi
