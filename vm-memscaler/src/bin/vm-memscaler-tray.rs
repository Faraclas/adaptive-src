use std::f32::consts::PI;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;
use ksni::blocking::TrayMethods;
use ksni::menu::{StandardItem, SubMenu};
use ksni::{Category, Icon, MenuItem, Status, ToolTip, Tray};

use vm_memscaler::config::DEFAULT_STATE_FILE_PATH;
use vm_memscaler::controller::format_eta;
use vm_memscaler::state::{RuntimeState, VmRuntimeState, read_state};

const PULSE_FRAMES: usize = 16;
const PULSE_TICK_MS: u64 = 110;

#[derive(Debug, Parser)]
#[command(
    name = "vm-memscaler-tray",
    version,
    about = "System tray status indicator for vm-memscaler"
)]
struct Cli {
    /// Path to the daemon's runtime state JSON file
    #[arg(long, default_value = DEFAULT_STATE_FILE_PATH)]
    state_file: PathBuf,

    /// State file poll interval in milliseconds
    #[arg(long, default_value_t = 1000)]
    poll_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisualState {
    Idle,
    Active,
    Releasing,
}

struct IconBank {
    idle: Vec<Icon>,
    active: Vec<Icon>,
    releasing: Vec<Vec<Icon>>,
}

impl IconBank {
    fn generate() -> Self {
        let idle = render_icon_set(VisualState::Idle, 0.0);
        let active = render_icon_set(VisualState::Active, 1.0);
        let releasing = (0..PULSE_FRAMES)
            .map(|frame| {
                let phase = (frame as f32 / PULSE_FRAMES as f32) * 2.0 * PI;
                let pulse = 0.5 - 0.5 * phase.cos();
                let opacity = 0.18 + 0.82 * pulse;
                render_icon_set(VisualState::Releasing, opacity)
            })
            .collect();
        Self {
            idle,
            active,
            releasing,
        }
    }

    fn pixmap(&self, state: VisualState, frame: usize) -> Vec<Icon> {
        match state {
            VisualState::Idle => self.idle.clone(),
            VisualState::Active => self.active.clone(),
            VisualState::Releasing => self.releasing[frame % PULSE_FRAMES].clone(),
        }
    }
}

struct MemscalerTray {
    icons: Arc<IconBank>,
    running: Arc<AtomicBool>,
    runtime: Option<RuntimeState>,
    stale: bool,
    pulse_frame: usize,
}

impl MemscalerTray {
    fn visual_state(&self) -> VisualState {
        if self.stale {
            return VisualState::Idle;
        }
        match &self.runtime {
            Some(rt) if rt.any_releasing() => VisualState::Releasing,
            Some(rt) if rt.any_running() => VisualState::Active,
            _ => VisualState::Idle,
        }
    }

    fn header_label(&self) -> String {
        if self.stale || self.runtime.is_none() {
            return "vm-memscaler — Daemon offline".to_string();
        }
        let rt = self.runtime.as_ref().unwrap();
        if rt.any_releasing() {
            let releasing_names: Vec<&str> = rt
                .vms
                .iter()
                .filter(|v| {
                    v.balloon_release.as_ref().is_some_and(|r| r.active) || v.state == "in shutdown"
                })
                .map(|v| v.name.as_str())
                .collect();
            return format!(
                "vm-memscaler — Releasing memory ({})",
                releasing_names.join(", ")
            );
        }
        let active_count = rt.vms.iter().filter(|v| v.state == "running").count();
        if active_count == 0 {
            "vm-memscaler — Idle (no running VMs)".to_string()
        } else if active_count == 1 {
            "vm-memscaler — 1 VM active".to_string()
        } else {
            format!("vm-memscaler — {active_count} VMs active")
        }
    }
}

impl Tray for MemscalerTray {
    fn id(&self) -> String {
        "vm-memscaler".to_string()
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        match self.visual_state() {
            VisualState::Releasing => Status::NeedsAttention,
            VisualState::Active => Status::Active,
            VisualState::Idle => Status::Active,
        }
    }

    fn title(&self) -> String {
        self.header_label()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icons.pixmap(self.visual_state(), self.pulse_frame)
    }

