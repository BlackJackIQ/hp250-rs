# Changelog

## v1.1.0 (2026-12-22)
- Full 1:1 port from `ux581-rs` targeting `-C target-cpu=goldmont` (`32` unit tests, `0` clippy `-D warnings`):
  - `hp250g6-core`: `util.rs` (861L from `ux581-core`) + `hw.rs` (dynamic `x86_pkg_temp`/`TCPU` thermal discovery, RAPL 15W).
  - `hp250g6-rt`: `coredump.rs` (615L, `zlib-rs`), `early.rs` (820L, `sysctl.d(5)` masking/globs, `/dev/rfkill`, `RestoreOutcome::Deferred` + 5% floor), `hw_tune.rs` (RAPL 6–15W verify + 4-core N4200 IRQ affinity), `igpu_stat.rs` (193L), `sys_ctl.rs` (JSON status, rollback on `quad9.conf`, targeted `hp250-mm.conf` update).
  - `hp250g6-ops`: `health.rs` (parallel `thread::scope` audit + SpiderMonkey `gjs` extension gate), `auto_update.rs` (network wait, `flock`, version/pacnew diff, `/tmp`-backed `paru`), `why.rs` (510L / `witr`).
  - `hp250g6-rs`: zero-dep exec router.
