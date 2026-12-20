//! Disk discovery from sysfs/udev: identity, link speed, hwmon sensor, I/O counters.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::smart::SmartState;

pub const SECTOR: u64 = 512;
const HIST: usize = 1024;

// GT/s -> (generation, usable bytes/s per lane)
const PCIE: [(f64, u32, f64); 6] = [
    (2.5, 1, 250e6),
    (5.0, 2, 500e6),
    (8.0, 3, 984.6e6),
    (16.0, 4, 1969.2e6),
    (32.0, 5, 3938.5e6),
    (64.0, 6, 7563e6),
];
const USB: [(f64, &str); 8] = [
    (1.5, "USB 1.0"),
    (12.0, "USB 1.1"),
    (480.0, "USB 2.0"),
    (5000.0, "USB 3.2 Gen 1"),
    (10000.0, "USB 3.2 Gen 2"),
    (20000.0, "USB 3.2 Gen 2x2"),
    (40000.0, "USB4"),
    (80000.0, "USB4 v2"),
];

pub fn rd(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn realpath(p: impl AsRef<Path>) -> Option<PathBuf> {
    fs::canonicalize(p).ok()
}

fn udev_props(name: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    let data = rd(format!("/sys/block/{name}/dev"))
        .and_then(|dev| fs::read_to_string(format!("/run/udev/data/b{dev}")).ok());
    for line in data.as_deref().unwrap_or("").lines() {
        if let Some((k, v)) = line.strip_prefix("E:").and_then(|l| l.split_once('=')) {
            props.insert(k.to_string(), v.to_string());
        }
    }
    props
}

pub struct Link {
    pub iface: &'static str, // NVMe / SATA / USB / ...
    pub text: String,        // e.g. "PCIe 4.0 x4"
    pub bw: Option<f64>,     // theoretical bytes/s
    pub degraded: Option<String>, // why the link is below capability
    pub extra: String,
}

impl Link {
    fn new(iface: &'static str, text: &str) -> Link {
        Link { iface, text: text.to_string(), bw: None, degraded: None, extra: String::new() }
    }

    pub fn label(&self) -> String {
        if self.text.starts_with(self.iface) {
            self.text.clone()
        } else {
            format!("{} {}", self.iface, self.text)
        }
    }
}

/// `p` and its parents, nearest first, stopping above the bus root (/sys/devices/pci0000:00).
fn ancestors(p: &Path) -> impl Iterator<Item = &Path> {
    p.ancestors().take_while(|a| a.starts_with("/sys/devices") && a.components().count() > 4)
}

/// "nvme0n1" -> "nvme0"
fn nvme_ctrl(name: &str) -> Option<String> {
    let rest = name.strip_prefix("nvme")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| format!("nvme{digits}"))
}

fn parse_pcie(speed: Option<String>, width: Option<String>) -> Option<(Option<u32>, u32, f64, f64)> {
    let gt: f64 = speed?.split_whitespace().next()?.parse().ok()?;
    let w: u32 = width?.parse().ok()?;
    let (generation, lane) = PCIE
        .iter()
        .find(|p| p.0 == gt)
        .map_or((None, 0.0), |p| (Some(p.1), p.2));
    Some((generation, w, gt, lane * w as f64))
}

fn pcie_link(pci: &Path) -> Link {
    let cur = parse_pcie(rd(pci.join("current_link_speed")), rd(pci.join("current_link_width")));
    let mx = parse_pcie(rd(pci.join("max_link_speed")), rd(pci.join("max_link_width")));
    let Some((generation, w, gt, bw)) = cur else {
        return Link::new("NVMe", "PCIe ?");
    };
    let text = match generation {
        Some(g) => format!("PCIe {g}.0 x{w}"),
        None => format!("PCIe {gt} GT/s x{w}"),
    };
    let degraded = mx.filter(|m| m.2 > gt || m.1 > w).map(|m| match m.0 {
        Some(g) => format!("max PCIe {g}.0 x{}", m.1),
        None => format!("max {} GT/s x{}", m.2, m.1),
    });
    Link { iface: "NVMe", text, bw: (bw > 0.0).then_some(bw), degraded, extra: format!("{gt} GT/s") }
}

