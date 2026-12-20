//! Human-readable number formatting.

pub fn rate(bps: f64) -> String {
    let mut v = bps;
    for unit in ["B/s", "kB/s", "MB/s", "GB/s"] {
        if v < 1000.0 || unit == "GB/s" {
            return if unit == "B/s" { format!("{v:.0} {unit}") } else { format!("{v:.1} {unit}") };
        }
        v /= 1000.0;
    }
    unreachable!()
}

pub fn bytes(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if v < 1024.0 || unit == "PiB" {
            return if unit == "B" { format!("{v:.0} {unit}") } else { format!("{v:.1} {unit}") };
        }
        v /= 1024.0;
    }
    unreachable!()
}

pub fn size(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "kB", "MB", "GB", "TB", "PB"] {
        if v < 1000.0 || unit == "PB" {
            return format!("{v:.1} {unit}");
        }
        v /= 1000.0;
    }
    unreachable!()
}

pub fn count(n: f64) -> String {
    if n < 1000.0 {
        format!("{n:.0}")
    } else if n < 1e6 {
        format!("{:.1}k", n / 1e3)
    } else {
        format!("{:.1}M", n / 1e6)
    }
}

/// Round up to 1/2/5 x 10^n.
pub fn nice_ceil(v: f64) -> f64 {
    if v <= 0.0 {
        return 1.0;
    }
    let e = 10f64.powi((v.trunc() as u64).to_string().len() as i32 - 1);
    for m in [1.0, 2.0, 5.0, 10.0] {
        if v <= m * e {
            return m * e;
        }
    }
    10.0 * e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(rate(512.0), "512 B/s");
        assert_eq!(rate(1_500_000.0), "1.5 MB/s");
        assert_eq!(rate(3e12), "3000.0 GB/s");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(size(4_000_787_030_016), "4.0 TB");
        assert_eq!(count(1234.0), "1.2k");
        assert_eq!(nice_ceil(1.3e6), 2e6);
        assert_eq!(nice_ceil(5e6), 5e6);
        assert_eq!(nice_ceil(0.3), 1.0);
    }
}
