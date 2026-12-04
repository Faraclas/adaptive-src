use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::{ScaleMode, VmPolicy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainState {
    Running,
    Paused,
    ShutOff,
    InShutdown,
    Crashed,
    PmSuspended,
    Other(String),
}

impl DomainState {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => DomainState::Running,
            "paused" => DomainState::Paused,
            "shut off" => DomainState::ShutOff,
            "in shutdown" => DomainState::InShutdown,
            "crashed" => DomainState::Crashed,
            "pmsuspended" => DomainState::PmSuspended,
            other => DomainState::Other(other.to_string()),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, DomainState::Running)
    }
}

impl fmt::Display for DomainState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DomainState::Running => f.write_str("running"),
            DomainState::Paused => f.write_str("paused"),
            DomainState::ShutOff => f.write_str("shut off"),
            DomainState::InShutdown => f.write_str("in shutdown"),
            DomainState::Crashed => f.write_str("crashed"),
            DomainState::PmSuspended => f.write_str("pmsuspended"),
            DomainState::Other(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainInfo {
    pub state: DomainState,
    pub max_memory_kib: u64,
    pub used_memory_kib: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemStat {
    pub actual_kib: Option<u64>,
    pub unused_kib: Option<u64>,
    pub available_kib: Option<u64>,
    pub usable_kib: Option<u64>,
    pub swap_in_kib: Option<u64>,
    pub swap_out_kib: Option<u64>,
    pub major_fault: Option<u64>,
    pub minor_fault: Option<u64>,
    pub disk_caches_kib: Option<u64>,
    pub rss_kib: Option<u64>,
    pub last_update: Option<u64>,
}

pub trait MemoryBackend {
    fn domain_info(&self, vm: &str) -> Result<Option<DomainInfo>>;
    fn memstat(&self, vm: &str) -> Result<MemStat>;
    fn set_memory(&self, vm: &str, policy: &VmPolicy, target_kib: u64) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct VirshBackend {
    virsh_bin: String,
    uri: String,
    timeout: Duration,
}

impl VirshBackend {
    pub fn new(virsh_bin: impl Into<String>, uri: impl Into<String>, timeout: Duration) -> Self {
        Self {
            virsh_bin: virsh_bin.into(),
            uri: uri.into(),
            timeout,
        }
    }

    fn run_virsh(&self, args: &[String]) -> Result<CommandResult> {
        let mut child = Command::new(&self.virsh_bin)
            .env("LC_ALL", "C")
            .arg("-c")
            .arg(&self.uri)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn '{}'", self.virsh_bin))?;

        let mut stdout_pipe = child.stdout.take().context("missing stdout pipe")?;
        let mut stderr_pipe = child.stderr.take().context("missing stderr pipe")?;

        let stdout_handle = thread::spawn(move || {
            let mut buf = String::new();
            let _ = stdout_pipe.read_to_string(&mut buf);
            buf
        });
        let stderr_handle = thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr_pipe.read_to_string(&mut buf);
            buf
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait().context("failed waiting for virsh")? {
                Some(status) => break status,
                None => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        bail!(
                            "virsh {} timed out after {}s",
                            args.join(" "),
                            self.timeout.as_secs()
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        };

        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();

        Ok(CommandResult {
            success: status.success(),
            code: status.code(),
            stdout,
            stderr,
        })
    }
}

struct CommandResult {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl MemoryBackend for VirshBackend {
    fn domain_info(&self, vm: &str) -> Result<Option<DomainInfo>> {
        let res = self.run_virsh(&["dominfo".to_string(), vm.to_string()])?;
        if !res.success {
            let stderr_lc = res.stderr.to_ascii_lowercase();
            if stderr_lc.contains("failed to get domain") || stderr_lc.contains("domain not found")
            {
                return Ok(None);
            }
            bail!(
                "virsh dominfo {} failed (exit {:?}): {}",
                vm,
                res.code,
                res.stderr.trim()
            );
        }
        parse_dominfo(&res.stdout).map(Some)
    }

    fn memstat(&self, vm: &str) -> Result<MemStat> {
        let res = self.run_virsh(&["dommemstat".to_string(), vm.to_string()])?;
        if !res.success {
            bail!(
                "virsh dommemstat {} failed (exit {:?}): {}",
                vm,
                res.code,
                res.stderr.trim()
            );
        }
        Ok(parse_dommemstat(&res.stdout))
    }

    fn set_memory(&self, vm: &str, policy: &VmPolicy, target_kib: u64) -> Result<()> {
        let args = build_set_memory_args(vm, policy, target_kib)?;
        let res = self.run_virsh(&args)?;
        if !res.success {
            bail!(
                "virsh {} failed (exit {:?}): {}",
                args.join(" "),
                res.code,
                res.stderr.trim()
            );
        }
        Ok(())
    }
}

pub fn build_set_memory_args(vm: &str, policy: &VmPolicy, target_kib: u64) -> Result<Vec<String>> {
    match policy.mode {
        ScaleMode::VirtioBalloon => Ok(vec![
            "setmem".to_string(),
            vm.to_string(),
            format!("{target_kib}KiB"),
            "--live".to_string(),
        ]),
        ScaleMode::VirtioMem => build_virtio_mem_args(vm, policy, target_kib),
    }
}

#[cfg(feature = "virtio-mem")]
fn build_virtio_mem_args(vm: &str, policy: &VmPolicy, target_kib: u64) -> Result<Vec<String>> {
    let requested_kib = compute_virtio_mem_requested_kib(policy, target_kib);
    let mut args = vec!["update-memory-device".to_string(), vm.to_string()];
    if let Some(alias) = &policy.virtio_mem_alias {
        args.push("--alias".to_string());
        args.push(alias.clone());
    }
    if let Some(node) = policy.virtio_mem_node {
        args.push("--node".to_string());
        args.push(node.to_string());
    }
    args.push("--requested-size".to_string());
    args.push(format!("{requested_kib}KiB"));
    args.push("--live".to_string());
    Ok(args)
}

#[cfg(not(feature = "virtio-mem"))]
fn build_virtio_mem_args(_vm: &str, _policy: &VmPolicy, _target_kib: u64) -> Result<Vec<String>> {
    bail!("mode = \"virtio-mem\" is disabled in this build; rebuild with feature \"virtio-mem\"")
}

#[cfg(feature = "virtio-mem")]
pub fn compute_virtio_mem_requested_kib(policy: &VmPolicy, target_kib: u64) -> u64 {
    let base_kib = policy.virtio_mem_base_kib();
    let align_kib = policy.alignment_kib().max(1024);
    let raw = target_kib.saturating_sub(base_kib);
    (raw / align_kib) * align_kib
}

pub fn parse_dominfo(raw: &str) -> Result<DomainInfo> {
    let mut state: Option<DomainState> = None;
    let mut max_memory_kib: Option<u64> = None;
    let mut used_memory_kib: Option<u64> = None;

    for line in raw.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "State" => state = Some(DomainState::parse(val)),
            "Max memory" => max_memory_kib = Some(parse_memory_quantity_kib(val)?),
            "Used memory" => used_memory_kib = Some(parse_memory_quantity_kib(val)?),
            _ => {}
        }
    }

    Ok(DomainInfo {
        state: state.context("missing 'State' in virsh dominfo output")?,
        max_memory_kib: max_memory_kib.context("missing 'Max memory' in virsh dominfo output")?,
        used_memory_kib,
    })
}

pub fn parse_memory_quantity_kib(raw: &str) -> Result<u64> {
    let mut parts = raw.split_whitespace();
    let num_str = parts.next().context("empty memory quantity")?;
    let unit = parts.next().unwrap_or("KiB");
    let num: u64 = num_str
        .parse()
        .with_context(|| format!("invalid integer in memory quantity '{raw}'"))?;
    let mult = match unit {
        "KiB" | "kB" | "KB" => 1,
        "MiB" | "MB" => 1024,
        "GiB" | "GB" => 1024 * 1024,
        "TiB" | "TB" => 1024 * 1024 * 1024,
        other => bail!("unsupported memory unit '{other}' in '{raw}'"),
    };
    num.checked_mul(mult)
        .with_context(|| format!("memory quantity overflow in '{raw}'"))
}

pub fn parse_dommemstat(raw: &str) -> MemStat {
    let mut stat = MemStat::default();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val_str)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "actual" => stat.actual_kib = Some(val),
            "unused" => stat.unused_kib = Some(val),
            "available" => stat.available_kib = Some(val),
            "usable" => stat.usable_kib = Some(val),
            "swap_in" => stat.swap_in_kib = Some(val),
            "swap_out" => stat.swap_out_kib = Some(val),
            "major_fault" => stat.major_fault = Some(val),
            "minor_fault" => stat.minor_fault = Some(val),
            "disk_caches" => stat.disk_caches_kib = Some(val),
            "rss" => stat.rss_kib = Some(val),
            "last_update" => stat.last_update = Some(val),
            _ => {}
        }
    }
    stat
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{VmDefaults, VmOverride};

    #[test]
    fn parses_dominfo_running_and_shutoff() {
        let running = "\
Id:             1
Name:           win11-a
UUID:           00000000-1111-2222-3333-444444444444
OS Type:        hvm
State:          running
CPU(s):         8
CPU time:       1441.0s
Max memory:     33554432 KiB
Used memory:    33554432 KiB
Persistent:     yes
";
        let info = parse_dominfo(running).unwrap();
        assert_eq!(info.state, DomainState::Running);
        assert_eq!(info.max_memory_kib, 33_554_432);
        assert_eq!(info.used_memory_kib, Some(33_554_432));

        let shut = "\
Id:             -
Name:           win11-b
State:          shut off
Max memory:     32 GiB
Used memory:    32768 MiB
";
        let info2 = parse_dominfo(shut).unwrap();
        assert_eq!(info2.state, DomainState::ShutOff);
        assert_eq!(info2.max_memory_kib, 33_554_432);
        assert_eq!(info2.used_memory_kib, Some(33_554_432));
    }

    #[test]
    fn parses_dommemstat_full_and_partial() {
        let raw = "\
actual 33554432
swap_in 17109716
swap_out 0
major_fault 1170891
minor_fault 18320849
unused 29506272
available 33534360
usable 29578802
last_update 1796335773
disk_caches 145060
hugetlb_pgalloc 0
hugetlb_pgfail 0
rss 33722708
";
        let stat = parse_dommemstat(raw);
        assert_eq!(stat.actual_kib, Some(33_554_432));
        assert_eq!(stat.swap_out_kib, Some(0));
        assert_eq!(stat.major_fault, Some(1_170_891));
        assert_eq!(stat.usable_kib, Some(29_578_802));
        assert_eq!(stat.available_kib, Some(33_534_360));
        assert_eq!(stat.rss_kib, Some(33_722_708));
        assert_eq!(stat.last_update, Some(1_796_335_773));

        let partial = "actual 16777216\nrss 16900000\n";
        let stat2 = parse_dommemstat(partial);
        assert_eq!(stat2.actual_kib, Some(16_777_216));
        assert_eq!(stat2.usable_kib, None);
        assert_eq!(stat2.last_update, None);
    }

    #[test]
    fn builds_virtio_balloon_command() {
        let balloon =
            VmPolicy::from_defaults("win11-a", &VmDefaults::default(), &VmOverride::default());
        assert_eq!(
            build_set_memory_args("win11-a", &balloon, 16_777_216).unwrap(),
            vec!["setmem", "win11-a", "16777216KiB", "--live"]
        );
    }

    #[cfg(feature = "virtio-mem")]
    #[test]
    fn builds_virtio_mem_command_when_enabled() {
        let vmem_over = VmOverride {
            mode: Some(ScaleMode::VirtioMem),
            min_gib: Some(12.0),
            virtio_mem_base_gib: Some(8.0),
            virtio_mem_alias: Some("virtiomem0".to_string()),
            virtio_mem_node: Some(0),
            ..Default::default()
        };
        let vmem = VmPolicy::from_defaults("win11-b", &VmDefaults::default(), &vmem_over);
        assert_eq!(
            build_set_memory_args("win11-b", &vmem, 16 * 1024 * 1024).unwrap(),
            vec![
                "update-memory-device",
                "win11-b",
                "--alias",
                "virtiomem0",
                "--node",
                "0",
                "--requested-size",
                "8388608KiB",
                "--live"
            ]
        );
    }

    #[cfg(not(feature = "virtio-mem"))]
    #[test]
    fn rejects_virtio_mem_command_when_disabled() {
        let vmem_over = VmOverride {
            mode: Some(ScaleMode::VirtioMem),
            ..Default::default()
        };
        let vmem = VmPolicy::from_defaults("win11-b", &VmDefaults::default(), &vmem_over);
        let err = build_set_memory_args("win11-b", &vmem, 16 * 1024 * 1024).unwrap_err();
        assert!(err.to_string().contains("virtio-mem"));
    }
}