fn usb_link(p: &Path) -> Link {
    let mbps: f64 = rd(p.join("speed")).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let label = USB.iter().find(|u| u.0 == mbps).map_or("USB", |u| u.1);
    let ver = rd(p.join("version")).unwrap_or_default();
    let mut drv = "";
    for e in fs::read_dir(p).into_iter().flatten().flatten() {
        if !e.file_name().to_string_lossy().contains(':') {
            continue;
        }
        match realpath(e.path().join("driver")).as_deref().and_then(Path::file_name).and_then(|n| n.to_str()) {
            Some("uas") => drv = "UAS",
            Some("usb-storage") => drv = "BOT",
            _ => continue,
        }
        break;
    }
    let degraded = ver
        .parse::<f64>()
        .is_ok_and(|v| v >= 3.0 && mbps <= 480.0)
        .then(|| format!("device is USB {ver}, port runs USB 2"));
    let rate = if mbps >= 1000.0 { format!("{} Gb/s", mbps / 1000.0) } else { format!("{mbps} Mb/s") };
    // rough usable bandwidth: 8b/10b below 10G, 128b/132b above
    let bw = mbps * 1e6 / 8.0 * if mbps <= 5000.0 { 0.8 } else { 0.97 };
    let extra = if drv.is_empty() { rate } else { format!("{rate} · {drv}") };
    Link { iface: "USB", text: label.to_string(), bw: (bw > 0.0).then_some(bw), degraded, extra }
}

/// libata port number from a path containing ".../ataN/...".
fn ata_port(syspath: &Path) -> Option<String> {
    syspath.components().find_map(|c| {
        let n = c.as_os_str().to_str()?.strip_prefix("ata")?;
        (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.to_string())
    })
}

fn sata_link(port: &str) -> Link {
    let (exact, pmp) = (format!("link{port}"), format!("link{port}."));
    let mut links: Vec<PathBuf> = fs::read_dir("/sys/class/ata_link")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n == exact || n.starts_with(&pmp)
        })
        .map(|e| e.path())
        .collect();
    links.sort();
    let spd = links.first().and_then(|l| rd(l.join("sata_spd"))).unwrap_or_default();
    let g: String = spd.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let (generation, bw) = match g.as_str() {
        "1.5" => ("SATA I", Some(150e6)),
        "3.0" => ("SATA II", Some(300e6)),
        "6.0" => ("SATA III", Some(600e6)),
        "" => return Link { extra: "link down?".into(), ..Link::new("SATA", "SATA") },
        _ => ("SATA", None),
    };
    Link { iface: "SATA", text: generation.into(), bw, degraded: None, extra: format!("{g} Gb/s") }
}

fn detect_link(name: &str, syspath: &Path, devpath: &Path) -> Link {
    // USB: nearest ancestor that is a USB device (has speed + idVendor)
    if let Some(p) = ancestors(syspath).find(|p| p.join("idVendor").exists() && p.join("speed").exists()) {
        return usb_link(p);
    }
    if let Some(port) = ata_port(syspath) {
        return sata_link(&port);
    }
    if let Some(ctrl) = nvme_ctrl(name) {
        let cands = [Some(devpath.to_path_buf()), realpath(format!("/sys/class/nvme/{ctrl}/device"))];
        for cand in cands.iter().flatten() {
            if let Some(p) = ancestors(cand).find(|p| p.join("current_link_speed").exists()) {
                return pcie_link(p);
            }
        }
        return Link::new("NVMe", "NVMe");
    }
    if name.starts_with("mmcblk") {
        return Link::new("MMC", "SD/eMMC");
    }
    if name.starts_with("vd") {
        return Link::new("virtio", "virtio");
    }
    Link::new("SCSI", "SCSI")
}

fn find_hwmon(name: &str, devpath: &Path) -> Option<PathBuf> {
    let mut roots = vec![devpath.to_path_buf()];
    roots.extend(nvme_ctrl(name).and_then(|c| realpath(format!("/sys/class/nvme/{c}"))));
    let mut best: Option<(usize, PathBuf)> = None;
    for e in fs::read_dir("/sys/class/hwmon").into_iter().flatten().flatten() {
        let Some(dev) = realpath(e.path().join("device")) else { continue };
        let len = dev.as_os_str().len();
        if roots.iter().any(|r| dev.starts_with(r)) && best.as_ref().is_none_or(|b| len > b.0) {
            best = Some((len, e.path()));
        }
    }
    best.map(|b| b.1)
}

