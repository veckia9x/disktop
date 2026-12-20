//! Built-in SMART temperature reader: SG_IO ioctls straight to /dev/sdX, no smartctl.
//!
//! ATA disks (SATA, and USB enclosures with a SAT bridge) get ATA PASS-THROUGH(16):
//! CHECK POWER MODE first, so a sleeping HDD is never spun up, then SMART READ DATA
//! (attributes 194/190/231) and, if those have no temperature, the SCT status.
//! Anything that rejects ATA commands (SAS, SCSI-only bridges) gets LOG SENSE page 0x0D.
//!
//! The kernel only accepts these commands from a process with CAP_SYS_RAWIO, and
//! opening /dev/sdX needs read access: root, or `setcap cap_sys_rawio,cap_dac_read_search+ep`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const SG_IO: libc::c_ulong = 0x2285;
const SG_DXFER_NONE: i32 = -1;
const SG_DXFER_FROM_DEV: i32 = -3;
const IO_TIMEOUT_MS: u32 = 8000;
const CAP_DAC_OVERRIDE: u32 = 1;
const CAP_DAC_READ_SEARCH: u32 = 2;
const CAP_SYS_RAWIO: u32 = 17;

#[repr(C)]
struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut libc::c_void,
    cmdp: *const u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
}

pub enum Reading {
    Temp(f64),
    Asleep,
}

/// Effective capability set of this process.
fn cap_eff() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let hex = s.lines().find_map(|l| l.strip_prefix("CapEff:"))?;
            u64::from_str_radix(hex.trim(), 16).ok()
        })
        .unwrap_or(0)
}

/// The capabilities from the setcap recipe that this process lacks. Root has them all.
/// cap_dac_override also lets it open /dev/sdX, so that one counts as having access.
pub fn missing_caps() -> Vec<&'static str> {
    let caps = cap_eff();
    let has = |bit: u32| caps >> bit & 1 == 1;
    let mut m = Vec::new();
    if !has(CAP_SYS_RAWIO) {
        m.push("cap_sys_rawio");
    }
    if !has(CAP_DAC_READ_SEARCH) && !has(CAP_DAC_OVERRIDE) {
        m.push("cap_dac_read_search");
    }
    m
}

struct Reply {
    sense: [u8; 32],
    sense_len: usize,
    data: Vec<u8>,
}

