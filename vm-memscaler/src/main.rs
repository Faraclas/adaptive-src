use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use vm_memscaler::backend::{MemoryBackend, VirshBackend};
use vm_memscaler::config::{
    Config, DEFAULT_CONFIG_PATH, VIRTIO_MEM_COMPILED, is_valid_log_level, kib_to_gib,
};
use vm_memscaler::controller::{CycleContext, VmController, step_vm_with_state};
use vm_memscaler::host::read_host_memory;
use vm_memscaler::state::{RuntimeState, STATE_SCHEMA_VERSION, write_state_atomic};
use vm_memscaler::status::{collect_status, print_status};

#[derive(Debug, Parser)]
#[command(
    name = "vm-memscaler",
    version,
    about = "Dynamic host-side memory auto-scaler for libvirt/QEMU VMs"
)]
struct Cli {
    /// Path to configuration file
    #[arg(short, long, global = true, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    /// Override libvirt connection URI
    #[arg(long, global = true)]
    uri: Option<String>,

    /// Override log level (error, warn, info, debug, trace)
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the memory auto-scaling control loop
    Run {
        /// Compute and log planned adjustments without calling virsh setmem
        #[arg(long)]
        dry_run: bool,

        /// Run a single evaluation cycle and exit
        #[arg(long)]
        once: bool,
    },
    /// Show current VM memory telemetry and computed targets
    Status {
        /// Output status report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Validate configuration file and exit
    CheckConfig,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(level) = &cli.log_level
        && !is_valid_log_level(level)
    {
        bail!(
            "invalid --log-level '{}': expected one of error, warn, info, debug, trace",
            level
        );
    }

    let mut cfg = Config::load(&cli.config)?;
    if let Some(uri) = cli.uri {
        if uri.trim().is_empty() {
            bail!("--uri must not be empty");
        }
        cfg.daemon.libvirt_uri = uri;
    }

    let effective_level = cli.log_level.as_deref().unwrap_or(&cfg.daemon.log_level);

    init_logging(effective_level)?;

    let backend = VirshBackend::new(
        &cfg.daemon.virsh_bin,
        &cfg.daemon.libvirt_uri,
        Duration::from_secs(cfg.daemon.virsh_timeout_sec),
    );

    match cli.command {
        Commands::CheckConfig => {
            let vms = cfg.resolved_vms();
            let virtio_mem_state = if VIRTIO_MEM_COMPILED {
                "enabled"
            } else {
                "disabled"
            };
            println!(
                "Configuration {} is valid (uri={}, poll={}s, vms={}, virtio-mem={})",
                cli.config.display(),
                cfg.daemon.libvirt_uri,
                cfg.daemon.poll_interval_sec,
                vms.len(),
                virtio_mem_state
            );
            Ok(())
        }
        Commands::Status { json } => {
            let report = collect_status(&cfg, &backend);
            print_status(&report, json)
        }
        Commands::Run { dry_run, once } => run_daemon(&cfg, &backend, dry_run, once),
    }
}

fn init_logging(default_level: &str) -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(default_level))
        .context("failed to initialize log filter")?;

    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);

    if std::env::var_os("JOURNAL_STREAM").is_some() {
        builder.without_time().init();
    } else {
        builder.init();
    }
    Ok(())
}

fn run_daemon(cfg: &Config, backend: &dyn MemoryBackend, dry_run: bool, once: bool) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    if !once {
        let flag = Arc::clone(&running);
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("failed to install signal handler")?;
    }

    let policies = cfg.resolved_vms();
    if policies.is_empty() {
        warn!("no [vms.<name>] entries configured; daemon will idle without scaling any VM");
    }

    info!(
        uri = %cfg.daemon.libvirt_uri,
        poll_interval_sec = cfg.daemon.poll_interval_sec,
        dry_run,
        vm_count = policies.len(),
        "vm-memscaler starting"
    );

    let mut controllers: BTreeMap<String, VmController> = policies
        .iter()
        .map(|p| (p.name.clone(), VmController::new()))
        .collect();
    let mut was_under_pressure = false;
    let mut state_write_warned = false;
    let poll_interval = Duration::from_secs(cfg.daemon.poll_interval_sec);
    let release_poll_interval = Duration::from_secs(cfg.daemon.poll_interval_sec.min(2));

    loop {
        let cycle_start = Instant::now();
        let host = read_host_memory(&cfg.host_pressure);
        if host.under_pressure != was_under_pressure {
            if host.under_pressure {
                warn!(
                    reason = host.reason.as_deref().unwrap_or("pressure"),
                    "host memory pressure detected; accelerating idle VM shrink"
                );
            } else {
                info!("host memory pressure cleared");
            }
            was_under_pressure = host.under_pressure;
        }

        let mut vm_states = Vec::with_capacity(policies.len());
        for policy in &policies {
            if !running.load(Ordering::SeqCst) {
                break;
            }
            let ctrl = controllers
                .get_mut(&policy.name)
                .expect("controller registered for every policy");

            let vm_ctx = CycleContext {
                now: Instant::now(),
                now_unix: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                host: &host,
                host_cfg: &cfg.host_pressure,
            };
            let (_, vm_state) = step_vm_with_state(ctrl, backend, policy, vm_ctx, dry_run);
            vm_states.push(vm_state);
        }

        let any_releasing = vm_states.iter().any(|v| {
            v.balloon_release.as_ref().is_some_and(|r| r.active) || v.state == "in shutdown"
        });
        let active_poll_interval = if any_releasing {
            release_poll_interval
        } else {
            poll_interval
        };

        if let Some(state_path) = cfg.daemon.state_file_path() {
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let runtime_state = RuntimeState {
                schema_version: STATE_SCHEMA_VERSION,
                updated_at_unix: now_unix,
                poll_interval_sec: active_poll_interval.as_secs().max(1),
                libvirt_uri: cfg.daemon.libvirt_uri.clone(),
                host_total_gib: host.total_kib.map(kib_to_gib),
                host_available_gib: host.available_kib.map(kib_to_gib),
                host_psi_some_avg10: host.psi_some_avg10,
                host_under_pressure: host.under_pressure,
                host_pressure_reason: host.reason.clone(),
                vms: vm_states,
            };
            match write_state_atomic(state_path, &runtime_state) {
                Ok(()) => state_write_warned = false,
                Err(err) => {
                    if !state_write_warned {
                        warn!(path = %state_path.display(), error = %err, "failed to write runtime state file");
                        state_write_warned = true;
                    }
                }
            }
        }

        if once || !running.load(Ordering::SeqCst) {
            break;
        }

        let elapsed = cycle_start.elapsed();
        let mut remaining = active_poll_interval.saturating_sub(elapsed);
        while !remaining.is_zero() && running.load(Ordering::SeqCst) {
            let slice = remaining.min(Duration::from_millis(200));
            thread::sleep(slice);
            remaining = remaining.saturating_sub(slice);
        }

        if !running.load(Ordering::SeqCst) {
            break;
        }
    }

    if !once && let Some(state_path) = cfg.daemon.state_file_path() {
        let _ = std::fs::remove_file(state_path);
    }

    info!("vm-memscaler stopped");
    Ok(())
}
