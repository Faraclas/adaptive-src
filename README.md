# adaptive-src

First-party host utilities and system daemons packaged in
[Faraclas/adaptive-overlay](https://github.com/Faraclas/adaptive-overlay).

## Repository Layout

Each project lives in its own top-level directory with an independent release tag stream
(`<tool>-vX.Y.Z`). Pushing a release tag triggers CI to publish a GitHub Release whose tag
tarball is consumed directly by the corresponding Gentoo ebuild.

## Projects

- [`vm-memscaler`](vm-memscaler/README.md) — Dynamic host-side memory auto-scaler for
  libvirt/QEMU virtual machines (`app-emulation/vm-memscaler`, tag `vm-memscaler-vX.Y.Z`).
