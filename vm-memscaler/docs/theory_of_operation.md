# Theory of Operation

This document explains why `vm-memscaler` exists, how it manages multiple VMs safely on a
shared Linux KVM/QEMU host, and how its control loop and backends operate.

## 1. Why a Host Daemon Is Needed for Windows Guests

Linux KVM hosts commonly configure `<memballoon model='virtio' autodeflate='on'
freePageReporting='on'>` alongside `memfd` shared memory backing (`<memoryBacking><source
type='memfd'/><access mode='shared'/></memoryBacking>`). On modern Linux guests,
`VIRTIO_BALLOON_F_REPORTING` continuously hints unused guest pages back to QEMU so host RAM
reclaims itself automatically.

Windows guests behave differently for two reasons:

1. **No `freePageReporting` implementation:** Windows' `balloon.sys` (including `virtio-win`
   0.1.302) does not implement `VIRTIO_BALLOON_F_REPORTING`, so freed guest RAM is never
   returned to QEMU automatically.
2. **Zero Page Thread re-faulting:** Pulsing `virsh setmem` down and immediately back up to
   32 GiB does not keep host RSS low either. As `balloon.sys` frees balloon pages, Windows'
   Zero Page Thread zeroes those pages on return, faulting them straight back into host
   `memfd` backing memory.

Because guest RSS remains pinned at the allocation size until the balloon is actively held
inflated, a host-side controller must track actual guest headroom and keep the balloon
adjusted to match workload demand.

## 2. Multi-VM Host Architecture

`vm-memscaler` runs as a lightweight `systemd` daemon on the KVM host and evaluates each
configured libvirt domain independently every `poll_interval_sec` (default `5s`).

![Multi-VM Host Architecture](assets/multi-vm-host-overview.png)

Each tick gathers two categories of telemetry:

- **Host memory state (read-only):** Reads `/proc/meminfo` (`MemTotal`, `MemAvailable`) and
  `/proc/pressure/memory` (`some avg10`, `full avg10`).
- **Per-VM libvirt state (`LC_ALL=C`):** Runs `virsh dominfo <vm>` (domain state and
  `Max memory`) followed by `virsh dommemstat <vm>` (`actual`, `usable`, `available`,
  `swap_out`, `major_fault`, `rss`, `last_update`).

Because each VM is evaluated against its own policy and timers, an active build/IDE VM
(`win11-a`) can sit at `24 GiB` while an idle VM (`win11-b`) rests at its `12 GiB` floor,
returning unused `memfd` pages to the host page cache and other workloads.

## 3. Boot Memory Sizing (`<memory>` vs `<currentMemory>`)

In `virtio-balloon` mode, a VM does **not** need to boot with its full 32 GiB ceiling
allocated. Libvirt separates two domain XML fields:

- `<memory unit='GiB'>32</memory>`: Maximum memory ceiling exposed to guest firmware
  (`balloon` cannot grow past this limit).
- `<currentMemory unit='GiB'>16</currentMemory>`: Initial memory target applied at boot.

For example, setting `<memory>` to `32 GiB` and `<currentMemory>` to `16 GiB` (via
`virsh setmem <vm> 16G --config`) boots the VM at 16 GiB once `balloon.sys` initializes, while
still allowing `vm-memscaler` to scale live between `12 GiB` and `32 GiB`.

## 4. Memory Backends: `virtio-balloon` vs `virtio-mem`

`vm-memscaler` supports two libvirt resizing backends:

![virtio-balloon vs virtio-mem Comparison](assets/balloon-vs-virtio-mem.png)

| Aspect | `virtio-balloon` (default) | `virtio-mem` (`USE="virtio-mem"`) |
| --- | --- | --- |
| Libvirt command | `virsh setmem <vm> <size> --live` | `virsh update-memory-device ...` |
| Guest driver | `balloon.sys` (4 KiB pages) | `viomem.sys` (Windows) / `virtio_mem` (Linux) |
| Shrink reliability on Windows 11 | High (4 KiB page granularity) | Fragmentation-sensitive (whole-block unplug) |
| Windows shutdown speed | ~9s per GiB inflated (`balloon.sys` release) | Fast (~5–10s, coarse block unplug) |
| VFIO PCIe passthrough | Incompatible (IOMMU pins all RAM) | Compatible (only plugged blocks mapped) |
| Domain XML setup | `<memballoon>` + `<stats period='5'/>` | `<maxMemory>`, NUMA, `virtio-mem` + `<stats>` |

Note that libvirt disables guest memory statistics polling by default (`period=0`). Both
`virtio-balloon` and `virtio-mem` modes require `<memballoon model='virtio'><stats
period='5'/></memballoon>` (with `period < stats_max_age_sec`) in the domain XML so QEMU
populates `usable` and `last_update`—do not set `<memballoon model='none'/>` when using
`virtio-mem`.

`virtio-balloon` is the default and recommended mode whenever VMs do not require VFIO PCIe
passthrough. Support for `virtio-mem` is gated behind the optional Cargo feature `virtio-mem`
(Gentoo `USE="virtio-mem"`), keeping it opt-in for hosts that need the VFIO escape hatch.

In `virtio-mem` mode, `vm-memscaler` converts the desired total `target_kib` into the
device's requested hotplug delta:

