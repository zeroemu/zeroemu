# Developing zeroemu

Building from source, the tests, the development commands, and every debugging
variable. [CONTRIBUTING.md](../CONTRIBUTING.md) has the rules for pull requests, and
[INTERNALS.md](INTERNALS.md) says how each part works.

## Building

Requires Rust 1.89+ (`File::try_lock` needs 1.89) and, on macOS, the Xcode Command Line
Tools (`xcode-select --install`): the linker and macOS SDK for zeroemu, and clang to build
the test guests.

```sh
cargo build --release
codesign -s - -f --entitlements entitlements.plist target/release/zeroemu
```

On macOS, `cargo run` signs the binary with the `com.apple.security.hypervisor`
entitlement (see `scripts/macos-runner.sh`, the runner `.cargo/config.toml` sets);
without it the VM cannot be created. `cargo build` relinks the binary and drops the
signature, so after a plain `cargo build`, sign it again as above. `cargo test` goes
through the same runner, so test binaries are signed too.

On Windows, enable the "Windows Hypervisor Platform" optional feature. From
a Mac, check that the Windows build still compiles with:

```sh
rustup target add x86_64-pc-windows-msvc
cargo check --release --target x86_64-pc-windows-msvc
```

To try it on a Windows PC (x86_64, Windows 10 or 11), build it on the Mac with
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw/releases), which the PC then
doesn't need, nor Rust:

```sh
LLVM_MINGW=<llvm-mingw>/bin scripts/build-windows.sh
```

and copy `target/windows` to the PC. There, turn the feature on once, in PowerShell as
administrator, and restart Windows:

```powershell
Enable-WindowsOptionalFeature -Online -All -FeatureName HypervisorPlatform
```

`scripts/build-windows.sh --zip` builds only the download that a release has.

Then, in the copied folder, run the unit tests and the x86_64 guests:

```powershell
powershell -ExecutionPolicy Bypass -File test-windows.ps1 -Exe zeroemu.exe -Guests guest -UnitTests zeroemu-tests.exe
```

To boot Android there, install the SDK's `emulator` and
`system-images;android-36.1;google_apis_playstore;x86_64` packages, and run `zeroemu.exe`.
`ZEROEMU_SAVE_FRAMES=<file.bmp>` keeps the newest frame shown in a file, at most one a
second, and `ZEROEMU_SAVE_WINDOW=<file.bmp>` the whole window, with its bar and frame. Both
work over ssh too, where the window is on no screen. `ZEROEMU_LIST_SNAPSHOT` (below) draws
the list of devices and its forms there too, in one look. Windows's Smart App
Control blocks an unsigned `zeroemu.exe`.

## Running programs and inspecting images

Besides booting, zeroemu runs single Linux programs, static or from an image, and reads
images without running anything:

```
zeroemu [--system <img>] [--strace] [--display] <program> [args...]
zeroemu --system <img> --ls <path> | --cat <path>
zeroemu --gpu-selftest
```

```sh
./scripts/build-guests.sh                 # static Linux test binaries (arm64 + x86_64)
cargo run -- target/guest/smoke_aarch64 alpha beta
cargo run -- --strace target/guest/hello_aarch64

IMG=~/Library/Android/sdk/system-images/android-36.1/google_apis_playstore/arm64-v8a/system.img
cargo run --release -- --system $IMG /system/bin/toybox ls -l /apex/com.android.art/bin
cargo run --release -- --system $IMG /system/bin/sh      # Android's mksh, reading stdin
cargo run --release -- --system $IMG --ls /system/bin    # inspect the image without running anything
cargo run --release -- --system $IMG --cat /system/build.prop
cargo run --release                                      # boot the tested image in a window
```

`--display` gives a program run the GPU and a window, as a boot has. `zeroemu
--gpu-selftest` checks the renderer and window alone, in the frame `--frame` and
`--no-punch-hole` say. With `ZEROEMU_INPUT_FIFO` set, its window stays open until it is
closed, and takes the FIFO's lines, so that frames and sizes can be looked at without a boot.

