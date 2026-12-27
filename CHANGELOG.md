# Changelog

## 0.3.0

- Licensed under CC BY-NC-SA 4.0 (`LICENSE`, summary in the README).
- Built-in SMART temperature reader (`SG_IO`): smartmontools is no longer required.
  Power state is checked first, so sleeping HDDs stay asleep. ATA (SATA, SAT bridges),
  SCT status and SCSI LOG SENSE are supported.
- Needs root or `sudo setcap cap_sys_rawio,cap_dac_read_search+ep` on the binary;
  disktop reports which capability is missing and prints the command.
- smartctl is now only a fallback, also tried when the built-in reader fails on a disk.
- README notice that the project is AI-assisted; first release with a prebuilt x86_64 binary.
- New `docs/ARCHITECTURE.md` and a step-by-step Install section in the README.

## 0.2.0

- Rewritten from scratch in Rust as a static musl binary (no Python, ncurses or terminfo). The earlier Python prototype is not part of this repository.
- hwmon temperature (nvme, drivetemp) with smartctl as fallback; clear on-screen and
  stderr messages when smartctl is missing, too old, or needs root.
- smartctl search beyond `$PATH` (`/usr/sbin`, …), `--smartctl PATH`, documented PATH note.
- `--once` plain-text mode.
