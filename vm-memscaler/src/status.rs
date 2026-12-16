use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::backend::{DomainInfo, MemStat, MemoryBackend};
use crate::config::{Config, VmPolicy, kib_to_gib};
use crate::controller::{CycleContext, Decision, VmController};
use crate::host::{HostMemoryStatus, read_host_memory};
use crate::state::BalloonReleaseStatus;

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub libvirt_uri: String,
    pub host_total_gib: Option<f64>,
    pub host_available_gib: Option<f64>,
    pub host_psi_some_avg10: Option<f64>,
    pub host_under_pressure: bool,
    pub host_pressure_reason: Option<String>,
    pub vms: Vec<VmStatusRow>,
}

#[derive(Debug, Serialize)]
pub struct VmStatusRow {
    pub name: String,
    pub state: String,
    pub mode: String,
    pub actual_gib: Option<f64>,
    pub rss_gib: Option<f64>,
    pub usable_gib: Option<f64>,
    pub used_gib: Option<f64>,
    pub swap_out_kib: Option<u64>,
    pub major_fault: Option<u64>,
    pub stats_age_sec: Option<u64>,
    pub target_gib: Option<f64>,
    pub action: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balloon_release: Option<BalloonReleaseStatus>,
}

pub fn collect_status(cfg: &Config, backend: &dyn MemoryBackend) -> StatusReport {
    let host = read_host_memory(&cfg.host_pressure);
    let now = Instant::now();
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let rows = cfg
        .resolved_vms()
        .into_iter()
        .map(|policy| evaluate_status_row(cfg, backend, &policy, &host, now, now_unix))
        .collect();

    StatusReport {
        libvirt_uri: cfg.daemon.libvirt_uri.clone(),
        host_total_gib: host.total_kib.map(kib_to_gib),
        host_available_gib: host.available_kib.map(kib_to_gib),
        host_psi_some_avg10: host.psi_some_avg10,
        host_under_pressure: host.under_pressure,
        host_pressure_reason: host.reason,
        vms: rows,
    }
}

fn evaluate_status_row(
    cfg: &Config,
    backend: &dyn MemoryBackend,
    policy: &VmPolicy,
    host: &HostMemoryStatus,
    now: Instant,
    now_unix: u64,
) -> VmStatusRow {
    let domain: Option<DomainInfo> = match backend.domain_info(&policy.name) {
        Ok(d) => d,
        Err(err) => {
            return VmStatusRow {
                name: policy.name.clone(),
                state: "error".to_string(),
                mode: policy.mode.to_string(),
                actual_gib: None,
                rss_gib: None,
                usable_gib: None,
                used_gib: None,
                swap_out_kib: None,
                major_fault: None,
                stats_age_sec: None,
                target_gib: None,
                action: "error".to_string(),
                reason: err.to_string(),
                balloon_release: None,
            };
        }
    };

    let stats: Option<MemStat> = match domain.as_ref() {
        Some(d) if d.state.is_running() => match backend.memstat(&policy.name) {
            Ok(s) => Some(s),
            Err(err) => {
                return VmStatusRow {
                    name: policy.name.clone(),
                    state: d.state.to_string(),
                    mode: policy.mode.to_string(),
                    actual_gib: None,
                    rss_gib: None,
                    usable_gib: None,
                    used_gib: None,
                    swap_out_kib: None,
                    major_fault: None,
                    stats_age_sec: None,
                    target_gib: None,
                    action: "error".to_string(),
                    reason: err.to_string(),
                    balloon_release: None,
                };
            }
        },
        _ => None,
    };

    let mut ctrl = VmController::new();
    let ctx = CycleContext {
        now,
        now_unix,
        host,
        host_cfg: &cfg.host_pressure,
    };
    let decision = ctrl.evaluate(ctx, policy, domain.as_ref(), stats.as_ref());

    let actual_kib = stats.as_ref().and_then(|s| s.actual_kib);
    let usable_kib = stats.as_ref().and_then(|s| s.usable_kib);
    let used_kib = match (actual_kib, usable_kib) {
        (Some(a), Some(u)) => Some(a.saturating_sub(u.min(a))),
        _ => None,
    };
    let stats_age_sec = stats
        .as_ref()
        .and_then(|s| s.last_update)
        .map(|lu| now_unix.saturating_sub(lu));

    let target_gib = match decision {
        Decision::Grow { target_kib, .. } | Decision::Shrink { target_kib, .. } => {
            Some(kib_to_gib(target_kib))
        }
        Decision::Hold { .. } => actual_kib.map(kib_to_gib),
        Decision::Skip { .. } => None,
    };

    VmStatusRow {
        name: policy.name.clone(),
        state: domain
            .map(|d| d.state.to_string())
            .unwrap_or_else(|| "missing".to_string()),
        mode: policy.mode.to_string(),
        actual_gib: actual_kib.map(kib_to_gib),
        rss_gib: stats.as_ref().and_then(|s| s.rss_kib).map(kib_to_gib),
        usable_gib: usable_kib.map(kib_to_gib),
        used_gib: used_kib.map(kib_to_gib),
        swap_out_kib: stats.as_ref().and_then(|s| s.swap_out_kib),
        major_fault: stats.as_ref().and_then(|s| s.major_fault),
        stats_age_sec,
        target_gib,
        action: decision.action_label().to_string(),
        reason: decision.reason().to_string(),
        balloon_release: ctrl.balloon_release().cloned(),
    }
}