pub type Stats = [u64; 11];

pub fn read_diskstats() -> HashMap<String, Stats> {
    let mut out = HashMap::new();
    for line in fs::read_to_string("/proc/diskstats").unwrap_or_default().lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 14 {
            continue;
        }
        let mut s = [0u64; 11];
        for (i, v) in s.iter_mut().enumerate() {
            *v = p[3 + i].parse().unwrap_or(0);
        }
        out.insert(p[2].to_string(), s);
    }
    out
}

pub fn list_disks() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        // no device link: loop, zram, dm-*, md*
        .filter(|b| Path::new("/sys/block").join(b).join("device").exists())
        .filter(|b| !b.starts_with("sr") && !b.starts_with("fd"))
        .filter(|b| rd(format!("/sys/block/{b}/size")).is_some_and(|s| s != "0"))
        .collect();
    names.sort();
    names
}

/// Changes when a different device takes over the same name (unplug + replug).
pub fn ident(name: &str) -> String {
    let dev = rd(format!("/sys/block/{name}/dev")).unwrap_or_default();
    let seq = rd(format!("/sys/block/{name}/diskseq")).unwrap_or_default();
    format!("{dev}#{seq}")
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Nvme,
    Ssd,
    Hdd,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Nvme => "NVMe",
            Kind::Ssd => "SSD",
            Kind::Hdd => "HDD",
        }
    }

    pub fn order(self) -> u8 {
        self as u8
    }

    /// (warn, crit) defaults when the sensor doesn't report thresholds
    fn limits(self) -> (f64, f64) {
        match self {
            Kind::Hdd => (45.0, 55.0),
            Kind::Ssd => (60.0, 70.0),
            Kind::Nvme => (70.0, 80.0),
        }
    }
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() == HIST {
        q.pop_front();
    }
    q.push_back(v);
}

pub struct Disk {
    pub name: String,
    pub ident: String,
    pub model: String,
    pub serial: String,
    pub kind: Kind,
    pub size: u64,
    pub link: Link,
    pub hwmon: Option<PathBuf>,
    pub warn: f64,
    pub crit: f64,
    /// Written by the smartctl poller thread for disks without hwmon.
    pub smart: Arc<Mutex<SmartState>>,
    pub smart_busy: Arc<AtomicBool>,
    pub temp: Option<f64>,
    prev: Option<(Stats, Instant)>,
    pub r_bps: f64,
    pub w_bps: f64,
    pub r_iops: f64,
    pub w_iops: f64,
    pub util: f64,
    pub lat: f64,
    pub qd: f64,
    pub tot_r: u64,
    pub tot_w: u64,
    pub peak_r: f64,
    pub peak_w: f64,
    pub h_r: VecDeque<f64>,
    pub h_w: VecDeque<f64>,
    pub h_t: VecDeque<Option<f64>>,
}