fn sg_io(f: &File, cdb: &[u8], data_len: usize) -> Result<Reply, String> {
    let mut data = vec![0u8; data_len];
    let mut sense = [0u8; 32];
    let mut h = SgIoHdr {
        interface_id: b'S' as i32,
        dxfer_direction: if data_len == 0 { SG_DXFER_NONE } else { SG_DXFER_FROM_DEV },
        cmd_len: cdb.len() as u8,
        mx_sb_len: sense.len() as u8,
        iovec_count: 0,
        dxfer_len: data_len as u32,
        dxferp: if data_len == 0 { std::ptr::null_mut() } else { data.as_mut_ptr().cast() },
        cmdp: cdb.as_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: IO_TIMEOUT_MS,
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    // SAFETY: `h` points at buffers that outlive the call; SG_IO only writes within the
    // lengths given in the header.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), SG_IO as _, &mut h) };
    if rc < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    let r = Reply { sense, sense_len: h.sb_len_wr as usize, data };
    // with CK_COND the "failure" is the sense data carrying the ATA registers
    let bad_transport = h.host_status != 0 || h.driver_status & 0x7 != 0;
    let bad_status = h.status != 0 && r.ata_regs().is_none();
    if bad_transport || bad_status {
        Err(describe_failure(h.status, h.host_status, &r))
    } else {
        Ok(r)
    }
}

fn describe_failure(status: u8, host: u16, r: &Reply) -> String {
    if host != 0 {
        return format!("transport error (host status {host:#x})");
    }
    let s = &r.sense[..r.sense_len.min(r.sense.len())];
    match s.first().map(|b| b & 0x7f) {
        Some(0x70 | 0x71) if s.len() >= 14 => {
            format!("SCSI check condition: key {:#x} asc {:#04x}/{:#04x}", s[2] & 0xf, s[12], s[13])
        }
        Some(0x72 | 0x73) if s.len() >= 4 => {
            format!("SCSI check condition: key {:#x} asc {:#04x}/{:#04x}", s[1] & 0xf, s[2], s[3])
        }
        _ => format!("command failed (status {status:#x})"),
    }
}

impl Reply {
    /// (error, count, status) of the ATA Status Return descriptor in the sense data.
    fn ata_regs(&self) -> Option<(u8, u8, u8)> {
        let s = &self.sense[..self.sense_len.min(self.sense.len())];
        if s.len() < 8 || s[0] & 0x7f != 0x72 {
            return None;
        }
        let end = (8 + s[7] as usize).min(s.len());
        let mut i = 8;
        while i + 14 <= end {
            if s[i] == 0x09 {
                return Some((s[i + 3], s[i + 5], s[i + 13]));
            }
            i += 2 + s[i + 1] as usize;
        }
        None
    }
}

/// ATA PASS-THROUGH(16). `proto`: 3 non-data, 4 PIO data-in. `regs`: features, count,
/// lba low/mid/high, device (all 28-bit, so the high-order halves stay zero).
fn ata16(proto: u8, ck_cond: bool, regs: [u8; 6], cmd: u8) -> [u8; 16] {
    let [feat, count, lo, mid, hi, dev] = regs;
    let mut c = [0u8; 16];
    c[0] = 0x85;
    c[1] = proto << 1;
    // data-in: t_dir = to host, byte_block = 1, length in the sector count field
    c[2] = if proto == 4 { 0x0e } else { u8::from(ck_cond) << 5 };
    c[4] = feat;
    c[6] = count;
    c[8] = lo;
    c[10] = mid;
    c[12] = hi;
    c[13] = dev;
    c[14] = cmd;
    c
}

/// `Some(true)` = the drive is in standby/sleep; None = the bridge didn't tell.
fn standby(f: &File) -> Option<bool> {
    let cdb = ata16(3, true, [0; 6], 0xE5);
    let (_, count, _) = sg_io(f, &cdb, 0).ok()?.ata_regs()?;
    Some(matches!(count, 0x00 | 0x01))
}

const SMART_CMD: u8 = 0xB0;
const SMART_HI: u8 = 0xC2;
const SMART_MID: u8 = 0x4F;

fn smart_read_data(f: &File) -> Result<Vec<u8>, String> {
    let cdb = ata16(4, false, [0xD0, 1, 0, SMART_MID, SMART_HI, 0], SMART_CMD);
    sg_io(f, &cdb, 512).map(|r| r.data)
}

fn smart_sct_status(f: &File) -> Result<Vec<u8>, String> {
    // SMART READ LOG, log address 0xE0 (SCT command/status), one sector
    let cdb = ata16(4, false, [0xD5, 1, 0xE0, SMART_MID, SMART_HI, 0], SMART_CMD);
    sg_io(f, &cdb, 512).map(|r| r.data)
}

fn plausible(t: i64) -> Option<f64> {
    (1..=120).contains(&t).then_some(t as f64)
}

/// Temperature from the SMART attribute table (194, then 190, then 231).
fn attr_temp(data: &[u8]) -> Result<Option<f64>, String> {
    if data.len() < 512 || data.iter().all(|&b| b == 0) {
        return Err("empty SMART data".into());
    }
    if data.iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
        return Err("SMART data has a bad checksum".into());
    }
    for want in [194u8, 190, 231] {
        for a in data[2..362].chunks_exact(12) {
            if a[0] == want {
                if let Some(t) = plausible(a[5] as i64) {
                    return Ok(Some(t));
                }
            }
        }
    }
    Ok(None)
}

/// Current temperature (signed byte at offset 200) of the SCT status page.
fn sct_temp(data: &[u8]) -> Option<f64> {
    let b = *data.get(200)?;
    // 0x80 = "not available"
    plausible(i64::from(b as i8))
}

