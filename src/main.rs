//! disktop — TUI monitor for HDDs/SSDs (temperature, link speed, I/O), htop/nvtop style.
//!
//! No process list: just per-disk temperature, interface/link speed and throughput.
//! Temperature comes from hwmon (nvme / drivetemp); for disks without a hwmon sensor
//! (e.g. USB enclosures) it reads SMART itself over SG_IO (root or CAP_SYS_RAWIO),
//! with smartctl as the fallback.

mod fmt;
mod monitor;
mod native;
mod smart;
mod sys;
mod ui;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use monitor::Monitor;

const HELP: &str = concat!(
    "disktop ",
    env!("CARGO_PKG_VERSION"),
    " — disk monitor TUI: temperature, link speed, I/O

Usage: disktop [OPTIONS]

Options:
  -i, --interval SECS   refresh interval in seconds (0.25-10, default 1)
  -c, --compact         start in compact mode (one line per disk)
      --once            print one sample as plain text and exit
      --smartctl PATH   smartctl fallback binary, instead of searching for it
  -h, --help            show this help and exit
  -V, --version         show the version and exit

Keys: q quit, +/- interval, g IO/temp graph, c compact, up/down scroll,
      s poll SMART now

Temperature:
  Read from the kernel hwmon sensors (nvme, drivetemp) when a disk has one.
  The others (SATA disks without the drivetemp module, most USB enclosures)
  are read by disktop itself over SG_IO (ATA SMART / SCSI log page), without
  waking a sleeping HDD. That needs raw disk access: run as root, or grant it
  once to the binary (not on a nosuid mount; cp/install drops it, so redo it
  after updating):
    sudo setcap cap_sys_rawio,cap_dac_read_search+ep /usr/local/bin/disktop
  cap_dac_read_search lets the process read any file; disktop only opens
  /dev/sdX. Without the capabilities, smartctl (smartmontools 7.0+) is the
  fallback, via root, `sudo -n` or `doas -n`, and is also tried when the
  built-in reader fails on a disk. A missing capability is reported on screen
  with the command to fix it. When nothing works, disktop says why on
  screen (and on stderr with --once) and those disks show no temperature.
  USB NVMe enclosures are not read natively.

Note on PATH:
  Only the smartctl fallback depends on PATH. smartctl is usually installed
  in /usr/sbin, which some distributions (e.g. Debian, openSUSE) leave out of
  a regular user's PATH. disktop looks in $PATH first, then in /usr/sbin,
  /sbin, /usr/local/sbin, /usr/bin, /bin, /usr/local/bin and
  /run/current-system/sw/bin. If smartctl lives anywhere else (/opt, a custom
  prefix, Homebrew...), pass --smartctl PATH. sudo/doas are found the same
  way, and smartctl is run through them by its absolute path, so a sudoers
  rule must name that exact path, e.g.:
    youruser ALL=(root) NOPASSWD: /usr/sbin/smartctl
"
);

struct Args {
    interval: f64,
    compact: bool,
    once: bool,
    smartctl: Option<PathBuf>,
}

/// Ok(None): --help / --version already printed.
fn parse_args() -> Result<Option<Args>, String> {
    let mut a = Args { interval: 1.0, compact: false, once: false, smartctl: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ if arg.starts_with("-i") && arg.len() > 2 => ("-i".to_string(), Some(arg[2..].to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next()).ok_or(format!("{key} needs a value"));
        match key.as_str() {
            "-i" | "--interval" => {
                let v = value()?;
                a.interval = v
                    .parse::<f64>()
                    .ok()
                    .filter(|i| i.is_finite() && *i > 0.0)
                    .ok_or(format!("invalid interval: {v}"))?;
            }
            "--smartctl" => a.smartctl = Some(PathBuf::from(value()?)),
            "-c" | "--compact" => a.compact = true,
            "--once" => a.once = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("disktop {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            _ => return Err(format!("unknown option: {arg}")),
        }
    }
    Ok(Some(a))
}

fn print_once(mon: &mut Monitor, interval: f64) {
    let start = Instant::now();
    mon.sample();
    mon.poll_smart_now();
    thread::sleep(Duration::from_secs_f64(interval).saturating_sub(start.elapsed()));
    mon.sample();
    if let Some((reason, hint)) = mon.smart.degraded().filter(|_| !mon.needs_smart().is_empty()) {
        eprintln!("disktop: {reason} — fix: {hint}");
    }
    if let Some((reason, hint)) = mon.smart.unavailable() {
        let need = mon.needs_smart();
        if need.is_empty() {
            eprintln!("disktop: note: {reason} (not needed now: every disk has a hwmon sensor)");
        } else {
            eprintln!("disktop: {reason}: no temperature for {} — {hint}", need.join(", "));
        }
    }
    for d in &mon.disks {
        let l = &d.link;
        let t = match d.temp {
            Some(t) => format!("{t:.1}°C ({})", d.temp_src()),
            None => format!("-- ({})", d.temp_note()),
        };
        println!("{}: {} [{}, {}]", d.name, d.model, d.kind.label(), fmt::size(d.size));
        println!("  temp  {t}  warn {:.0} crit {:.0}", d.warn, d.crit);
        let mut link = format!("  link  {} {}", l.label(), l.extra);
        if let Some(bw) = l.bw {
            link += &format!(" ~{}", fmt::rate(bw));
        }
        if let Some(why) = &l.degraded {
            link += &format!("  DEGRADED: {why}");
        }
        println!("{link}");
        println!(
            "  read  {} {} IOPS   write {} {} IOPS   busy {:.1}%  lat {:.2} ms",
            fmt::rate(d.r_bps),
            fmt::count(d.r_iops),
            fmt::rate(d.w_bps),
            fmt::count(d.w_iops),
            d.util,
            d.lat
        );
        println!("  total R {}  W {}", fmt::bytes(d.tot_r), fmt::bytes(d.tot_w));
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("disktop: {e}\nTry 'disktop --help'.");
            return ExitCode::from(2);
        }
    };
    if !args.once && !std::io::stdout().is_terminal() {
        eprintln!("disktop: stdout is not a terminal (use --once for plain text)");
        return ExitCode::FAILURE;
    }
    let mut mon = Monitor::new(args.smartctl.as_deref(), !args.once);
    if args.once {
        print_once(&mut mon, args.interval.max(0.5));
        return ExitCode::SUCCESS;
    }
    match ui::run(&mut mon, args.interval.clamp(0.25, 10.0), args.compact) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("disktop: {e}");
            ExitCode::FAILURE
        }
    }
}
