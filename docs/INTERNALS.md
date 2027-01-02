# How zeroemu works

This is the long version of the README's "How it works". It says how each part
works and where it is in the source. For building, tests and debugging aids, see
[DEVELOPMENT.md](DEVELOPMENT.md); for what is missing, [KNOWN-GAPS.md](KNOWN-GAPS.md);
for memory, CPU and frame-time measurements, [PERFORMANCE.md](PERFORMANCE.md).

## The idea

The Android Emulator boots a complete virtual phone: a Linux kernel, virtual
devices, and a GPU command stream forwarded to the host. zeroemu instead runs
Android's unmodified Linux binaries directly on the host CPU inside a minimal
hardware VM, and implements the Linux kernel ABI in Rust on the host side. It
is the same idea as Fuchsia's Starnix, aimed at desktop OSes.

```
 guest (EL0 / ring 3)        Android binaries: init, servicemanager, ART, apps…
 ─────────────────────────── syscall / fault = VM exit, no guest kernel
 kernel (src/kernel/)        Linux personality in Rust: processes, threads, fds,
                             pipes, futexes, signals. Host-OS independent.
 mm (src/mm.rs, paging.rs)   per-process page tables we own, filled on page faults
 vfs (src/vfs.rs, android.rs) Android's mount namespace, built from the SDK image
 image (src/image/)          GPT → super (LP) → EROFS/ext4, APEX zips, LZ4, inflate
 hv backend (src/hv/)        hvf.rs: Hypervisor.framework (macOS, arm64)
                             whp.rs: Windows Hypervisor Platform (x86_64)
 host                        macOS / Windows
```

