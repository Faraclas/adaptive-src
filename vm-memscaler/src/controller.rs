use std::time::{Duration, Instant};

use crate::backend::{DomainInfo, DomainState, MemStat, MemoryBackend};
use crate::config::{HostPressureConfig, VmPolicy, gib_to_kib, kib_to_gib};
use crate::host::HostMemoryStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Skip {
        tag: &'static str,
        reason: String,
    },
    Hold {
        tag: &'static str,
        reason: String,
    },
    Grow {
        current_kib: u64,
        target_kib: u64,
        reason: String,
    },
    Shrink {
        current_kib: u64,
        target_kib: u64,
        reason: String,
    },
}

impl Decision {
    pub fn action_label(&self) -> &'static str {
        match self {
            Decision::Skip { .. } => "skip",
            Decision::Hold { .. } => "hold",
            Decision::Grow { .. } => "grow",
            Decision::Shrink { .. } => "shrink",
        }
    }

    pub fn tag(&self) -> &'static str {
        match self {
            Decision::Skip { tag, .. } | Decision::Hold { tag, .. } => tag,
            Decision::Grow { .. } => "grow",
            Decision::Shrink { .. } => "shrink",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Decision::Skip { reason, .. }
            | Decision::Hold { reason, .. }
            | Decision::Grow { reason, .. }
            | Decision::Shrink { reason, .. } => reason,
        }
    }

    pub fn target_kib(&self) -> Option<u64> {
        match self {
            Decision::Grow { target_kib, .. } | Decision::Shrink { target_kib, .. } => {
                Some(*target_kib)
            }
            Decision::Skip { .. } | Decision::Hold { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CycleContext<'a> {
    pub now: Instant,
    pub now_unix: u64,
    pub host: &'a HostMemoryStatus,
    pub host_cfg: &'a HostPressureConfig,
}

#[derive(Debug, Default)]
pub struct VmController {
    idle_since: Option<Instant>,
    last_grow_at: Option<Instant>,
    last_shrink_at: Option<Instant>,
    prev_swap_out: Option<u64>,
    prev_major_fault: Option<u64>,
    pub last_logged_tag: Option<&'static str>,
}

impl VmController {
    pub fn new() -> Self {
        Self::default()
    }

    fn reset_transient(&mut self) {
        self.idle_since = None;
        self.prev_swap_out = None;
        self.prev_major_fault = None;
    }

    pub fn evaluate(
        &mut self,
        ctx: CycleContext<'_>,
        policy: &VmPolicy,
        domain: Option<&DomainInfo>,
        stats: Option<&MemStat>,
    ) -> Decision {
        let now = ctx.now;
        let now_unix = ctx.now_unix;
        let host = ctx.host;
        let host_cfg = ctx.host_cfg;
        if !policy.enabled {
            self.reset_transient();
            return Decision::Skip {
                tag: "disabled",
                reason: "disabled in config".to_string(),
            };
        }

        let Some(domain) = domain else {
            self.reset_transient();
            return Decision::Skip {
                tag: "missing_domain",
                reason: "domain not found in libvirt".to_string(),
            };
        };

        if domain.state != DomainState::Running {
            self.reset_transient();
            return Decision::Skip {
                tag: "not_running",
                reason: format!("domain state is '{}'", domain.state),
            };
        }

        let Some(stats) = stats else {
            self.idle_since = None;
            return Decision::Hold {
                tag: "missing_stats",
                reason: "memstat unavailable".to_string(),
            };
        };

        let (Some(actual), Some(usable), Some(available), Some(last_update)) = (
            stats.actual_kib,
            stats.usable_kib,
            stats.available_kib,
            stats.last_update,
        ) else {
            self.idle_since = None;
            return Decision::Hold {
                tag: "incomplete_stats",
                reason: "missing actual/usable/available/last_update".to_string(),
            };
        };

        if actual == 0 || available == 0 {
            self.idle_since = None;
            return Decision::Hold {
                tag: "zero_stats",
                reason: "balloon stats report 0 memory".to_string(),
            };
        }

        let age_sec = now_unix.saturating_sub(last_update);
        if age_sec > policy.stats_max_age_sec {
            self.idle_since = None;
            return Decision::Hold {
                tag: "stale_stats",
                reason: format!(
                    "memstat stale ({}s > {}s)",
                    age_sec, policy.stats_max_age_sec
                ),
            };
        }

        let effective_max = policy.max_kib().min(domain.max_memory_kib);
        let effective_min = policy.min_kib().min(effective_max);
        let align_kib = policy.alignment_kib();
        let min_change_kib = policy.min_change_kib();

        let usable = usable.min(actual);
        let used = actual.saturating_sub(usable);

        // Compute monotonic counter deltas; counter decreases indicate a guest reboot.
        let swap_out_delta = match (self.prev_swap_out, stats.swap_out_kib) {
            (Some(prev), Some(curr)) if curr >= prev => curr - prev,
            _ => 0,
        };
        let major_fault_delta = match (self.prev_major_fault, stats.major_fault) {
            (Some(prev), Some(curr)) if curr >= prev => curr - prev,
            _ => 0,
        };
        self.prev_swap_out = stats.swap_out_kib;
        self.prev_major_fault = stats.major_fault;

        // Enforce strict [effective_min, effective_max] bounds.
        if actual < effective_min {
            self.idle_since = None;
            let target = align_up_kib(effective_min, align_kib).min(effective_max);
            if target > actual {
                self.last_grow_at = Some(now);
                return Decision::Grow {
                    current_kib: actual,
                    target_kib: target,
                    reason: format!(
                        "actual {:.2} GiB below min {:.2} GiB",
                        kib_to_gib(actual),
                        kib_to_gib(effective_min)
                    ),
                };
            }
        }
        if actual > effective_max {
            self.idle_since = None;
            let target = align_down_kib(effective_max, align_kib).max(effective_min);
            if actual > target {
                self.last_shrink_at = Some(now);
                return Decision::Shrink {
                    current_kib: actual,
                    target_kib: target,
                    reason: format!(
                        "actual {:.2} GiB above max {:.2} GiB",
                        kib_to_gib(actual),
                        kib_to_gib(effective_max)
                    ),
                };
            }
        }

        // Fast grow path.
        let low_headroom_kib = policy.low_headroom_kib();
        let low_headroom = usable < low_headroom_kib;
        let swap_spike = swap_out_delta >= policy.swap_out_spike_kib;
        let fault_spike = major_fault_delta >= policy.major_fault_spike;

        if low_headroom || swap_spike || fault_spike {
            self.idle_since = None;

            // Emergency low-headroom always bypasses grow_cooldown; spike-only respects it.
            if !low_headroom
                && let Some(last_grow) = self.last_grow_at
                && now.duration_since(last_grow) < Duration::from_secs(policy.grow_cooldown_sec)
            {
                return Decision::Hold {
                    tag: "grow_cooldown",
                    reason: "spike during grow cooldown".to_string(),
                };
            }

            let target_from_headroom = used.saturating_add(policy.target_headroom_kib());
            let needed_delta = target_from_headroom.saturating_sub(actual);
            let step_delta =
                needed_delta.clamp(policy.grow_step_min_kib(), policy.grow_step_max_kib());
            let raw_target = actual.saturating_add(step_delta).min(effective_max);
            let target = align_up_kib(raw_target, align_kib).clamp(effective_min, effective_max);

            if target > actual && (target - actual >= min_change_kib || target == effective_max) {
                let mut triggers = Vec::new();
                if low_headroom {
                    triggers.push(format!(
                        "usable {:.2} GiB < low {:.2} GiB",
                        kib_to_gib(usable),
                        kib_to_gib(low_headroom_kib)
                    ));
                }
                if swap_spike {
                    triggers.push(format!("swap_out +{swap_out_delta} KiB"));
                }
                if fault_spike {
                    triggers.push(format!("major_fault +{major_fault_delta}"));
                }
                self.last_grow_at = Some(now);
                return Decision::Grow {
                    current_kib: actual,
                    target_kib: target,
                    reason: triggers.join(", "),
                };
            }

            return Decision::Hold {
                tag: "at_max",
                reason: format!("at ceiling ({:.2} GiB)", kib_to_gib(effective_max)),
            };
        }

        // Compute host-pressure-adjusted shrink parameters.
        let (eff_target_headroom_kib, eff_idle_sec, eff_cooldown_sec) = if host.under_pressure {
            let scaled_headroom = (policy.target_headroom_gib * host_cfg.target_headroom_scale)
                .max(policy.low_headroom_gib);
            let scaled_idle = (policy.shrink_idle_sec as f64 * host_cfg.idle_scale)
                .round()
                .max(5.0) as u64;
            let scaled_cd = (policy.shrink_cooldown_sec as f64 * host_cfg.idle_scale)
                .round()
                .max(5.0) as u64;
            (gib_to_kib(scaled_headroom), scaled_idle, scaled_cd)
        } else {
            (
                policy.target_headroom_kib(),
                policy.shrink_idle_sec,
                policy.shrink_cooldown_sec,
            )
        };

        if actual <= effective_min {
            self.idle_since = None;
            return Decision::Hold {
                tag: "at_min",
                reason: format!("at floor ({:.2} GiB)", kib_to_gib(effective_min)),
            };
        }

        if let Some(last_grow) = self.last_grow_at {
            let elapsed = now.duration_since(last_grow);
            let cd = Duration::from_secs(policy.grow_cooldown_sec);
            if elapsed < cd {
                self.idle_since = None;
                return Decision::Hold {
                    tag: "post_grow_cooldown",
                    reason: format!(
                        "post-grow hold ({}s remaining)",
                        cd.saturating_sub(elapsed).as_secs()
                    ),
                };
            }
        }

        let shrink_trigger_kib = eff_target_headroom_kib.saturating_add(policy.hysteresis_kib());
        if usable <= shrink_trigger_kib {
            self.idle_since = None;
            return Decision::Hold {
                tag: "in_band",
                reason: format!(
                    "usable {:.2} GiB in target band (shrink > {:.2} GiB)",
                    kib_to_gib(usable),
                    kib_to_gib(shrink_trigger_kib)
                ),
            };
        }

        let idle_start = *self.idle_since.get_or_insert(now);
        let idle_elapsed = now.duration_since(idle_start);
        let idle_needed = Duration::from_secs(eff_idle_sec);
        if idle_elapsed < idle_needed {
            return Decision::Hold {
                tag: "idle_wait",
                reason: format!(
                    "idle {}s/{}s (usable {:.2} GiB)",
                    idle_elapsed.as_secs(),
                    eff_idle_sec,
                    kib_to_gib(usable)
                ),
            };
        }

        if let Some(last_shrink) = self.last_shrink_at {
            let cd_elapsed = now.duration_since(last_shrink);
            let cd_needed = Duration::from_secs(eff_cooldown_sec);
            if cd_elapsed < cd_needed {
                return Decision::Hold {
                    tag: "shrink_cooldown",
                    reason: format!(
                        "shrink cooldown ({}s remaining)",
                        cd_needed.saturating_sub(cd_elapsed).as_secs()
                    ),
                };
            }
        }

        // Align ideal floor UP so shrinking never undercuts target_headroom.
        let ideal = align_up_kib(used.saturating_add(eff_target_headroom_kib), align_kib)
            .max(effective_min);
        let stepped = actual.saturating_sub(policy.shrink_step_kib()).max(ideal);
        let target =
            align_down_kib(stepped, align_kib).clamp(ideal.min(effective_max), effective_max);

        if actual > target && actual - target >= min_change_kib {
            self.last_shrink_at = Some(now);
            let pressure_note = if host.under_pressure {
                " [host pressure]"
            } else {
                ""
            };
            Decision::Shrink {
                current_kib: actual,
                target_kib: target,
                reason: format!(
                    "usable {:.2} GiB > {:.2} GiB for {}s{}",
                    kib_to_gib(usable),
                    kib_to_gib(shrink_trigger_kib),
                    idle_elapsed.as_secs(),
                    pressure_note
                ),
            }
        } else {
            Decision::Hold {
                tag: "delta_below_min",
                reason: format!(
                    "usable {:.2} GiB near target floor ({:.2} GiB)",
                    kib_to_gib(usable),
                    kib_to_gib(ideal)
                ),
            }
        }
    }
}

pub fn step_vm(
    ctrl: &mut VmController,
    backend: &dyn MemoryBackend,
    policy: &VmPolicy,
    ctx: CycleContext<'_>,
    dry_run: bool,
) -> Decision {
    let domain = match backend.domain_info(&policy.name) {
        Ok(d) => d,
        Err(err) => {
            if ctrl.last_logged_tag != Some("backend_error") {
                tracing::warn!(vm = %policy.name, error = %err, "failed to query domain info");
                ctrl.last_logged_tag = Some("backend_error");
            }
            return Decision::Hold {
                tag: "backend_error",
                reason: err.to_string(),
            };
        }
    };

    let stats = match domain.as_ref() {
        Some(d) if d.state.is_running() => match backend.memstat(&policy.name) {
            Ok(s) => Some(s),
            Err(err) => {
                if ctrl.last_logged_tag != Some("memstat_error") {
                    tracing::warn!(vm = %policy.name, error = %err, "failed to query dommemstat");
                    ctrl.last_logged_tag = Some("memstat_error");
                }
                None
            }
        },
        _ => None,
    };

    let decision = ctrl.evaluate(ctx, policy, domain.as_ref(), stats.as_ref());

    match &decision {
        Decision::Grow {
            current_kib,
            target_kib,
            reason,
        }
        | Decision::Shrink {
            current_kib,
            target_kib,
            reason,
        } => {
            let prefix = if dry_run { "[DRY-RUN] " } else { "" };
            tracing::info!(
                vm = %policy.name,
                action = decision.action_label(),
                mode = %policy.mode,
                from_gib = format_args!("{:.2}", kib_to_gib(*current_kib)),
                to_gib = format_args!("{:.2}", kib_to_gib(*target_kib)),
                reason = %reason,
                "{prefix}memory adjustment"
            );
            if !dry_run && let Err(err) = backend.set_memory(&policy.name, policy, *target_kib) {
                tracing::warn!(vm = %policy.name, error = %err, "failed to apply memory change");
            }
            ctrl.last_logged_tag = Some(decision.tag());
        }
        Decision::Skip { tag, reason } => {
            if ctrl.last_logged_tag != Some(*tag) {
                tracing::info!(vm = %policy.name, state = %tag, reason = %reason, "skipping VM");
                ctrl.last_logged_tag = Some(*tag);
            }
        }
        Decision::Hold { tag, reason } => {
            if matches!(
                *tag,
                "missing_stats" | "incomplete_stats" | "zero_stats" | "stale_stats"
            ) && ctrl.last_logged_tag != Some(*tag)
            {
                tracing::warn!(vm = %policy.name, state = %tag, reason = %reason, "holding VM memory");
            } else {
                tracing::debug!(vm = %policy.name, state = %tag, reason = %reason, "holding VM memory");
            }
            ctrl.last_logged_tag = Some(*tag);
        }
    }

    decision
}

pub fn align_up_kib(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    val.div_ceil(align).saturating_mul(align)
}

pub fn align_down_kib(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    (val / align).saturating_mul(align)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use anyhow::Result;

    use super::*;
    use crate::config::{VmDefaults, VmOverride};

    const GIB: u64 = 1024 * 1024;

    struct MockBackend {
        domain: Option<DomainInfo>,
        stats: MemStat,
        set_calls: RefCell<Vec<(String, u64)>>,
    }

    impl MemoryBackend for MockBackend {
        fn domain_info(&self, _vm: &str) -> Result<Option<DomainInfo>> {
            Ok(self.domain.clone())
        }

        fn memstat(&self, _vm: &str) -> Result<MemStat> {
            Ok(self.stats.clone())
        }

        fn set_memory(&self, vm: &str, _policy: &VmPolicy, target_kib: u64) -> Result<()> {
            self.set_calls
                .borrow_mut()
                .push((vm.to_string(), target_kib));
            Ok(())
        }
    }

    fn test_policy() -> VmPolicy {
        VmPolicy::from_defaults("win11-a", &VmDefaults::default(), &VmOverride::default())
    }

    fn running_domain() -> DomainInfo {
        DomainInfo {
            state: DomainState::Running,
            max_memory_kib: 32 * GIB,
            used_memory_kib: Some(32 * GIB),
        }
    }

    fn make_stat(actual_gib: u64, usable_gib: u64, last_update: u64) -> MemStat {
        MemStat {
            actual_kib: Some(actual_gib * GIB),
            usable_kib: Some(usable_gib * GIB),
            available_kib: Some(actual_gib * GIB),
            last_update: Some(last_update),
            swap_out_kib: Some(0),
            major_fault: Some(100),
            rss_kib: Some(actual_gib * GIB),
            ..Default::default()
        }
    }

    fn eval(
        ctrl: &mut VmController,
        now: Instant,
        now_unix: u64,
        policy: &VmPolicy,
        domain: Option<&DomainInfo>,
        stats: Option<&MemStat>,
        host: &HostMemoryStatus,
    ) -> Decision {
        let host_cfg = HostPressureConfig::default();
        let ctx = CycleContext {
            now,
            now_unix,
            host,
            host_cfg: &host_cfg,
        };
        ctrl.evaluate(ctx, policy, domain, stats)
    }

    #[test]
    fn fast_grow_on_low_usable() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let stat = make_stat(16, 2, 1_000);
        let d = eval(
            &mut ctrl,
            t0,
            1_002,
            &policy,
            Some(&domain),
            Some(&stat),
            &host,
        );
        assert_eq!(
            d,
            Decision::Grow {
                current_kib: 16 * GIB,
                target_kib: 20 * GIB,
                reason: "usable 2.00 GiB < low 3.00 GiB".to_string(),
            }
        );
    }

    #[test]
    fn fast_grow_on_swap_out_and_major_fault_spike_and_reboot_safe() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s1 = MemStat {
            swap_out_kib: Some(1_000),
            major_fault: Some(5_000),
            ..make_stat(16, 5, 1_000)
        };
        let d1 = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&domain),
            Some(&s1),
            &host,
        );
        assert_eq!(d1.action_label(), "hold");

        let s2 = MemStat {
            swap_out_kib: Some(41_000),
            major_fault: Some(5_010),
            ..make_stat(16, 5, 1_005)
        };
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(5),
            1_006,
            &policy,
            Some(&domain),
            Some(&s2),
            &host,
        );
        assert!(matches!(d2, Decision::Grow { .. }));

        // Guest reboots: counters drop back to 0 -> must NOT false-trigger spike.
        let s3 = MemStat {
            swap_out_kib: Some(0),
            major_fault: Some(50),
            ..make_stat(20, 5, 1_030)
        };
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(30),
            1_031,
            &policy,
            Some(&domain),
            Some(&s3),
            &host,
        );
        assert_eq!(d3.action_label(), "hold");

        let s4 = MemStat {
            swap_out_kib: Some(0),
            major_fault: Some(700),
            ..make_stat(20, 5, 1_045)
        };
        let d4 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(45),
            1_046,
            &policy,
            Some(&domain),
            Some(&s4),
            &host,
        );
        assert!(matches!(d4, Decision::Grow { .. }));
    }

    #[test]
    fn hysteresis_and_sustained_idle_window_for_shrink_and_grow_cancels_idle() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s_band = make_stat(24, 6, 1_000);
        let d = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&domain),
            Some(&s_band),
            &host,
        );
        assert_eq!(d.tag(), "in_band");

        let s_idle = make_stat(24, 14, 1_010);
        let d1 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(10),
            1_011,
            &policy,
            Some(&domain),
            Some(&s_idle),
            &host,
        );
        assert_eq!(d1.tag(), "idle_wait");
        assert!(ctrl.idle_since.is_some());

        // Sudden spike cancels idle timer immediately.
        let s_spike = make_stat(24, 2, 1_050);
        let d_grow = eval(
            &mut ctrl,
            t0 + Duration::from_secs(50),
            1_051,
            &policy,
            Some(&domain),
            Some(&s_spike),
            &host,
        );
        assert!(matches!(d_grow, Decision::Grow { .. }));
        assert!(ctrl.idle_since.is_none());

        // Restart idle at t=70 (past grow_cooldown 10s).
        let s_idle2 = make_stat(28, 18, 1_070);
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(70),
            1_071,
            &policy,
            Some(&domain),
            Some(&s_idle2),
            &host,
        );
        assert_eq!(d2.tag(), "idle_wait");

        let s_idle3 = make_stat(28, 18, 1_160);
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(160),
            1_161,
            &policy,
            Some(&domain),
            Some(&s_idle3),
            &host,
        );
        assert_eq!(
            d3,
            Decision::Shrink {
                current_kib: 28 * GIB,
                target_kib: 26 * GIB + 512 * 1024,
                reason: "usable 18.00 GiB > 6.50 GiB for 90s".to_string(),
            }
        );

        let s_idle4 = make_stat(26, 16, 1_165);
        let d4 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(165),
            1_166,
            &policy,
            Some(&domain),
            Some(&s_idle4),
            &host,
        );
        assert_eq!(d4.tag(), "shrink_cooldown");
    }

    #[test]
    fn stale_stats_and_non_running_vm_hold_and_reset_idle() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s_idle = make_stat(24, 14, 1_000);
        let _ = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&domain),
            Some(&s_idle),
            &host,
        );
        assert!(ctrl.idle_since.is_some());

        let d_stale = eval(
            &mut ctrl,
            t0 + Duration::from_secs(25),
            1_025,
            &policy,
            Some(&domain),
            Some(&s_idle),
            &host,
        );
        assert_eq!(d_stale.tag(), "stale_stats");
        assert!(ctrl.idle_since.is_none());

        let shut = DomainInfo {
            state: DomainState::ShutOff,
            max_memory_kib: 32 * GIB,
            used_memory_kib: None,
        };
        let d_shut = eval(
            &mut ctrl,
            t0 + Duration::from_secs(30),
            1_030,
            &policy,
            Some(&shut),
            None,
            &host,
        );
        assert_eq!(d_shut.action_label(), "skip");
    }

    #[test]
    fn host_pressure_accelerates_shrink_while_respecting_floor() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let pressure_host = HostMemoryStatus {
            under_pressure: true,
            reason: Some("host MemAvailable 10.0 GiB < 16.0 GiB".to_string()),
            ..Default::default()
        };
        let t0 = Instant::now();

        let s1 = make_stat(24, 14, 1_000);
        let d1 = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&domain),
            Some(&s1),
            &pressure_host,
        );
        assert_eq!(d1.tag(), "idle_wait");

        let s2 = make_stat(24, 14, 1_032);
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(32),
            1_033,
            &policy,
            Some(&domain),
            Some(&s2),
            &pressure_host,
        );
        assert!(matches!(d2, Decision::Shrink { .. }));

        let s_min = make_stat(12, 10, 1_060);
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(60),
            1_061,
            &policy,
            Some(&domain),
            Some(&s_min),
            &pressure_host,
        );
        assert_eq!(d3.tag(), "at_min");
    }

    #[test]
    fn clamps_to_domain_max_memory() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let smaller_domain = DomainInfo {
            state: DomainState::Running,
            max_memory_kib: 24 * GIB,
            used_memory_kib: Some(22 * GIB),
        };
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let stat = make_stat(22, 1, 1_000);
        let d = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&smaller_domain),
            Some(&stat),
            &host,
        );
        assert_eq!(
            d,
            Decision::Grow {
                current_kib: 22 * GIB,
                target_kib: 24 * GIB,
                reason: "usable 1.00 GiB < low 3.00 GiB".to_string(),
            }
        );
    }

    #[test]
    fn dry_run_does_not_invoke_set_memory() {
        let backend = MockBackend {
            domain: Some(running_domain()),
            stats: make_stat(16, 2, 1_000),
            set_calls: RefCell::new(Vec::new()),
        };
        let policy = test_policy();
        let host = HostMemoryStatus::default();
        let host_cfg = HostPressureConfig::default();
        let t0 = Instant::now();

        let ctx = CycleContext {
            now: t0,
            now_unix: 1_001,
            host: &host,
            host_cfg: &host_cfg,
        };

        let mut ctrl_dry = VmController::new();
        let d1 = step_vm(&mut ctrl_dry, &backend, &policy, ctx, true);
        assert!(matches!(d1, Decision::Grow { .. }));
        assert!(backend.set_calls.borrow().is_empty());

        let mut ctrl_live = VmController::new();
        let d2 = step_vm(&mut ctrl_live, &backend, &policy, ctx, false);
        assert!(matches!(d2, Decision::Grow { .. }));
        assert_eq!(
            backend.set_calls.borrow().as_slice(),
            &[("win11-a".to_string(), 20 * GIB)]
        );
    }
}
