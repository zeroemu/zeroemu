//! zeroemu: runs Android's (Linux) userspace binaries directly on the host CPU
//! inside a kernel-less hardware VM, implementing the Linux syscall ABI in Rust.

/// std's, but what can't be written is lost. An app's stderr is its log: on a full disk
/// std's would panic, and any message stop the device, or keep an alert from showing.
#[cfg(not(test))] // which would no longer catch what a test prints
macro_rules! eprintln {
    ($($text:tt)*) => {{
        let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{}\n", format_args!($($text)*)));
    }};
}

mod android;
mod app;
mod arch;
mod devices;
mod doctor;
mod elf;
mod errno;
#[allow(dead_code)] // implemented by the gfxstream host backend, called by the DRM driver
mod gpu;
mod hostfile;
mod hv;
mod image;
mod kernel;
#[allow(dead_code)] // the GPS (src/kernel/vsock.rs) and Device > Location use it
mod location;
mod mm;
mod pagecache;
mod paging;
mod phys;
mod sdk;
mod tmpfs;
#[cfg(any(target_os = "macos", windows))]
mod updates;
mod vfs;

use kernel::Kernel;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What an error with the command line prints, on stderr.
const USAGE: &str = "usage: zeroemu [options]                  boot Android in a window
       zeroemu images | devices | doctor
       zeroemu [--system <img>] <program> [args...]
zeroemu --help lists the options.";

/// `--help`, on stdout.
fn help() -> String {
    let data = if cfg!(windows) {
        r"%LOCALAPPDATA%\zeroemu"
    } else if cfg!(target_os = "macos") {
        "~/Library/Application Support/zeroemu"
    } else {
        "~/.local/share/zeroemu"
    };
    let stop = if cfg!(windows) {
        "Stop it by closing the window or pressing Ctrl-C;\n/data is saved then."
    } else {
        "Stop it by quitting (Command-Q), closing the window or pressing Ctrl-C;\n/data is saved then."
    };
    format!(
        "zeroemu {version}: runs Android's userspace from an Android SDK system image on the
host CPU, with no guest kernel.

usage:
  zeroemu [options]       boot Android in a window
  zeroemu images          list the system images installed in the Android SDK,
                          and whether each can boot: tested, untested, or
                          unsupported (and why)
  zeroemu devices         list your devices, and whether each is running: those
                          zeroemu.app made, and the /data a boot without
                          --device keeps for each image
  zeroemu doctor          check what a boot needs, and say how to fix what's
                          missing
  zeroemu --help | -h     show this help
  zeroemu --version | -V  show the version

Boot options:
  --image <name>          an installed image, by level, level/tag or package:
                            {level}
                            {level}/{tag}
                            {package}
                          The ABI is always this computer's.
  --system <path>         a system.img file, or the folder holding it
  --device <name>         a device zeroemu.app made: its image, its /data and
                          its settings, which --screen, --density, --frame,
                          --no-punch-hole, --ram, --cpus, --no-net, --timezone
                          and --location override for one boot
  --screen <w>x<h>        the screen's size in pixels (default 1080x2400)
  --density <dpi>         the screen's density (default 420)
  --frame <phone>         the phone drawn around the screen, or none (default:
                          one with a screen of that shape, if there is one).
                          Without --device it brings the phone's own screen,
                          and a --screen given too gets a density to match. A
                          --screen must have the phone's shape:
{frames}
  --no-punch-hole         the frame without its camera's hole
  --cpus <n>              the cores Android sees and uses, 2 to 64 (default:
                          all of this computer's)
  --timezone <zone>       a time zone such as Europe/Berlin, set at every boot
                          (default: this computer's)
  --location <where>      where the GPS says the device is: <lat>,<lon>, a
                          place such as googleplex, a route, or off (default:
                          the time zone's main city, or the Googleplex for a
                          zone with none, such as UTC)
  --data <file>           keep /data in this file (by default, a file per image
                          in {data})
  --ephemeral             keep nothing: /data starts empty and is thrown away
  --wipe-data             start /data over
  --ram <MB>              how much memory Android is told it has (default 4096)
  --no-net                no network
  --adb-port <port>       the port host adb connects to (by default the first
                          free pair from 5554/5555, so adb lists emulator-5554)
  --no-adb                no adb
  --headless              no window
  --boot                  boot; the same as giving no program

Without --image or --system, zeroemu boots {level}/{tag},
the image it is tested with. {stop}

Development:
  --push <host>:<guest>   copy a host file into the booted device
  --run <cmd>             run a shell command once SurfaceFlinger is up
  zeroemu --system <img> --ls <path> | --cat <path>
                          list a folder or print a file of the image
  zeroemu [--system <img>] [--strace] [--display] [--] <program> [args...]
                          run one program: from the image, or a static Linux
                          binary. -- ends the options, for a program whose
                          name starts with -
  zeroemu --gpu-selftest  check the renderer and the window

Environment:
  ANDROID_HOME            the Android SDK; else ANDROID_SDK_ROOT, else
                          {sdk}
  ZEROEMU_LOG=<V|D|I|W|E|F|S>
                          the lowest priority of Android's log that prints:
                          W for a boot, I for a program
  ZEROEMU_GFXSTREAM=<path>
                          the renderer library, in place of the Android
                          Emulator's
  ZEROEMU_GPU_LOG=<S|E|W|I|D>
                          the lowest priority of the renderer's log that
                          prints: E (its errors) by default
  ZEROEMU_BACKGROUND=1    open the window behind others, without taking focus
",
        version = env!("CARGO_PKG_VERSION"),
        level = sdk::TESTED_LEVEL,
        tag = sdk::TESTED_TAG,
        package = sdk::tested_package(),
        sdk = sdk::default_root_shown(),
        frames = frame_names(),
    )
}

/// The frames --frame takes, a maker's on lines of their own, for the help.
fn frame_names() -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut maker = "";
    for f in gpu::frames::FRAMES {
        let (new, full) = (f.maker != maker, lines.last().is_some_and(|l| l.len() + f.id.len() + 2 > 78));
        maker = f.maker;
        match lines.last_mut().filter(|_| !new && !full) {
            Some(l) => *l += &format!(", {}", f.id),
            None => {
                if let Some(l) = lines.last_mut() {
                    l.push(',');
                }
                lines.push(format!("                            {}", f.id));
            }
        }
    }
    lines.join("\n")
}

/// Something in the way of a boot, and what fixes it.
#[derive(Debug)]
pub struct Problem {
    pub what: String,
    /// A line each: the first is what to do, the rest say more.
    pub fix: Vec<String>,
}

impl Problem {
    pub fn new(what: impl Into<String>, fix: impl IntoIterator<Item = impl Into<String>>) -> Problem {
        Problem { what: what.into(), fix: fix.into_iter().map(Into::into).collect() }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.what)?;
        for (i, line) in self.fix.iter().enumerate() {
            write!(f, "\n  {} {line}", if i == 0 { "fix:" } else { "    " })?;
        }
        Ok(())
    }
}

