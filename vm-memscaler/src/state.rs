use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const STATE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BalloonReleaseStatus {
    pub active: bool,
    pub actual_gib: f64,
    pub rss_gib: f64,
    pub ceiling_gib: f64,
    pub progress_pct: f64,
    pub rate_mib_per_sec: Option<f64>,
    pub eta_sec: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub schema_version: u32,
    pub updated_at_unix: u64,
    pub poll_interval_sec: u64,
    pub libvirt_uri: String,
    pub host_total_gib: Option<f64>,
    pub host_available_gib: Option<f64>,
    pub host_psi_some_avg10: Option<f64>,
    pub host_under_pressure: bool,
    pub host_pressure_reason: Option<String>,
    pub vms: Vec<VmRuntimeState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmRuntimeState {
    pub name: String,
    pub state: String,
    pub mode: String,
    pub min_gib: f64,
    pub max_gib: f64,
    pub domain_max_gib: Option<f64>,
    pub actual_gib: Option<f64>,
    pub rss_gib: Option<f64>,
    pub usable_gib: Option<f64>,
    pub used_gib: Option<f64>,
    pub stats_age_sec: Option<u64>,
    pub target_gib: Option<f64>,
    pub action: String,
    pub tag: String,
    pub reason: String,
    pub balloon_release: Option<BalloonReleaseStatus>,
}

impl RuntimeState {
    pub fn is_stale(&self, now_unix: u64) -> bool {
        let max_age = (self.poll_interval_sec.saturating_mul(3)).max(20);
        now_unix.saturating_sub(self.updated_at_unix) > max_age
    }

    pub fn any_running(&self) -> bool {
        self.vms
            .iter()
            .any(|v| v.state == "running" || v.state == "in shutdown")
    }

    pub fn any_releasing(&self) -> bool {
        self.vms.iter().any(|v| {
            v.balloon_release.as_ref().is_some_and(|r| r.active) || v.state == "in shutdown"
        })
    }
}

pub fn write_state_atomic(path: &Path, state: &RuntimeState) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state directory {}", parent.display()))?;
    }

    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);

    let payload = serde_json::to_vec_pretty(state).context("failed to serialize runtime state")?;
    {
        let mut file = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp state file {}", tmp_path.display()))?;
        file.write_all(&payload)
            .with_context(|| format!("failed to write temp state file {}", tmp_path.display()))?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }

    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("failed to chmod temp state file {}", tmp_path.display()))?;

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;

    Ok(())
}

pub fn read_state(path: &Path) -> Result<RuntimeState> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read runtime state {}", path.display()))?;
    let state: RuntimeState = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse runtime state {}", path.display()))?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_atomic_state_file() {
        let dir = std::env::temp_dir().join(format!("vm-memscaler-state-{}", std::process::id()));
        let path = dir.join("state.json");
        let state = RuntimeState {
            schema_version: STATE_SCHEMA_VERSION,
            updated_at_unix: 1_797_380_900,
            poll_interval_sec: 5,
            libvirt_uri: "qemu:///system".to_string(),
            host_total_gib: Some(64.0),
            host_available_gib: Some(40.0),
            host_psi_some_avg10: Some(0.12),
            host_under_pressure: false,
            host_pressure_reason: None,
            vms: vec![VmRuntimeState {
                name: "bobcat".to_string(),
                state: "running".to_string(),
                mode: "virtio-balloon".to_string(),
                min_gib: 12.0,
                max_gib: 32.0,
                domain_max_gib: Some(32.0),
                actual_gib: Some(12.0),
                rss_gib: Some(22.0),
                usable_gib: None,
                used_gib: None,
                stats_age_sec: Some(80),
                target_gib: Some(12.0),
                action: "hold".to_string(),
                tag: "balloon_releasing".to_string(),
                reason: "releasing balloon memory (50%)".to_string(),
                balloon_release: Some(BalloonReleaseStatus {
                    active: true,
                    actual_gib: 12.0,
                    rss_gib: 22.0,
                    ceiling_gib: 32.0,
                    progress_pct: 50.0,
                    rate_mib_per_sec: Some(113.0),
                    eta_sec: Some(90),
                }),
            }],
        };

        write_state_atomic(&path, &state).expect("write state");
        let loaded = read_state(&path).expect("read state");
        assert_eq!(loaded, state);
        assert!(loaded.any_running());
        assert!(loaded.any_releasing());
        assert!(!loaded.is_stale(1_797_380_910));
        assert!(loaded.is_stale(1_797_380_930));

        let _ = fs::remove_dir_all(&dir);
    }
}
