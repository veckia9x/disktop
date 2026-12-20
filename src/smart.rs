//! SMART temperature for disks without a hwmon sensor: the built-in SG_IO reader
//! (`native`) first, smartctl as the fallback.
//!
//! Both leave a sleeping HDD alone (smartctl runs with `-n standby`).

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::native;

const SMART_PERIOD: Duration = Duration::from_secs(60);
const SMART_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Searched after $PATH: smartctl lives in an sbin directory on most distributions,
/// and those are often missing from a regular user's PATH (Debian, openSUSE).
/// Keep in sync with the PATH note in --help and README.md.
pub const SEARCH_DIRS: [&str; 7] = [
    "/usr/sbin",
    "/sbin",
    "/usr/local/sbin",
    "/usr/bin",
    "/bin",
    "/usr/local/bin",
    "/run/current-system/sw/bin", // NixOS
];

#[derive(Default)]
pub struct SmartState {
    pub temp: Option<f64>,
    pub note: String,
    pub sleeping: bool,
    /// smartctl -d type that worked ("" = auto); None until one did.
    dtype: Option<String>,
}

#[derive(Clone)]
pub struct Target {
    pub name: String,
    pub usb: bool,
    pub state: Arc<Mutex<SmartState>>,
    /// Set while a smartctl for this disk is running (it can hang on a bad USB bridge).
    pub inflight: Arc<AtomicBool>,
}

pub enum Msg {
    Disks(Vec<Target>),
    Wake,
}

enum Smartctl {
    Ready { path: PathBuf, prefix: Vec<OsString> },
    Unavailable { reason: String },
}

pub struct Smart {
    /// This process may send raw commands to disks (root or CAP_SYS_RAWIO).
    native: bool,
    missing_caps: Vec<&'static str>,
    ctl: Smartctl,
}