impl From<Problem> for String {
    fn from(p: Problem) -> String {
        p.to_string()
    }
}

/// Running one program rather than a boot: when zeroemu itself fails, it exits 127,
/// as a shell does for a program it can't run.
static PROGRAM: AtomicBool = AtomicBool::new(false);

/// Waits end up to 15.6 ms late on Windows unless a program asks otherwise, and a
/// guest times its frames and sound in milliseconds. Windows 11 stops honouring that
/// for a program whose windows are all hidden, unless told not to. Both last as long as
/// the process.
#[cfg(windows)]
fn ask_for_fine_timers() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };
    let keep = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // Windows 10 doesn't know the second, and doesn't need it.
    unsafe {
        windows_sys::Win32::Media::timeBeginPeriod(1);
        SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, (&raw const keep).cast(), size_of_val(&keep) as u32);
    }
}

fn main() -> ExitCode {
    // A panic is a zeroemu bug. Unhandled, it kills only the host thread that
    // was running one guest thread, which then freezes without a trace; stop
    // everything loudly instead.
    kernel::reserve_dump_signal();
    #[cfg(unix)]
    raise_fd_limit();
    #[cfg(windows)]
    ask_for_fine_timers();
    // zeroemu.app has no terminal: its output goes to a log, and why it stops to an alert.
    let as_app = app::opened_as_app();
    let log = if as_app { app::start_log() } else { None };
    let default = std::panic::take_hook();
    let panic_log = log.clone();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        kernel::trace::flush_if_free();
        eprintln!("[zeroemu] internal error in {}; stopping", std::thread::current().name().unwrap_or("?"));
        if as_app {
            gpu::alert_crash(panic_log.as_deref());
        }
        std::process::exit(101);
    }));
    // Development: the list of devices drawn into PNGs, for looking at its layout.
    if let Some(dir) = std::env::var_os("ZEROEMU_LIST_SNAPSHOT") {
        return match gpu::snapshot_list(Path::new(&dir)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("zeroemu: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let mut args: Vec<String> = app::args().collect();
    // Opened with nothing to do: the app's list of devices, which starts each in a
    // zeroemu of its own.
    if as_app && args.is_empty() {
        gpu::show_device_list();
        return ExitCode::SUCCESS;
    }
    let from_list = as_app && args[0] == app::FROM_LIST;
    if from_list {
        args.remove(0);
    }
    let device = args.get(1).filter(|_| from_list).cloned();
    let result = run(args);
    kernel::flush_connections(std::time::Duration::from_secs(1));
    kernel::trace::flush();
    match result {
        Ok(code) => {
            let booted = !PROGRAM.load(Ordering::Relaxed);
            // Not as the user logs off, which an alert would hold up.
            let tell = as_app && booted && !kernel::session_ending();
            if tell && let Some(why) = kernel::save_failure() {
                let why = format!("What changed since it was last saved is lost. {why}");
                gpu::alert_failure("The device's data wasn't saved", &why, log.as_deref());
            }
            if tell && let Some(why) = app::stopped_by_itself(code, kernel::reboot_target().as_deref()) {
                eprintln!("zeroemu: {why}");
                gpu::alert_failure("Android stopped", &why, log.as_deref());
            } else if from_list && !gpu::quit_chosen() {
                // The device's window was closed, or Android powered off: back to the
                // list, opened again if it was closed meanwhile.
                app::back_to_list();
            }
            ExitCode::from(code as u8)
        }
        Err(e) => {
            eprintln!("zeroemu: {e}");
            // Started twice at once, from the list and a device's menu: it runs, and comes
            // forward as it would if chosen now.
            let running = || devices::Store::open()?.find(&device?).ok()?.running();
            if let Some(pid) = running().filter(|pid| *pid != Some(std::process::id())) {
                eprintln!("zeroemu: that one comes forward");
                pid.into_iter().for_each(gpu::activate_device);
            } else if as_app && !kernel::session_ending() {
                gpu::alert_failure("zeroemu can't run Android", &e, log.as_deref());
            }
            ExitCode::from(if PROGRAM.load(Ordering::Relaxed) { 127 } else { 1 })
        }
    }
}

/// The system image a boot or program uses.
struct Chosen {
    path: PathBuf,
    /// Its SDK package, when it is one.
    image: Option<sdk::Image>,
    support: sdk::Support,
}

fn run(args: Vec<String>) -> Result<i32, String> {
    let mut args = args.into_iter().peekable();
    if let Some(cmd) = args.next_if(|a| a == "images" || a == "devices" || a == "doctor") {
        if let Some(extra) = args.next() {
            return Err(format!("{cmd} takes no arguments, got {extra}\n{USAGE}"));
        }
        return Ok(match cmd.as_str() {
            "images" => doctor::images(),
            "devices" => devices::print_list(),
            _ => doctor::doctor(),
        });
    }
    let mut root = PathBuf::from("/");
    let mut system: Option<PathBuf> = None;
    let mut image: Option<String> = None;
    let mut device: Option<String> = None;
    let mut inspect: Option<(String, String)> = None;
    let mut strace = std::env::var_os("ZEROEMU_STRACE").is_some();
    let mut boot = false;
    let mut push: Vec<(String, Vec<u8>)> = Vec::new();
    let mut run: Option<String> = None;
    let mut display = false;
    let mut headless = false;
    let mut gpu_selftest = false;
    let mut data: Option<PathBuf> = None;
    let mut ephemeral = false;
    let mut wipe_data = false;
    let mut adb_port: Option<u16> = None;
    let mut no_adb = false;
    let mut no_net = false;
    // A device's settings, given for this boot: they win over the device's own.
    let mut screen: Option<(u32, u32)> = None;
    let mut density: Option<u32> = None;
    let mut ram_mb: Option<u64> = None;
    let mut cpus: Option<usize> = None;
    let mut time_zone: Option<String> = None;
    let mut place: Option<location::Source> = None;
    let mut frame: Option<gpu::frames::FrameChoice> = None;
    let mut punch_hole: Option<bool> = None;
    let wants = |flag: &str| format!("{flag} wants a value\n{USAGE}");
    while let Some(flag) = args.peek().filter(|a| a.starts_with('-')).cloned() {
        args.next();
        let mut value = || args.next().ok_or_else(|| wants(&flag));
        match flag.as_str() {
            // The end of the options: what follows is the program and its arguments,
            // or init's, even if they start with -.
            "--" => break,
            "--help" | "-h" => {
                print!("{}", help());
                return Ok(0);
            }
            "--version" | "-V" => {
                println!("zeroemu {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "--root" => root = value()?.into(),
            "--system" => system = Some(value()?.into()),
            "--image" => image = Some(value()?),
            "--device" => device = Some(value()?),
            "--ls" | "--cat" => inspect = Some((flag.clone(), value()?)),
            "--strace" => strace = true,
            // Android's init as pid 1. First-stage init's work (mounting
            // partitions, loading SELinux policy) is done by zeroemu itself,
            // so init starts at its second stage. A window comes with it
            // unless --headless is also given. The same as giving no program,
            // but what follows goes to init.
            "--boot" => boot = true,
            // Development: copy a host file into the booted device (a
            // writable path such as /data/local/tmp/x), and run a shell command
            // once SurfaceFlinger is up, its output on the terminal.
            "--push" => {
                let spec = value()?;
                let (host, guest) = spec.split_once(':').ok_or(format!("--push wants <host file>:<guest path>, got {spec}"))?;
                push.push((guest.to_string(), std::fs::read(host).map_err(|e| format!("{host}: {e}"))?));
            }
            "--run" => run = Some(value()?),
            // Where a booted device keeps /data between boots (by default, a file for
            // this image in the user's application data); not at all; or starting over.
            "--data" => data = Some(value()?.into()),
            "--ephemeral" => ephemeral = true,
            "--wipe-data" => wipe_data = true,
            // Host adb: normally found on the first port pair free for an emulator.
            "--adb-port" => {
                let v = value()?;
                adb_port = Some(v.parse().map_err(|_| format!("--adb-port wants a port number, got {v}"))?);
            }
            "--no-adb" => no_adb = true,
            "--no-net" => no_net = true,
            // As hw.ramSize says in an AVD: what the guest believes it has.
            "--ram" => {
                let v = value()?;
                let mb = v.parse::<u64>().map_err(|_| format!("--ram wants megabytes, got {v}"))?;
                ram_mb = Some(devices::check_ram(mb).map_err(|e| format!("--ram: {e}"))?);
            }
            // As hw.lcd.width/height and hw.lcd.density do: the screen Android draws.
            "--screen" => screen = Some(gpu::Display::parse_size(&value()?).map_err(|e| format!("--screen: {e}"))?),
            "--density" => {
                let v = value()?;
                density = Some(v.parse().map_err(|_| format!("--density wants dots per inch, such as 420, got {v}"))?);
            }
            // As hw.cpu.ncore does: the cores Android sees, and at most uses at once.
            "--cpus" => {
                let v = value()?;
                cpus = Some(v.parse().ok().filter(|n| (kernel::MIN_CPUS..=64).contains(n)).ok_or(format!("--cpus wants a number from {} to 64, got {v}", kernel::MIN_CPUS))?);
            }
            "--timezone" => {
                let v = value()?;
                devices::check_time_zone(&v).map_err(|e| format!("--timezone: {e}"))?;
                time_zone = Some(v);
            }
            "--location" => place = Some(location::Source::parse(&value()?).map_err(|e| format!("--location: {e}"))?),
            "--frame" => frame = Some(gpu::frames::FrameChoice::parse(&value()?).map_err(|e| format!("--frame: {e}"))?),
            "--no-punch-hole" => punch_hole = Some(false),
            "--display" => display = true,
            "--headless" => headless = true,
            "--gpu-selftest" => gpu_selftest = true,
            _ => return Err(format!("unknown flag {flag}\n{USAGE}")),
        }
    }
    if gpu_selftest {
        gpu::set_look(gpu::frames::Look::new(frame.as_ref(), punch_hole.unwrap_or(true), gpu::Display::DEFAULT));
        return gpu::selftest();
    }
    let mut argv: Vec<String> = args.collect();
    // No program: a boot.
    let boot = boot || (argv.is_empty() && inspect.is_none());
    // Mistakes in the command line exit 1, a program or not.
    if !boot && (!push.is_empty() || run.is_some()) {
        return Err("--push and --run are for a boot, not a program".into());
    }
    if image.is_some() && system.is_some() {
        return Err("--image and --system both name an image; give one".into());
    }
    let mut device_found = None;
    if let Some(name) = &device {
        if image.is_some() || system.is_some() || data.is_some() || ephemeral || !argv.is_empty() || inspect.is_some() {
            return Err("--device names an image and its /data: give it without --image, --system, --data, --ephemeral or a program".into());
        }
        let d = find_device(name)?;
        gpu::set_title(&d.name);
        image = Some(d.package.clone());
        data = Some(d.data.clone());
        device_found = Some(d);
    }
    // The settings: a flag's, else the device's, else the default.
    let saved = device_found.as_ref().map(|d| d.settings.clone()).unwrap_or_default();
    let typed = screen.is_some();
    // A phone named for a boot that isn't a device's brings its own screen.
    let (own, density) = match frame {
        Some(gpu::frames::FrameChoice::Phone(f)) if device_found.is_none() => {
            (Some(f.display), density.or(screen.map(|(w, h)| f.density_at(w.min(h)))))
        }
        _ => (saved.display, density),
    };
    let screen = boot_display(screen, density, own)?;
    // The frame around it, before the window opens and Android is told of its hole.
    check_shape(screen, typed, frame, saved.frame)?;
    let look = gpu::frames::Look::new(frame.or(saved.frame).as_ref(), punch_hole.or(saved.punch_hole).unwrap_or(true), screen);
    // Without a window there is no phone to see.
    if !headless {
        gpu::frames::set_screen(screen);
    }
    gpu::set_look(look);
    gpu::frames::set_first_size(saved.size);
    if let Some(mb) = ram_mb.or(saved.ram_mb) {
        phys::set_ram(mb << 20);
    }
    if let Some(n) = cpus.or(saved.cpus) {
        kernel::set_cpus(n);
    }
    let network = !no_net && saved.network != Some(false);
    // --timezone, else the device's, if this computer's tz database knows it (one saved
    // on a newer Mac may not be, and Android would fall back to GMT), else this
    // computer's.
    let zone_given = time_zone.is_some();
    let time_zone = match time_zone {
        Some(z) => Some(z),
        None => saved
            .time_zone
            .filter(|z| match devices::check_time_zone(z) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("zeroemu: the device's time zone: {e}; this computer's is used");
                    false
                }
            })
            .or_else(devices::host_time_zone),
    };
    PROGRAM.store(!boot && inspect.is_none(), Ordering::Relaxed);
    if boot {
        kernel::quiet_logs(app::opened_as_app());
    }
    // The VM first: without one nothing else matters. The guest's threads use this one.
    let hv = match inspect {
        Some(_) => None,
        None => Some(hv::create()?),
    };
    let chosen = choose_image(image.as_deref(), system.as_deref(), boot)?;
    let vfs = match &chosen {
        Some(c) => Some(android::open_system_image(&c.path, !boot).map_err(|e| format!("{}: {e}", c.path.display()))?),
        None => None,
    };
    // A zone this image's Android hasn't (one newer than its tzdata, or one it leaves
    // out) would quietly be GMT: refused when given, else Android keeps its own.
    let time_zone = match (time_zone, vfs.as_ref().filter(|_| boot).and_then(android::time_zones)) {
        (Some(z), Some(known)) if !known.contains(&z) => {
            if zone_given {
                return Err(format!("--timezone: this image's Android has no time zone {z:?}"));
            }
            eprintln!("zeroemu: this image's Android has no time zone {z:?}; it keeps its own");
            None
        }
        (z, _) => z,
    };
    // Where the GPS starts: unset, the main city of the zone the boot uses, which the
    // boot line names; with Android keeping its own zone, the fallback.
    let chosen_place = place.or(saved.location);
    let zone_city = chosen_place.is_none().then(|| time_zone.as_deref().and_then(location::zone_city).map(|c| c.0)).flatten();
    let place = chosen_place.unwrap_or_else(|| location::default_for_zone(time_zone.as_deref()));
    if let Some((cmd, path)) = inspect {
        return inspect_image(vfs.as_ref().ok_or("--ls and --cat need --system or --image")?, &cmd, &path);
    }
    let hv = hv.expect("made above for all but --ls and --cat");
    if boot {
        if argv.is_empty() {
            argv = vec!["second_stage".into()];
        }
        argv.insert(0, "/system/bin/init".into());
    }
    let argv_copy = argv.clone();
    // --headless wins over both --display and the window a boot has.
    // ZEROEMU_GPU=fake is the in-memory virtio-gpu (guest tests, no window).
    let show = !headless && (display || boot);
    let fake = std::env::var("ZEROEMU_GPU").as_deref() == Ok("fake");
    if show && !fake {
        check_renderer()?;
    }
    let system = chosen.as_ref().map(|c| c.path.clone());
    // The page size programs see: what the image was built for (its product
    // partition says, else its SDK tags), or ZEROEMU_PAGE_SIZE (4096 or 16384: the
    // test guests run under both).
    let page_size = match std::env::var("ZEROEMU_PAGE_SIZE").ok().filter(|v| !v.is_empty()) {
        Some(v) => match v.parse::<u64>() {
            Ok(p @ (4096 | 16384)) => p,
            _ => return Err(format!("ZEROEMU_PAGE_SIZE={v}: it is 4096 or 16384")),
        },
        None => match vfs.as_ref().and_then(android::page_size) {
            Some(p) => p,
            None if chosen.as_ref().and_then(|c| c.image.as_ref()).is_some_and(|i| i.page_size_16k()) => 16 << 10,
            None => 4 << 10,
        },
    };
    mm::set_program_page_size(page_size);
    let data = match &system {
        Some(img) if boot && !ephemeral => data.or_else(|| default_data_image(img)).map(|path| kernel::DataImage {
            path,
            wipe: wipe_data,
            stop_if_in_use: app::opened_as_app(),
            device: device_found.clone(),
        }),
        _ => None,
    };
    // Before any thread starts: they all inherit the mask.
    if data.is_some() {
        kernel::reserve_exit_signals();
    }
    let data_path = data.as_ref().map(|d| d.path.clone());
    if boot {
        location::set(place.clone());
        // The device's location, kept with its device.ini while it runs: the device
        // booted, or the one zeroemu.app's list makes of this /data (Store::adopt), which
        // it shows as running and lets Edit… change; once this zeroemu has the /data's
        // lock, as a second one on it keeps nothing.
        if let Some(path) = &data_path {
            devices::follow_location(device_found.clone(), path.clone(), time_zone.clone(), kernel::keeps_data);
        }
    }
    let extras = boot.then_some(kernel::BootExtras { push, run, data, network, time_zone: time_zone.clone() });
    let adb = if (boot && !no_adb) || adb_port.is_some() { kernel::adb::start(adb_port) } else { None };
    if boot && let Some(c) = &chosen {
        print_status(c, data_path.as_deref(), adb, show);
        let net = if network { "network" } else { "no network" };
        let zone = time_zone.as_deref().unwrap_or("Android's own time zone");
        eprintln!(
            "zeroemu: {} at {} dpi ({}), {} MB, {} cores, {net}, {zone}, location {}",
            format_args!("{}x{}", screen.width, screen.height),
            screen.dpi,
            match look.shown(screen).filter(|_| !headless) {
                Some(f) => {
                    let part = look.part(screen);
                    let used = if part == (screen.width, screen.height) { String::new() } else { format!(", {}x{} of it used", part.0, part.1) };
                    format!("in a {}'s frame{}{used}", f.name, if look.hole { "" } else { ", no punch hole" })
                }
                None => "no frame".into(),
            },
            phys::ram() >> 20,
            kernel::cpus(),
            match (&zone_city, &place) {
                (Some(city), location::Source::Point { .. }) => format!("{city} (its time zone's city)"),
                _ => place.shown(),
            }
        );
    }
    let gpu: Option<Arc<dyn gpu::GpuBackend>> = if fake {
        Some(gpu::fake(screen))
    } else if show {
        Some(gpu::open(screen)?)
    } else {
        None
    };
    if show && !fake {
        let gpu_guest = gpu.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_thr = done.clone();
        let slot: Arc<Mutex<Option<Result<i32, String>>>> = Arc::new(Mutex::new(None));
        let slot_thr = slot.clone();
        let root = root.clone();
        std::thread::spawn(move || {
            let _stop = Stop(done_thr);
            let code = boot_guest(hv, root, system, vfs, strace, extras, argv, argv_copy, gpu_guest);
            *slot_thr.lock().unwrap_or_else(|p| p.into_inner()) = Some(code);
        });
        gpu::pump_until(&done);
        // Last owner: tear the renderer down on the main thread.
        drop(gpu);
        return slot.lock().unwrap_or_else(|p| p.into_inner()).take().unwrap_or_else(|| Err("guest thread panicked".into()));
    }
    boot_guest(hv, root, system, vfs, strace, extras, argv, argv_copy, gpu)
}

/// The image `--image` or `--system` names, or for a boot without either, the
/// tested one. An image that can't boot is an error that says why.
fn choose_image(image: Option<&str>, system: Option<&Path>, boot: bool) -> Result<Option<Chosen>, String> {
    if let Some(spec) = image {
        let sdk = sdk::require()?;
        let (img, support) = sdk::pick(spec, &sdk.images(), sdk::classify)?;
        return Ok(Some(Chosen { path: img.system_img(), image: Some(img), support }));
    }
    if let Some(p) = system {
        let path = if p.is_dir() { p.join("system.img") } else { p.to_path_buf() };
        if !path.is_file() {
            return Err(format!("{}: no such file", path.display()));
        }
        let (image, support) = sdk::classify_file(&path);
        if let sdk::Support::Unsupported(why) = &support {
            return Err(format!("{}: unsupported: {why}", path.display()));
        }
        return Ok(Some(Chosen { path, image, support }));
    }
    if !boot {
        return Ok(None);
    }
    let sdk = sdk::require()?;
    let images = sdk.images();
    let Some(img) = images.iter().find(|i| i.is_tested()) else {
        return Err(not_installed(&sdk, &images));
    };
    match sdk::classify(img) {
        sdk::Support::Unsupported(why) => Err(Problem::new(
            format!("the tested system image, {} ({}), can't boot: {why}", img.name(), img.abi),
            [format!("{} reinstalls it", sdk.sdkmanager(&img.package()))],
        )
        .into()),
        support => Ok(Some(Chosen { path: img.system_img(), image: Some(img.clone()), support })),
    }
}

/// The tested image isn't installed: how to install it, and what else could boot.
fn not_installed(sdk: &sdk::Sdk, images: &[sdk::Image]) -> String {
    let mut out = format!(
        "the system image zeroemu is tested with isn't installed: {}/{} ({})\nInstall it with:\n  {}\n",
        sdk::TESTED_LEVEL,
        sdk::TESTED_TAG,
        sdk::host_abi(),
        sdk.sdkmanager(&sdk::tested_package())
    );
    if images.is_empty() {
        out += &format!("No system images are installed in {}.", sdk.root.display());
        return out;
    }
    let images = doctor::classify_all(images);
    out += &format!("Installed in {}:\n", sdk.root.display());
    out += &doctor::image_table(&images, "  ");
    out += if images.iter().any(|(_, s)| s.boots()) { "--image <name> boots one of those, untested." } else { "None of those can boot." };
    out
}

/// What a boot says before it starts: the image, where /data is kept, the adb
/// serial, and how to stop.
fn print_status(c: &Chosen, data: Option<&Path>, adb: Option<u16>, window: bool) {
    let what = match &c.image {
        Some(i) => format!("{} ({}{})", i.name(), i.release().map(|r| format!("Android {r}, ")).unwrap_or_default(), i.abi),
        None => c.path.display().to_string(),
    };
    eprintln!("zeroemu: image {what}, {}", c.support);
    match data {
        Some(p) => eprintln!("zeroemu: /data is kept in {}", p.display()),
        None => eprintln!("zeroemu: /data is not kept"),
    }
    if let Some(port) = adb {
        eprintln!("zeroemu: adb serial emulator-{}", port - 1);
    }
    let how = match window {
        true if cfg!(target_os = "macos") => "quit (Command-Q), close the window or press Ctrl-C",
        true => "close the window or press Ctrl-C",
        false => "press Ctrl-C",
    };
    let save = match data {
        Some(_) => "; /data is saved then",
        None => "",
    };
    eprintln!("zeroemu: to stop, {how}{save}");
}

/// The renderer must be there before a window opens; a release other than the
/// tested one only gets a warning.
fn check_renderer() -> Result<(), Problem> {
    let r = sdk::require_renderer()?;
    if r.from_env {
        return Ok(());
    }
    let Some(sdk) = sdk::find() else { return Ok(()) };
    match sdk.emulator_version() {
        Some(v) if sdk::emulator_tested(&v) => {}
        Some(v) => eprintln!("zeroemu: warning: Android Emulator {v} is installed; zeroemu is tested with {}, and other releases' renderers may not work", sdk::tested_emulators_shown()),
        None => eprintln!("zeroemu: warning: can't tell which Android Emulator is installed (no Pkg.Revision in {})", sdk.root.join("emulator/source.properties").display()),
    }
    Ok(())
}

struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
fn boot_guest(
    hv: Arc<dyn hv::Hypervisor>,
    root: PathBuf,
    system: Option<PathBuf>,
    vfs: Option<vfs::Vfs>,
    strace: bool,
    extras: Option<kernel::BootExtras>,
    argv: Vec<String>,
    argv_copy: Vec<String>,
    gpu: Option<Arc<dyn gpu::GpuBackend>>,
) -> Result<i32, String> {
    let gpu = gpu;
    let program = argv.first().ok_or(USAGE)?.clone();
    let envp = vec![
        "PATH=/product/bin:/apex/com.android.runtime/bin:/system/bin:/system_ext/bin:/vendor/bin".to_string(),
        "ANDROID_ROOT=/system".to_string(),
        "ANDROID_DATA=/data".to_string(),
        "HOME=/".to_string(),
    ];

    let partitions = match &system {
        Some(img) => android::logical_partitions(img).map_err(|e| format!("{}: {e}", img.display()))?,
        None => Vec::new(),
    };
    let kernel = Kernel::new(hv, vfs, partitions, strace, extras, gpu)?;
    let mut mm = kernel.new_address_space().map_err(|e| format!("address space: errno {e}"))?;
    let (state, exe) = if system.is_some() {
        let (state, exe, _) = kernel.load_program(None, &mut mm, "/", &program, None, argv, &envp).map_err(|e| format!("{program}: cannot execute (errno {e})"))?;
        (state, exe)
    } else {
        // No image: a freestanding host binary (the test guests).
        let read = |p: &str| std::fs::read(root.join(p.trim_start_matches('/'))).or_else(|_| std::fs::read(p)).map_err(|e| format!("{p}: {e}"));
        let source = |data: Vec<u8>| (data.len() as u64, kernel.bytes_source(data.into()));
        let (size, src) = source(read(&program)?);
        let main = elf::load(&mut mm, &src, size, &program, false)?;
        let (entry, base) = match &main.interp {
            Some(i) => {
                let (size, src) = source(read(i)?);
                let li = elf::load(&mut mm, &src, size, i, true)?;
                (li.entry, li.bias)
            }
            None => (main.entry, 0),
        };
        mm.set_brk_start(main.end);
        let sp = elf::build_stack(&mut mm, &main, base, &argv, &envp, elf::AuxIds::default()).map_err(|e| format!("stack: errno {e}"))?;
        mm.set_name(main.lo, main.end - main.lo, &program);
        (hv::CpuState::new_user(entry, sp), program.clone())
    };
    kernel.start(mm, exe, &argv_copy, state)?;
    let status = kernel.wait_root();
    kernel.save_data();
    // Like a shell: the exit code, or 128 + the signal that killed it.
    Ok(if status & 0x7f == 0 { (status >> 8) & 0xff } else { 128 + (status & 0x7f) })
}

/// Each host connection is a descriptor, and launchd's default allows 256.
#[cfg(unix)]
fn raise_fd_limit() {
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
            return;
        }
        // macOS refuses its own "infinity" as a limit, so try something less.
        for want in [r.rlim_max, 65536, 10240] {
            let want = want.min(r.rlim_max);
            if want <= r.rlim_cur {
                return;
            }
            if libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: want, rlim_max: r.rlim_max }) == 0 {
                return;
            }
        }
    }
}