For a boot, `--push <host file>:<guest path>` copies a file into the booted device
(e.g. into `/data/local/tmp`) and `--run "<cmd>"` runs a shell command once
SurfaceFlinger is up, its output on stderr. `ZEROEMU_BACKGROUND=1` opens the window
behind other windows without taking focus, which the boot tests use.

## Tests

| Command | What it does | Needs |
|---|---|---|
| `cargo test --release` | Unit tests: the image readers (EROFS, ext4, zip, inflate, LZ4), page tables, the page cache, tmpfs, the SELinux policy parser, DNS, netlink and more. They don't create a VM | Any Mac that builds zeroemu. Tests that read an SDK image skip when the tested image isn't installed |
| `scripts/build-guests.sh` | Builds the static Linux test programs in `guest/` for arm64 and x86_64, with the host clang and the `rust-lld` that ships with rustup (no Linux toolchain needed) | Xcode Command Line Tools |
| `scripts/test-guests.sh` | Builds and signs zeroemu, builds the guests, and runs each one under zeroemu, with 4 KB pages and then with 16 KB ones | Apple Silicon |
| `scripts/test-android.sh [system.img]` | End-to-end checks against a real image: runs bionic's dynamic linker, toybox and mksh from it | Apple Silicon and an SDK image: by default the tested one, in the SDK found as zeroemu finds it (`ANDROID_HOME`, `ANDROID_SDK_ROOT`, then `~/Library/Android/sdk`). Its expected outputs are the tested image's |
| `scripts/test-net.py` | zeroemu's host connections, which adb uses, from the host side | Apple Silicon, a signed `target/release/zeroemu` and the guests |
| `scripts/test-tcp.py` | Guest sockets against real servers on the host, reached through 10.0.2.2 | Apple Silicon, a signed `target/release/zeroemu` and the guests |
| `scripts/test-controls.sh` | Boots the tested image (its window behind others, `/data` in a scratch file), does each of the window's device controls through `ZEROEMU_INPUT_FIFO`, and checks with adb what Android did. Some go the way a user's would, as Device menu items, toolbar items, shortcuts and a click on a turned screen. The frames, the punch hole and the window's sizes are checked by what the window says it shows, and by the hole, corners and status bar Android has. Screenshots are compared with Android's own `screencap`. Ends with Quit, which must save `/data` and exit 0 | The same as `test-adb.sh` |
| `scripts/test-video.sh` | Boots the tested image and plays the numbered clips in `scripts/video` (H.264, HEVC, VP9) in Google Photos. The frame numbers read off the buffer the window shows, and off Android's `screencap` running beside it, must only go up: an old buffer shown again or a clip that doesn't play fails it | The same as `test-adb.sh`; Photos, which the Google Play images have |
| `scripts/test-devices.sh` | Boots two named devices of the same image in a scratch store and uses adb to check that each keeps its own `/data` across boots, and that a wipe clears it; and that a place chosen in the window is saved in device.ini and reaches Android's GPS (Maps asks for it), that one saved there while the device runs moves it, and that it starts there next time | The same as `test-adb.sh`; Maps, which the Google Play images have |
| `scripts/test-several.sh` | Opens the built `zeroemu.app` on a scratch store, behind other windows, and starts two devices from its list, through `ZEROEMU_LIST_FIFO`. Checks that both boot at the same time with the list still there, that no window covers another, that each has its own adb serial, `/data` and log, that one runs on as the other stops and the list closes, and that in a device's menu bar New Device reaches the list (its form isn't opened) and Start Device starts one | The same as `test-adb.sh`; `scripts/build-app.sh` first, and room for two devices |
| `scripts/test-checkpoints.sh` | Boots the tested image with `/data` in a scratch file and a checkpoint every 10 seconds, writes to `/data` over adb, and kills zeroemu with SIGKILL once a checkpoint has been taken since; the next boot must have what was written. Then a clean exit must save the file and delete the log, and a kill on top of that saved file must leave the next boot the log's checkpoint | The same as `test-adb.sh` |
| `scripts/test-adb.sh` | Boots the tested image (ephemeral, its window behind others) and uses real adb against it: shell, logcat, push and pull, shared storage, screencap, input, install, reconnecting, and a key adbd doesn't know being refused | Apple Silicon, a signed `target/release/zeroemu`, and the SDK with `emulator`, `platform-tools` and the image (`IMG` picks another). With build-tools, a platform and a JDK it also installs a small debuggable app from `scripts/sdtest`, and checks `run-as` with it, and that only the copy of it with the INTERNET permission can use the network |

