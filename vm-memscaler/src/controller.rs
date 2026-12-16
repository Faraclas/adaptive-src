use std::time::{Duration, Instant};

use crate::backend::{DomainInfo, DomainState, MemStat, MemoryBackend};
use crate::config::{HostPressureConfig, ScaleMode, VmPolicy, gib_to_kib, kib_to_gib};
use crate::host::HostMemoryStatus;
use crate::state::{BalloonReleaseStatus, VmRuntimeState};

/// Minimum host RSS excess above `actual` before balloon release can be detected.
const RSS_RELEASE_MIN_EXCESS_KIB: u64 = 256 * 1024;
/// Host RSS excess above `actual` that immediately indicates balloon release even on a single poll.
const RSS_RELEASE_IMMEDIATE_EXCESS_KIB: u64 = 512 * 1024;
/// Minimum host RSS increase between consecutive polls while guest stats are absent.
const RSS_RELEASE_STEP_KIB: u64 = 32 * 1024;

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
    last_action_stats_update: Option<u64>,
    prev_missing_usable_rss: Option<u64>,
    release_start: Option<(Instant, u64)>,
    balloon_release: Option<BalloonReleaseStatus>,
    pub last_logged_tag: Option<&'static str>,
}

impl VmController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn balloon_release(&self) -> Option<&BalloonReleaseStatus> {
        self.balloon_release.as_ref()
    }

    pub fn reset_transient(&mut self) {
        self.idle_since = None;
        self.prev_swap_out = None;
        self.prev_major_fault = None;
        self.last_action_stats_update = None;
    }

    fn reset_release(&mut self) {
        self.prev_missing_usable_rss = None;
        self.release_start = None;
        self.balloon_release = None;
    }

    fn reset_lifecycle(&mut self) {
        self.reset_transient();
        self.reset_release();
        self.last_grow_at = None;
        self.last_shrink_at = None;
    }

    fn detect_balloon_release(
        &mut self,
        now: Instant,
        policy: &VmPolicy,
        domain: &DomainInfo,
        stats: &MemStat,
    ) -> Option<BalloonReleaseStatus> {
        if policy.mode != ScaleMode::VirtioBalloon || stats.usable_kib.is_some() {
            self.reset_release();
            return None;
        }

        let (Some(actual), Some(rss)) = (stats.actual_kib, stats.rss_kib) else {
            self.reset_release();
            return None;
        };

        let ceiling_kib = domain.max_memory_kib;
        if actual == 0 || ceiling_kib <= actual {
            self.reset_release();
            return None;
        }

        let excess = rss.saturating_sub(actual);
        let stepped_up = self
            .prev_missing_usable_rss
            .is_some_and(|prev| rss > prev.saturating_add(RSS_RELEASE_STEP_KIB));
        let already_releasing = self.release_start.is_some();

        self.prev_missing_usable_rss = Some(rss);

        let is_releasing = excess >= RSS_RELEASE_MIN_EXCESS_KIB
            && (already_releasing || stepped_up || excess >= RSS_RELEASE_IMMEDIATE_EXCESS_KIB);

        if !is_releasing {
            self.release_start = None;
            self.balloon_release = None;
            return None;
        }

        let (start_at, start_rss) = *self.release_start.get_or_insert((now, rss));
        let total_gap = (ceiling_kib - actual) as f64;
        let progress_pct = ((excess as f64 / total_gap) * 100.0).clamp(0.0, 100.0);

        let elapsed_sec = now.duration_since(start_at).as_secs_f64();
        let (rate_mib_per_sec, eta_sec) = if elapsed_sec >= 2.0 && rss > start_rss {
            let rate_kib_s = (rss - start_rss) as f64 / elapsed_sec;
            let remaining_kib = ceiling_kib.saturating_sub(rss);
            let eta = (remaining_kib as f64 / rate_kib_s).round() as u64;
            (Some(rate_kib_s / 1024.0), Some(eta))
        } else {
            (None, None)
        };

        let status = BalloonReleaseStatus {
            active: true,
            actual_gib: kib_to_gib(actual),
            rss_gib: kib_to_gib(rss),
            ceiling_gib: kib_to_gib(ceiling_kib),
            progress_pct,
            rate_mib_per_sec,
            eta_sec,
        };
        self.balloon_release = Some(status.clone());
        Some(status)
    }

    pub fn commit_action(
        &mut self,
        now: Instant,
        decision: &Decision,
        stats_last_update: Option<u64>,
    ) {
        match decision {
            Decision::Grow { .. } => {
                self.last_grow_at = Some(now);
                self.last_action_stats_update = stats_last_update;
            }
            Decision::Shrink { .. } => {
                self.last_shrink_at = Some(now);
                self.last_action_stats_update = stats_last_update;
            }
            Decision::Skip { .. } | Decision::Hold { .. } => {}
        }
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
            self.reset_lifecycle();
            return Decision::Skip {
                tag: "disabled",
                reason: "disabled in config".to_string(),
            };
        }

        let Some(domain) = domain else {
            self.reset_lifecycle();
            return Decision::Skip {
                tag: "missing_domain",
                reason: "domain not found in libvirt".to_string(),
            };
        };

        if domain.state != DomainState::Running {
            self.reset_lifecycle();
            return Decision::Skip {
                tag: "not_running",
                reason: format!("domain state is '{}'", domain.state),
            };
        }

        let Some(stats) = stats else {
            self.reset_transient();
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
            self.reset_transient();
            if let Some(rel) = self.detect_balloon_release(now, policy, domain, stats) {
                let eta_note = rel
                    .eta_sec
                    .map(|s| format!(", ~{}", format_eta(s)))
                    .unwrap_or_default();
                return Decision::Hold {
                    tag: "balloon_releasing",
                    reason: format!(
                        "releasing balloon memory ({:.0}%, RSS {:.2}/{:.2} GiB{eta_note})",
                        rel.progress_pct, rel.rss_gib, rel.ceiling_gib
                    ),
                };
            }
            return Decision::Hold {
                tag: "incomplete_stats",
                reason: "missing actual/usable/available/last_update".to_string(),
            };
        };

        self.reset_release();

        if actual == 0 || available == 0 {
            self.reset_transient();
            return Decision::Hold {
                tag: "zero_stats",
                reason: "balloon stats report 0 memory".to_string(),
            };
        }

        let age_sec = now_unix.saturating_sub(last_update);
        if age_sec > policy.stats_max_age_sec {
            self.reset_transient();
            return Decision::Hold {
                tag: "stale_stats",
                reason: format!(
                    "memstat stale ({}s > {}s)",
                    age_sec, policy.stats_max_age_sec
                ),
            };
        }

        if self.last_action_stats_update == Some(last_update) {
            return Decision::Hold {
                tag: "awaiting_fresh_stats",
                reason: format!(
                    "awaiting fresh dommemstat after last resize (last_update={last_update})"
                ),
            };
        }
        self.last_action_stats_update = None;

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
        // Spike triggers (swap_out / major_fault) only fire when guest headroom is already at or
        // below the top of the hold deadband (target_headroom + hysteresis), preventing routine
        // Windows disk-backed hard page faults from growing an idle VM with abundant free RAM.
        // Setting a spike threshold to 0 disables that trigger.
        let low_headroom_kib = policy.low_headroom_kib();
        let low_headroom = usable < low_headroom_kib;
        let spike_headroom_cap = policy
            .target_headroom_kib()
            .saturating_add(policy.hysteresis_kib());
        let in_spike_zone = usable <= spike_headroom_cap;
        let swap_spike = in_spike_zone
            && policy.swap_out_spike_kib > 0
            && swap_out_delta >= policy.swap_out_spike_kib;
        let fault_spike = in_spike_zone
            && policy.major_fault_spike > 0
            && major_fault_delta >= policy.major_fault_spike;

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
            let scaled_idle = ((policy.shrink_idle_sec as f64 * host_cfg.idle_scale).round()
                as u64)
                .max(5)
                .min(policy.shrink_idle_sec);
            let scaled_cd = ((policy.shrink_cooldown_sec as f64 * host_cfg.idle_scale).round()
                as u64)
                .max(5)
                .min(policy.shrink_cooldown_sec);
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