/// The user's application data: where zeroemu's folder of saved devices goes.
fn app_data() -> Option<PathBuf> {
    if cfg!(windows) {
        Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support"))
    } else {
        Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share"))
    }
}

/// Where devices are saved, a file per system image, and where they were saved
/// under the project's old name.
pub fn data_dirs() -> Option<(PathBuf, PathBuf)> {
    let base = app_data()?;
    Some((base.join("zeroemu"), base.join("droidrt")))
}

/// Whether the screen can be in the phone's frame chosen with --frame, or else the
/// device's `saved` one. A phone has one shape, and a size `typed` with --screen must have
/// it. A size that wasn't may have another, as the frame of a running device is changed
/// too: Android then uses the part that has the phone's (Frame::part).
fn check_shape(screen: gpu::Display, typed: bool, frame: Option<gpu::frames::FrameChoice>, saved: Option<gpu::frames::FrameChoice>) -> Result<(), String> {
    let Some(gpu::frames::FrameChoice::Phone(f)) = frame.or(saved) else { return Ok(()) };
    let panel = (screen.width, screen.height);
    let fine = if typed { f.fits(screen) && f.part(panel) == panel } else { frame.is_none() || f.fits(screen) };
    if fine {
        return Ok(());
    }
    let narrow = screen.width.min(screen.height);
    let (w, h) = (narrow, f.height_at(narrow));
    let has = if gpu::Display::new(w, h, screen.dpi).is_ok() { format!(": {w}x{h} does, and") } else { ":".into() };
    Err(format!("a {}x{} screen doesn't have the {}'s shape{has} --frame none takes any size", screen.width, screen.height, f.name))
}

