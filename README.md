# hp250g6-rs

[![CI](https://github.com/BlackJackIQ/hp250g6-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/BlackJackIQ/hp250g6-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Native Rust multicall system runtime, early-boot loader, coredump handler, and diagnostics workspace for **HP 250 G6** (`2XZ15ES` / `832E`, Intel Pentium N4200 Apollo Lake, Arch Linux + GNOME 51), built strictly for `-C target-cpu=goldmont` (x86-64-v2, no AVX/AVX2). Direct 1:1 port of [`ux581-rs`](https://github.com/BlackJackIQ/ux581-rs) (`32` unit tests, `0` clippy `-D warnings`). See [CHANGELOG.md](CHANGELOG.md).

## Workspace Crates
- **`hp250g6-core`** — Hardened OS helpers (`util.rs`) + dynamic CPU package thermal zone discovery (`x86_pkg_temp` / `TCPU`, skipping `INT3400 Thermal`), RAPL 15W, and cpufreq readers (`hw.rs`).
- **`hp250g6-rt`** — Multicall runtime (`hp250g6-coredump`, `hp250g6-early`, `hp250g6-hw-tune`, `hp250g6-igpu-stat`, `hp250g6-sys-ctl`).
- **`hp250g6-ops`** — Maintenance & parallel diagnostics (`hp250g6-auto-update`, `hp250g6-health`, `hp250g6-why` / `witr`).
- **`hp250g6-rs`** — Zero-dep `exec` router.

## Testing & Building
~~~bash
unset RUSTFLAGS
CARGO_TARGET_DIR=/tmp/hp250g6-rs-target cargo clippy --locked --workspace --all-targets -- -D warnings
CARGO_TARGET_DIR=/tmp/hp250g6-rs-target cargo test --locked --workspace
CARGO_TARGET_DIR=/tmp/hp250g6-rs-target cargo build --release --workspace
~~~

## License
MIT — see [LICENSE](LICENSE).