`ZEROEMU_TEST_IMAGE=<system.img>` picks the image the unit tests read. Without it, they
read the tested image from the SDK zeroemu finds, and skip when it isn't installed. An
image named by `ZEROEMU_TEST_IMAGE` must be one zeroemu can open: the tests fail, rather
than skip, on one it refuses (one older than Android 10, for example).

GitHub's macOS runners have no nested virtualization, so CI runs only the build, a
check with Rust 1.89 (the `rust-version` in Cargo.toml), clippy, the unit tests, the
guest build and the Windows compile check. Everything that
creates a VM runs on a developer's Mac.

## Android's log

Android log records (`liblog`, i.e. `ALOGI` and friends) print to stderr as
`<secs since start> <pid> <tid> <prio> <tag>: <message>`; `ZEROEMU_LOG=<V|D|I|W|E|F|S>`
sets the lowest priority shown (by default `W` for a boot and `I` for a program run;
`S` silences them). zeroemu.app's default is `S`, except for init's `/dev/kmsg` records,
which print from `W`: its log is a file, and the rest of Android's log would grow it by
thousands of lines a minute. zeroemu's own notes for its developers print only when it
is `I` or more verbose.

## Debugging variables

Tracing:

- `ZEROEMU_STRACE=1` (or `--strace`) logs every syscall (`ZEROEMU_STRACE=<name>`:
  only of programs whose path contains it).
- `ZEROEMU_NO_VDSO=1` gives arm64 programs no vDSO, so their `clock_gettime`,
  `gettimeofday` and `clock_getres` calls are syscalls again, which `ZEROEMU_STRACE`
  logs and `ZEROEMU_SYSCOUNT` counts. With the vDSO they never leave the VM.
- `ZEROEMU_BINDER_TRACE=1` logs every binder transaction.
- `ZEROEMU_BINDER_RING=1` keeps each thread's last binder events, ioctls included, and
  prints them when its process is killed by a signal.
- `ZEROEMU_FD_TRACE=<name>` logs every descriptor added to or removed from the tables
  of programs whose path contains it.
- `ZEROEMU_NET_TRACE=1` logs each network socket call and where connections go.
- `ZEROEMU_SCHED_TRACE=1` logs each change in a thread's host priority.
- `ZEROEMU_SENSOR_TRACE=1` logs the rates the sensors HAL asks for.
- `ZEROEMU_DAC_LOG=1` logs every file permission refusal: the process, its ids and
  groups, the syscall, the path, and the mode and owner that refused it (or the rule:
  sticky directory, owner only, a missing capability).
- `ZEROEMU_FAULTLOG=1` reports every fault that raises a signal, handled or not
  (`ZEROEMU_FAULTLOG=0x<address>`: only faults at that address).
- `ZEROEMU_LATEWAKE=1` reports a poll, select, epoll or futex wait that only its
  fallback timeout (30 s) ended: readiness, a signal or an ask for the thread's vCPU
  that no wakeup announced. Such waits work, but only as fast as that timeout.
- `ZEROEMU_TRACE=<file>` writes Android's own trace markers to a host file, each with the
  guest's monotonic time, pid and tid, with zeroemu's GPU ioctls on the guest thread that made
  them; turn Android's tags on with `ZEROEMU_PROPS=debug.atrace.tags.enableflags=0x86e`
  (graphics, input, view, window and activity managers, HALs). Tracing slows the guest
  little enough to measure frames with it.

Stuck or busy guests:

- `ZEROEMU_WATCHDOG=<secs>` forces a stuck guest out of the VM and dumps its registers.
- Fatal faults print a backtrace as library+offset, and writes to `/dev/kmsg` (where
  `servicemanager` and `init` log) appear on stderr.