fn ata_read(f: &File) -> Result<Reading, String> {
    if standby(f) == Some(true) {
        return Ok(Reading::Asleep);
    }
    let data = smart_read_data(f)?;
    if let Some(t) = attr_temp(&data)? {
        return Ok(Reading::Temp(t));
    }
    match smart_sct_status(f) {
        Ok(d) => sct_temp(&d).map(Reading::Temp).ok_or_else(|| "no SMART temperature".into()),
        Err(_) => Err("no SMART temperature".into()),
    }
}

/// LOG SENSE, page 0x0D (Temperature), parameter 0.
fn scsi_read(f: &File) -> Result<Reading, String> {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x4D;
    cdb[2] = 0x40 | 0x0D; // PC = current values
    cdb[7] = 0x01; // allocation length 0x0100
    let r = sg_io(f, &cdb, 256)?;
    let page_len = u16::from_be_bytes([r.data[2], r.data[3]]) as usize;
    let page = &r.data[4..(4 + page_len).min(r.data.len())];
    let mut i = 0;
    while i + 4 <= page.len() {
        let (code, len) = (u16::from_be_bytes([page[i], page[i + 1]]), page[i + 3] as usize);
        if code == 0 && len >= 2 && i + 4 + len <= page.len() {
            return plausible(i64::from(page[i + 5])).map(Reading::Temp).ok_or_else(|| "no SCSI temperature".into());
        }
        i += 4 + len;
    }
    Err("no SCSI temperature".into())
}

/// Reads `/dev/<name>`. Errors are meant to be shown to the user.
pub fn read(dev: &str) -> Result<Reading, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dev)
        .map_err(|e| format!("cannot open {dev}: {e}"))?;
    match ata_read(&f) {
        Ok(r) => Ok(r),
        Err(ata) => scsi_read(&f).map_err(|scsi| format!("{ata}; {scsi}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(attrs: &[(u8, u8)]) -> Vec<u8> {
        let mut d = vec![0u8; 512];
        d[0] = 0x10;
        for (i, (id, raw)) in attrs.iter().enumerate() {
            d[2 + i * 12] = *id;
            d[2 + i * 12 + 5] = *raw;
        }
        let sum = d.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        d[511] = 0u8.wrapping_sub(sum);
        d
    }

    #[test]
    fn picks_194_before_190() {
        assert_eq!(attr_temp(&table(&[(190, 30), (194, 41)])), Ok(Some(41.0)));
        assert_eq!(attr_temp(&table(&[(190, 30)])), Ok(Some(30.0)));
        assert_eq!(attr_temp(&table(&[(9, 30)])), Ok(None));
    }

    #[test]
    fn rejects_garbage() {
        assert!(attr_temp(&[0; 512]).is_err());
        let mut bad = table(&[(194, 41)]);
        bad[100] ^= 1;
        assert!(attr_temp(&bad).unwrap_err().contains("checksum"));
        assert_eq!(attr_temp(&table(&[(194, 0)])), Ok(None));
    }

    #[test]
    fn sct_signed_byte() {
        let mut d = vec![0u8; 512];
        d[200] = 38;
        assert_eq!(sct_temp(&d), Some(38.0));
        d[200] = 0x80;
        assert_eq!(sct_temp(&d), None);
    }

    #[test]
    fn ata_return_descriptor() {
        let mut sense = [0u8; 32];
        sense[0] = 0x72;
        sense[7] = 14;
        sense[8] = 0x09;
        sense[9] = 0x0c;
        sense[8 + 5] = 0xFF;
        sense[8 + 13] = 0x50;
        let r = Reply { sense, sense_len: 22, data: vec![] };
        assert_eq!(r.ata_regs(), Some((0, 0xFF, 0x50)));
        let none = Reply { sense: [0; 32], sense_len: 0, data: vec![] };
        assert_eq!(none.ata_regs(), None);
    }

    #[test]
    fn cdb_layout() {
        let c = ata16(4, false, [0xD0, 1, 0, 0x4F, 0xC2, 0], 0xB0);
        assert_eq!(c[..3], [0x85, 0x08, 0x0e]);
        assert_eq!((c[4], c[6], c[10], c[12], c[14]), (0xD0, 1, 0x4F, 0xC2, 0xB0));
        let p = ata16(3, true, [0; 6], 0xE5);
        assert_eq!((p[1], p[2], p[14]), (0x06, 0x20, 0xE5));
    }
}