    fn tool_tip(&self) -> ToolTip {
        let description = match (&self.runtime, self.stale) {
            (Some(rt), false) if !rt.vms.is_empty() => rt
                .vms
                .iter()
                .map(format_vm_summary_line)
                .collect::<Vec<_>>()
                .join("\n"),
            (Some(_), false) => "No VMs configured".to_string(),
            _ => "Waiting for vm-memscaler daemon".to_string(),
        };
        ToolTip {
            title: self.header_label(),
            description,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();

        items.push(
            StandardItem {
                label: self.header_label(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);

        match (&self.runtime, self.stale) {
            (Some(rt), false) => {
                if rt.vms.is_empty() {
                    items.push(
                        StandardItem {
                            label: "(no VMs configured)".to_string(),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                } else {
                    for vm in &rt.vms {
                        items.push(build_vm_submenu(vm));
                    }
                }

                items.push(MenuItem::Separator);
                items.push(
                    StandardItem {
                        label: format_host_line(rt),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                );
            }
            _ => {
                items.push(
                    StandardItem {
                        label: "Start daemon: sudo systemctl enable --now vm-memscaler".to_string(),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }

        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    tray.running.store(false, Ordering::SeqCst);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

fn format_vm_summary_line(vm: &VmRuntimeState) -> String {
    if let Some(rel) = vm.balloon_release.as_ref().filter(|r| r.active) {
        let eta = rel
            .eta_sec
            .map(|s| format!(", ~{}", format_eta(s)))
            .unwrap_or_default();
        return format!(
            "🟠 {} — Releasing {:.0}% ({:.1} → {:.1} GiB{eta})",
            vm.name, rel.progress_pct, rel.rss_gib, rel.ceiling_gib
        );
    }
    if vm.state == "in shutdown" {
        return format!("🟠 {} — Shutting down...", vm.name);
    }
    if vm.state == "running" {
        let alloc = vm
            .actual_gib
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "?".to_string());
        let max = vm.domain_max_gib.unwrap_or(vm.max_gib);
        if let Some(used) = vm.used_gib {
            return format!(
                "🟢 {} — {alloc} / {max:.0} GiB (used {used:.1} GiB)",
                vm.name
            );
        }
        return format!("🟢 {} — {alloc} / {max:.0} GiB", vm.name);
    }
    format!("⚪ {} — {}", vm.name, vm.state)
}

fn build_vm_submenu(vm: &VmRuntimeState) -> MenuItem<MemscalerTray> {
    let mut sub: Vec<MenuItem<MemscalerTray>> = Vec::new();
    let add_info = |list: &mut Vec<MenuItem<MemscalerTray>>, text: String| {
        list.push(
            StandardItem {
                label: text,
                enabled: false,
                ..Default::default()
            }
            .into(),
        );
    };

    if let Some(rel) = vm.balloon_release.as_ref().filter(|r| r.active) {
        add_info(
            &mut sub,
            format!(
                "Status: Releasing balloon memory ({:.0}%)",
                rel.progress_pct
            ),
        );
        add_info(
            &mut sub,
            format!(
                "Host RSS: {:.2} / {:.2} GiB (reclaiming pages)",
                rel.rss_gib, rel.ceiling_gib
            ),
        );
        add_info(
            &mut sub,
            format!("Balloon Target (actual): {:.2} GiB", rel.actual_gib),
        );
        match (rel.rate_mib_per_sec, rel.eta_sec) {
            (Some(rate), Some(eta)) => add_info(
                &mut sub,
                format!("Rate: ~{rate:.0} MiB/s  |  ETA: ~{}", format_eta(eta)),
            ),
            (Some(rate), None) => add_info(&mut sub, format!("Rate: ~{rate:.0} MiB/s")),
            _ => add_info(&mut sub, "Estimating release speed...".to_string()),
        }
    } else if vm.state == "running" {
        add_info(&mut sub, format!("Status: running ({})", vm.mode));
        if let Some(actual) = vm.actual_gib {
            add_info(&mut sub, format!("Allocated (actual): {actual:.2} GiB"));
        }
        if let Some(used) = vm.used_gib {
            add_info(&mut sub, format!("Guest Used: {used:.2} GiB"));
        }
        if let Some(usable) = vm.usable_gib {
            add_info(&mut sub, format!("Usable Headroom: {usable:.2} GiB"));
        }
        if let Some(rss) = vm.rss_gib {
            add_info(&mut sub, format!("Host RSS: {rss:.2} GiB"));
        }
        add_info(
            &mut sub,
            format!("Policy Bounds: {:.1} – {:.1} GiB", vm.min_gib, vm.max_gib),
        );
        add_info(&mut sub, format!("Scaler: {} — {}", vm.action, vm.reason));
    } else {
        add_info(&mut sub, format!("Status: {}", vm.state));
        add_info(
            &mut sub,
            format!("Policy Bounds: {:.1} – {:.1} GiB", vm.min_gib, vm.max_gib),
        );
        add_info(&mut sub, format!("Mode: {}", vm.mode));
    }

    SubMenu {
        label: format_vm_summary_line(vm),
        submenu: sub,
        ..Default::default()
    }
    .into()
}

fn format_host_line(rt: &RuntimeState) -> String {
    let avail = rt
        .host_available_gib
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "?".to_string());
    let total = rt
        .host_total_gib
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "?".to_string());
    let psi = rt
        .host_psi_some_avg10
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "n/a".to_string());
    let pressure = if rt.host_under_pressure {
        " [PRESSURE]"
    } else {
        ""
    };
    format!("Host Avail: {avail} / {total} GiB  |  PSI: {psi}{pressure}")
}

// --- Pure-Rust 4x supersampled SDF renderer for Concept D (VM Cube) ---

fn render_icon_set(state: VisualState, border_opacity: f32) -> Vec<Icon> {
    vec![
        render_vm_cube_icon(24, state, border_opacity),
        render_vm_cube_icon(48, state, border_opacity),
    ]
}

fn render_vm_cube_icon(size: i32, state: VisualState, border_opacity: f32) -> Icon {
    let mut data = vec![0u8; (size * size * 4) as usize];

    let glyph_rgb: (f32, f32, f32) = match state {
        VisualState::Idle => (156.0, 163.0, 175.0),   // #9ca3af
        VisualState::Active => (229.0, 231.0, 235.0), // #e5e7eb
        VisualState::Releasing => (229.0, 231.0, 235.0), // #e5e7eb
    };
    let border_rgb: Option<(f32, f32, f32, f32)> = match state {
        VisualState::Idle => None,
        VisualState::Active => Some((34.0, 197.0, 94.0, 1.0)), // #22c55e
        VisualState::Releasing => Some((249.0, 115.0, 22.0, border_opacity.clamp(0.0, 1.0))), // #f97316
    };

    // Isometric cube vertices in 64x64 logical space
    let cube_pts: [(f32, f32); 6] = [
        (32.0, 14.0),
        (48.0, 23.0),
        (48.0, 41.0),
        (32.0, 50.0),
        (16.0, 41.0),
        (16.0, 23.0),
    ];
    let center = (32.0_f32, 32.0_f32);

    // Outer hexagonal ring vertices in 64x64 logical space
    let mut hex_pts = [(0.0_f32, 0.0_f32); 6];
    for (i, pt) in hex_pts.iter_mut().enumerate() {
        let ang = ((60.0 * i as f32) - 90.0).to_radians();
        *pt = (32.0 + 27.5 * ang.cos(), 32.0 + 27.5 * ang.sin());
    }

    let scale = 64.0 / size as f32;
    let ss = 4; // 4x4 supersampling
    let inv_samples = 1.0 / (ss * ss) as f32;

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..ss {
                for sx in 0..ss {
                    let x = (px as f32 + (sx as f32 + 0.5) / ss as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / ss as f32) * scale;
                    let p = (x, y);

                    // Cube outer polygon stroke (width 3.2 -> half-width 1.6)
                    let mut d_outer = f32::MAX;
                    for i in 0..6 {
                        d_outer = d_outer.min(dist_segment(p, cube_pts[i], cube_pts[(i + 1) % 6]));
                    }

                    // Cube inner Y edges (width 2.8 -> half-width 1.4)
                    let d_inner = dist_segment(p, cube_pts[5], center)
                        .min(dist_segment(p, cube_pts[1], center))
                        .min(dist_segment(p, center, cube_pts[3]));

                    // Center core dot (radius 3.6)
                    let d_core = hypot(p.0 - center.0, p.1 - center.1);

                    let glyph_hit = d_outer <= 1.6 || d_inner <= 1.4 || d_core <= 3.6;

                    // Outer hexagonal border (width 4.0 -> half-width 2.0)
                    let mut border_hit = false;
                    if border_rgb.is_some() {
                        let mut d_hex = f32::MAX;
                        for i in 0..6 {
                            d_hex = d_hex.min(dist_segment(p, hex_pts[i], hex_pts[(i + 1) % 6]));
                        }
                        border_hit = d_hex <= 2.0;
                    }

                    if glyph_hit {
                        acc_r += glyph_rgb.0;
                        acc_g += glyph_rgb.1;
                        acc_b += glyph_rgb.2;
                        acc_a += 1.0;
                    } else if border_hit && let Some((br, bg, bb, ba)) = border_rgb {
                        acc_r += br * ba;
                        acc_g += bg * ba;
                        acc_b += bb * ba;
                        acc_a += ba;
                    }
                }
            }

            let a = (acc_a * inv_samples).clamp(0.0, 1.0);
            let idx = ((py * size + px) * 4) as usize;
            if a > 0.001 {
                // Convert premultiplied accumulator back to straight ARGB32 (network byte order)
                let r = (acc_r * inv_samples / a).clamp(0.0, 255.0).round() as u8;
                let g = (acc_g * inv_samples / a).clamp(0.0, 255.0).round() as u8;
                let b = (acc_b * inv_samples / a).clamp(0.0, 255.0).round() as u8;
                let ab = (a * 255.0).clamp(0.0, 255.0).round() as u8;
                data[idx] = ab;
                data[idx + 1] = r;
                data[idx + 2] = g;
                data[idx + 3] = b;
            }
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}

fn hypot(dx: f32, dy: f32) -> f32 {
    (dx * dx + dy * dy).sqrt()
}

fn dist_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let abx = b.0 - a.0;
    let aby = b.1 - a.1;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= 1e-6 {
        return hypot(p.0 - a.0, p.1 - a.1);
    }
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * abx;
    let proj_y = a.1 + t * aby;
    hypot(p.0 - proj_x, p.1 - proj_y)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let poll_interval = Duration::from_millis(cli.poll_ms.max(200));

    let running = Arc::new(AtomicBool::new(true));
    {
        let flag = Arc::clone(&running);
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("failed to install signal handler")?;
    }

    let icons = Arc::new(IconBank::generate());
    let initial_runtime = read_state(&cli.state_file).ok();
    let initial_stale = initial_runtime
        .as_ref()
        .map(|rt| rt.is_stale(now_unix()))
        .unwrap_or(true);

    let tray = MemscalerTray {
        icons,
        running: Arc::clone(&running),
        runtime: initial_runtime,
        stale: initial_stale,
        pulse_frame: 0,
    };

    let handle = tray
        .spawn()
        .context("failed to register StatusNotifierItem on session D-Bus")?;

    let mut last_poll = Instant::now() - poll_interval;
    let mut last_pulse = Instant::now();
    let mut is_releasing = false;

    while running.load(Ordering::SeqCst) {
        let now = Instant::now();

        if now.duration_since(last_poll) >= poll_interval {
            last_poll = now;
            let loaded = read_state(&cli.state_file).ok();
            let stale = loaded
                .as_ref()
                .map(|rt| rt.is_stale(now_unix()))
                .unwrap_or(true);

            let mut releasing_now = false;
            handle.update(|t: &mut MemscalerTray| {
                t.runtime = loaded;
                t.stale = stale;
                releasing_now = t.visual_state() == VisualState::Releasing;
                if !releasing_now {
                    t.pulse_frame = 0;
                }
            });
            is_releasing = releasing_now;
        }

        if is_releasing && now.duration_since(last_pulse) >= Duration::from_millis(PULSE_TICK_MS) {
            last_pulse = now;
            handle.update(|t: &mut MemscalerTray| {
                if t.visual_state() == VisualState::Releasing {
                    t.pulse_frame = (t.pulse_frame + 1) % PULSE_FRAMES;
                }
            });
        }

        let sleep_dur = if is_releasing {
            Duration::from_millis(30)
        } else {
            Duration::from_millis(150)
        };
        thread::sleep(sleep_dur);
    }

    handle.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_vm_cube_icons_for_all_states() {
        let bank = IconBank::generate();
        assert_eq!(bank.idle.len(), 2);
        assert_eq!(bank.active.len(), 2);
        assert_eq!(bank.releasing.len(), PULSE_FRAMES);

        // Idle should have transparent outer corners and non-empty cube pixels
        let idle_48 = &bank.idle[1];
        assert_eq!(idle_48.width, 48);
        assert_eq!(idle_48.data.len(), 48 * 48 * 4);
        assert_eq!(idle_48.data[0], 0); // top-left corner transparent
        assert!(idle_48.data.as_chunks::<4>().0.iter().any(|px| px[0] > 200));

        // Active should have green border pixels
        let active_48 = &bank.active[1];
        assert!(
            active_48
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] > 200 && px[2] > 180 && px[1] < 60)
        );

        // Releasing frames should vary in alpha along the sine wave
        let peak_orange_alpha = |ic: &Icon| -> u8 {
            ic.data
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[1] > 220 && px[2] > 90 && px[3] < 40)
                .map(|px| px[0])
                .max()
                .unwrap_or(0)
        };
        let a_min = peak_orange_alpha(&bank.releasing[0][1]);
        let a_max = peak_orange_alpha(&bank.releasing[PULSE_FRAMES / 2][1]);
        assert!(
            a_max > a_min + 100,
            "expected sine pulse variation: min={a_min} max={a_max}"
        );
    }
}
