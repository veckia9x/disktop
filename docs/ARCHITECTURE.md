# Architecture

disktop is a single static binary (Rust 2024, musl). Dependencies: `crossterm`
(terminal), `serde_json` (smartctl fallback output) and `libc` (ioctl, setsid, kill).
It reads everything else from `/sys`, `/proc` and `/run/udev`.

## Modules

| File | Role |
|---|---|
| `src/main.rs` | Argument parsing, `--help` text, `--once` plain-text mode, entry point. |
| `src/monitor.rs` | `Monitor`: keeps the disk list current (rescan on change), samples I/O counters, hands the disks that need SMART to the poller. |
| `src/sys.rs` | Disk discovery from sysfs/udev: identity, link detection (PCIe, SATA, USB), hwmon sensor lookup, `/proc/diskstats` counters, the `Disk` model with its histories. |
| `src/smart.rs` | SMART temperature orchestration: the poller thread, per-disk state, the smartctl fallback (path search, sudo/doas, JSON parsing, timeouts). |
| `src/native.rs` | Built-in SMART reader over `SG_IO` ioctls (no smartctl). |
| `src/ui.rs` | The TUI: screen buffer, braille graphs, panels, key handling, notice banner. |
| `src/fmt.rs` | Number formatting helpers. |

## Temperature pipeline

```
Disk has an hwmon sensor?  ── yes ─▶ read temp1_input (nvme, drivetemp)   no root needed
        │ no
        ▼
poller thread (every 60 s, or on `s`)
        │
        ├─ capabilities ok? ─ yes ─▶ native::read(/dev/X)  ── Temp / Asleep ─▶ done
        │                                   │ error
        ▼                                   ▼
   smartctl usable? ─ yes ─▶ smartctl -j -n standby -A [-d sat] ─▶ done
        │ no
        ▼
   disk note = the reason (shown in the TEMP row and in the banner)
```

### Built-in reader (`native.rs`)

1. Opens `/dev/X` read-only and non-blocking.
2. **ATA path** (SATA, USB enclosures with a SAT bridge), via ATA PASS-THROUGH(16):
   - `CHECK POWER MODE` (0xE5) with `CK_COND`: the ATA registers come back in the sense
     data. Count `0x00`/`0x01` means standby, and the disk is left alone. If the bridge
     doesn't answer, it proceeds (same as `smartctl -n standby`).
   - `SMART READ DATA` (0xB0 / 0xD0): the 512-byte table must pass its checksum;
     attribute 194, then 190, then 231 gives the temperature (raw low byte, 1–120 °C).
   - Fallback: SCT status (`SMART READ LOG` 0xE0), signed byte at offset 200.
3. **SCSI path** (SAS, SCSI-only bridges): `LOG SENSE` page 0x0D, parameter 0.
4. Runs on its own thread with a 30 s timeout; an in-flight flag stops a hung device
   from stacking up new reads.

The kernel accepts ATA pass-through only from root or `CAP_SYS_RAWIO`, and opening
`/dev/sdX` needs read access (`CAP_DAC_READ_SEARCH`, `CAP_DAC_OVERRIDE`, or group
`disk`). `native::missing_caps()` reads `CapEff` from `/proc/self/status` so disktop can
say which capability is missing. File capabilities are not inherited across `exec`
for non-root, so the `smartctl` fallback children run unprivileged (or through
`sudo`/`doas`).

### smartctl fallback (`smart.rs`)

- Found in `$PATH` (absolute entries only), then `SEARCH_DIRS`; `--smartctl PATH` overrides.
- Must be smartmontools 7.0+ (JSON). Run directly as root, else via `sudo -n` / `doas -n`
  by absolute path; the probe happens once at startup.
- Always `-n standby`. USB disks try auto-detection, then `-d sat`; the working type is
  remembered per disk. Vendor NVMe-bridge types are never tried blindly.
- Each run gets its own session (`setsid`) so sudo can't touch the TUI's terminal; on
  timeout the child gets SIGTERM.
- Only the JSON decides success: smartctl's exit status is a bit mask that is non-zero
  for harmless reasons.

### Notices

`Smart::unavailable()` is set when neither reader can work; `Smart::degraded()` when a
capability is missing but smartctl covers for it. The TUI shows them on the line above
the key bar and `--once` on stderr, only if some disk actually lacks hwmon.

## Threads

- Main thread: input, sampling `/proc/diskstats`, drawing.
- Poller thread: SMART reads, one disk at a time, writing into each disk's
  `Arc<Mutex<SmartState>>`.
- Short-lived helper threads: one per native read, one per smartctl child (to wait on it).

## Testing

`cargo test` covers the parsers (SMART table, SCT, ATA return descriptor, CDB layout,
smartctl JSON), formatting and graph fitting. Anything touching real hardware needs a
disk and the capabilities, and was verified by hand on a USB (JMicron/UAS) HDD and an
NVMe SSD.