/// The screen a boot gives Android: --screen and --density over the device's or the
/// phone's of --frame, over the default. Either flag alone changes only its half.
fn boot_display(screen: Option<(u32, u32)>, density: Option<u32>, saved: Option<gpu::Display>) -> Result<gpu::Display, String> {
    let base = saved.unwrap_or(gpu::Display::DEFAULT);
    if screen.is_none() && density.is_none() {
        return Ok(base);
    }
    let (w, h) = screen.unwrap_or((base.width, base.height));
    gpu::Display::new(w, h, density.unwrap_or(base.dpi)).map_err(|e| format!("{e} (--screen and --density set it)"))
}

/// The device `name` names, with its image installed.
fn find_device(name: &str) -> Result<devices::Device, String> {
    let store = devices::Store::open().ok_or("can't tell where devices are kept: HOME isn't set")?;
    let sdk = sdk::require()?;
    let images = sdk.images();
    store.adopt(&images, |i| default_data_image(&i.system_img()));
    let d = store.find(name)?;
    if d.image(&images).is_none() {
        return Err(Problem::new(
            format!("{}'s system image isn't installed: {}", d.name, d.package),
            [format!("{} installs it", sdk.sdkmanager(&d.package))],
        )
        .to_string());
    }
    Ok(d)
}

