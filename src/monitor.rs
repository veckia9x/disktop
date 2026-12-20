//! Keeps the disk list current and feeds the smartctl poller.

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use crate::smart::{self, Msg, Smart, Target};
use crate::sys::{self, Disk};

pub struct Monitor {
    /// Sorted NVMe, SSD, HDD, then by name.
    pub disks: Vec<Disk>,
    pub smart: Arc<Smart>,
    poller: Option<Sender<Msg>>,
}

impl Monitor {
    /// `background`: poll smartctl from a thread (TUI) instead of on demand (--once).
    pub fn new(smartctl: Option<&Path>, background: bool) -> Monitor {
        let smart = Arc::new(Smart::resolve(smartctl));
        let poller = background.then(|| smart::spawn_poller(smart.clone()));
        let mut m = Monitor { disks: Vec::new(), smart, poller };
        m.rescan();
        m
    }

    pub fn rescan(&mut self) {
        let names = sys::list_disks();
        let mut old: HashMap<String, Disk> = self.disks.drain(..).map(|d| (d.name.clone(), d)).collect();
        let mut changed = names.len() != old.len();
        let mut disks = Vec::with_capacity(names.len());
        for n in names {
            let id = sys::ident(&n);
            match old.remove(&n) {
                Some(d) if d.ident == id => disks.push(d),
                _ => {
                    changed = true;
                    disks.push(Disk::new(&n, id));
                }
            }
        }
        disks.sort_by(|a, b| (a.kind.order(), &a.name).cmp(&(b.kind.order(), &b.name)));
        self.disks = disks;
        if changed {
            let targets = self.targets();
            if let Some((reason, _)) = self.smart.unavailable() {
                for t in &targets {
                    t.state.lock().unwrap().note = reason.to_string();
                }
            }
            if let Some(tx) = &self.poller {
                let _ = tx.send(Msg::Disks(targets));
            }
        }
    }

    fn targets(&self) -> Vec<Target> {
        self.disks
            .iter()
            .filter(|d| d.hwmon.is_none())
            .map(|d| Target {
                name: d.name.clone(),
                usb: d.link.iface == "USB",
                state: d.smart.clone(),
                inflight: d.smart_busy.clone(),
            })
            .collect()
    }

    /// Disks whose temperature can only come from smartctl.
    pub fn needs_smart(&self) -> Vec<&str> {
        self.disks.iter().filter(|d| d.hwmon.is_none()).map(|d| d.name.as_str()).collect()
    }

    pub fn sample(&mut self) {
        let (st, now) = (sys::read_diskstats(), Instant::now());
        for d in &mut self.disks {
            if let Some(s) = st.get(&d.name) {
                d.update(*s, now);
            }
        }
    }

    pub fn wake_smart(&self) {
        if let Some(tx) = &self.poller {
            let _ = tx.send(Msg::Wake);
        }
    }

    /// Synchronous smartctl round, for --once.
    pub fn poll_smart_now(&self) {
        for t in self.targets() {
            self.smart.poll(&t);
        }
    }
}