- `ZEROEMU_DUMP=<secs>` prints, every that many seconds, each guest thread with the
  syscall it is in, for how long, and its backtrace; `kill -USR1` on zeroemu prints one
  such dump at any time (without backtraces unless `ZEROEMU_DUMP` is set).
- `ZEROEMU_SYSCOUNT=1` adds to each thread dump what each thread has called since the
  last, which finds a thread in a loop: send `SIGUSR1` twice, a few seconds apart. From
  the second dump on, `[exits]` lines also give the exits from the VM per second since
  the last dump, by kind (syscalls, page faults, kicks) and by syscall, the share of
  a core that page faults took, and the TLB flushes run in the guest, by what they
  covered and by why translations went stale.
- `ZEROEMU_MEMSTAT=1` adds to each thread dump where memory has gone, by kind and by file.
- `ZEROEMU_RSS_CHECK=1` checks each process's count of resident pages, which
  `/proc/<pid>/stat`, `statm`, `status` and `oom_score` and `getrusage` report, against a
  walk of its page tables, at each read of it and when the address space goes. It prints
  any difference, and at the first check and every thousandth how many differed.
- `ZEROEMU_WAKE_STATS=1` adds the keys that woke the most to `ZEROEMU_GPU_STATS=1`'s
  line, and prints where a key that wakes over a hundred threads at once is announced
  from.

Behaviour:

- `ZEROEMU_CHECKPOINT=<secs>` leaves that long between checkpoints of `/data` (30 by
  default; 0 for none while zeroemu runs, though an exit still takes one into a log it
  went on with). At `ZEROEMU_LOG=I`, each says how much it wrote and how long guest code
  stopped for it.
- `ZEROEMU_PAGE_SIZE=16384` shows programs 16 KB pages whatever the image (4096 for 4 KB
  pages). Without it, an image built for 16 KB pages gets them and others 4 KB.
- `ZEROEMU_DAC=0` turns file permissions off altogether, as before zeroemu had them,
  to tell whether one is behind a failure.
- `ZEROEMU_PROPS="name=value ..."` adds Android properties at boot (`ro.lmk.debug=true`
  makes `lmkd` say what it decides).
- `ZEROEMU_INPUT_FIFO=<path>` takes lines from a host FIFO as if from the window,
  for tests that must not touch the host's mouse: `down X Y`, `move X Y`, `up X Y`,
  `wheel X Y DX DY` (0 to 1 across the display), `key CODE 1|0` (Linux key codes, on
  the keyboard), `button CODE 1|0` (on the device's buttons: Back 158, Home 172, recent
  apps 580, volume up 115 and down 114, mute 113, Power 116, sleep 142, notifications
  204, screenshot 99), `usage USAGE CODE 1|0` (a button sent with a HID usage in hex:
  `usage 0x0c019f 579 1` presses Settings), `resize W H` (the window's content, in
  points), `shot PATH`, which writes the frame on show as a BMP, and `window`, which
  prints the window's number (for `screencapture -l`) and what it shows: its size and
  place, the screen's in it, the scale, and the size, frame and hole chosen. For the window's
  device controls (src/gpu/controls.rs): `action NAME` does what the control does
  (`back`, `home`, `recents`, `notifications`, `settings`, `volume-up`, `volume-down`,
  `mute`, `power`, `lock`, `power-menu`, `rotate-left`, `rotate-right`, `screenshot`,
  `android-screenshot`); `menu Menu/Item` chooses a menu bar item by its titles
  (`menu Device/Recent Apps`, `menu zeroemu/Quit zeroemu`, and in a submenu
  `menu Device/Location/City Run`), one for the key window (`menu Window/Zoom`) going
  to the device's window, which behind other windows isn't key;
  `location off|LAT,LON|PRESET` moves the device as Device > Location does, but
  without saving it in device.ini (`location 28.6129,77.2295`, `location
  freeway-drive`; the presets' ids are in src/location.rs); `toolbar NAME` clicks a
  toolbar item, named as the actions are, and `toolbar NAME/Item` chooses an item of a
  toolbar item's menu (`toolbar location/City Run`); `keyeq MODS KEYCODE CHARS` types a
  key into the window with modifiers (`cmd`, `shift`, `alt`, `ctrl` joined by `+`, or
  `none`), its Mac key code and its character (or `up`, `down`, `left`, `right`), so
  that a shortcut takes a real key's route; `click U V` clicks the picture in the window at
  U and V from 0 to 1 from its top left, as shown, so that a click on a turned device
  takes a real one's route. `toolbar NAME` finds only items in the toolbar as it is,
  customized or not. The FIFO must exist before zeroemu starts.
- `ZEROEMU_SCREENSHOTS=<dir>` saves the window's screenshots there rather than where
  the Mac saves its own.
- `ZEROEMU_LIST_FIFO=<path>` works zeroemu.app's list of devices
  (src/gpu/window_macos/list.rs) from a host FIFO, for tests that must not touch the
  host's mouse: `new NAME` makes a device of the tested image (or the first that
  boots), `start NAME` starts one as Start does, `menu Menu/Item` chooses an item of its
  menu bar, and `quit` closes the list. With
  `HOME` set to a scratch folder, the devices are the test's own; with the FIFO, an
  empty list doesn't open New Device by itself. A list reopened when a device's window
  closes gets the same variables, so the next lines go to it. The FIFO must exist
  before the app opens.