fn is_exe(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Absolute path of `name` from $PATH, then SEARCH_DIRS.
pub fn find_exe(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .chain(SEARCH_DIRS.iter().map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| is_exe(p))
}

struct InFlight(Arc<AtomicBool>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Runs `cmd` with a timeout. The child gets its own session, so it has no controlling
/// terminal: sudo/doas can never prompt or touch the TUI's tty. `guard` is dropped when
/// the child really exits, which may be after the timeout.
fn run<G: Send + 'static>(cmd: &mut Command, timeout: Duration, guard: G) -> Result<Output, String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id() as libc::pid_t;
    let reaped = Arc::new(Mutex::new(false));
    let (tx, rx) = mpsc::channel();
    let flag = reaped.clone();
    thread::spawn(move || {
        let out = child.wait_with_output();
        *flag.lock().unwrap() = true;
        drop(guard);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => out.map_err(|e| e.to_string()),
        Err(_) => {
            // SIGTERM rather than SIGKILL: sudo relays it to the root-owned smartctl
            if !*reaped.lock().unwrap() {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            Err(format!("timed out after {}s", timeout.as_secs()))
        }
    }
}

fn version(path: &Path) -> Result<(u32, u32), String> {
    let out = run(Command::new(path).arg("--version"), PROBE_TIMEOUT, ())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut words = text.split_whitespace();
    let v = (words.next() == Some("smartctl")).then(|| words.next()).flatten();
    let mut nums = v.unwrap_or("").split('.').map(|n| n.parse::<u32>());
    match (nums.next(), nums.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => Ok((major, minor)),
        _ => Err("unexpected `smartctl --version` output".into()),
    }
}

fn first_line(b: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(b);
    s.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

enum Reading {
    Temp(f64),
    Asleep,
    Nothing(Option<String>),
}

fn parse(out: &Output) -> Reading {
    // smartctl's exit status is a bit mask that is non-zero for many harmless
    // reasons, so only the JSON decides.
    let Ok(j) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Reading::Nothing(first_line(&out.stderr).or_else(|| first_line(&out.stdout)));
    };
    let msgs: Vec<&Value> = j["smartctl"]["messages"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let text = |m: &Value| m["string"].as_str().unwrap_or("").to_string();
    if msgs.iter().any(|m| {
        let s = text(m).to_lowercase();
        s.contains("standby") || s.contains("sleep mode")
    }) {
        return Reading::Asleep;
    }
    if let Some(t) = j["temperature"]["current"].as_f64() {
        return Reading::Temp(t);
    }
    Reading::Nothing(msgs.iter().find(|m| m["severity"] == "error").map(|m| text(m)))
}

impl Smartctl {
    fn resolve(custom: Option<&Path>) -> Smartctl {
        let unavailable = |reason: String| Smartctl::Unavailable { reason };
        let path = match custom {
            Some(p) if is_exe(p) => fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
            Some(p) => return unavailable(format!("--smartctl {}: not an executable file", p.display())),
            None => match find_exe("smartctl") {
                Some(p) => p,
                None => return unavailable("smartctl not found".into()),
            },
        };
        match version(&path) {
            Err(e) => return unavailable(format!("cannot run {}: {e}", path.display())),
            Ok((major, minor)) if major < 7 => {
                return unavailable(format!("smartctl {major}.{minor} is too old, 7.0+ needed"));
            }
            Ok(_) => {}
        }
        if unsafe { libc::geteuid() } == 0 {
            return Smartctl::Ready { path, prefix: vec![] };
        }
        for tool in ["sudo", "doas"] {
            let Some(t) = find_exe(tool) else { continue };
            let ok = run(Command::new(&t).arg("-n").arg(&path).arg("--version"), PROBE_TIMEOUT, ())
                .is_ok_and(|o| o.status.success());
            if ok {
                return Smartctl::Ready { path, prefix: vec![t.into(), "-n".into()] };
            }
        }
        unavailable(format!("smartctl needs root: `sudo -n {}` not allowed", path.display()))
    }

    /// Reads one disk's temperature into its state with smartctl.
    fn poll(&self, t: &Target) -> Result<(), String> {
        let Smartctl::Ready { path, prefix } = self else { return Err("smartctl unavailable".into()) };
        let dtypes: Vec<String> = match &t.state.lock().unwrap().dtype {
            Some(d) => vec![d.clone()],
            None if t.usb => vec![String::new(), "sat".into()],
            None => vec![String::new()],
        };
        let dev = format!("/dev/{}", t.name.replace('!', "/"));
        let mut why = "no SMART temperature".to_string();
        for dt in dtypes {
            if t.inflight.swap(true, Ordering::SeqCst) {
                why = "previous SMART read still running (stuck device?)".into();
                break;
            }
            let mut cmd = match prefix.split_first() {
                Some((tool, args)) => {
                    let mut c = Command::new(tool);
                    c.args(args).arg(path);
                    c
                }
                None => Command::new(path),
            };
            cmd.args(["-j", "-n", "standby", "-A"]);
            if !dt.is_empty() {
                cmd.args(["-d", &dt]);
            }
            cmd.arg(&dev);
            let out = match run(&mut cmd, SMART_TIMEOUT, InFlight(t.inflight.clone())) {
                Ok(o) => o,
                Err(e) => {
                    why = format!("smartctl: {e}");
                    break;
                }
            };
            match parse(&out) {
                Reading::Temp(v) => {
                    let mut s = t.state.lock().unwrap();
                    *s = SmartState { temp: Some(v), note: String::new(), sleeping: false, dtype: Some(dt) };
                    return Ok(());
                }
                Reading::Asleep => {
                    set_asleep(t);
                    return Ok(());
                }
                Reading::Nothing(msg) => why = msg.unwrap_or(why),
            }
        }
        Err(why)
    }
}

fn set_temp(t: &Target, v: f64) {
    let mut s = t.state.lock().unwrap();
    *s = SmartState { temp: Some(v), note: String::new(), sleeping: false, dtype: s.dtype.take() };
}

fn set_asleep(t: &Target) {
    let mut s = t.state.lock().unwrap();
    s.temp = None;
    s.sleeping = true;
    s.note = "standby (sleeping)".into();
}

/// Built-in reader on its own thread, so a bridge that never answers can't stall the poller.
fn native_read(t: &Target, dev: &str) -> Result<native::Reading, String> {
    if t.inflight.swap(true, Ordering::SeqCst) {
        return Err("previous SMART read still running (stuck device?)".into());
    }
    let guard = InFlight(t.inflight.clone());
    let (tx, rx) = mpsc::channel();
    let dev = dev.to_string();
    thread::spawn(move || {
        let r = native::read(&dev);
        drop(guard);
        let _ = tx.send(r);
    });
    rx.recv_timeout(SMART_TIMEOUT).unwrap_or_else(|_| Err(format!("timed out after {}s", SMART_TIMEOUT.as_secs())))
}

impl Smart {
    pub fn resolve(custom: Option<&Path>) -> Smart {
        let missing_caps = native::missing_caps();
        Smart { native: !missing_caps.contains(&"cap_sys_rawio"), missing_caps, ctl: Smartctl::resolve(custom) }
    }

    /// (what is wrong, how to fix it) when the built-in reader is off or may fail to open
    /// disks for lack of capabilities, but disks can still be read some other way.
    pub fn degraded(&self) -> Option<(String, String)> {
        if self.missing_caps.is_empty() || self.unavailable().is_some() {
            return None;
        }
        let missing = self.missing_caps.join(", ");
        let reason = if self.native {
            format!("built-in SMART reader may fail to open disks (missing {missing})")
        } else {
            format!("built-in SMART reader off (missing {missing}), using smartctl")
        };
        let exe = env::current_exe().map_or_else(|_| "disktop".into(), |p| p.display().to_string());
        Some((reason, format!("sudo setcap cap_sys_rawio,cap_dac_read_search+ep {exe}")))
    }

    /// Why no disk can be read at all (None when either reader is usable).
    pub fn unavailable(&self) -> Option<(String, String)> {
        if self.native {
            return None;
        }
        match &self.ctl {
            Smartctl::Ready { .. } => None,
            Smartctl::Unavailable { reason } => Some((
                format!("no SMART access (not root, no CAP_SYS_RAWIO; {reason})"),
                "run as root, or give disktop the capabilities from --help"
                    .into(),
            )),
        }
    }

    /// Reads one disk's temperature into its state. Blocks up to SMART_TIMEOUT per try.
    pub fn poll(&self, t: &Target) {
        let dev = format!("/dev/{}", t.name.replace('!', "/"));
        let mut why = String::new();
        if self.native {
            match native_read(t, &dev) {
                Ok(native::Reading::Temp(v)) => return set_temp(t, v),
                Ok(native::Reading::Asleep) => return set_asleep(t),
                Err(e) => why = e,
            }
        }
        match &self.ctl {
            Smartctl::Ready { .. } => match self.ctl.poll(t) {
                Ok(()) => return,
                Err(e) if why.is_empty() => why = e,
                Err(e) => why = format!("{why}; smartctl: {e}"),
            },
            Smartctl::Unavailable { reason } if why.is_empty() => why = reason.clone(),
            Smartctl::Unavailable { .. } => {}
        }
        let mut s = t.state.lock().unwrap();
        s.temp = None;
        s.sleeping = false;
        s.note = why;
    }
}

/// Background thread polling `Msg::Disks` targets every SMART_PERIOD, or right away on `Msg::Wake`.
pub fn spawn_poller(smart: Arc<Smart>) -> Sender<Msg> {
    let (tx, rx) = mpsc::channel();
    if smart.unavailable().is_some() {
        return tx; // receiver dropped: sends are ignored
    }
    thread::spawn(move || {
        let mut targets: Vec<Target> = Vec::new();
        loop {
            match rx.recv_timeout(SMART_PERIOD) {
                Ok(Msg::Disks(t)) => targets = t,
                Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(m) = rx.try_recv() {
                if let Msg::Disks(t) = m {
                    targets = t;
                }
            }
            for t in &targets {
                smart.poll(t);
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn out(stdout: &str, stderr: &str) -> Output {
        Output { status: ExitStatus::from_raw(0), stdout: stdout.into(), stderr: stderr.into() }
    }

    #[test]
    fn parses_smartctl_json() {
        assert!(matches!(parse(&out(r#"{"temperature":{"current":41}}"#, "")), Reading::Temp(t) if t == 41.0));
        let standby = r#"{"smartctl":{"messages":[{"string":"Device is in STANDBY mode, exit(2)","severity":"information"}]}}"#;
        assert!(matches!(parse(&out(standby, "")), Reading::Asleep));
        let err = r#"{"smartctl":{"messages":[{"string":"Smartctl open device: /dev/sdz failed: No such device","severity":"error"}]}}"#;
        assert!(matches!(parse(&out(err, "")), Reading::Nothing(Some(m)) if m.contains("No such device")));
        let sudo = parse(&out("", "sudo: a password is required\n"));
        assert!(matches!(sudo, Reading::Nothing(Some(m)) if m == "sudo: a password is required"));
    }

    #[test]
    fn missing_custom_smartctl_is_reported() {
        let s = Smartctl::resolve(Some(Path::new("/nonexistent/smartctl")));
        assert!(matches!(s, Smartctl::Unavailable { reason } if reason.contains("not an executable file")));
    }

    #[test]
    fn timeout_kills_child() {
        let flag = Arc::new(AtomicBool::new(true));
        let r = run(Command::new("sleep").arg("5"), Duration::from_millis(200), InFlight(flag.clone()));
        assert!(r.unwrap_err().contains("timed out"));
        thread::sleep(Duration::from_millis(300));
        assert!(!flag.load(Ordering::SeqCst), "SIGTERM should have ended the child");
    }
}