The guest ISA always matches the host CPU, so guest code runs at native speed:
arm64 Android on Apple Silicon Macs, and x86_64
Android on x86_64 Windows PCs. There is no backend for Windows on ARM, and none for
Intel Macs (Hypervisor.framework's x86 interface would need one of its own).

## Milestones

| Milestone | State |
|---|---|
| M0: kernel-less VM, static ELF, basic syscalls (macOS) | done |
| M0: Windows Hypervisor Platform backend (x86_64) | done: runs the guest tests on Windows 11 (Ryzen 5 PRO 5650U) |
| M1: Android's own `linker64`, `toybox`, and `mksh` straight from an SDK `system.img` | done (macOS, Android 16 image) |
| M2: demand paging, threads, futex, `fork`/`execve`/`wait4`, pipes, signals | done (macOS, Windows) |
| M3: binder, `servicemanager`, property service, `logd`, `init` | done (macOS) |
| M4: SurfaceFlinger, with Android's graphics stack unmodified on a virtio-gpu device backed by the Android Emulator's gfxstream renderer | done (macOS) |
| M5: zygote, ART, `system_server`, launcher, apps | done (macOS): Android 16's Pixel launcher in the window, and boot complete about 17 s after start on a first boot and about 12 s after that |
| M6: input from the window | done (macOS): mouse as touch, scroll as a finger drag, keyboard; Chrome and Play Store open and draw from a tap |
| Network | done (macOS): Android validates the network, Chrome loads sites over HTTP, HTTPS and QUIC, and `adb forward` and `reverse` work. See [the network](#the-network) for what a network with no packets can't do |
| Shared storage | done (macOS), as a stand-in for MediaProvider's FUSE daemon: vold mounts the emulated volume, `/sdcard` has its standard directories, `adb push`/`pull` work there, and apps get their `Android/data` directories. See [shared storage](#shared-storage) |
| Smoothness | in progress: the renderer draws straight into the window, and one app's GL stream no longer waits on another's. See [PERFORMANCE.md](PERFORMANCE.md) |
| Windows | boots Android 16 to the home screen in a phone's frame, with touch, wheel, keyboard and the Mac's controls, on the one PC tried (AMD, Windows 11). What it lacks is in [KNOWN-GAPS.md](KNOWN-GAPS.md) |

## Reading the system image (M1)

M1 reads the image directly; nothing is extracted to disk. The chain is
`system.img` (GPT) → `super` (dynamic partitions) → EROFS with LZ4 → `.apex`
zip (CRC-checked) → `original_apex` (deflate, for compressed APEXes) → ext4
payload, mounted at `/apex/<name>` on first use. A program launch takes ~50 ms.

The logical partitions themselves (system, vendor, system_ext, product,
system_dlkm) are EROFS or ext4, whichever their superblock says (`open_fs`); the
Google Play images for Android 15 and 16 are EROFS, most others ext4. The same ext4
reader opens APEX payloads.

## Processes, memory and signals (M2)

M2 gives each process its own page tables (39-bit VA on arm64, 48-bit on
x86_64), built by `mm` and populated on page faults, so bionic's 8 GiB
allocator reservation costs nothing until touched. Each guest thread runs on
its own host thread with its own vCPU; `fork` copies the address space, and
signals use Linux-compatible frames, so mksh pipelines, `$(...)`, background
jobs, `trap`, and `kill` all work. 40 rounds of `$(ls /system/bin | wc -l)`
(120 processes) take ~1 s.

Guest frames and page tables are 4 KB. For an image built for 16 KB pages (its
product partition's `ro.product.page_size` says 16384, or failing that its SDK tag
contains `ps16k` or `SystemImage.TagId` has `page_size_16kb`) programs see 16 KB
pages, as on Android's own x86_64 16 KB emulator kernels, which emulate the page
size the same way: `AT_PAGESZ` and `androidboot.hardware.cpu.pagesize` say 16384,
and what `mmap`, `munmap`, `mprotect`, `madvise`, `mremap`, `msync`, `mlock`,
`mincore`, `brk` and userfaultfd take or give is aligned and rounded to 16 KB
(`AddressSpace::page_size`, `mm::program_page_size`), as are pipe sizes and tmpfs's
`size=` and quota. A fault fills the whole 16 KB page, so what `/proc` counts and
`mincore` shows are whole pages, as on a device, but for a file's frames that the
file has nothing for yet or that would first have to be read in, which come in with
faults of their own (`AddressSpace::fill_program_page`); resident counts are the
frames present, rounded down to whole pages. Copy-on-write still copies 4 KB at a time. `/proc/vmstat` and `/proc/zoneinfo` count in 16 KB pages too, since
lmkd compares MemFree, turned into pages by `getpagesize()`, with zoneinfo's
watermarks. `ZEROEMU_PAGE_SIZE=16384` runs any guest that way (the test guests run under
both). The vDSO's image and the signal page are on 16 KB boundaries whichever size
programs see, and `[vvar]` is the page right below the image, with the clock data
in its last 4 KB, where `vdso.lds` puts it.

## IPC and system services (M3)

M3 so far adds the IPC Android's system services stand on: `eventfd`,
`epoll`, `timerfd`, `signalfd`, Unix sockets with `SCM_RIGHTS`, tmpfs
(`/dev`, `/data`, `/tmp`, …) with `MAP_SHARED` and `memfd` (with its seals), `/proc`, `/sys`,
a permissive selinuxfs built from the image's CIL policy, the property area
and property service (as init provides them), a binder driver, and logd's
sockets. Android's own
`servicemanager` runs, and `service list` / `service check` talk to it over
binder. Every process's liblog output is printed to stderr, and Android's
`logcat` (dump, stream, `-c`, `-g`) reads it back from the kernel's buffer.
Path-bound Unix sockets are `S_IFSOCK` nodes, as on Linux (`ls -l
/dev/socket` lists the kernel's own services), so init can unlink them and
bind its own; once the real logd owns `/dev/socket/logdw`, the kernel still
prints what it receives.

SELinux is permissive: selinuxfs, process and socket contexts, and exec
domain transitions follow the image's CIL policy (with file labels from
the images' xattrs), but no access is ever denied.

## Booting and the window (M4 to M6)

`--boot` (the default when no program is given) runs Android's own `init` in a
window. It needs the Android Emulator installed: zeroemu loads its GPU renderer,
`libgfxstream_backend`, from the SDK (or `ZEROEMU_GFXSTREAM=<path>`), with the SDK's
ANGLE on Metal underneath (`ANGLE_DEFAULT_PLATFORM` overrides). The SDK is looked for
in `ANDROID_HOME`, then `ANDROID_SDK_ROOT`, then the default location
(`~/Library/Android/sdk` on macOS, `%LOCALAPPDATA%\Android\Sdk` on Windows).
`--headless` opens no window and gives the guest no GPU, so the boot stops at
SurfaceFlinger, which needs one: it never reaches the home screen.

Android's graphics stack runs unmodified on a virtio-gpu device, as in the Android
Emulator's virtio-gpu mode: the guest's gralloc is minigbm, and its GLES and Vulkan
calls are encoded by the image's own gfxstream guest libraries and decoded by the
renderer on the host. The display is one panel of a fixed size and density
(gpu::Display, 1080x2400 at 420 dpi by default), whatever the window's size: the KMS
mode and the renderer's framebuffer are that size. The renderer draws each frame into
the window itself, scaled to fit as the Android Emulator does, at the screen's real
pixel density. The window keeps the panel's shape, turned as the device is, or its
frame's, as its edges are dragged (NSWindow's contentAspectRatio), and Zoom makes it as
large as the screen holds in that shape, about where it was; full screen, the picture has
bars beside it.

In the window, the mouse is a finger and scrolling drags one (a person's flick
becomes a fling). F1 is Home, Escape is Back, F2 is recent apps. Other keys go to
Android as a keyboard's would, except Command shortcuts that the menu bar uses.

The toolbar and the menu bar's Device menu (src/gpu/controls.rs) press a phone's
buttons on a third input device, keys only, whose name no key layout in the image
matches, so that Android gives it the stock `Generic.kl`. That layout has the keys
the image's own `qwerty2.kl` lacks: Mute, Notifications and Android's screenshot,
and Settings as a HID usage. Rotating turns the phone: the accelerometer that zeroemu
serves to the image's sensors HAL reads the new way, Android turns its screen as it
would on a phone, and the window shows the panel turned. The renderer turns the frame
as it draws it (gfxstream's setupSubWindow rotation), and clicks are turned back onto
the panel, as Android expects. Quit stops the device as closing the window does, so
that `/data` is saved.

On Windows the window has no frame of the system's, and no menu bar to put things in. It is
one bitmap with transparency (src/gpu/window_windows/draw.rs): a bar with the title and
buttons, and the phone. src/gpu/skin.rs says where each part is and what a press on it is
for, and scales the pictures. A new frame redraws only the screen's part of it, about 2.5 ms
at a usual size on the PC tried. The menu (menu.rs) has what the Mac's menu bar has. On the
full screen the bitmap is the whole screen, black around the phone, with the bar drawn over
the phone while it is out. Which buttons the bar has is in `window.ini`, beside the devices.

The list of devices and the forms (list.rs, dialog.rs) are Windows' own controls. What the
form that makes a device offers, and what is typed in it as a device's settings, is
src/gpu/form.rs, which the Mac's list uses too. `zeroemu.exe` is a console program: one with
a console to itself was opened from Explorer, and then it lets the console go, writes to
its log and shows the list (src/app.rs).

A process runs one device, as Hypervisor.framework gives it one VM. So the list, on either
system, starts each device in a zeroemu of its own (`app::start_device`), and several run at
once with nothing shared but files: the device's `/data` and its lock, by which the list
knows that it runs; `zeroemu-list.lock`, held by the zeroemu that shows the list, by which a
device whose window closes finds it; `zeroemu-new-device`, by which a device's New Device
asks the list for its form; and `zeroemu-windows.lock`, where each window's place on
the screen is written as it opens, so that two devices started together don't take the same
one (src/gpu/place.rs). Each zeroemu opened as an app locks a log of its own.

A phone's frame (Device > Frame) is a picture of the phone from the front, with nothing
where its screen is, in a layer over the renderer's view (src/gpu/window_macos/frame.rs).
The window has no background of its own then, so it has the phone's outline and shadow,
and the phone's body moves it. The picture is only ever scaled, never stretched: the
phone keeps its shape. The panel, which has one size for as long as the device runs, may
have another. Android then uses the largest part of it that has the phone's
(Frame::part), as wide as the panel or as tall, so that its pixels stay the panel's: `wm
size` says how large, and Android puts it in the panel's middle and takes touches there.
The renderer still draws all of the panel, and a mask on its view leaves the part
(frame.rs). The hole is part of the picture; without it, those pixels are cleared. The
window keeps the size chosen for it (Window > Physical Size and the three after it), and
works it out again when it turns, gets another frame or goes to another of the Mac's
screens.

Android has the hole and the corners from its resources, which overlays go over, as the
emulator's own do for its skins. zeroemu makes them in the device: the image has some
for most of the Pixels but none for the Galaxies or the Pixel 10a, and those are in the
pixels of the phone's own screen and always have the hole. It sets the property
`vendor.zeroemu.cutout`: the image's `qemu-props` asks for a list of properties over the
qemud `boot-properties` pipe and sets each it gets, and as zeroemu never ends the list,
it can send one whenever the frame changes. An init script then runs
src/kernel/cutout.sh as root, which makes the overlays with `cmd overlay fabricate` and
turns them on: the hole's outline and the rectangle around it, the status bar's heights,
the corners' radius, and how far in SystemUI starts the status bar's clock, which would
be under a round corner otherwise. The status bar is twice as high as the hole's middle
is down, as Google has it on its Pixels but the 9a and 10a, whose bar is a little lower.
The same property has the part of the panel to use, and the script says `wm size`. Android
remembers that in `/data`, so the script keeps a list of what it said there
(`/data/local/zeroemu.sizes`), and takes back only a size on it, not one of the user's own.
Android makes the hole and corners smaller by as much as the part is smaller than the
panel, from the panel's left edge, so they are given larger, and the hole further right.
Since Android 14 that command makes no dimensions, so the script makes a whole number,
and changes its type in the overlay's file before it turns the overlay on; then the
checksum in the file, so that Android makes its index of it again. Before Android 14 it
takes no strings, which the hole's outline is, so the script only sets the size there.
Android drops such overlays when `system_server` starts, so init runs the script each time
zygote does.

Device > Location (src/location.rs) is what the GPS reports. The image's GNSS HAL
(android.hardware.gnss-service.ranchu) opens the qemud `gps` service through
libqemupipe, as the sensors HAL opens `sensors`, and reads NMEA sentences from it.
zeroemu sends a `$GPGGA` and a `$GPRMC` four times a second, with nothing before them,
as the Android Emulator's gps service is a serial line that qemud doesn't frame. Not
once a second: the HAL passes a fix on only when the interval an app asked for has
passed since the last, so fixes a second apart that arrive a little early are dropped. With the
location None it sends nothing, and Android keeps the last fix it had, as a phone
with no sky in view does. A route is followed at its speed, heading along the leg it
is on, and starts again from its beginning when chosen.

A device's location is its device.ini's `location=` (src/devices.rs), and stays with
it while it runs, both ways (devices::follow_location): the device booted with
`--device`, or the one zeroemu.app's list makes of a terminal boot's `/data`, then or
while it runs, and only in the zeroemu that holds the `/data`'s lock, as a second one
on it keeps nothing. What the Location menu, or the toolbar's Location button that
opens it, chooses is saved there, so the device starts there next time. zeroemu reads
device.ini once a second, and when its location is not the one it last read or wrote
there, which is what Edit… in zeroemu.app's list does while the device runs, the device
goes there. The device moves and device.ini is read or written under one lock, so that
the two can't cross. The frame, the hole and the window's size chosen in the window are
saved there the same way (`frame=`, `punch-hole=`, `size=`), but only read when the device
starts.

## Saving /data

A device keeps its `/data` and `/metadata` between boots, in one file per system image
in the user's application data (`~/Library/Application Support/zeroemu/data-<hash>.img`
on macOS, `%LOCALAPPDATA%\zeroemu\` on Windows, `~/.local/share/zeroemu/` elsewhere;
the hash is of the image's full path), saved when the window closes, on SIGINT, SIGTERM
or SIGHUP, or when Android shuts down: `--data <file>` puts it elsewhere, `--ephemeral`
keeps nothing, and `--wipe-data` starts over. A second zeroemu on the same file keeps
nothing, and one that can't read the file moves it aside as `<file>.bad` rather than
saving over it. A second signal while saving exits at once, with status 128 plus the
signal. `--ram <MB>` says how much memory the guest believes it has (4096 by
default, as AVDs do).

Between saves, checkpoints go to a log beside the file, `<file>.log`, about every 30
seconds (`ZEROEMU_CHECKPOINT=<seconds>` between one and the next; 0 for none while
zeroemu runs; src/kernel/checkpoint.rs). While Android runs, the pages of `/data` that
have changed and that nothing maps are written to the log. Then guest code stops for a
moment (`vcpus::Pool::pause`: threads wait at the door into the guest, and those inside
are kicked out), so that `/data` is as it was at one moment: what was done before the moment is there,
and what came after isn't. A system call under way in the kernel goes on: each file is
as it was at one moment of the pause (its size, modification time and pages are taken
together, under the lock its writes and truncations hold), but a call under way that
changes more than one file may show in some and not others, and one copying into a
shared mapping of a file (a `read` into it) may show in part. The pages changed since
are written then, or, if a mapping may still write them, copied and given a place in
the log, which is quicker; and the trees' structure is taken, with where each page is
kept: in the file, unchanged since it was saved, or in the log. Android runs again while
the copies and that structure are written to the log and synced, and then a header
naming it, in the other
of the log's two header pages than the last checkpoint's: a header half written leaves
the one before. Pages of `/data` that leave memory go to the log too, rather than to a
scratch file, and nothing in the log is written over: a place given up is used again
only once a checkpoint begun after that is written (`pagecache::Log`). A page a shared
mapping may write is written at every checkpoint, since nothing says when it changes;
only mappings of a file opened for writing count.

At boot, a log whose newest checkpoint was taken against the file there now (its device
and inode numbers, length and modification time) is what `/data` starts from, and
zeroemu says so. Only the newest: once it was written, the places an older one named
were free to be used again. A checkpoint that failed to be written keeps its places
until the next is written over its header, since that header may have reached the disk
anyway. Exiting cleanly stops guest code the same way, for good, takes a last
checkpoint, then saves the file and, once the new file's name is synced to the disk,
deletes the log (on Windows, where that can't be known, the log stays); a log left by an exit that didn't get that far was taken against the
file before, and is passed over. If guest code doesn't stop within 5 seconds, nothing
is saved, and the next boot starts from the last checkpoint. At boot the log is synced
before any of its places is used again, as the newest checkpoint may have reached only
the host's memory. A log whose newest checkpoint can't
be read whole is moved aside as `<file>.log.bad` (or `.bad.1` on, never over another
file), or left alone if it can't be, and `/data` is the file's. zeroemu writes over or
deletes `<file>.log` only if it is a log of its own, as a header page in the open file
says, and makes a new one only where there is no file. Another file there, a link, or
one whose owner can't be read is left alone, and there are no checkpoints.

## adb

Host `adb` finds a booted device as it finds an emulator, as `emulator-5554` or the
next pair of ports free. adbd keeps its RSA check, and the key in `~/.android/adbkey.pub`
is offered as `/adb_keys`, so the user's own adb is authorized and no other is. Guest
networking isn't involved. `--adb-port <port>` picks the port and `--no-adb` turns this off.

The ports are on 127.0.0.1 only. zeroemu connects each host connection to adbd's vsock
listener in the guest (`src/kernel/adb.rs`), and tells a running adb server about the
device, as an emulator does.

## The network

A device has a network, as `eth1` at 10.0.2.15 with the name server at 10.0.2.3. It's a
NAT without packets: a guest's sockets and ports are its own, and a host socket appears
only when a connection really goes out. `--no-net` leaves the network out altogether.

10.0.2.2 is the host's loopback for every app on the device, as on the emulator, except
for the adb server and devices' own ports. [KNOWN-GAPS.md](KNOWN-GAPS.md) lists what a
network without packets can't do.

## File permissions

File permissions follow Linux's rules (fs/namei.c, fs/attr.c, mm/mmap.c): search
permission on every directory a path walks through, read and write by open's access mode
(and write for `O_TRUNC`), write and search on the directory to create, remove, rename or
link, the sticky bit, chmod and utimes by the owner, chown by `CAP_CHOWN` (and set-uid and
set-gid dropped as Linux drops them), execute permission and `noexec` mounts for `execve`
and executable mappings, write permission on a socket to connect to it, a descriptor open
for reading to map it and for writing to map it shared and writable (which `mprotect`
can't add later, nor past ashmem's protection mask or a memfd's write seals), the xattr
namespaces' rules, and `CAP_SYS_ADMIN` for device-mapper. Root with its capabilities
passes as on Linux; an app's uid is held to them. `execve` gives a program the
credentials Linux would (fs/exec.c, security/commoncap.c): set-uid and set-gid bits, file
capabilities from `security.capability` (so `run-as` gets `CAP_SETUID` and `CAP_SETGID`),
root's rules, and neither on a `nosuid` mount or under `no_new_privs`; a set-id or
capability-gaining exec sets `AT_SECURE`. A write, truncation or chown takes those
privileges away first, as Linux's file_remove_privs does. zeroemu's own device nodes have the
modes and owners ueventd.rc gives them. `src/kernel/perm.rs` has the shared checks and
says which filesystems they cover.

## Shared storage

Shared storage (`/sdcard`, `/storage/emulated`) is the device's arrangement with the
round trips left out. vold opens `/dev/fuse`, mounts it at `/mnt/user/0/emulated` and hands
the descriptor to MediaProvider, whose FUSE daemon reads FUSE_INIT and answers it, so vold,
StorageManagerService and MediaProvider all see the volume mounted. The mount itself is a
second view of `/data/media` in `/data`'s tmpfs, served by zeroemu directly, so its files are
saved with `/data` and no file operation waits on a guest process. As on a fuse mount without
`default_permissions`, nothing is refused there, chmod and chown change nothing, and what is
created belongs to the daemon's uid, as on the lower filesystem where MediaProvider would make
it. vold's binds of `/data/media/0/Android/data` and `obb`, and zygote's per-app views, work as
on a device; `/data`'s tmpfs keeps ext4's inode flags and quota project ids
(`FS_IOC_SETFLAGS`, `FS_IOC_FSSETXATTR`), which vold sets on each app's directories. See
`src/kernel/fuse.rs`, and [KNOWN-GAPS.md](KNOWN-GAPS.md) for what this leaves out.

## Scheduling

Guest threads take their host priority from what Android says about them: real-time
policies and nice -4 or better count as display work, the `top-app` cgroup as
foreground, nice 10 or worse and the `background` and `dex2oat` cgroups as
background. Background threads take turns on half the cores Android is given or the
Mac has, whichever is fewer (one of two), as a phone would keep them to its little
ones. In line for a turn, a thread that woke from sleep goes ahead of those back from a
slice of running, as Linux's fair scheduler places a waking thread ahead of busy ones,
but not ahead of one that has already waited a slice: threads waking each other in
turn would otherwise keep a busy one waiting for good. A thread whose priority falls
into background while it runs (system_server's threads do around each lock they take)
runs on, if no turn is free, until it blocks or for a slice, as a lower nice on Linux
changes a thread's share of the CPU and not whether it has one that moment; then it is
stopped and waits as background work does. Each fall starts a new slice, so a thread
raised again within one never waits, as on Linux. Before both, a settings thread could wait so
long, each message taking several slices of busy background work, that a setting
changed just after boot wasn't saved for many seconds.

Android is given all of the host's cores unless a device asks for fewer. macOS cannot
keep a thread to some of the cores, so then zeroemu lets no more guest threads run at
once than the device has cores. A thread takes a core on its way into the guest and
keeps it through its syscalls, as on Linux, until it blocks in the kernel, calls
`sched_yield` while others wait, or has had a 10 ms turn while others wait. A core
given up goes straight to the first thread in line, so one that comes for a core
meanwhile cannot take it. Display work is served first: for each display thread in
line, one thread of other work gives its core up at once, and only threads running
guest code are kicked to make way, as one in the kernel makes way when it comes back.
A display thread that has held its core 50 ms while only other work waits, or calls
`sched_yield` then, takes 10 ms turns with the others until it next blocks, so a
display thread that spins cannot shut them out, as Linux's real-time throttling
ensures; one that blocks now and then is display work again each time it wakes.
Display threads taking turns among themselves could still keep other work out, so
once display work has kept other work out for 50 ms more than other work's running
has paid for, the first of it goes first, display work making way after its own 50 ms,
and keeps that core for a 10 ms turn: however busy display work is, other work has
about 10 ms in every 50, as Linux's real-time throttling leaves fair threads a share
of each second, and display work has the rest of the time. Each moment other work
runs as other work pays for five of display work's, counted from when its thread goes
into the guest with the core, so a turn display work takes back at once, as when it
blocks for a moment in a binder call, pays nothing, nor does the Mac's time waking the
thread, nor a binder thread's time serving display work at its urgency. Other work is owed
50 ms at most going into its turn, so a long stretch of display work doesn't make it
go first for as long again afterwards. Only time while
other work waits, and display work waits for a core too or holds them all, counts:
display work on some of the cores leaves other work the others, as Linux throttles
real-time threads only once they take a whole CPU. A thread handed a core looks again
on its way into the guest, as display work that came meanwhile could not stop it
there. A thread waiting for a core keeps its vCPU, which costs far less than destroying it and
making another, unless the hypervisor's vCPUs run short. Every thread takes a
background place, a core and a vCPU in that order, and waits for them only on its way
into the guest, where it holds no kernel lock, so threads cannot deadlock over them.
See `src/kernel/vcpus.rs`.

zeroemu tells macOS its work is user-initiated, so App Nap doesn't throttle it while
its window is covered: a device keeps running in the background, as a phone's apps do
with the screen off. The Mac can still sleep.

## Design rules

- `src/kernel/`, `src/elf.rs`, and `src/arch.rs` must not use POSIX APIs to implement
  what the guest sees. Windows has no `fork`, `mmap`, or signals, so processes, address
  spaces, and file descriptors are implemented inside the runtime and never delegated
  to the host. (The only POSIX calls in `src/kernel/` are behind `cfg(unix)`, for the
  host's own signals: SIGUSR1 thread dumps, and saving `/data` on SIGINT, SIGTERM and
  SIGHUP.)
- Syscalls are decoded through `arch::Sysno`, so one implementation serves both
  the arm64 (generic) and x86_64 syscall tables.
- `mm` owns all page tables. Backends contribute only kernel-window pages
  (trap stubs at `paging::KERNEL_WINDOW`, mapped privileged-only into every
  address space) and enter the guest on the page-table root they are given.
