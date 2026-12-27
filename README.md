# disktop

[![License: CC BY-NC-SA 4.0](https://img.shields.io/badge/License-CC%20BY--NC--SA%204.0-lightgrey.svg)](https://creativecommons.org/licenses/by-nc-sa/4.0/)

TUI monitor for HDDs/SSDs, htop/nvtop style: per-disk temperature, interface/link
speed (PCIe generation and width, SATA generation, USB mode and UAS/BOT) and I/O
(throughput, IOPS, busy %, latency, queue depth), with braille graphs.

Temperature of SATA/USB disks is read by disktop itself (SG_IO), without smartmontools
and without waking a sleeping HDD.

A single static binary (Rust, musl): it doesn't depend on Python, ncurses, terminfo
or glibc, so the same file runs on any x86_64 Linux distribution.

> **AI-assisted project.** The code and the documentation in this repository were
> written with the help of an AI assistant (Claude, by Anthropic), under human direction
> and testing on real hardware. Review it as you would any code you didn't write
> yourself, especially the parts that send raw commands to disks (`src/native.rs`).
> Test it in your environment before relying on it. Use at your own risk.

## Install

Either download the prebuilt x86_64 binary from the
[Releases](https://github.com/veckia9x/disktop/releases) page (the repository is private,
so this needs access to it), or build it from source. Both give one static file that runs
on any x86_64 Linux machine.

**Prebuilt binary:**

```sh
gh release download v0.3.0 -R veckia9x/disktop -p 'disktop-*.tar.gz*'
sha256sum -c disktop-0.3.0-x86_64-linux-musl.tar.gz.sha256
tar xzf disktop-0.3.0-x86_64-linux-musl.tar.gz
sudo install -m 755 disktop /usr/local/bin/
```

then continue at step 4 below (the steps from 1 to 3 are for building from source).

**1. Requirements** (build machine only): `git` and [rustup](https://rustup.rs). The
repository pins the toolchain in `rust-toolchain.toml`, so rustup downloads the right
Rust and the musl target by itself on the first build. A distribution `cargo` without
rustup can't add the musl target, so use rustup. No C compiler or musl package is needed.

**2. Get the source and build**

```sh
git clone https://github.com/veckia9x/disktop.git     # private repo: or `gh repo clone veckia9x/disktop`
cd disktop
cargo build --release --target x86_64-unknown-linux-musl
```

**3. Install the binary**

```sh
sudo install -m 755 target/x86_64-unknown-linux-musl/release/disktop /usr/local/bin/
```

Without root, `install -m 755 … ~/.local/bin/` works too (make sure that directory is
in your `PATH`).

**4. Allow reading disk temperatures without `sudo`** (one time, see
[Where the temperature comes from](#where-the-temperature-comes-from)):

```sh
sudo setcap cap_sys_rawio,cap_dac_read_search+ep /usr/local/bin/disktop
```

`setcap` comes from `libcap` (Arch, Fedora, openSUSE) or `libcap2-bin` (Debian, Ubuntu).
Skip this step if you run `sudo disktop` instead, or if every disk has a kernel
(hwmon) sensor, as NVMe drives do.

**5. Check it**

```sh
getcap /usr/local/bin/disktop     # → cap_dac_read_search,cap_sys_rawio=ep
disktop --once                    # one sample as text; notes about missing access go to stderr
disktop                           # the TUI
```

If a capability is missing, disktop names it on screen and prints the exact `setcap`
command to run.

**Updating:** `git pull`, build and install again, **then run `setcap` again**:
overwriting the file removes its capabilities.

**Uninstalling:** `sudo rm /usr/local/bin/disktop`. Also delete
`/etc/sudoers.d/disktop` if you created it for the smartctl fallback.

Other architectures (e.g. `aarch64-unknown-linux-musl`) need that Rust target plus a
cross linker.

## Usage

```
disktop [-i SECS] [-c] [--once] [--smartctl PATH]
```

| Option | |
|---|---|
| `-i, --interval SECS` | refresh interval, 0.25–10 s (default 1) |
| `-c, --compact` | one line per disk |
| `--once` | print one sample as plain text and exit (works without a terminal) |
| `--smartctl PATH` | smartctl fallback binary, instead of searching for it |

Keys: `q` quit · `+`/`-` interval · `g` I/O ↔ temperature graph · `c` compact ·
`↑`/`↓` scroll · `s` poll SMART now.

## Where the temperature comes from

1. **hwmon (kernel)** — no root needed.
   - NVMe: built in since kernel 5.5.
   - SATA: needs the `drivetemp` module (kernel 5.6+), which most distributions
     don't load automatically:
     ```sh
     sudo modprobe drivetemp
     echo drivetemp | sudo tee /etc/modules-load.d/drivetemp.conf   # keep it after reboot
     ```
2. **Built-in SMART reader** — for disks without a hwmon sensor (SATA without
   `drivetemp`, most USB enclosures). disktop talks to the disk itself with SG_IO, so
   smartmontools is **not required**:
   - ATA disks (SATA, USB enclosures with a SAT bridge): CHECK POWER MODE first, so a
     sleeping HDD is never spun up (it shows "standby (sleeping)"), then SMART READ
     DATA (attributes 194/190/231) and, failing that, the SCT status.
   - SAS disks and SCSI-only bridges: LOG SENSE temperature page.

   The kernel only allows this for root or a process with `CAP_SYS_RAWIO`, and
   `/dev/sdX` is usually `root:disk 0660`. Either run `sudo disktop`, or grant the
   capabilities to the binary once:
   ```sh
   sudo setcap cap_sys_rawio,cap_dac_read_search+ep /usr/local/bin/disktop
   ```
   Caveats: `setcap` is in the `libcap`/`libcap2-bin` package; it doesn't work on a
   `nosuid` mount; `cp`/`install` over the binary drops the capabilities, so repeat it
   after every update; `cap_dac_read_search` lets the process read any file (disktop
   only opens `/dev/sdX`). Each disk is polled every 60 s (or on `s`).
3. **smartctl (fallback)** — used when disktop has no raw disk access, or when the
   built-in reader fails on a disk (odd bridge). Needs **smartmontools 7.0+** (JSON
   output) and **root**:
   - run `sudo disktop`, or
   - allow it without a password, e.g. with `visudo -f /etc/sudoers.d/disktop`:
     ```
     youruser ALL=(root) NOPASSWD: /usr/sbin/smartctl
     ```
     `doas -n` works too (`permit nopass youruser cmd /usr/sbin/smartctl`).

   smartctl always runs with `-n standby`, so a sleeping HDD is never spun up.

### When no SMART reader can be used

disktop starts anyway and says why. In the TUI the reason shows on a line above the
key bar (and in each affected disk's TEMP row); with `--once` it goes to stderr. When
the capabilities are missing, disktop names the missing ones and prints the `setcap`
command, even if smartctl is covering for it; other problems show per disk:

| Situation | Message |
|---|---|
| capabilities missing, smartctl works | `built-in SMART reader off (missing cap_sys_rawio, cap_dac_read_search), using smartctl — fix: sudo setcap …` (yellow line while a disk needs it; stderr with `--once`) |
| `cap_dac_read_search` missing only | `built-in SMART reader may fail to open disks (missing cap_dac_read_search) — fix: …` (ignore it if your user can read `/dev/sdX`, e.g. group `disk`) |
| no capabilities/root, no smartctl | `no SMART access (not root, no CAP_SYS_RAWIO; smartctl not found): no temperature for sdb — run as root, or give disktop the capabilities from --help` |
| capabilities but `/dev/sdX` unreadable | `cannot open /dev/sdb: Permission denied` (add `cap_dac_read_search`) |
| `--smartctl` wrong | `--smartctl /x/smartctl: not an executable file` |
| smartmontools < 7.0 | `smartctl 6.6 is too old, 7.0+ needed` |
| smartctl without root or sudo rule | `smartctl needs root: sudo -n … not allowed` |
| bridge rejects the commands | `SCSI check condition: key 0x5 …` (smartctl is tried next) |
| device doesn't answer | `timed out after 30s` (no new read is started for it while the old one is still running) |

If every disk has a hwmon sensor, a missing reader is only shown as a dimmed note.

### Note on PATH

Only the smartctl fallback depends on `PATH`. smartctl is usually installed in `/usr/sbin`, which some distributions (e.g. Debian,
openSUSE) leave out of a regular user's `PATH`. disktop looks in `$PATH` first, then
in:

```
/usr/sbin  /sbin  /usr/local/sbin  /usr/bin  /bin  /usr/local/bin  /run/current-system/sw/bin
```

If smartctl is installed anywhere else (`/opt`, a custom prefix, Homebrew…), pass
`--smartctl PATH`. `sudo`/`doas` are found the same way, and smartctl is run through
them by its **absolute path**, so a sudoers/doas rule must name that exact path.
Relative entries in `$PATH` (like `.`) are ignored.

## Development

```sh
cargo test                                   # parsers, formatting, graph layout
cargo clippy --target x86_64-unknown-linux-musl
```

How it is put together: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). History:
[CHANGELOG.md](CHANGELOG.md).

## Known limitations

- **USB NVMe enclosures**: the built-in reader doesn't speak the vendor NVMe
  pass-through, and smartctl is tried with auto-detection and `-d sat` only.
  Bridges that need `-d sntjmicron`, `sntasmedia` or `sntrealtek` show "no SMART
  temperature". Those vendor pass-through types aren't tried blindly, because sending
  them to the wrong bridge can reset it.
- **sudo with `requiretty`** (old RHEL/CentOS defaults): smartctl runs without a
  controlling terminal, so that setting blocks it. Remove `requiretty` for the rule
  or run disktop as root.
- **Linux text console (tty)**: its fonts usually lack braille and box-drawing
  glyphs, so graphs and borders look garbled. Use a terminal emulator, or `-c`.
- **CJK locales**: box-drawing characters are "ambiguous width". Terminals set to
  draw them double-width will misalign the panels.
- **Containers**: there is no `/run/udev`, so the model falls back to sysfs and the
  serial number may be empty. `/sys` and `/proc/diskstats` must be the host's to see
  real disks.
- PCIe links that lower their speed dynamically to save power can be reported as
  degraded ("▼ max PCIe 4.0 x4") while idle.

## License

This project is licensed under the **Creative Commons Attribution-NonCommercial-ShareAlike 4.0
International (CC BY-NC-SA 4.0)** license. See the full text in [`LICENSE`](LICENSE).

In short:

- **Non-commercial use allowed:** you may use, study, modify and redistribute the project for
  non-commercial purposes.
- **Credit required:** any copy, distribution or derivative work must keep the attribution to
  the original author (`veckia9x`) and indicate whether changes were made.
- **ShareAlike:** changes and derivative works must be distributed under this same license
  (CC BY-NC-SA 4.0), keeping the non-commercial restriction.
- **Commercial use:** not allowed without prior permission from the copyright holder.
- **No warranty:** the software is provided as is.

This is only an informational summary; if in doubt, the full license text in
[`LICENSE`](LICENSE) prevails.

The Rust libraries disktop is built with (`crossterm`, `serde_json`, `libc` and their
dependencies) are under their own permissive licenses (MIT and/or Apache-2.0), which
apply to that code.

## AI-use notice

This project (code, scripts, configuration and documentation) was created with the help of
generative AI tools. Review the content carefully, test it in your environment and validate
its behavior before using it in production or on critical systems. The authors are not
liable for damages resulting from the use of this material.