pub fn print_status(report: &StatusReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }

    let avail = report
        .host_available_gib
        .map(|v| format!("{v:.1} GiB"))
        .unwrap_or_else(|| "-".to_string());
    let total = report
        .host_total_gib
        .map(|v| format!("{v:.1} GiB"))
        .unwrap_or_else(|| "-".to_string());
    let psi = report
        .host_psi_some_avg10
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "n/a".to_string());
    let pressure = if report.host_under_pressure {
        report.host_pressure_reason.as_deref().unwrap_or("active")
    } else {
        "normal"
    };

    println!(
        "URI: {} | Host MemAvailable: {} / {} | PSI some avg10: {} | Pressure: {}",
        report.libvirt_uri, avail, total, psi, pressure
    );
    println!();

    if report.vms.is_empty() {
        println!("(no VMs configured under [vms.<name>])");
        return Ok(());
    }

    println!(
        "{:<12} {:<10} {:<14} {:>8} {:>8} {:>8} {:>8} {:>10} {:>8} {:>5} {:>8} {:<7} REASON",
        "VM",
        "STATE",
        "MODE",
        "ACTUAL",
        "RSS",
        "USABLE",
        "USED",
        "SWAP_OUT",
        "MAJ_FLT",
        "AGE",
        "TARGET",
        "ACTION"
    );

    for r in &report.vms {
        println!(
            "{:<12} {:<10} {:<14} {:>8} {:>8} {:>8} {:>8} {:>10} {:>8} {:>5} {:>8} {:<7} {}",
            r.name,
            r.state,
            r.mode,
            fmt_gib(r.actual_gib),
            fmt_gib(r.rss_gib),
            fmt_gib(r.usable_gib),
            fmt_gib(r.used_gib),
            fmt_u64(r.swap_out_kib),
            fmt_u64(r.major_fault),
            r.stats_age_sec
                .map(|s| format!("{s}s"))
                .unwrap_or_else(|| "-".to_string()),
            fmt_gib(r.target_gib),
            r.action,
            r.reason,
        );
    }

    Ok(())
}

fn fmt_gib(val: Option<f64>) -> String {
    val.map(|v| format!("{v:.2}G"))
        .unwrap_or_else(|| "-".to_string())
}

fn fmt_u64(val: Option<u64>) -> String {
    val.map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string())
}