- `ZEROEMU_LIST_SNAPSHOT=<dir>` draws the list of devices and the form making one, in
  light and dark, into PNGs in that folder without showing them, then exits: for
  looking at their layout without a screen.
- `ZEROEMU_BACKGROUND=1` opens the window behind other windows without taking focus.
- `ZEROEMU_NET=1` gives a program run (not a boot) the network interface;
  `scripts/test-guests.sh` turns it on only for the guest that expects one.

Graphics:

- `ZEROEMU_GFXSTREAM=<path>` loads the renderer library from this path rather than
  from the SDK. `ANGLE_DEFAULT_PLATFORM` overrides ANGLE's backend (Metal by default).
- `ZEROEMU_GPU=fake` is an in-memory virtio-gpu with no renderer and no window, which
  the guest tests use.
- `ZEROEMU_GPU_FEATURES="Name:enabled,..."` overrides the renderer features zeroemu
  asks for (by default `Minigbm:enabled`, as the guest's gralloc is minigbm).
- `ZEROEMU_GPU_STATS=1` prints the display's frame rate every five seconds (and black
  frames, when frames are read back); the line also says how many sleeping threads
  events woke, how many vCPUs were made, how often a thread waited for one, and how
  many calls waited for the renderer's one thread (`virtio-gpu`), each second, and how
  many vCPUs are in use and how many of their holders are asleep. It ends with what the
  guest holds of the GPU: resources and their size, handles, dma-bufs, contexts and
  framebuffers, and any resource still attached to a context the renderer has
  destroyed; one an attach or detach is holding in the renderer just then is left out
  and counted as busy, and if the device is held just then, the line ends with
  "device busy" after the dma-bufs. With `ZEROEMU_MEMSTAT=1` the thread dump has the
  same counts.
- `ZEROEMU_DRM_TRACE=1` logs GPU ioctls, transfers and fences.
- `ZEROEMU_GPU_LOG=<S|E|W|I|D>` sets how much of the renderer's own log shows, from
  nothing (`S`) to everything (`D`). By default its errors show during a boot.
- `ZEROEMU_READBACK=1` reads each frame back for the window to draw, as zeroemu did
  before the renderer drew into the window itself, and `ZEROEMU_GPU_SERIAL=1` sends
  every GPU call through one thread again.
- `ZEROEMU_SAVE_FRAMES=<dir>` (with `ZEROEMU_READBACK=1`) and `ZEROEMU_DUMP_RES=<dir>`
  save displayed frames and GPU buffers as raw pixels.

Tests:

- `ZEROEMU_TEST_IMAGE=<system.img>` is the image unit tests read.

[PERFORMANCE.md](PERFORMANCE.md) says how memory, CPU and frame times were measured.