/// A file for this image's device in the user's application data. Moves devices
/// saved under the project's old name first.
pub fn default_data_image(system: &Path) -> Option<PathBuf> {
    // FNV-1a of the image's path: a device per image.
    let path = std::fs::canonicalize(system).ok()?;
    let id = path.to_string_lossy().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
    let (dir, legacy) = data_dirs()?;
    if !dir.exists() && legacy.is_dir() && std::fs::rename(&legacy, &dir).is_ok() {
        eprintln!("zeroemu: moved saved devices from {} to {}", legacy.display(), dir.display());
    }
    Some(dir.join(format!("data-{id:016x}.img")))
}

fn inspect_image(vfs: &vfs::Vfs, cmd: &str, path: &str) -> Result<i32, String> {
    let node = vfs
        .resolve("/", path, cmd == "--cat")
        .map_err(|e| format!("{path}: errno {e}"))?;
    if cmd == "--cat" {
        let data = vfs
            .read_all(&node)
            .map_err(|e| format!("{path}: errno {e}"))?;
        std::io::Write::write_all(&mut std::io::stdout(), &data).map_err(|e| e.to_string())?;
        return Ok(0);
    }
    let st = vfs.stat(&node).map_err(|e| format!("{path}: errno {e}"))?;
    if st.mode & vfs::S_IFMT != vfs::S_IFDIR {
        println!(
            "{:o} {:>6}:{:<6} {:>10} {}",
            st.mode, st.uid, st.gid, st.size, node.path
        );
        return Ok(0);
    }
    let mut entries = vfs
        .readdir(&node)
        .map_err(|e| format!("{path}: errno {e}"))?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    for e in entries.iter().filter(|e| e.name != "." && e.name != "..") {
        let child = format!("{}/{}", node.path.trim_end_matches('/'), e.name);
        match vfs.resolve("/", &child, false).and_then(|n| vfs.stat(&n)) {
            Ok(st) if st.mode & vfs::S_IFMT == vfs::S_IFLNK => {
                let n = vfs.resolve("/", &child, false).unwrap();
                let target = vfs
                    .read_all(&n)
                    .map(|t| String::from_utf8_lossy(&t).into_owned())
                    .unwrap_or_default();
                println!("{:o} {:>10} {} -> {}", st.mode, st.size, e.name, target);
            }
            Ok(st) => println!("{:o} {:>10} {}", st.mode, st.size, e.name),
            Err(errno) => println!("? {} (errno {errno})", e.name),
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A size typed must have the shape of the phone it is for; a device's own needn't.
    #[test]
    fn a_screen_typed_has_its_phones_shape() {
        let phone = |id: &str| gpu::frames::FrameChoice::parse(id).ok();
        let check = |w, h, dpi, typed, frame, saved| check_shape(gpu::Display { width: w, height: h, dpi }, typed, frame, saved);
        let (s26, none) = (phone("galaxy-s26"), phone("none"));
        for (w, h, dpi) in [(1080, 2340, 420), (1440, 3120, 560), (720, 1560, 320)] {
            assert_eq!((check(w, h, dpi, true, s26, None), check(w, h, dpi, true, None, s26)), (Ok(()), Ok(())));
        }
        let e = check(1080, 1920, 420, true, s26, None).unwrap_err();
        assert!(e.contains("Galaxy S26's shape: 1080x2340 does"), "{e}");
        assert!(check(1080, 2400, 420, true, None, s26).is_err(), "a device's frame counts too");
        assert!(check(2560, 1600, 320, true, s26, None).unwrap_err().contains("--frame none"));
        assert_eq!((check(1080, 1920, 420, true, none, s26), check(1080, 1920, 420, true, None, None)), (Ok(()), Ok(())), "no phone's");
        assert_eq!(check(1080, 2400, 420, false, s26, None), Ok(()), "a device's own screen, of which it has a part");
        assert!(check(2560, 1600, 320, false, s26, None).is_err() && check(2560, 1600, 320, false, None, s26).is_ok());
    }
}