pub fn format_eta(sec: u64) -> String {
    if sec >= 60 {
        format!("{}m {:02}s", sec / 60, sec % 60)
    } else {
        format!("{sec}s")
    }
}

fn is_healthy_tag(tag: &str) -> bool {
    !matches!(
        tag,
        "disabled"
            | "missing_domain"
            | "not_running"
            | "backend_error"
            | "memstat_error"
            | "missing_stats"
            | "incomplete_stats"
            | "balloon_releasing"
            | "zero_stats"
            | "stale_stats"
    )
}

pub fn step_vm(
    ctrl: &mut VmController,
    backend: &dyn MemoryBackend,
    policy: &VmPolicy,
    ctx: CycleContext<'_>,
    dry_run: bool,
) -> Decision {
    step_vm_with_state(ctrl, backend, policy, ctx, dry_run).0
}

pub fn step_vm_with_state(
    ctrl: &mut VmController,
    backend: &dyn MemoryBackend,
    policy: &VmPolicy,
    ctx: CycleContext<'_>,
    dry_run: bool,
) -> (Decision, VmRuntimeState) {
    let domain = match backend.domain_info(&policy.name) {
        Ok(d) => d,
        Err(err) => {
            ctrl.reset_transient();
            if ctrl.last_logged_tag != Some("backend_error") {
                tracing::warn!(vm = %policy.name, error = %err, "failed to query domain info");
                ctrl.last_logged_tag = Some("backend_error");
            }
            let decision = Decision::Hold {
                tag: "backend_error",
                reason: err.to_string(),
            };
            let vm_state =
                build_vm_runtime_state(policy, None, None, &decision, None, ctx.now_unix);
            return (decision, vm_state);
        }
    };

    let stats = match domain.as_ref() {
        Some(d) if d.state.is_running() => match backend.memstat(&policy.name) {
            Ok(s) => Some(s),
            Err(err) => {
                ctrl.reset_transient();
                if ctrl.last_logged_tag != Some("memstat_error") {
                    tracing::warn!(vm = %policy.name, error = %err, "failed to query dommemstat");
                    ctrl.last_logged_tag = Some("memstat_error");
                }
                let decision = Decision::Hold {
                    tag: "memstat_error",
                    reason: err.to_string(),
                };
                let vm_state = build_vm_runtime_state(
                    policy,
                    domain.as_ref(),
                    None,
                    &decision,
                    None,
                    ctx.now_unix,
                );
                return (decision, vm_state);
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
            let stats_lu = stats.as_ref().and_then(|s| s.last_update);
            if dry_run {
                ctrl.commit_action(ctx.now, &decision, stats_lu);
            } else if let Err(err) = backend.set_memory(&policy.name, policy, *target_kib) {
                tracing::warn!(vm = %policy.name, error = %err, "failed to apply memory change");
            } else {
                ctrl.commit_action(ctx.now, &decision, stats_lu);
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
            if *tag == "balloon_releasing" {
                if ctrl.last_logged_tag != Some(*tag) {
                    tracing::info!(vm = %policy.name, state = %tag, reason = %reason, "guest releasing balloon memory");
                } else {
                    tracing::debug!(vm = %policy.name, state = %tag, reason = %reason, "guest releasing balloon memory");
                }
            } else if !is_healthy_tag(tag) {
                if ctrl.last_logged_tag != Some(*tag) {
                    tracing::warn!(vm = %policy.name, state = %tag, reason = %reason, "holding VM memory");
                }
            } else if ctrl
                .last_logged_tag
                .is_none_or(|prev| !is_healthy_tag(prev))
            {
                if let Some(s) = stats.as_ref()
                    && let (Some(actual), Some(raw_usable)) = (s.actual_kib, s.usable_kib)
                {
                    let usable = raw_usable.min(actual);
                    let used = actual.saturating_sub(usable);
                    tracing::info!(
                        vm = %policy.name,
                        mode = %policy.mode,
                        actual_gib = format_args!("{:.2}", kib_to_gib(actual)),
                        usable_gib = format_args!("{:.2}", kib_to_gib(usable)),
                        used_gib = format_args!("{:.2}", kib_to_gib(used)),
                        state = %tag,
                        "VM telemetry ready"
                    );
                }
            } else {
                tracing::debug!(vm = %policy.name, state = %tag, reason = %reason, "holding VM memory");
            }
            ctrl.last_logged_tag = Some(*tag);
        }
    }

    let vm_state = build_vm_runtime_state(
        policy,
        domain.as_ref(),
        stats.as_ref(),
        &decision,
        ctrl.balloon_release().cloned(),
        ctx.now_unix,
    );
    (decision, vm_state)
}

fn build_vm_runtime_state(
    policy: &VmPolicy,
    domain: Option<&DomainInfo>,
    stats: Option<&MemStat>,
    decision: &Decision,
    balloon_release: Option<BalloonReleaseStatus>,
    now_unix: u64,
) -> VmRuntimeState {
    let actual_kib = stats.and_then(|s| s.actual_kib);
    let usable_kib = stats.and_then(|s| s.usable_kib);
    let used_kib = match (actual_kib, usable_kib) {
        (Some(a), Some(u)) => Some(a.saturating_sub(u.min(a))),
        _ => None,
    };
    let stats_age_sec = stats
        .and_then(|s| s.last_update)
        .map(|lu| now_unix.saturating_sub(lu));
    let target_gib = match decision {
        Decision::Grow { target_kib, .. } | Decision::Shrink { target_kib, .. } => {
            Some(kib_to_gib(*target_kib))
        }
        Decision::Hold { .. } => actual_kib.map(kib_to_gib),
        Decision::Skip { .. } => None,
    };

    VmRuntimeState {
        name: policy.name.clone(),
        state: domain
            .map(|d| d.state.to_string())
            .unwrap_or_else(|| "missing".to_string()),
        mode: policy.mode.to_string(),
        min_gib: policy.min_gib,
        max_gib: policy.max_gib,
        domain_max_gib: domain.map(|d| kib_to_gib(d.max_memory_kib)),
        actual_gib: actual_kib.map(kib_to_gib),
        rss_gib: stats.and_then(|s| s.rss_kib).map(kib_to_gib),
        usable_gib: usable_kib.map(kib_to_gib),
        used_gib: used_kib.map(kib_to_gib),
        stats_age_sec,
        target_gib,
        action: decision.action_label().to_string(),
        tag: decision.tag().to_string(),
        reason: decision.reason().to_string(),
        balloon_release,
    }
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
        domain: Result<Option<DomainInfo>, String>,
        stats: Result<MemStat, String>,
        set_result: Result<(), String>,
        set_calls: RefCell<Vec<(String, u64)>>,
    }

    impl MockBackend {
        fn new(domain: Option<DomainInfo>, stats: MemStat) -> Self {
            Self {
                domain: Ok(domain),
                stats: Ok(stats),
                set_result: Ok(()),
                set_calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl MemoryBackend for MockBackend {
        fn domain_info(&self, _vm: &str) -> Result<Option<DomainInfo>> {
            match &self.domain {
                Ok(d) => Ok(d.clone()),
                Err(e) => anyhow::bail!("{e}"),
            }
        }

        fn memstat(&self, _vm: &str) -> Result<MemStat> {
            match &self.stats {
                Ok(s) => Ok(s.clone()),
                Err(e) => anyhow::bail!("{e}"),
            }
        }

        fn set_memory(&self, vm: &str, _policy: &VmPolicy, target_kib: u64) -> Result<()> {
            self.set_calls
                .borrow_mut()
                .push((vm.to_string(), target_kib));
            match &self.set_result {
                Ok(()) => Ok(()),
                Err(e) => anyhow::bail!("{e}"),
            }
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
        let decision = ctrl.evaluate(ctx, policy, domain, stats);
        ctrl.commit_action(now, &decision, stats.and_then(|s| s.last_update));
        decision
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
                target_kib: 19 * GIB,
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
        let backend = MockBackend::new(Some(running_domain()), make_stat(16, 2, 1_000));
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
            &[("win11-a".to_string(), 19 * GIB)]
        );
    }

    #[test]
    fn duplicate_resize_blocked_until_last_update_advances() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s1 = make_stat(16, 2, 1_000);
        let d1 = eval(
            &mut ctrl,
            t0,
            1_001,
            &policy,
            Some(&domain),
            Some(&s1),
            &host,
        );
        assert!(matches!(d1, Decision::Grow { .. }));

        // Next tick sees updated actual=19G, but last_update is still 1000 and usable is still 2G.
        let s_stale_lu = make_stat(19, 2, 1_000);
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(5),
            1_006,
            &policy,
            Some(&domain),
            Some(&s_stale_lu),
            &host,
        );
        assert_eq!(d2.tag(), "awaiting_fresh_stats");

        // Once last_update advances with still-low usable, growth resumes.
        let s_fresh = make_stat(19, 2, 1_007);
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(10),
            1_008,
            &policy,
            Some(&domain),
            Some(&s_fresh),
            &host,
        );
        assert!(matches!(d3, Decision::Grow { .. }));
    }

    #[test]
    fn failed_set_memory_does_not_arm_cooldown() {
        let mut backend = MockBackend::new(
            Some(running_domain()),
            MemStat {
                swap_out_kib: Some(0),
                ..make_stat(16, 5, 1_000)
            },
        );
        let policy = test_policy();
        let host = HostMemoryStatus::default();
        let host_cfg = HostPressureConfig::default();
        let t0 = Instant::now();

        let mut ctrl = VmController::new();
        let ctx1 = CycleContext {
            now: t0,
            now_unix: 1_001,
            host: &host,
            host_cfg: &host_cfg,
        };
        let _ = step_vm(&mut ctrl, &backend, &policy, ctx1, false);

        backend.stats = Ok(MemStat {
            swap_out_kib: Some(50_000),
            ..make_stat(16, 5, 1_005)
        });
        backend.set_result = Err("transient virsh error".to_string());
        let ctx2 = CycleContext {
            now: t0 + Duration::from_secs(5),
            now_unix: 1_006,
            host: &host,
            host_cfg: &host_cfg,
        };
        let d2 = step_vm(&mut ctrl, &backend, &policy, ctx2, false);
        assert!(matches!(d2, Decision::Grow { .. }));
        assert!(ctrl.last_grow_at.is_none());
        assert!(ctrl.last_action_stats_update.is_none());
    }

    #[test]
    fn errors_and_stale_stats_reset_transient_state_and_deduplicate() {
        let policy = test_policy();
        let host = HostMemoryStatus::default();
        let host_cfg = HostPressureConfig::default();
        let t0 = Instant::now();

        let mut ctrl = VmController::new();
        let mut backend = MockBackend::new(
            Some(running_domain()),
            MemStat {
                major_fault: Some(1_000),
                ..make_stat(24, 14, 1_000)
            },
        );
        let ctx1 = CycleContext {
            now: t0,
            now_unix: 1_001,
            host: &host,
            host_cfg: &host_cfg,
        };
        let d1 = step_vm(&mut ctrl, &backend, &policy, ctx1, false);
        assert_eq!(d1.tag(), "idle_wait");
        assert!(ctrl.idle_since.is_some());
        assert_eq!(ctrl.prev_major_fault, Some(1_000));

        // memstat error clears idle_since + counter baselines and sets memstat_error tag.
        backend.stats = Err("stats error".to_string());
        let ctx2 = CycleContext {
            now: t0 + Duration::from_secs(5),
            now_unix: 1_006,
            host: &host,
            host_cfg: &host_cfg,
        };
        let d2 = step_vm(&mut ctrl, &backend, &policy, ctx2, false);
        assert_eq!(d2.tag(), "memstat_error");
        assert_eq!(ctrl.last_logged_tag, Some("memstat_error"));
        assert!(ctrl.idle_since.is_none());
        assert!(ctrl.prev_major_fault.is_none());

        // Subsequent domain_info error also resets transient state.
        backend.domain = Err("connection lost".to_string());
        let d3 = step_vm(&mut ctrl, &backend, &policy, ctx2, false);
        assert_eq!(d3.tag(), "backend_error");
        assert!(ctrl.idle_since.is_none());
    }

    #[test]
    fn host_pressure_never_lengthens_small_timers() {
        let mut ctrl = VmController::new();
        let over = VmOverride {
            shrink_idle_sec: Some(2),
            shrink_cooldown_sec: Some(2),
            ..Default::default()
        };
        let policy = VmPolicy::from_defaults("win11-a", &VmDefaults::default(), &over);
        let domain = running_domain();
        let pressure_host = HostMemoryStatus {
            under_pressure: true,
            reason: Some("low mem".to_string()),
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

        // After 2s (original shrink_idle_sec), shrink should trigger without waiting 5s.
        let s2 = make_stat(24, 14, 1_002);
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(2),
            1_003,
            &policy,
            Some(&domain),
            Some(&s2),
            &pressure_host,
        );
        assert!(matches!(d2, Decision::Shrink { .. }));
    }

    #[test]
    fn spikes_ignored_when_usable_above_headroom_band() {
        let mut ctrl = VmController::new();
        let policy = test_policy();
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s1 = MemStat {
            swap_out_kib: Some(1_000),
            major_fault: Some(5_000),
            ..make_stat(28, 22, 1_000)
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
        assert_eq!(d1.tag(), "idle_wait");

        let s2 = MemStat {
            swap_out_kib: Some(66_536),
            major_fault: Some(10_000),
            ..make_stat(28, 22, 1_050)
        };
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(50),
            1_051,
            &policy,
            Some(&domain),
            Some(&s2),
            &host,
        );
        assert_eq!(d2.tag(), "idle_wait");

        let s3 = MemStat {
            swap_out_kib: Some(66_536),
            major_fault: Some(15_000),
            ..make_stat(28, 22, 1_090)
        };
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(90),
            1_091,
            &policy,
            Some(&domain),
            Some(&s3),
            &host,
        );
        assert!(matches!(d3, Decision::Shrink { .. }));
    }

    #[test]
    fn zero_spike_threshold_disables_spike_trigger() {
        let mut ctrl = VmController::new();
        let over = VmOverride {
            swap_out_spike_kib: Some(0),
            major_fault_spike: Some(0),
            ..Default::default()
        };
        let policy = VmPolicy::from_defaults("win11-a", &VmDefaults::default(), &over);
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
        assert_eq!(d1.tag(), "in_band");

        let s2 = MemStat {
            swap_out_kib: Some(66_536),
            major_fault: Some(10_000),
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
        assert_eq!(d2.tag(), "in_band");
    }

    #[test]
    fn telemetry_ready_transition_updates_healthy_tag() {
        let mut backend = MockBackend::new(Some(running_domain()), MemStat::default());
        let policy = test_policy();
        let host = HostMemoryStatus::default();
        let host_cfg = HostPressureConfig::default();
        let t0 = Instant::now();

        let mut ctrl = VmController::new();
        let ctx1 = CycleContext {
            now: t0,
            now_unix: 1_001,
            host: &host,
            host_cfg: &host_cfg,
        };
        let d1 = step_vm(&mut ctrl, &backend, &policy, ctx1, false);
        assert_eq!(d1.tag(), "incomplete_stats");
        assert_eq!(ctrl.last_logged_tag, Some("incomplete_stats"));
        assert!(!is_healthy_tag("incomplete_stats"));

        backend.stats = Ok(make_stat(16, 10, 1_005));
        let ctx2 = CycleContext {
            now: t0 + Duration::from_secs(5),
            now_unix: 1_006,
            host: &host,
            host_cfg: &host_cfg,
        };
        let d2 = step_vm(&mut ctrl, &backend, &policy, ctx2, false);
        assert_eq!(d2.tag(), "idle_wait");
        assert_eq!(ctrl.last_logged_tag, Some("idle_wait"));
        assert!(is_healthy_tag("idle_wait"));
    }

    #[test]
    fn detects_balloon_release_during_windows_shutdown() {
        let mut ctrl = VmController::new();
        let policy =
            VmPolicy::from_defaults("bobcat", &VmDefaults::default(), &VmOverride::default());
        let domain = running_domain(); // max_memory = 32 GiB
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        // 1. blnsvr.exe just stopped: usable vanishes, RSS still near actual (12 GiB + 144 MiB).
        let s1 = MemStat {
            actual_kib: Some(12 * 1024 * 1024),
            rss_kib: Some(12 * 1024 * 1024 + 144 * 1024),
            last_update: Some(1_000),
            ..Default::default()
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
        assert_eq!(d1.tag(), "incomplete_stats");
        assert!(ctrl.balloon_release().is_none());

        // 2. 10s later: balloon.sys releasing pages, RSS climbed to 13.0 GiB (+1.0 GiB above actual).
        let s2 = MemStat {
            actual_kib: Some(12 * 1024 * 1024),
            rss_kib: Some(13 * 1024 * 1024),
            last_update: Some(1_000),
            ..Default::default()
        };
        let d2 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(10),
            1_011,
            &policy,
            Some(&domain),
            Some(&s2),
            &host,
        );
        assert_eq!(d2.tag(), "balloon_releasing");
        let r2 = ctrl.balloon_release().expect("release detected");
        assert!(r2.active);
        assert!((r2.progress_pct - 5.0).abs() < 0.1);
        assert!(r2.eta_sec.is_none()); // first release sample

        // 3. 100s later (90s after release started): RSS at 22.0 GiB (50% of 12->32 GiB gap).
        let s3 = MemStat {
            actual_kib: Some(12 * 1024 * 1024),
            rss_kib: Some(22 * 1024 * 1024),
            last_update: Some(1_000),
            ..Default::default()
        };
        let d3 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(100),
            1_101,
            &policy,
            Some(&domain),
            Some(&s3),
            &host,
        );
        assert_eq!(d3.tag(), "balloon_releasing");
        let r3 = ctrl.balloon_release().expect("release still active");
        assert!((r3.progress_pct - 50.0).abs() < 0.1);
        assert!(r3.rate_mib_per_sec.is_some_and(|r| r > 90.0 && r < 115.0));
        assert!(r3.eta_sec.is_some_and(|e| e > 80 && e < 120));

        // 4. Domain powers off -> release state clears.
        let shut_off = DomainInfo {
            state: DomainState::ShutOff,
            max_memory_kib: 32 * 1024 * 1024,
            used_memory_kib: None,
        };
        let d4 = eval(
            &mut ctrl,
            t0 + Duration::from_secs(190),
            1_191,
            &policy,
            Some(&shut_off),
            None,
            &host,
        );
        assert_eq!(d4.tag(), "not_running");
        assert!(ctrl.balloon_release().is_none());
    }

    #[test]
    fn boot_with_missing_usable_does_not_false_trigger_release() {
        let mut ctrl = VmController::new();
        let policy =
            VmPolicy::from_defaults("bobcat", &VmDefaults::default(), &VmOverride::default());
        let domain = running_domain();
        let host = HostMemoryStatus::default();
        let t0 = Instant::now();

        let s1 = MemStat {
            actual_kib: Some(12 * 1024 * 1024),
            rss_kib: Some(8 * 1024 * 1024),
            ..Default::default()
        };
        let d1 = eval(
            &mut ctrl,
            t0,
            1_000,
            &policy,
            Some(&domain),
            Some(&s1),
            &host,
        );
        assert_eq!(d1.tag(), "incomplete_stats");
        assert!(ctrl.balloon_release().is_none());
    }
}
