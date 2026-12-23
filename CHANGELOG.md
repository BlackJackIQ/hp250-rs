# Changelog

## Unreleased — 2026-12-23
- `auto-update`: a failed `checkupdates` / `paru -Qua` is reported as an error instead of "no updates"; an AUR outage no longer holds back repo updates.
- `auto-update`: every `pacman` transaction runs in its own system unit, so logout or shutdown waits for it instead of killing it.
- `coredump`: interrupted captures clean up after themselves, leftovers of killed handlers are swept, `list` shows the space really used.

## v1.2.0 — 2026-12-22
- Renamed workspace, crates, binaries, symlinks, and config/state paths from `hp250g6-*` to `hp250-*` (kernel family `linux-hp250g6` preserved in reboot checks).
- Built and live-verified with **2-pass nightly Rust PGO** on real Intel Pentium N4200 (`-Z no-profiler-runtime` + `13` `.profraw` → `1.7M` `.profdata` → Pass 2 with `0` missing-function warnings; BOLT intentionally skipped on Goldmont).
- Stripped binary sizes: `hp250-rt` (`1697K`), `hp250-ops` (`542K`), `hp250-rs` (`55K`).
- Live Goldmont audit passed (`0` `SIGILL`, `SYSTEM HEALTH: PASS`, `32` unit tests).

## v1.1.0 — 2026-12-22
- Initial 1:1 Goldmont port of `ux581-rs`: `core`, `rt`, `ops`, and `rs` router.