impl Disk {
    pub fn new(name: &str, ident: String) -> Disk {
        let b = PathBuf::from(format!("/sys/block/{name}"));
        let syspath = realpath(&b).unwrap_or_else(|| b.clone());
        let devpath = realpath(b.join("device")).unwrap_or_else(|| b.join("device"));
        let u = udev_props(name);
        let model = u
            .get("ID_MODEL")
            .map(|m| m.replace('_', " "))
            .filter(|m| !m.is_empty())
            .or_else(|| rd(b.join("device/model")).filter(|m| !m.is_empty()))
            .unwrap_or_else(|| "?".into())
            .trim()
            .to_string();
        let serial = u
            .get("ID_SERIAL_SHORT")
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| rd(b.join("device/serial")))
            .unwrap_or_default();
        let rota = rd(b.join("queue/rotational")).as_deref() == Some("1");
        let size = rd(b.join("size")).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) * SECTOR;
        let kind = if name.starts_with("nvme") {
            Kind::Nvme
        } else if rota {
            Kind::Hdd
        } else {
            Kind::Ssd
        };
        let link = detect_link(name, &syspath, &devpath);
        let hwmon = find_hwmon(name, &devpath);
        let (mut warn, mut crit) = kind.limits();
        if let Some(h) = &hwmon {
            for (slot, file) in [(&mut warn, "temp1_max"), (&mut crit, "temp1_crit")] {
                let v = rd(h.join(file)).and_then(|s| s.parse::<f64>().ok()).map(|v| v / 1000.0);
                if let Some(v) = v.filter(|v| (30.0..=150.0).contains(v)) {
                    *slot = v;
                }
            }
            if crit <= warn {
                crit = warn + 5.0;
            }
        }
        Disk {
            name: name.to_string(),
            ident,
            model,
            serial,
            kind,
            size,
            link,
            hwmon,
            warn,
            crit,
            smart: Arc::default(),
            smart_busy: Arc::default(),
            temp: None,
            prev: None,
            r_bps: 0.0,
            w_bps: 0.0,
            r_iops: 0.0,
            w_iops: 0.0,
            util: 0.0,
            lat: 0.0,
            qd: 0.0,
            tot_r: 0,
            tot_w: 0,
            peak_r: 0.0,
            peak_w: 0.0,
            h_r: VecDeque::new(),
            h_w: VecDeque::new(),
            h_t: VecDeque::new(),
        }
    }

    pub fn temp_src(&self) -> &'static str {
        if self.hwmon.is_some() { "hwmon" } else { "smart" }
    }

    /// Why there is no temperature right now.
    pub fn temp_note(&self) -> String {
        let s = self.smart.lock().unwrap();
        if !s.note.is_empty() {
            s.note.clone()
        } else if s.sleeping {
            "drive asleep".into()
        } else {
            "waiting…".into()
        }
    }

    pub fn update(&mut self, st: Stats, now: Instant) {
        if let Some((p, pt)) = &self.prev {
            let dt = now.duration_since(*pt).as_secs_f64();
            if dt > 0.0 {
                // counters only go backwards when they wrap or reset: count that as 0
                let d: Vec<f64> = st.iter().zip(p).map(|(a, b)| a.saturating_sub(*b) as f64).collect();
                self.r_bps = d[2] * SECTOR as f64 / dt;
                self.w_bps = d[6] * SECTOR as f64 / dt;
                self.r_iops = d[0] / dt;
                self.w_iops = d[4] / dt;
                self.util = (d[9] / (dt * 10.0)).min(100.0);
                let ios = d[0] + d[4];
                self.lat = if ios > 0.0 { (d[3] + d[7]) / ios } else { 0.0 };
                self.qd = d[10] / (dt * 1000.0);
                self.peak_r = self.peak_r.max(self.r_bps);
                self.peak_w = self.peak_w.max(self.w_bps);
                push(&mut self.h_r, self.r_bps);
                push(&mut self.h_w, self.w_bps);
            }
        }
        self.prev = Some((st, now));
        self.tot_r = st[2] * SECTOR;
        self.tot_w = st[6] * SECTOR;
        self.temp = match &self.hwmon {
            Some(h) => rd(h.join("temp1_input")).and_then(|v| v.parse::<f64>().ok()).map(|v| v / 1000.0),
            None => self.smart.lock().unwrap().temp,
        };
        if !self.h_r.is_empty() {
            push(&mut self.h_t, self.temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(nvme_ctrl("nvme12n1").as_deref(), Some("nvme12"));
        assert_eq!(nvme_ctrl("sda"), None);
        let p = Path::new("/sys/devices/pci0000:00/0000:00:17.0/ata3/host2/target2:0:0/2:0:0:0/block/sda");
        assert_eq!(ata_port(p).as_deref(), Some("3"));
        assert_eq!(ata_port(Path::new("/sys/devices/x/atapi/y")), None);
    }

    #[test]
    fn ancestors_stop_at_bus_root() {
        let p = Path::new("/sys/devices/pci0000:00/0000:00:01.0/nvme/nvme0");
        let last = ancestors(p).last().unwrap();
        assert_eq!(last, Path::new("/sys/devices/pci0000:00/0000:00:01.0"));
    }

    #[test]
    fn pcie() {
        let l = parse_pcie(Some("16.0 GT/s PCIe".into()), Some("4".into())).unwrap();
        assert_eq!((l.0, l.1), (Some(4), 4));
        assert!(parse_pcie(Some("Unknown".into()), Some("4".into())).is_none());
    }
}
