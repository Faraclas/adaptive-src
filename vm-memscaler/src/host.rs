use std::fs;
use std::path::Path;

use crate::config::{HostPressureConfig, gib_to_kib, kib_to_gib};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostMemoryStatus {
    pub total_kib: Option<u64>,
    pub available_kib: Option<u64>,
    pub psi_some_avg10: Option<f64>,
    pub psi_full_avg10: Option<f64>,
    pub under_pressure: bool,
    pub reason: Option<String>,
}

pub fn read_host_memory(cfg: &HostPressureConfig) -> HostMemoryStatus {
    read_host_memory_from(
        cfg,
        Path::new("/proc/meminfo"),
        Path::new("/proc/pressure/memory"),
    )
}

pub fn read_host_memory_from(
    cfg: &HostPressureConfig,
    meminfo_path: &Path,
    psi_path: &Path,
) -> HostMemoryStatus {
    let meminfo_raw = fs::read_to_string(meminfo_path).ok();
    let psi_raw = fs::read_to_string(psi_path).ok();

    let (total_kib, available_kib) = meminfo_raw
        .as_deref()
        .map(parse_meminfo)
        .unwrap_or((None, None));
    let (psi_some_avg10, psi_full_avg10) = psi_raw
        .as_deref()
        .map(parse_psi_memory)
        .unwrap_or((None, None));

    evaluate_host_pressure(
        cfg,
        total_kib,
        available_kib,
        psi_some_avg10,
        psi_full_avg10,
    )
}

pub fn evaluate_host_pressure(
    cfg: &HostPressureConfig,
    total_kib: Option<u64>,
    available_kib: Option<u64>,
    psi_some_avg10: Option<f64>,
    psi_full_avg10: Option<f64>,
) -> HostMemoryStatus {
    let mut reasons = Vec::new();
    if cfg.enabled {
        let min_kib = gib_to_kib(cfg.min_available_gib);
        if let Some(avail) = available_kib
            && avail < min_kib
        {
            reasons.push(format!(
                "host MemAvailable {:.1} GiB < {:.1} GiB",
                kib_to_gib(avail),
                cfg.min_available_gib
            ));
        }
        if let Some(some) = psi_some_avg10
            && some >= cfg.psi_some_avg10_threshold
        {
            reasons.push(format!(
                "host PSI some avg10 {:.2} >= {:.2}",
                some, cfg.psi_some_avg10_threshold
            ));
        }
    }

    let under_pressure = !reasons.is_empty();
    let reason = if under_pressure {
        Some(reasons.join("; "))
    } else {
        None
    };

    HostMemoryStatus {
        total_kib,
        available_kib,
        psi_some_avg10,
        psi_full_avg10,
        under_pressure,
        reason,
    }
}

pub fn parse_meminfo(raw: &str) -> (Option<u64>, Option<u64>) {
    let mut total = None;
    let mut available = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kib_field(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = parse_kib_field(rest);
        }
        if total.is_some() && available.is_some() {
            break;
        }
    }

    (total, available)
}

pub fn parse_psi_memory(raw: &str) -> (Option<f64>, Option<f64>) {
    let mut some = None;
    let mut full = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("some ") {
            some = parse_psi_avg10(rest);
        } else if let Some(rest) = trimmed.strip_prefix("full ") {
            full = parse_psi_avg10(rest);
        }
    }

    (some, full)
}

fn parse_kib_field(rest: &str) -> Option<u64> {
    rest.split_whitespace().next()?.parse::<u64>().ok()
}

fn parse_psi_avg10(rest: &str) -> Option<f64> {
    for token in rest.split_whitespace() {
        if let Some(val) = token.strip_prefix("avg10=") {
            return val.parse::<f64>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo_and_psi() {
        let meminfo = "\
MemTotal:       131447760 kB
MemFree:        15862588 kB
MemAvailable:   52418692 kB
Buffers:          650000 kB
";
        let psi = "\
some avg10=1.25 avg60=0.40 avg300=0.10 total=12345
full avg10=0.05 avg60=0.01 avg300=0.00 total=100
";
        assert_eq!(parse_meminfo(meminfo), (Some(131447760), Some(52418692)));
        assert_eq!(parse_psi_memory(psi), (Some(1.25), Some(0.05)));
    }

    #[test]
    fn detects_low_mem_available_and_high_psi() {
        let cfg = HostPressureConfig::default();
        let ok = evaluate_host_pressure(
            &cfg,
            Some(131_072_000),
            Some(50 * 1024 * 1024),
            Some(0.5),
            Some(0.0),
        );
        assert!(!ok.under_pressure);
        assert!(ok.reason.is_none());

        let low_mem = evaluate_host_pressure(
            &cfg,
            Some(131_072_000),
            Some(10 * 1024 * 1024),
            Some(0.5),
            Some(0.0),
        );
        assert!(low_mem.under_pressure);
        assert!(low_mem.reason.as_deref().unwrap().contains("MemAvailable"));

        let high_psi = evaluate_host_pressure(
            &cfg,
            Some(131_072_000),
            Some(50 * 1024 * 1024),
            Some(6.2),
            Some(0.5),
        );
        assert!(high_psi.under_pressure);
        assert!(high_psi.reason.as_deref().unwrap().contains("PSI"));
    }

    #[test]
    fn handles_missing_psi_gracefully() {
        let dir = std::env::temp_dir();
        let status = read_host_memory_from(
            &HostPressureConfig::default(),
            &dir.join("nonexistent-meminfo-xyz"),
            &dir.join("nonexistent-psi-xyz"),
        );
        assert!(!status.under_pressure);
        assert!(status.available_kib.is_none());
        assert!(status.psi_some_avg10.is_none());
    }
}
