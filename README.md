[![hp250-rs: system tools compiled for one exact processor](.github/cover.webp)](https://blackjackiq.github.io)

# hp250-rs

A handful of small programs that look after an HP 250 G6: they set the hardware up early in the boot, record crashes, check the health of the system, and install updates in the background. They are compiled for its Pentium N4200 and trained on that machine.

[![CI](https://github.com/BlackJackIQ/hp250-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/BlackJackIQ/hp250-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/BlackJackIQ/hp250-rs)](https://github.com/BlackJackIQ/hp250-rs/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Technical overview

Native Rust multicall system runtime, early-boot loader, coredump handler, and parallel diagnostics workspace for **HP 250 G6 (`2XZ15ES` / board `832E`, Insyde BIOS `F.72`, Intel Pentium N4200 Apollo Lake, Arch Linux + GNOME Shell 51)**.

Built strictly for **`-C target-cpu=goldmont`** (x86-64-v2, **no AVX/AVX2**; LLVM BOLT intentionally omitted on Goldmont) using **2-pass nightly Rust PGO** (`-Z no-profiler-runtime` + live N4200 `.profraw` collection → `llvm-profdata merge` → optimized Pass 2, Fat LTO, `codegen-units=1`, `panic=abort`, `32` workspace unit tests, `0` Clippy warnings). Direct port of `ux581-rs`. See [CHANGELOG.md](CHANGELOG.md).

## Workspace Crates

- **`hp250-core`** — Hardened OS helpers (`util.rs`) and dynamic CPU package thermal zone discovery (`x86_pkg_temp` / `TCPU`, skipping `INT3400 Thermal`), RAPL 15W, and cpufreq readers (`hw.rs`).
- **`hp250-rt`** (`1697K` stripped PGO2) — Multicall runtime (`hp250-coredump`, `hp250-early`, `hp250-hw-tune`, `hp250-igpu-stat`, `hp250-sys-ctl`).
- **`hp250-ops`** (`542K` stripped PGO2) — Maintenance & parallel diagnostics (`hp250-auto-update`, `hp250-health` with SpiderMonkey `gjs` extension gate, `hp250-why`).
- **`hp250-rs`** (`55K` stripped PGO2) — Zero-dependency `exec` router.

## Testing & Building

```bash
unset RUSTFLAGS
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --release --workspace
```

Goldmont ISA audit verified on live N4200 (`0` `SIGILL`, `0` coredumps): outside explicit runtime-CPUID-dispatched `avx2` crate paths (`memchr`/`aho_corasick`), the only flagged mnemonic is `tzcnt` (`f3 0f bc`), which hardware-executes as `bsf` on Intel Goldmont.

## Hardware Warning

RAPL `15W` limits, thermal zone selection, and `hp250-early` sysctl/rfkill/backlight behavior are tuned for **HP 250 G6 (`2XZ15ES` / `832E`, N4200)**. Review constants before running on other hardware.

## Related Repositories

- [`BlackJackIQ/hp250-linux-stack`](https://github.com/BlackJackIQ/hp250-linux-stack) — Installer, `linux-hp250g6-2xz15es` kernel builder, 2-pass PGO `systemd 262.3-3.10`, and live `etc-configs/`.
- [`BlackJackIQ/hp250-efi`](https://github.com/BlackJackIQ/hp250-efi) — Minimal `10.5 KiB` zero-dependency `no_std` Rust UEFI bootloader.
- [`BlackJackIQ/hp250-gnome-shell-51`](https://github.com/BlackJackIQ/hp250-gnome-shell-51) — Four single-screen GNOME Shell 51 ESM extensions.

## License

MIT — see [LICENSE](LICENSE).