```text
requested_kib = align_down(target_kib - virtio_mem_base_kib, alignment_kib)
```

## 5. Asymmetric Hysteresis Control Loop

A symmetric controller oscillates against Windows' Standby List and page zeroing. To prevent
thrashing, `vm-memscaler` uses an asymmetric band around guest `usable` free RAM
(`used = actual - usable`):

![Asymmetric Hysteresis Control Loop](assets/asymmetric-control-loop.png)

### Fast-Grow Path

Triggered immediately on any single tick when **any** of these hold:

1. **Low headroom:** `usable < low_headroom_gib` (default `< 3.0 GiB`).
2. **Swap spike:** `swap_out_delta >= swap_out_spike_kib` (default `>= 32 MiB` in one tick)
   when `usable <= target_headroom_gib + hysteresis_gib` (`<= 6.5 GiB` default; `0` disables).
3. **Major-fault spike:** `major_fault_delta >= major_fault_spike` (default `>= 500` in one tick)
   when `usable <= target_headroom_gib + hysteresis_gib` (`<= 6.5 GiB` default, ignoring routine
   Windows disk-backed hard page faults when abundant free RAM is present; `0` disables).

Fast grow immediately clears any active shrink idle timer and computes:

```text
needed_delta = (used + target_headroom) - actual
step_delta   = clamp(needed_delta, grow_step_min, grow_step_max)
target       = align_up(min(actual + step_delta, effective_max), alignment)
```

Low-headroom grows bypass `grow_cooldown_sec` so a sudden workload spike can step up across
consecutive ticks until headroom recovers. Spike-only grows honor `grow_cooldown_sec` (`10s`).

### Hold Deadband

When `low_headroom_gib <= usable <= target_headroom_gib + hysteresis_gib` (default `3.0` to
`6.5 GiB`), the controller holds steady, resets the idle timer, and emits no `setmem` calls.

### Slow-Shrink Path

When `usable > target_headroom_gib + hysteresis_gib` (default `> 6.5 GiB`) **and**
`actual > effective_min`:

1. Starts (or continues) the per-VM `idle_since` timer.
2. Once `idle_elapsed >= shrink_idle_sec` (default `90s`) and `shrink_cooldown_sec` (`20s`)
   has passed since the last shrink, steps down gradually by `shrink_step_gib` (`1.5 GiB`):

```text
ideal  = max(align_up(used + eff_target_headroom, alignment), effective_min)
target = align_down(max(actual - shrink_step, ideal), alignment)
```

### Host Memory Pressure Scaling

When `[host_pressure]` is enabled and either `MemAvailable < min_available_gib` (`16 GiB`) or
PSI `some avg10 >= psi_some_avg10_threshold` (`5.0`):

- `eff_idle_sec = min(shrink_idle_sec, max(5, round(shrink_idle_sec * idle_scale)))` (`90s -> 32s`)
- `eff_cooldown_sec = min(shrink_cooldown_sec, max(5, round(shrink_cooldown_sec * idle_scale)))` (`20s -> 7s`)
- `eff_target_headroom = max(target_headroom_gib * target_headroom_scale, low_headroom_gib)`
  (`5.0 * 0.75 = 3.75 GiB`, never below `low_headroom_gib`)

Idle VMs still never shrink below `min_gib` or starve active guest workloads.

## 6. Safety Gates, Lifecycle Handling, and Crash Recovery

![Safety Gates and Recovery Pipeline](assets/safety-state-machine.svg)

- **Shutdown & paused VMs:** If `virsh dominfo` reports any state other than `running` (such
  as `in shutdown`, `shut off`, or `paused`), or if the domain is missing, `vm-memscaler`
  resets that VM's idle timer and counter baselines and skips it.
- **Boot & stale-telemetry guard:** If `actual` or `available` is zero, if `actual`,
  `usable`, `available`, or `last_update` is missing, or if `now - last_update >
  stats_max_age_sec` (`20s`), the controller resets transient state and holds steady (a
  zero `usable` reading intentionally triggers fast-grow). Transitioning out of
  `not_running`, `incomplete_stats`, `stale_stats`, or error states into healthy
  telemetry emits a one-time `INFO` `"VM telemetry ready"` log line.
- **Fresh-sample guard:** After any resize, the controller holds (`awaiting_fresh_stats`)
  until QEMU's `last_update` timestamp advances so it never resizes twice against stale
  pre-resize `usable` telemetry.
- **Guest reboot counter guard:** `swap_out` and `major_fault` deltas are computed only when
  `curr >= prev`. If counters drop after a guest reboot, the baseline resets cleanly without
  false-triggering a grow.
- **Bounds clamping:** Every target is clamped to `[min_gib, min(max_gib, domain_max_memory)]`.
- **Subprocess timeout:** Every `virsh` call runs under a `virsh_timeout_sec` (`10s`) watchdog
  that kills and reaps hung child processes.
- **Crash recovery:** `vm-memscaler.service` configures `Restart=on-failure` (`RestartSec=5s`)
  and `TimeoutStopSec=15s`. Because the daemon is stateless on disk, a restart immediately
  evaluates live `dommemstat` telemetry: low-headroom VMs grow on the very first tick, while
  idle VMs require a fresh `shrink_idle_sec` window before shrinking.
