# zeroemu on Windows

**This is an early preview.** It boots Android 16 to the home screen and runs apps, but it
has been tried on one PC: an AMD Ryzen laptop with Windows 11. Intel processors, other
graphics cards and Windows 10 should work and are untested, so
[a report from yours](#say-how-it-went) helps either way.
[Known gaps](KNOWN-GAPS.md#platforms-and-images) lists what is missing.

zeroemu is a developer tool, not a sandbox. Read [SECURITY.md](../SECURITY.md) before
running apps you don't trust.

## What you need

- A PC with a 64-bit Intel or AMD processor. Windows on ARM isn't supported.
- Windows 10 or 11, any edition, with virtualization turned on in the PC's firmware
  (Task Manager > Performance > CPU says whether it is).
- About 4 GB of free memory while a device runs, and 10 GB of disk for Android.

## 1. Turn on Windows Hypervisor Platform

Press Start, type **Turn Windows features on or off** and open it. Tick **Windows
Hypervisor Platform**, click OK, and restart the PC.

Or, in PowerShell as administrator, and then restart:

```powershell
Enable-WindowsOptionalFeature -Online -All -FeatureName HypervisorPlatform
```

It needs an administrator once; zeroemu itself doesn't. Some other emulators and virtual
machine programs may run slower or not at all while it is on. Turn it off the same way.

## 2. Install the Android pieces

zeroemu uses the Android Emulator's graphics renderer and a system image, both from
Google's Android SDK.

**With [Android Studio](https://developer.android.com/studio):** open **SDK Manager**.

- In **SDK Tools**, tick **Android Emulator** and **Android SDK Platform-Tools**.
- In **SDK Platforms**, tick **Show Package Details**, and under Android 16 QPR2 (API 36.1)
  tick **Google Play Intel x86_64 Atom System Image**.

**With the [command-line tools](https://developer.android.com/studio#command-line-tools-only):**

```powershell
sdkmanager "emulator" "platform-tools" "system-images;android-36.1;google_apis_playstore;x86_64"
```

zeroemu looks in `%LOCALAPPDATA%\Android\Sdk`, where Android Studio puts the SDK, unless
`ANDROID_HOME` or `ANDROID_SDK_ROOT` names another folder. It is tested with Android
Emulator 37.3.10.

## 3. Install zeroemu

Windows downloads start with version 0.9.0. Once a Windows ZIP is published,
run the [installer](../scripts/install.sh) in Git Bash on an Intel or AMD PC.

```bash
curl -fsSL https://raw.githubusercontent.com/zeroemu/zeroemu/main/scripts/install.sh | bash
```

The script uses Windows PowerShell to fetch the newest Windows release, including
previews, verify its SHA-256 and extract it into `%LOCALAPPDATA%\Programs\zeroemu`.
Open `zeroemu.exe` there from Explorer. The script adds that folder to your
user PATH so you can run `zeroemu --version` from a new terminal. The same
executable handles terminal commands. To skip the PATH change, replace
`| bash` with `| bash -s -- --no-path`.
The installer stops if the folder already exists.

For a manual install, from
[the releases](https://github.com/zeroemu/zeroemu/releases), download
`zeroemu-<version>-x86_64-pc-windows.zip` and extract all of it to a folder of your own,
such as `zeroemu` in your user folder. To uninstall, delete the program folder.
Keep `%LOCALAPPDATA%\zeroemu` if you want to keep your devices and their data.

The device list [downloads updates automatically](../README.md#automatic-app-updates).
Choose **Update Now** to install and restart, or **Later** to install on
the next app launch. Close running devices first.

To check the download first, in PowerShell:

```powershell
Get-FileHash zeroemu-<version>-x86_64-pc-windows.zip     # compare with the .zip.sha256 file
gh attestation verify zeroemu-<version>-x86_64-pc-windows.zip --repo zeroemu/zeroemu
```

The second uses the [GitHub CLI](https://cli.github.com), and checks that GitHub Actions
built the zip from this repository.

### If Windows blocks it

`zeroemu.exe` isn't signed with a certificate that Windows knows.

- **"Windows protected your PC"** (SmartScreen): click **More info**, then **Run anyway**.
- **Smart App Control**, on some Windows 11 PCs, blocks unsigned programs with no way to
  allow just one. It can only be turned off as a whole, in Windows Security > App &
  browser control. That lowers the PC's protection for everything, and some versions of
  Windows can't turn it on again without being reset. If it is on, we suggest that you
  leave it on and wait for a signed zeroemu, or use another PC.

## 4. Start Android

Open `zeroemu.exe`. It shows your devices, none at first: click **New Device**, then
**Create**, and **Start**. The home screen takes about 40 seconds.

- The bar above the phone has its buttons, and ☰ opens a menu with everything else.
- The list stays as a device starts, so you can start another: each has a window, data and
  an adb serial of its own. **New Device…** and **Start Device** in ☰ do it from a running
  device. This is new, and hasn't been tried on a PC yet.
- Closing a device's window saves its data and brings the list forward.

The ☰ menu shows each control's shortcut (F11 for full screen, for one), and the README says
[what the window does](../README.md#usage). In a terminal, `.\zeroemu.exe` boots Android without the list, and
`.\zeroemu.exe help` lists the options.

## If it doesn't work

In a terminal in zeroemu's folder:

```powershell
.\zeroemu.exe doctor
```

It checks the hypervisor, the SDK, the renderer and the image, and says how to fix what is
missing. When zeroemu was opened from Explorer, what it printed is in
`%LOCALAPPDATA%\zeroemu`: the list's in `zeroemu.log` as a rule, and each device's in
`zeroemu-2.log` and so on. A device's log says which `/data` it has.

## Say how it went

[Open an issue](https://github.com/zeroemu/zeroemu/issues/new/choose) with what
`.\zeroemu.exe doctor` prints, whether it worked or not. It names your processor and
graphics card, which is what we most need to know. It also shows your user folder's path;
edit that out if you like.
