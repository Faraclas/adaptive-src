# vm-memscaler

Dynamic host-side memory auto-scaler for libvirt/QEMU virtual machines.

See [Theory of Operation](docs/theory_of_operation.md) for architecture diagrams, backend
trade-offs, and control-loop details.

## Overview

`vm-memscaler` polls guest memory statistics via `virsh dommemstat` and adjusts guest memory
allocations with an asymmetric control loop designed for Windows and Linux guests whose
balloon drivers do not return idle memory automatically:

- **Fast grow:** Immediately expands guest memory (`+3` to `+8` GiB or up to
  `used + target_headroom_gib`) when guest `usable` memory falls below `low_headroom_gib` or
  when `swap_out` / `major_fault` spikes occur while `usable <= target_headroom_gib +
  hysteresis_gib`.
- **Slow shrink:** Gradually reclaims memory (`shrink_step_gib` per cooldown window) only
  after `usable` stays above `target_headroom_gib + hysteresis_gib` for `shrink_idle_sec`.
- **Safety guards:** Skips non-running VMs, holds steady when `last_update` is stale or
  required balloon metrics are missing, ignores counter decreases across guest reboots, and
  clamps targets strictly to `[min_gib, min(max_gib, domain_max_memory)]`.
- **Host pressure awareness:** Reads `/proc/meminfo` (`MemAvailable`) and
  `/proc/pressure/memory` (`some avg10`) to shrink idle VMs more eagerly when host memory is
  constrained, while still respecting `min_gib` and `low_headroom_gib`.

## CLI Usage

```sh
vm-memscaler --config /etc/vm-memscaler.toml check-config
vm-memscaler --config /etc/vm-memscaler.toml status
vm-memscaler --config /etc/vm-memscaler.toml status --json
vm-memscaler --config /etc/vm-memscaler.toml run --dry-run
vm-memscaler --config /etc/vm-memscaler.toml run
```

Global flags:

- `-c, --config <PATH>`: Configuration file path (default `/etc/vm-memscaler.toml`).
- `--uri <URI>`: Override `daemon.libvirt_uri`.
- `--log-level <LEVEL>`: Override `daemon.log_level` (`error`, `warn`, `info`, `debug`,
  `trace`). `RUST_LOG` also takes precedence if set.

## Configuration

See [`packaging/vm-memscaler.toml`](packaging/vm-memscaler.toml) for the default template and
[`examples/workstations.toml`](examples/workstations.toml) for a multi-VM setup.

### `[daemon]`

| Key | Default | Description |
| --- | --- | --- |
| `libvirt_uri` | `"qemu:///system"` | Libvirt connection URI |
| `poll_interval_sec` | `5` | Control loop interval in seconds |
| `log_level` | `"info"` | Default tracing log level |
| `virsh_bin` | `"virsh"` | Path or binary name for `virsh` |
| `virsh_timeout_sec` | `10` | Per-invocation timeout for `virsh` |
| `state_file` | `"/run/vm-memscaler/state.json"` | Atomic runtime JSON snapshot path (`""` disables) |

### `[host_pressure]`

| Key | Default | Description |
| --- | --- | --- |
| `enabled` | `true` | Enable host memory pressure scaling |
| `min_available_gib` | `16.0` | Trigger pressure when `MemAvailable` drops below this |
| `psi_some_avg10_threshold` | `5.0` | Trigger pressure when PSI `some avg10` meets/exceeds this |
| `idle_scale` | `0.35` | Multiplier for `shrink_idle_sec` and `shrink_cooldown_sec` |
| `target_headroom_scale` | `0.75` | Multiplier for `target_headroom_gib` under pressure |

### `[defaults]` and `[vms.<name>]`

Every key under `[defaults]` can be overridden per domain under `[vms.<name>]`:

- `enabled` (`true`): Manage this VM.
- `mode` (`"virtio-balloon"`): `"virtio-balloon"` (`virsh setmem`) or `"virtio-mem"` (`virsh update-memory-device`).
- `min_gib` (`12.0`), `max_gib` (`32.0`): Strict allocation floor and ceiling in GiB.
- `low_headroom_gib` (`3.0`): Fast-grow threshold for guest `usable` RAM.
- `target_headroom_gib` (`5.0`): Target free `usable` RAM inside the guest.
- `hysteresis_gib` (`1.5`): Extra headroom required before the shrink idle timer starts.
- `grow_step_min_gib` (`3.0`), `grow_step_max_gib` (`8.0`): Fast-grow step bounds.
- `shrink_step_gib` (`1.5`): Slow-shrink step size.
- `shrink_idle_sec` (`90`), `shrink_cooldown_sec` (`20`), `grow_cooldown_sec` (`10`): Timers.
- `stats_max_age_sec` (`20`): Maximum acceptable age of `dommemstat` `last_update`.
- `swap_out_spike_kib` (`32768`), `major_fault_spike` (`500`): Per-poll delta spike thresholds
  (active when `usable <= target_headroom_gib + hysteresis_gib`; `0` disables the trigger).
- `min_change_mib` (`256`), `alignment_mib` (`128`): Minimum delta and size alignment.

- **Prerequisites:** Guest domain XML must enable balloon stats polling
  (`<memballoon model='virtio'><stats period='5'/></memballoon>`) in both `virtio-balloon`
  and `virtio-mem` modes so `virsh dommemstat` reports `usable` and `last_update`
  (`period < stats_max_age_sec`).

## Building & Features

`virtio-balloon` is enabled unconditionally. Optional features:

- `virtio-mem` (Gentoo `USE="virtio-mem"`): enables the `virtio-mem` hotplug backend.
- `tray` (Gentoo `USE="tray"`): builds the `vm-memscaler-tray` StatusNotifierItem system
  tray client (pure Rust via `ksni` / `zbus`, no GTK/C dependencies).

```sh
cargo build --release                      # default: virtio-balloon daemon only
cargo build --release --features virtio-mem
cargo build --release --features tray
cargo build --release --all-features
```

## System Tray Indicator (`vm-memscaler-tray`)

When built with `--features tray`, `vm-memscaler-tray` watches `/run/vm-memscaler/state.json`
and displays a StatusNotifierItem (compatible with GNOME `appindicatorsupport` / KDE) icon:

- **No border (muted):** no VMs running (or daemon offline).
- **Green border:** one or more VMs running.
- **Pulsing orange border:** a Windows guest is actively releasing inflated `virtio-balloon`
  pages during shutdown/reboot (detected as guest stats vanish while host `rss` climbs toward
  domain `max_memory`), with live progress `%`, host RSS growth, and ETA in the popup menu.

```sh
systemctl --user enable --now vm-memscaler-tray.service
```

## `virtio-mem` Escape Hatch

If a VM later uses VFIO PCIe passthrough where `virtio-balloon` cannot shrink pinned DMA
memory without guest cooperation or device hotplug limits, build with `--features virtio-mem`
(Gentoo `USE="virtio-mem"`) and configure `mode = "virtio-mem"` together with
`virtio_mem_base_gib` (cold-boot base memory), optional `virtio_mem_alias`, and optional
`virtio_mem_node`. `vm-memscaler` will translate `target_gib` into
`requested_size = target - base` and invoke `virsh update-memory-device --live`.

## Systemd Service

```sh
sudo systemctl enable --now vm-memscaler.service
journalctl -u vm-memscaler.service -f
```
