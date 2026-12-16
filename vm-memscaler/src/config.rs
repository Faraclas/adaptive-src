use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/vm-memscaler.toml";
pub const DEFAULT_STATE_FILE_PATH: &str = "/run/vm-memscaler/state.json";
pub const VIRTIO_MEM_COMPILED: bool = cfg!(feature = "virtio-mem");
const MAX_CONFIG_GIB: f64 = 1_048_576.0;
const KIB_PER_MIB: u64 = 1024;
const KIB_PER_GIB: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ScaleMode {
    #[default]
    VirtioBalloon,
    VirtioMem,
}

impl fmt::Display for ScaleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScaleMode::VirtioBalloon => f.write_str("virtio-balloon"),
            ScaleMode::VirtioMem => f.write_str("virtio-mem"),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub daemon: DaemonConfig,
    pub host_pressure: HostPressureConfig,
    pub defaults: VmDefaults,
    pub vms: BTreeMap<String, VmOverride>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub libvirt_uri: String,
    pub poll_interval_sec: u64,
    pub log_level: String,
    pub virsh_bin: String,
    pub virsh_timeout_sec: u64,
    pub state_file: String,
}

impl DaemonConfig {
    pub fn state_file_path(&self) -> Option<&Path> {
        let trimmed = self.state_file.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(Path::new(trimmed))
        }
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            libvirt_uri: "qemu:///system".to_string(),
            poll_interval_sec: 5,
            log_level: "info".to_string(),
            virsh_bin: "virsh".to_string(),
            virsh_timeout_sec: 10,
            state_file: DEFAULT_STATE_FILE_PATH.to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostPressureConfig {
    pub enabled: bool,
    pub min_available_gib: f64,
    pub psi_some_avg10_threshold: f64,
    pub idle_scale: f64,
    pub target_headroom_scale: f64,
}

impl Default for HostPressureConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_available_gib: 16.0,
            psi_some_avg10_threshold: 5.0,
            idle_scale: 0.35,
            target_headroom_scale: 0.75,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VmDefaults {
    pub enabled: bool,
    pub mode: ScaleMode,
    pub min_gib: f64,
    pub max_gib: f64,
    pub low_headroom_gib: f64,
    pub target_headroom_gib: f64,
    pub hysteresis_gib: f64,
    pub grow_step_min_gib: f64,
    pub grow_step_max_gib: f64,
    pub shrink_step_gib: f64,
    pub shrink_idle_sec: u64,
    pub shrink_cooldown_sec: u64,
    pub grow_cooldown_sec: u64,
    pub stats_max_age_sec: u64,
    pub swap_out_spike_kib: u64,
    pub major_fault_spike: u64,
    pub min_change_mib: u64,
    pub alignment_mib: u64,
    pub virtio_mem_alias: Option<String>,
    pub virtio_mem_node: Option<u32>,
    pub virtio_mem_base_gib: Option<f64>,
}

impl Default for VmDefaults {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: ScaleMode::VirtioBalloon,
            min_gib: 12.0,
            max_gib: 32.0,
            low_headroom_gib: 3.0,
            target_headroom_gib: 5.0,
            hysteresis_gib: 1.5,
            grow_step_min_gib: 3.0,
            grow_step_max_gib: 8.0,
            shrink_step_gib: 1.5,
            shrink_idle_sec: 90,
            shrink_cooldown_sec: 20,
            grow_cooldown_sec: 10,
            stats_max_age_sec: 20,
            swap_out_spike_kib: 32_768,
            major_fault_spike: 500,
            min_change_mib: 256,
            alignment_mib: 128,
            virtio_mem_alias: None,
            virtio_mem_node: None,
            virtio_mem_base_gib: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VmOverride {
    pub enabled: Option<bool>,
    pub mode: Option<ScaleMode>,
    pub min_gib: Option<f64>,
    pub max_gib: Option<f64>,
    pub low_headroom_gib: Option<f64>,
    pub target_headroom_gib: Option<f64>,
    pub hysteresis_gib: Option<f64>,
    pub grow_step_min_gib: Option<f64>,
    pub grow_step_max_gib: Option<f64>,
    pub shrink_step_gib: Option<f64>,
    pub shrink_idle_sec: Option<u64>,
    pub shrink_cooldown_sec: Option<u64>,
    pub grow_cooldown_sec: Option<u64>,
    pub stats_max_age_sec: Option<u64>,
    pub swap_out_spike_kib: Option<u64>,
    pub major_fault_spike: Option<u64>,
    pub min_change_mib: Option<u64>,
    pub alignment_mib: Option<u64>,
    pub virtio_mem_alias: Option<String>,
    pub virtio_mem_node: Option<u32>,
    pub virtio_mem_base_gib: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct VmPolicy {
    pub name: String,
    pub enabled: bool,
    pub mode: ScaleMode,
    pub min_gib: f64,
    pub max_gib: f64,
    pub low_headroom_gib: f64,
    pub target_headroom_gib: f64,
    pub hysteresis_gib: f64,
    pub grow_step_min_gib: f64,
    pub grow_step_max_gib: f64,
    pub shrink_step_gib: f64,
    pub shrink_idle_sec: u64,
    pub shrink_cooldown_sec: u64,
    pub grow_cooldown_sec: u64,
    pub stats_max_age_sec: u64,
    pub swap_out_spike_kib: u64,
    pub major_fault_spike: u64,
    pub min_change_mib: u64,
    pub alignment_mib: u64,
    pub virtio_mem_alias: Option<String>,
    pub virtio_mem_node: Option<u32>,
    pub virtio_mem_base_gib: Option<f64>,
}

impl VmPolicy {
    pub fn from_defaults(name: impl Into<String>, d: &VmDefaults, o: &VmOverride) -> Self {
        Self {
            name: name.into(),
            enabled: o.enabled.unwrap_or(d.enabled),
            mode: o.mode.unwrap_or(d.mode),
            min_gib: o.min_gib.unwrap_or(d.min_gib),
            max_gib: o.max_gib.unwrap_or(d.max_gib),
            low_headroom_gib: o.low_headroom_gib.unwrap_or(d.low_headroom_gib),
            target_headroom_gib: o.target_headroom_gib.unwrap_or(d.target_headroom_gib),
            hysteresis_gib: o.hysteresis_gib.unwrap_or(d.hysteresis_gib),
            grow_step_min_gib: o.grow_step_min_gib.unwrap_or(d.grow_step_min_gib),
            grow_step_max_gib: o.grow_step_max_gib.unwrap_or(d.grow_step_max_gib),
            shrink_step_gib: o.shrink_step_gib.unwrap_or(d.shrink_step_gib),
            shrink_idle_sec: o.shrink_idle_sec.unwrap_or(d.shrink_idle_sec),
            shrink_cooldown_sec: o.shrink_cooldown_sec.unwrap_or(d.shrink_cooldown_sec),
            grow_cooldown_sec: o.grow_cooldown_sec.unwrap_or(d.grow_cooldown_sec),
            stats_max_age_sec: o.stats_max_age_sec.unwrap_or(d.stats_max_age_sec),
            swap_out_spike_kib: o.swap_out_spike_kib.unwrap_or(d.swap_out_spike_kib),
            major_fault_spike: o.major_fault_spike.unwrap_or(d.major_fault_spike),
            min_change_mib: o.min_change_mib.unwrap_or(d.min_change_mib),
            alignment_mib: o.alignment_mib.unwrap_or(d.alignment_mib),
            virtio_mem_alias: o
                .virtio_mem_alias
                .clone()
                .or_else(|| d.virtio_mem_alias.clone()),
            virtio_mem_node: o.virtio_mem_node.or(d.virtio_mem_node),
            virtio_mem_base_gib: o.virtio_mem_base_gib.or(d.virtio_mem_base_gib),
        }
    }

    pub fn min_kib(&self) -> u64 {
        gib_to_kib(self.min_gib)
    }

    pub fn max_kib(&self) -> u64 {
        gib_to_kib(self.max_gib)
    }

    pub fn low_headroom_kib(&self) -> u64 {
        gib_to_kib(self.low_headroom_gib)
    }

    pub fn target_headroom_kib(&self) -> u64 {
        gib_to_kib(self.target_headroom_gib)
    }

    pub fn hysteresis_kib(&self) -> u64 {
        gib_to_kib(self.hysteresis_gib)
    }

    pub fn grow_step_min_kib(&self) -> u64 {
        gib_to_kib(self.grow_step_min_gib)
    }

    pub fn grow_step_max_kib(&self) -> u64 {
        gib_to_kib(self.grow_step_max_gib)
    }

    pub fn shrink_step_kib(&self) -> u64 {
        gib_to_kib(self.shrink_step_gib)
    }

    pub fn min_change_kib(&self) -> u64 {
        self.min_change_mib.saturating_mul(KIB_PER_MIB)
    }

    pub fn alignment_kib(&self) -> u64 {
        self.alignment_mib.saturating_mul(KIB_PER_MIB)
    }

    pub fn virtio_mem_base_kib(&self) -> u64 {
        gib_to_kib(self.virtio_mem_base_gib.unwrap_or(self.min_gib))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inner(true)
    }

    fn validate_inner(&self, is_vm: bool) -> Result<()> {
        let label = format!("vm '{}'", self.name);

        if is_vm {
            validate_identifier(&label, "vm name", &self.name)?;
        }
        if let Some(alias) = &self.virtio_mem_alias {
            validate_identifier(&label, "virtio_mem_alias", alias)?;
        }

        #[cfg(not(feature = "virtio-mem"))]
        if self.mode == ScaleMode::VirtioMem {
            bail!(
                "{label}: mode = \"virtio-mem\" is disabled in this build; rebuild with cargo feature \"virtio-mem\" (Gentoo USE=\"virtio-mem\")"
            );
        }

        check_finite(&label, "min_gib", self.min_gib)?;
        check_finite(&label, "max_gib", self.max_gib)?;
        check_finite(&label, "low_headroom_gib", self.low_headroom_gib)?;
        check_finite(&label, "target_headroom_gib", self.target_headroom_gib)?;
        check_finite(&label, "hysteresis_gib", self.hysteresis_gib)?;
        check_finite(&label, "grow_step_min_gib", self.grow_step_min_gib)?;
        check_finite(&label, "grow_step_max_gib", self.grow_step_max_gib)?;
        check_finite(&label, "shrink_step_gib", self.shrink_step_gib)?;

        if self.min_gib <= 0.0 {
            bail!("{label}: min_gib must be > 0");
        }
        if self.min_gib > self.max_gib {
            bail!(
                "{label}: min_gib ({}) must be <= max_gib ({})",
                self.min_gib,
                self.max_gib
            );
        }
        if self.low_headroom_gib <= 0.0 {
            bail!("{label}: low_headroom_gib must be > 0");
        }
        if self.low_headroom_gib > self.target_headroom_gib {
            bail!(
                "{label}: low_headroom_gib ({}) must be <= target_headroom_gib ({})",
                self.low_headroom_gib,
                self.target_headroom_gib
            );
        }
        if self.hysteresis_gib < 0.0 {
            bail!("{label}: hysteresis_gib must be >= 0");
        }
        if self.low_headroom_gib == self.target_headroom_gib && self.hysteresis_gib == 0.0 {
            bail!(
                "{label}: deadband width is zero (low_headroom_gib == target_headroom_gib and hysteresis_gib == 0)"
            );
        }
        if self.grow_step_min_gib <= 0.0 {
            bail!("{label}: grow_step_min_gib must be > 0");
        }
        if self.grow_step_min_gib > self.grow_step_max_gib {
            bail!(
                "{label}: grow_step_min_gib ({}) must be <= grow_step_max_gib ({})",
                self.grow_step_min_gib,
                self.grow_step_max_gib
            );
        }
        if self.shrink_step_gib <= 0.0 {
            bail!("{label}: shrink_step_gib must be > 0");
        }
        if self.alignment_mib == 0 {
            bail!("{label}: alignment_mib must be >= 1");
        }
        if self.min_change_mib == 0 {
            bail!("{label}: min_change_mib must be >= 1");
        }
        if let Some(base) = self.virtio_mem_base_gib {
            check_finite(&label, "virtio_mem_base_gib", base)?;
            if base < 0.0 || base > self.min_gib {
                bail!(
                    "{label}: virtio_mem_base_gib ({base}) must be in [0, min_gib ({})]",
                    self.min_gib
                );
            }
            if !gib_to_kib(base).is_multiple_of(self.alignment_kib()) {
                bail!(
                    "{label}: virtio_mem_base_gib ({base} GiB) must be a multiple of alignment_mib ({} MiB)",
                    self.alignment_mib
                );
            }
        }
        #[cfg(feature = "virtio-mem")]
        if is_vm && self.mode == ScaleMode::VirtioMem && self.virtio_mem_base_gib.is_none() {
            bail!("{label}: virtio_mem_base_gib must be set explicitly when mode = \"virtio-mem\"");
        }
        Ok(())
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        Self::parse_str(&raw)
    }

    pub fn parse_str(raw: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(raw).context("failed to parse TOML config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.daemon.libvirt_uri.trim().is_empty() {
            bail!("daemon.libvirt_uri must not be empty");
        }
        if self.daemon.virsh_bin.trim().is_empty() {
            bail!("daemon.virsh_bin must not be empty");
        }
        if self.daemon.poll_interval_sec == 0 {
            bail!("daemon.poll_interval_sec must be >= 1");
        }
        if self.daemon.virsh_timeout_sec == 0 {
            bail!("daemon.virsh_timeout_sec must be >= 1");
        }
        if !is_valid_log_level(&self.daemon.log_level) {
            bail!(
                "daemon.log_level '{}' must be one of: error, warn, info, debug, trace",
                self.daemon.log_level
            );
        }

        check_finite(
            "host_pressure",
            "min_available_gib",
            self.host_pressure.min_available_gib,
        )?;
        check_finite(
            "host_pressure",
            "psi_some_avg10_threshold",
            self.host_pressure.psi_some_avg10_threshold,
        )?;
        check_finite("host_pressure", "idle_scale", self.host_pressure.idle_scale)?;
        check_finite(
            "host_pressure",
            "target_headroom_scale",
            self.host_pressure.target_headroom_scale,
        )?;

        if self.host_pressure.min_available_gib < 0.0 {
            bail!("host_pressure.min_available_gib must be >= 0");
        }
        if self.host_pressure.psi_some_avg10_threshold < 0.0 {
            bail!("host_pressure.psi_some_avg10_threshold must be >= 0");
        }
        if !(0.0 < self.host_pressure.idle_scale && self.host_pressure.idle_scale <= 1.0) {
            bail!("host_pressure.idle_scale must be in (0.0, 1.0]");
        }
        if !(0.0 < self.host_pressure.target_headroom_scale
            && self.host_pressure.target_headroom_scale <= 1.0)
        {
            bail!("host_pressure.target_headroom_scale must be in (0.0, 1.0]");
        }

        VmPolicy::from_defaults("defaults", &self.defaults, &VmOverride::default())
            .validate_inner(false)?;

        for policy in self.resolved_vms() {
            policy.validate()?;
        }

        Ok(())
    }

    pub fn resolved_vms(&self) -> Vec<VmPolicy> {
        self.vms
            .iter()
            .map(|(name, over)| VmPolicy::from_defaults(name, &self.defaults, over))
            .collect()
    }
}

pub fn is_valid_log_level(level: &str) -> bool {
    matches!(
        level.to_ascii_lowercase().as_str(),
        "error" | "warn" | "info" | "debug" | "trace"
    )
}

pub fn gib_to_kib(gib: f64) -> u64 {
    if gib <= 0.0 || !gib.is_finite() {
        0
    } else {
        (gib * KIB_PER_GIB).round() as u64
    }
}

pub fn kib_to_gib(kib: u64) -> f64 {
    kib as f64 / KIB_PER_GIB
}

fn check_finite(scope: &str, field: &str, value: f64) -> Result<()> {
    if !value.is_finite() || value > MAX_CONFIG_GIB {
        bail!("{scope}.{field} must be a finite number <= {MAX_CONFIG_GIB}");
    }
    Ok(())
}

fn validate_identifier(scope: &str, field: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed != value {
        bail!("{scope}: {field} must be non-empty without leading/trailing whitespace");
    }
    if value.starts_with('-') {
        bail!("{scope}: {field} '{value}' must not start with '-'");
    }
    if value.chars().any(|c| c.is_whitespace() || c == '\0') {
        bail!("{scope}: {field} '{value}' must not contain whitespace or NUL");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_vm_overrides() {
        let toml = r#"
[daemon]
poll_interval_sec = 4

[defaults]
min_gib = 10.0
max_gib = 32.0

[vms.win11-a]
min_gib = 12.0

[vms.win11-b]
shrink_idle_sec = 120
"#;
        let cfg = Config::parse_str(toml).expect("valid config");
        assert_eq!(cfg.daemon.poll_interval_sec, 4);
        let vms = cfg.resolved_vms();
        assert_eq!(vms.len(), 2);
        assert_eq!(vms[0].name, "win11-a");
        assert_eq!(vms[0].mode, ScaleMode::VirtioBalloon);
        assert_eq!(vms[0].min_gib, 12.0);

        assert_eq!(vms[1].name, "win11-b");
        assert_eq!(vms[1].mode, ScaleMode::VirtioBalloon);
        assert_eq!(vms[1].min_gib, 10.0);
        assert_eq!(vms[1].shrink_idle_sec, 120);
    }

    #[cfg(feature = "virtio-mem")]
    #[test]
    fn parses_virtio_mem_overrides_when_enabled() {
        let toml = r#"
[vms.win11-b]
mode = "virtio-mem"
min_gib = 10.0
virtio_mem_alias = "mem0"
virtio_mem_node = 0
virtio_mem_base_gib = 8.0
"#;
        let cfg = Config::parse_str(toml).expect("valid virtio-mem config");
        let vms = cfg.resolved_vms();
        assert_eq!(vms[0].mode, ScaleMode::VirtioMem);
        assert_eq!(vms[0].virtio_mem_alias.as_deref(), Some("mem0"));
        assert_eq!(vms[0].virtio_mem_node, Some(0));
        assert_eq!(vms[0].virtio_mem_base_gib, Some(8.0));
    }

    #[cfg(not(feature = "virtio-mem"))]
    #[test]
    fn rejects_virtio_mem_when_feature_disabled() {
        let toml = r#"
[vms.win11-b]
mode = "virtio-mem"
"#;
        let err = Config::parse_str(toml).unwrap_err();
        assert!(err.to_string().contains("virtio-mem"));
    }

    #[test]
    fn rejects_invalid_bounds_and_unknown_fields() {
        let bad_bounds = r#"
[vms.win11-a]
min_gib = 24.0
max_gib = 16.0
"#;
        assert!(Config::parse_str(bad_bounds).is_err());

        let bad_headroom = r#"
[vms.win11-a]
low_headroom_gib = 8.0
target_headroom_gib = 4.0
"#;
        assert!(Config::parse_str(bad_headroom).is_err());

        let zero_deadband = r#"
[vms.win11-a]
low_headroom_gib = 4.0
target_headroom_gib = 4.0
hysteresis_gib = 0.0
"#;
        assert!(Config::parse_str(zero_deadband).is_err());

        let bad_vm_name = r#"
[vms."-help"]
min_gib = 10.0
"#;
        assert!(Config::parse_str(bad_vm_name).is_err());

        let empty_alias = r#"
[vms.win11-a]
virtio_mem_alias = ""
"#;
        assert!(Config::parse_str(empty_alias).is_err());

        let unknown_key = r#"
[defaults]
bogus_setting = 123
"#;
        assert!(Config::parse_str(unknown_key).is_err());
    }

    #[cfg(feature = "virtio-mem")]
    #[test]
    fn rejects_invalid_virtio_mem_base() {
        let bad_base = r#"
[vms.win11-a]
mode = "virtio-mem"
min_gib = 10.0
virtio_mem_base_gib = 12.0
"#;
        assert!(Config::parse_str(bad_base).is_err());

        let missing_base = r#"
[vms.win11-a]
mode = "virtio-mem"
min_gib = 10.0
"#;
        assert!(Config::parse_str(missing_base).is_err());

        let unaligned_base = r#"
[vms.win11-a]
mode = "virtio-mem"
min_gib = 12.0
alignment_mib = 1024
virtio_mem_base_gib = 8.5
"#;
        assert!(Config::parse_str(unaligned_base).is_err());
    }
}
