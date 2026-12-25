# Known gaps

What zeroemu doesn't do yet, or does differently from a phone or the Android
Emulator. [INTERNALS.md](INTERNALS.md) says how each part works.

## Platforms and images

- Only Apple Silicon Macs run zeroemu. Intel Macs have no backend.
- Windows has no window and has never run. The Windows Hypervisor Platform backend
  (x86_64) compiles (`cargo check --target x86_64-pc-windows-msvc`), and the x86_64 side
  of processes and threads (signal frames, TLB shootdown) is written but untested. There
  is no backend for Windows on ARM.
- On Windows, nothing saves `/data` on Ctrl-C or when the console closes.
- One system image is tested, in its 4 KB and 16 KB page-size builds:
  `system-images;android-36.1;google_apis_playstore;arm64-v8a` and
  `system-images;android-36.1;google_apis_playstore_ps16k;arm64-v8a` (Android 16 QPR2
  with Google Play), with emulator 37.1.11 and 37.2.13. The README's supported images
  table lists the rest:
  - Android 17's (`android-37.2` `google_apis_playstore_ps16k`) reaches the home screen
    and passes `scripts/test-android.sh`, `scripts/test-adb.sh` and
    `scripts/test-video.sh`, and has had no more testing than that.
  - Other `arm64-v8a` images are untested, whether their partitions are EROFS or ext4.
    `zeroemu images` says whether zeroemu can read each. One boot of `android-36`
    (Android 16) brought adb up, but its system services never started.
  - Images older than Android 10 (no `super` partition) aren't supported.
  - Under a 16 KB image, zeroemu still keeps 4 KB pages itself and shows programs 16 KB
    ones, as Android's own x86_64 16 KB emulator kernels do. What a program can still
    notice:
    - A write to a page copies 4 KB of it, not 16 KB. In a private mapping of a file,
      the rest of the page still shows what is written to the file afterwards, where
      on a device it keeps what it had; after `fork`, the rest stays shared.
    - `/proc`'s resident pages count a process's 4 KB frames, rounded down to whole
      pages, so they can be fewer than the pages `mincore` says are in memory: parts of
      a file's page that the file has nothing for yet (a hole, or past its end), or that
      weren't read in with the rest, come in only when touched.
    - `statfs`'s block size and `st_blksize` are 4096 on every filesystem and file,
      where Linux with 16 KB pages gives 16384 for tmpfs, `/proc`, pipes and the like
      (`/data`, a device's f2fs or ext4, is 4096 on a device too).
  - x86_64 images can't run on Apple Silicon: the guest's instruction set must be the
    host's.
- zeroemu calls a few of the emulator renderer's internal functions by name, so an
  emulator release other than the tested ones (37.1 and 37.2) can break it. 37.3, on
  Google's preview channel, is untested. One that zeroemu can't find its workaround's
  functions in says so as it starts: a screenshot or recording of a video may then show
  old frames, and so may apps that draw video as a texture.
- There is one display, of the size and density a device is set to (1080x2400 at 420 dpi
  by default). A size or density set inside Android (Settings > Display size, `wm size`,
  `wm density`) is saved in its `/data` and still wins over the device's after an Edit.
- Apps' `DisplayMetrics.xdpi` and `ydpi` come from the renderer's own default, not the
  device's density; `densityDpi` is right.
- CPU cores limit the threads of Android's that run at once, not zeroemu's own (the
  renderer, the network, disk I/O), so a device can use a little more of the Mac.
- A device with two cores can be slow for a minute or two after it starts: Google
  Play services' and system_server's work after boot fills the cores, and an app opened
  then can take a minute to show. Settings, for one, waits on Digital Wellbeing's
  settings provider, whose calls time out after 5 s each then. It did in about one
  start in four. One core nearly always did, so a device has two at least.
- A time zone chosen inside Android lasts until the device next starts, when the
  device's own is set again.
- `--headless` gives the guest no GPU, so a headless boot stops at SurfaceFlinger, which
  needs one. It never reaches the home screen.

## The window

- Command doesn't reach Android as Meta: its key layout for zeroemu's keyboard
  (`qwerty2.kl`) has no Meta key, so Android's Meta shortcuts don't work. Command
  shortcuts that the menu bar doesn't use are sent as the key alone.
- The Power toolbar button and menu item press the button briefly. A long press is
  Android's assistant on this image; Device > Power Menu gives the power menu instead.
- A frame changes how the window looks and what Android has for the hole, the corners and
  the status bar, not which phone Android says it is (`Build.MODEL`).
- A frame of another shape than the device's screen leaves a few of its rows or columns
  unused, or many if the screen is much shorter than a phone's. The panel's size is fixed
  while the device runs: `adb shell wm size` still gives it as the physical size, and a size
  set with that command is replaced when a frame that needs its own is chosen, or the device
  starts with one.
- The Galaxy frames are drawings from the phones' measures: Samsung's own pictures may not
  be passed on. The Pixels' are Google's, from the Android Open Source Project.
- Before Android 14 a device isn't told of its frame's hole and corners, and its apps draw
  under them: `cmd overlay fabricate`, which tells it, takes no strings there.
- A frame's side buttons are only drawn. The toolbar and the Device menu press them.
- Changing the frame or the hole can have Android start an app's open activity again, as
  turning the device does.
- Physical Size is as right as the size the display says it is. One that says none counts
  as having 110 points to the inch. A screen that no phone of the Frame menu has, nor the
  Pixel Tablet, is sized by its density when it has no frame.
- Rotation turns the window's picture and what the accelerometer reads. With auto-rotate
  off, Android shows its rotate button rather than turning, as a phone does.
- Device > Location's GPS reports no height (altitude 0 everywhere), and a route at one
  speed all the way round, its corners too. The satellites Android lists are made up
  by the image's GNSS HAL from the count zeroemu sends.
- Quitting during a logout cancels the logout: zeroemu first saves `/data`, then exits.
- Restart, in Android's power menu or from `adb reboot`, stops zeroemu as Power off does,
  after saving `/data`, rather than starting Android again.
- On a MacBook keyboard, F1 (Home) and F2 (recent apps) need Fn held, unless the keys are
  set to act as standard function keys.

## Network

- The network has no packets. Guest sockets connect to host sockets directly, so
  what depends on seeing traffic doesn't apply: `VpnService` (a VPN app's traffic goes
  straight out while Android believes it's tunnelled), packet capture, and per-app
  firewalling. A background restriction can block an app's DNS while its TCP still works.
- 10.0.2.2 is the host's loopback for every app on the device, as on the emulator,
  except for the adb server and devices' own ports.
- A non-blocking connect to the device itself is up or refused at once, where Linux says
  EINPROGRESS first, as zeroemu does for one that goes out.
- There's no IPv6, no ICMP (`ping` resolves and never hears back) and no incoming
  connections except through `adb forward`.
- The name server answers from the host's resolver: A records only, with a made-up TTL,
  no CNAMEs or HTTPS records, and every failure is SERVFAIL.
- Android thinks eth1 is unmetered, so Google's services download what they like once
  it's up, into a `/data` that's saved whole.

## /data

- `/data` is written whole only at a clean exit. In between, a checkpoint of it is
  taken about every 30 seconds (`ZEROEMU_CHECKPOINT`), so a kill or a crash loses what
  happened since the last one, where a phone loses only what apps hadn't synced. A
  checkpoint stops Android for about 10 milliseconds, more when much has changed since
  the last. `fsync` and `sync` make nothing reach the host's disk sooner: the next
  checkpoint does.
- `/data` is kept per image path. An image the SDK Manager updates in place keeps the old
  `/data`, and an SDK moved elsewhere starts with an empty one.

## Files and memory

- A mapping of a file doesn't raise SIGBUS past the file's end: it reads zeros. A read
  of a hole through a private mapping stays zeros if the file is written there later.
- `O_PATH` descriptors can be read and mapped, and `/dev/zero` can't be mapped.
- File permissions are Linux's (see [INTERNALS.md](INTERNALS.md#file-permissions)) only
  where owners and modes are real: tmpfs, binderfs, bpffs and the images. `/proc`, `/sys`, the
  cgroup hierarchies, selinuxfs, devpts and tracefs have modes zeroemu made up and
  owners nobody set, so any process may read and write what they let root.
  fs.protected_symlinks isn't applied, and `access()` walks the path with the effective
  ids rather than the real ones.
- Mounting a version 1 cgroup hierarchy finds the one already there only by the same
  controllers and name. Asking for it by name alone makes a second one, and so can two
  mounts at once; Linux gives them the same one.
- Shared storage has no scoped storage: MediaProvider's daemon is never asked anything
  after FUSE_INIT (see [INTERNALS.md](INTERNALS.md#shared-storage)), so any app with the
  volume in its mount namespace may read and write anything there, MediaProvider only
  learns of new files when it scans, and nothing is redacted or transcoded. Other apps'
  `Android/data` and `Android/obb` directories stay closed, as vold binds them from
  `/data/media` with their owners' modes. Files show the labels `/data/media` has rather
  than `u:object_r:fuse:s0`. vold logs that it can't set the volume's readahead: there is
  no `/sys/class/bdi/0:N`.
- POSIX ACLs on tmpfs are stored but not enforced, and new files don't inherit a default
  ACL: a file an app writes in its `Android/data` directory with umask 077 stays 0600,
  where the default ACL vold sets would let `ext_data_rw` (adb's shell) read it.
- A program that is running can still be opened for writing (no ETXTBSY), and one
  that can be run but not read stays dumpable. A thread other than the first that
  calls `execve` keeps its own thread id, where Linux gives it the process id.
  `process_vm_readv`/`writev` stop at a target's `execve` (a short count, or EFAULT
  if nothing was copied) where Linux finishes against the old image. AT_SECURE comes only from set-id bits
  and capabilities, not from an SELinux domain change, as policy is never enforced.
- memfds have Linux's seals (mm/memfd.c), but a memfd can't be reopened through
  `/proc/<pid>/fd/<n>` (ENOENT), fchmod and fchown on one return EBADF, and MFD_HUGETLB
  gives ordinary pages. No file can have a hole punched in it (EOPNOTSUPP). `/data` is a
  tmpfs, so F_GET_SEALS on a file there returns F_SEAL_SEAL where a phone's ext4 or f2fs
  returns EINVAL.
- userfaultfd has only what ART's compacting collector uses: SIGBUS mode, on private
  anonymous memory.
- `madvise` isn't Linux's (mm/madvise.c) in three ways:
  - Only MADV_DONTNEED, MADV_FREE, the fork advice and MADV_POPULATE_READ/WRITE do
    anything. Any other advice, an unknown one too, returns 0: MADV_WILLNEED reads
    nothing ahead, so a file's pages are read when first touched, and MADV_REMOVE leaves
    a shared mapping's data, where Linux frees it and it reads back as zeros.
  - A range with a hole: Linux acts on every mapped part, then returns ENOMEM.
    MADV_DONTNEED, MADV_FREE and the advice that does nothing return 0, the fork advice
    changes nothing and returns ENOMEM, and MADV_POPULATE_READ/WRITE fill in the pages
    before the hole and return ENOMEM. Where a mapping in the range can't take the fork
    advice (EINVAL), zeroemu changes nothing, and Linux has changed the mappings before
    that one. The advice that does nothing returns 0 for a start that isn't page-aligned, where
    Linux returns EINVAL.
  - MADV_FREE drops the pages of any mapping, as MADV_DONTNEED does, so a private file
    mapping's written pages read back from the file. Linux takes it only on private
    anonymous memory and refuses it elsewhere with EINVAL (`madvise_free_single_vma`).
- `epoll_wait` marks a one-shot registration as fired, and an edge-triggered one as
  reported, before it copies the events out. If the copy fails (EFAULT), those events
  are lost, where Linux puts them back (`ep_send_events` in fs/eventpoll.c).

## Threads and signals

- A signal or an exit that comes just as a thread goes to sleep in `sigsuspend`,
  `nanosleep`, `wait4`, a pipe or pty read or write, a file lock or binder, or while it
  waits for a vCPU, can be missed until the sleep's 2-second limit runs out. The thread
  is told without taking the lock it sleeps under (`Thread::sleep`). In `rt_sigtimedwait`
  (ART's signal catcher waits for SIGQUIT there) the window is wider: any of the
  awaited signals sent between its look at what is pending and its sleep can wait the
  2 seconds. Futex waits and `poll`, `select` and `epoll_wait` aren't affected.
- `futex` has no FUTEX_WAKE_OP, FUTEX_WAIT_REQUEUE_PI or FUTEX_CMP_REQUEUE_PI: they
  return ENOSYS.
- FUTEX_CMP_REQUEUE, FUTEX_LOCK_PI and FUTEX_UNLOCK_PI read or change the futex word
  with its bucket locked, and fault the word's page in there if it isn't in: a page read
  from a file then holds up the other futexes in that bucket. Linux faults the page in
  with the bucket unlocked and tries again (`futex_requeue` in kernel/futex/requeue.c,
  `futex_lock_pi` and `futex_unlock_pi` in kernel/futex/pi.c), as zeroemu's futex wait
  does. The callers in bionic and ART have just written or compared the word, so its
  page is in.
- A signal sent to a whole process goes to one thread that lets it in. If that thread
  blocks it or exits before taking it, no other thread is told, where Linux passes it on
  (`retarget_shared_pending`, from `__set_task_blocked` and `exit_signals` in
  kernel/signal.c): the signal waits for a thread that lets it in to look at its
  signals.

## Graphics

- An app that speaks the renderer's pipe protocol wrong gets an error, where the renderer
  would abort, but not through a pipe it has attached to two contexts at once, which
  zeroemu doesn't follow. A connection string past the first 4 KB of a pipe's pages is
  refused, though the renderer would take it. Android's GL library does neither.
- A `/dev/dma_heap` buffer gets its memory as it is touched, so one there isn't room for
  is a crash on use, where Linux fails the allocation. A mapping of a dma-buf keeps the
  name it had when it was made in `/proc/<pid>/maps`.
- Guest GLES reaches the renderer over virtio-gpu's pipe, not its shared-memory ring:
  gfxstream's guest library picks the pipe for the emulator's own EGL. Each GL call that
  waits for an answer is a round trip through zeroemu (a few hundred a second while an
  app scrolls).

## Android's own setup

- SELinux is permissive: selinuxfs, process and socket contexts, and exec
  domain transitions follow the image's CIL policy (with file labels from
  the images' xattrs), but no access is ever denied.
- APEX mount names come from file names (`com.android.tzdata6` should be
  `com.android.tzdata`); reading `apex_manifest.pb` lazily would fix it.
- `/linkerconfig/ld.config.txt` is not generated, so the linker warns and uses
  its default search paths.
- `execveat` and the other `*at` calls start from a directory descriptor's path when it
  was opened, so one renamed since is looked for by its old name. A `#!` script run by
  descriptor gets its own path as its argument, where Linux gives `/dev/fd/<n>` (and
  ENOENT if the descriptor is close-on-exec). A program renamed since it was opened
  runs, but `/proc/self/exe` still has its old name; one unlinked since doesn't run.
- BPF programs are loaded and attached but never run, so nothing they would count or
  block happens. A batch read of a hash map can stop anywhere, where Linux stops only
  between buckets (ENOSPC if one doesn't fit). A pinned map opened read-only can still be
  written through that descriptor. A mapped ring buffer doesn't keep its map's id once
  every descriptor is closed, and ring buffers stay empty. zeroemu itself does what two of
  netd's programs would: an app without the INTERNET permission gets EPERM for a network
  socket (Android 17 QPR2 misses an app with no network-related permission at all, there
  as on Google's emulator), and Android 17's socket option, which netd checks when it
  starts, is answered (a flag on TCP sockets).
- No process is ever frozen: BINDER_FREEZE does nothing, so a freeze notification only
  ever says a process is running.
