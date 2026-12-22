use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;
use hp250g6_core::util::write_atomic;

const STATE_BACKLIGHT_DIR: &str = "/var/lib/hp250g6-early/backlight";
const SYSTEMD_BACKLIGHT_DIR: &str = "/var/lib/systemd/backlight";
const RUN_BACKLIGHT_DIR: &str = "/run/hp250g6-early";

const SYSCTL_DIRS: &[&str] = &["/usr/lib/sysctl.d", "/run/sysctl.d", "/etc/sysctl.d"];

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RfkillEvent {
    idx: u32,
    type_: u8,
    op: u8,
    soft: u8,
    hard: u8,
}

const RFKILL_TYPE_WLAN: u8 = 1;
const RFKILL_TYPE_BLUETOOTH: u8 = 2;
const RFKILL_OP_CHANGE_ALL: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum SysctlDirective {
    Assign {
        key: String,
        value: String,
        ignore_missing: bool,
        source: String,
    },
    Exclude {
        relpath: String,
    },
}

/// Convert a sysctl.d(5) key into a relative path under `/proc/sys/`.
/// Handles both dots and slashes: if a key contains `/`, dots inside path components
/// (such as interface names like `net/ipv4/conf/enp0s3.10/rp_filter`) are preserved.
fn sysctl_key_to_relpath(key: &str) -> String {
    if key.contains('/') {
        key.trim_start_matches('/').to_string()
    } else {
        key.replace('.', "/")
    }
}

fn parse_sysctl_text(text: &str, source: &str) -> Vec<SysctlDirective> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            // sysctl.d(5) glob exclusion syntax: `-net.ipv4.conf.all.rp_filter` (no `=`)
            if let Some(ex) = line.strip_prefix('-') {
                let k = ex.trim();
                if !k.is_empty() {
                    out.push(SysctlDirective::Exclude {
                        relpath: sysctl_key_to_relpath(k),
                    });
                }
            }
            continue;
        };
        let mut key = lhs.trim();
        let ignore_missing = if let Some(stripped) = key.strip_prefix('-') {
            key = stripped.trim();
            true
        } else {
            false
        };
        if key.is_empty() {
            continue;
        }
        out.push(SysctlDirective::Assign {
            key: key.to_string(),
            value: rhs.trim().to_string(),
            ignore_missing,
            source: source.to_string(),
        });
    }
    out
}

/// Resolve drop-in `.conf` files across directories ordered lowest -> highest priority.
/// Higher-priority files override same-named lower-priority files; symlinks to `/dev/null` mask them.
fn collect_sysctl_files(dirs: &[&Path]) -> Vec<(String, PathBuf)> {
    let mut chosen: BTreeMap<String, Option<PathBuf>> = BTreeMap::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.ends_with(".conf") {
                continue;
            }
            names.push((name.to_string(), p));
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, p) in names {
            let is_null = fs::read_link(&p)
                .map(|t| t == Path::new("/dev/null"))
                .unwrap_or(false);
            if is_null {
                chosen.insert(name, None);
            } else {
                chosen.insert(name, Some(p));
            }
        }
    }
    chosen
        .into_iter()
        .filter_map(|(k, v)| v.map(|p| (k, p)))
        .collect()
}

fn apply_sysctl_in(dirs: &[&Path], proc_sys_root: &Path) -> (usize, usize, Vec<String>) {
    let files = collect_sysctl_files(dirs);
    let mut all_dirs: Vec<SysctlDirective> = Vec::new();
    let mut glob_excludes: HashSet<String> = HashSet::new();

    // First collect all directives & glob exclusions across files (per sysctl.d(5),
    // `-pattern` exclusions apply to wildcard entries in the same or earlier files).
    for (name, path) in files {
        let Ok(txt) = fs::read_to_string(&path) else {
            continue;
        };
        for d in parse_sysctl_text(&txt, &name) {
            if let SysctlDirective::Exclude { ref relpath } = d {
                glob_excludes.insert(relpath.clone());
            }
            all_dirs.push(d);
        }
    }

    let mut applied = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for d in all_dirs {
        let SysctlDirective::Assign {
            key,
            value,
            ignore_missing,
            source,
        } = d
        else {
            continue;
        };
        let rel = sysctl_key_to_relpath(&key);
        if rel.contains("..") {
            errors.push(format!("{source}:{key}: invalid path traversal"));
            continue;
        }
        let is_glob = rel.contains('*') || rel.contains('?') || rel.contains('[');
        if is_glob {
            let pat = proc_sys_root.join(&rel);
            let pat_s = pat.to_string_lossy().into_owned();
            let mut matched = 0usize;
            if let Ok(paths) = glob::glob(&pat_s) {
                for entry in paths.flatten() {
                    let rel_match = entry
                        .strip_prefix(proc_sys_root)
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if glob_excludes.contains(&rel_match) {
                        continue;
                    }
                    matched += 1;
                    match fs::write(&entry, format!("{value}\n")) {
                        Ok(()) => applied += 1,
                        Err(e) => {
                            if ignore_missing {
                                skipped += 1;
                            } else {
                                errors.push(format!("{source}:{key} ({}): write failed: {e}", entry.display()));
                            }
                        }
                    }
                }
            }
            if matched == 0 {
                skipped += 1;
            }
            continue;
        }
        let target = proc_sys_root.join(&rel);
        if !target.exists() {
            if ignore_missing {
                skipped += 1;
            } else {
                errors.push(format!("{source}:{key}: missing {}", target.display()));
            }
            continue;
        }
        match fs::write(&target, format!("{value}\n")) {
            Ok(()) => applied += 1,
            Err(e) => {
                if ignore_missing {
                    skipped += 1;
                } else {
                    errors.push(format!("{source}:{key}: write failed: {e}"));
                }
            }
        }
    }
    (applied, skipped, errors)
}

fn cmd_sysctl() -> i32 {
    let t0 = Instant::now();
    let dirs: Vec<&Path> = SYSCTL_DIRS.iter().map(Path::new).collect();
    let (applied, skipped, errors) = apply_sysctl_in(&dirs, Path::new("/proc/sys"));
    for e in &errors {
        eprintln!("hp250g6-early sysctl: {e}");
    }
    println!(
        "hp250g6-early sysctl: applied={applied} skipped_optional={skipped} errors={} ({:.2}ms)",
        errors.len(),
        t0.elapsed().as_secs_f64() * 1000.0
    );
    if errors.is_empty() { 0 } else { 1 }
}

fn encode_rfkill_event(type_: u8, soft_block: bool) -> [u8; 8] {
    let ev = RfkillEvent {
        idx: 0,
        type_,
        op: RFKILL_OP_CHANGE_ALL,
        soft: u8::from(soft_block),
        hard: 0,
    };
    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&ev.idx.to_ne_bytes());
    bytes[4] = ev.type_;
    bytes[5] = ev.op;
    bytes[6] = ev.soft;
    bytes[7] = ev.hard;
    bytes
}

fn apply_rfkill_policy() -> Result<&'static str, String> {
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/rfkill") {
        let bt = encode_rfkill_event(RFKILL_TYPE_BLUETOOTH, false);
        let wlan = encode_rfkill_event(RFKILL_TYPE_WLAN, false);
        f.write_all(&bt).map_err(|e| format!("write /dev/rfkill bt: {e}"))?;
        f.write_all(&wlan).map_err(|e| format!("write /dev/rfkill wlan: {e}"))?;
        return Ok("/dev/rfkill");
    }
    // Fallback to sysfs if /dev/rfkill is absent
    let rd = fs::read_dir("/sys/class/rfkill").map_err(|e| format!("read /sys/class/rfkill: {e}"))?;
    for ent in rd.flatten() {
        let p = ent.path();
        let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
        match kind.trim() {
            "bluetooth" => {
                let _ = fs::write(p.join("soft"), "0\n");
            }
            "wlan" => {
                let _ = fs::write(p.join("soft"), "0\n");
            }
            _ => {}
        }
    }
    Ok("sysfs")
}

fn cmd_rfkill() -> i32 {
    let t0 = Instant::now();
    match apply_rfkill_policy() {
        Ok(via) => {
            println!(
                "hp250g6-early rfkill: bt=unblocked wlan=unblocked via={via} ({:.2}ms)",
                t0.elapsed().as_secs_f64() * 1000.0
            );
            0
        }
        Err(e) => {
            eprintln!("hp250g6-early rfkill: {e}");
            1
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BacklightSpec {
    state_key: &'static str,
    kernel_name: &'static str,
    legacy_systemd_key: &'static str,
    sysfs_dir: &'static str,
    min_value: u32,
    min_percent: u32,       // e.g. 5% safety floor on primary OLED (matches systemd-backlight)
    skip_zero_restore: bool, // avoid waking ScreenPad (`brightness=0` with `bl_power=0` sets SCREENPAD_POWER=1)
    skip_zero_save: bool,    // do not overwrite saved OLED brightness with 0 during compositor shutdown blanking
}

const BACKLIGHTS: &[BacklightSpec] = &[
    BacklightSpec {
        state_key: "intel_backlight",
        kernel_name: "intel_backlight",
        legacy_systemd_key: "pci-0000:00:02.0:backlight:intel_backlight",
        sysfs_dir: "/sys/class/backlight/intel_backlight",
        min_value: 1,
        min_percent: 5,
        skip_zero_restore: false,
        skip_zero_save: true,
    },
];

fn clamp_backlight(val: u32, max_b: u32, min_value: u32, min_percent: u32) -> u32 {
    if max_b == 0 {
        return 0;
    }
    let pct_floor = if min_percent > 0 {
        (max_b.saturating_mul(min_percent) / 100).max(1)
    } else {
        0
    };
    let floor = min_value.max(pct_floor).min(max_b);
    val.clamp(floor, max_b)
}

fn parse_first_u32(text: &str) -> Option<u32> {
    text.split_whitespace().next()?.parse::<u32>().ok()
}

fn read_u32_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok().and_then(|s| parse_first_u32(&s))
}

fn is_panel_blanked(sys: &Path) -> bool {
    read_u32_file(&sys.join("bl_power")).is_some_and(|p| p != 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreOutcome {
    Restored,
    AlreadyCurrent,
    Deferred, // transient unavailability (sysfs/state missing or panel blanked) — do not keep boot stamp
}

fn restore_spec_at(
    spec: &BacklightSpec,
    sys: &Path,
    state_dir: &Path,
    legacy_dir: &Path,
) -> Result<RestoreOutcome, String> {
    if !sys.exists() || is_panel_blanked(sys) {
        return Ok(RestoreOutcome::Deferred);
    }
    let Some(max_b) = read_u32_file(&sys.join("max_brightness")) else {
        return Ok(RestoreOutcome::Deferred);
    };
    let saved = read_u32_file(&state_dir.join(spec.state_key))
        .or_else(|| read_u32_file(&legacy_dir.join(spec.legacy_systemd_key)));
    let Some(raw_val) = saved else {
        if !state_dir.exists() {
            eprintln!(
                "hp250g6-early backlight restore {}: state dir {} unavailable",
                spec.state_key,
                state_dir.display()
            );
            return Ok(RestoreOutcome::Deferred);
        }
        return Ok(RestoreOutcome::AlreadyCurrent);
    };
    if spec.skip_zero_restore && raw_val == 0 {
        return Ok(RestoreOutcome::AlreadyCurrent);
    }
    let target_val = clamp_backlight(raw_val, max_b, spec.min_value, spec.min_percent);
    if read_u32_file(&sys.join("brightness")) == Some(target_val) {
        return Ok(RestoreOutcome::AlreadyCurrent);
    }
    fs::write(sys.join("brightness"), format!("{target_val}\n"))
        .map_err(|e| format!("hp250g6-early backlight restore {}: {e}", spec.state_key))?;
    Ok(RestoreOutcome::Restored)
}

fn restore_one_once(
    spec: &BacklightSpec,
    sys: &Path,
    state_dir: &Path,
    legacy_dir: &Path,
    run_dir: &Path,
) -> Result<bool, String> {
    if let Err(e) = fs::create_dir_all(run_dir) {
        eprintln!(
            "hp250g6-early backlight restore-one {}: mkdir {} failed ({e}); continuing without stamp",
            spec.state_key,
            run_dir.display()
        );
        return restore_spec_at(spec, sys, state_dir, legacy_dir)
            .map(|o| o == RestoreOutcome::Restored);
    }
    let stamp = run_dir.join(format!("restored-{}", spec.state_key));
    let stamped = match OpenOptions::new().write(true).create_new(true).open(&stamp) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            eprintln!(
                "hp250g6-early backlight restore-one {}: stamp {} failed ({e}); continuing",
                spec.state_key,
                stamp.display()
            );
            false
        }
    };
    match restore_spec_at(spec, sys, state_dir, legacy_dir) {
        Ok(RestoreOutcome::Restored) => Ok(true),
        Ok(RestoreOutcome::AlreadyCurrent) => Ok(false),
        Ok(RestoreOutcome::Deferred) => {
            if stamped {
                let _ = fs::remove_file(&stamp);
            }
            Ok(false)
        }
        Err(e) => {
            if stamped {
                let _ = fs::remove_file(&stamp);
            }
            Err(e)
        }
    }
}

fn cmd_backlight_restore(state_dir: &Path, legacy_dir: &Path) -> i32 {
    let t0 = Instant::now();
    let mut restored = 0usize;
    let mut errors = 0usize;
    for spec in BACKLIGHTS {
        match restore_spec_at(spec, Path::new(spec.sysfs_dir), state_dir, legacy_dir) {
            Ok(RestoreOutcome::Restored) => restored += 1,
            Ok(RestoreOutcome::AlreadyCurrent | RestoreOutcome::Deferred) => {}
            Err(e) => {
                eprintln!("{e}");
                errors += 1;
            }
        }
    }
    println!(
        "hp250g6-early backlight restore: restored={restored} errors={errors} ({:.2}ms)",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    if errors == 0 { 0 } else { 1 }
}

fn cmd_backlight_restore_one(name: &str, state_dir: &Path, legacy_dir: &Path, run_dir: &Path) -> i32 {
    let Some(spec) = BACKLIGHTS
        .iter()
        .find(|s| s.kernel_name == name || s.state_key == name)
    else {
        return 0;
    };
    match restore_one_once(spec, Path::new(spec.sysfs_dir), state_dir, legacy_dir, run_dir) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn save_spec_at(spec: &BacklightSpec, sys: &Path, state_dir: &Path) -> Result<bool, String> {
    if is_panel_blanked(sys) {
        return Ok(false);
    }
    let Some(cur) = read_u32_file(&sys.join("brightness")) else {
        return Ok(false);
    };
    if spec.skip_zero_save && cur == 0 {
        return Ok(false);
    }
    let dst = state_dir.join(spec.state_key);
    write_atomic(&dst, format!("{cur}\n").as_bytes(), Some(0o644))
        .map_err(|e| format!("hp250g6-early backlight save {}: {e}", spec.state_key))?;
    Ok(true)
}

fn cmd_backlight_save(state_dir: &Path) -> i32 {
    let t0 = Instant::now();
    if let Err(e) = fs::create_dir_all(state_dir) {
        eprintln!("hp250g6-early backlight save mkdir: {e}");
        return 1;
    }
    let mut saved = 0usize;
    let mut errors = 0usize;
    for spec in BACKLIGHTS {
        match save_spec_at(spec, Path::new(spec.sysfs_dir), state_dir) {
            Ok(true) => saved += 1,
            Ok(false) => {}
            Err(e) => {
                eprintln!("{e}");
                errors += 1;
            }
        }
    }
    println!(
        "hp250g6-early backlight save: saved={saved} errors={errors} ({:.2}ms)",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    if errors == 0 { 0 } else { 1 }
}

fn cmd_status() -> i32 {
    println!("=== hp250g6-early status ===");
    for spec in BACKLIGHTS {
        let sys = Path::new(spec.sysfs_dir);
        let cur = fs::read_to_string(sys.join("brightness"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "n/a".into());
        let max = fs::read_to_string(sys.join("max_brightness"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "n/a".into());
        let saved = fs::read_to_string(Path::new(STATE_BACKLIGHT_DIR).join(spec.state_key))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "none".into());
        println!("backlight {}: cur={cur}/{max} saved={saved}", spec.state_key);
    }
    if let Ok(rd) = fs::read_dir("/sys/class/rfkill") {
        let mut devs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        devs.sort();
        for p in devs {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
            let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
            let soft = fs::read_to_string(p.join("soft")).unwrap_or_default();
            let hard = fs::read_to_string(p.join("hard")).unwrap_or_default();
            println!("rfkill {name}: type={} soft={} hard={}", kind.trim(), soft.trim(), hard.trim());
        }
    }
    0
}

pub fn run(args: &[String]) -> i32 {
    let state_dir = Path::new(STATE_BACKLIGHT_DIR);
    let legacy_dir = Path::new(SYSTEMD_BACKLIGHT_DIR);
    let run_dir = Path::new(RUN_BACKLIGHT_DIR);
    match args.first().map(|s| s.as_str()).unwrap_or("status") {
        "boot" => {
            let t0 = Instant::now();
            let r1 = cmd_sysctl();
            let r2 = cmd_rfkill();
            let r3 = cmd_backlight_restore(state_dir, legacy_dir);
            println!(
                "hp250g6-early boot complete in {:.2}ms (rc={},{},{})",
                t0.elapsed().as_secs_f64() * 1000.0,
                r1,
                r2,
                r3
            );
            if r1 == 0 && r2 == 0 && r3 == 0 { 0 } else { 1 }
        }
        "hw-boot" => {
            let t0 = Instant::now();
            let r1 = cmd_rfkill();
            let r2 = cmd_backlight_restore(state_dir, legacy_dir);
            println!(
                "hp250g6-early hw-boot complete in {:.2}ms (rc={},{})",
                t0.elapsed().as_secs_f64() * 1000.0,
                r1,
                r2
            );
            if r1 == 0 && r2 == 0 { 0 } else { 1 }
        }
        "shutdown" => cmd_backlight_save(state_dir),
        "sysctl" => cmd_sysctl(),
        "rfkill" => cmd_rfkill(),
        "backlight" => match args.get(1).map(|s| s.as_str()) {
            Some("restore") => cmd_backlight_restore(state_dir, legacy_dir),
            Some("restore-one") => match args.get(2) {
                Some(name) => cmd_backlight_restore_one(name, state_dir, legacy_dir, run_dir),
                None => {
                    eprintln!("Usage: hp250g6-early backlight restore-one <name>");
                    2
                }
            },
            Some("save") => cmd_backlight_save(state_dir),
            _ => {
                eprintln!("Usage: hp250g6-early backlight {{restore|restore-one <name>|save}}");
                2
            }
        },
        "status" => cmd_status(),
        "-h" | "--help" => {
            println!("Usage: hp250g6-early {{boot|hw-boot|shutdown|sysctl|rfkill|backlight {{restore|restore-one <name>|save}}|status}}");
            0
        }
        other => {
            eprintln!("hp250g6-early: unknown subcommand '{other}'");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn sysctl_dropin_precedence_masking_and_dash_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let d_usr = tmp.path().join("usr");
        let d_etc = tmp.path().join("etc");
        let proc_sys = tmp.path().join("proc_sys");
        fs::create_dir_all(&d_usr).unwrap();
        fs::create_dir_all(&d_etc).unwrap();
        fs::create_dir_all(proc_sys.join("vm")).unwrap();
        fs::create_dir_all(proc_sys.join("kernel")).unwrap();
        fs::write(proc_sys.join("vm/swappiness"), "60\n").unwrap();
        fs::write(proc_sys.join("kernel/pid_max"), "32768\n").unwrap();

        fs::write(d_usr.join("10-base.conf"), "vm.swappiness = 10\nkernel.pid_max = 65536\n").unwrap();
        fs::write(d_usr.join("50-masked.conf"), "vm.swappiness = 1\n").unwrap();
        // /etc overrides 10-base.conf and masks 50-masked.conf
        fs::write(d_etc.join("10-base.conf"), "vm.swappiness = 100\n-kernel.nonexistent = 0\n").unwrap();
        symlink("/dev/null", d_etc.join("50-masked.conf")).unwrap();

        let (applied, skipped, errors) =
            apply_sysctl_in(&[d_usr.as_path(), d_etc.as_path()], &proc_sys);
        assert_eq!(applied, 1);
        assert_eq!(skipped, 1);
        assert!(errors.is_empty());
        assert_eq!(fs::read_to_string(proc_sys.join("vm/swappiness")).unwrap(), "100\n");
        // 10-base.conf from /usr was fully shadowed by /etc/10-base.conf so pid_max stays 32768
        assert_eq!(fs::read_to_string(proc_sys.join("kernel/pid_max")).unwrap(), "32768\n");
    }

    #[test]
    fn sysctl_glob_wildcard_respects_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let d_usr = tmp.path().join("usr");
        let proc_sys = tmp.path().join("proc_sys");
        fs::create_dir_all(&d_usr).unwrap();
        for iface in ["all", "default", "wlo1"] {
            let p = proc_sys.join("net/ipv4/conf").join(iface);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("rp_filter"), "0\n").unwrap();
        }
        fs::write(
            d_usr.join("50-default.conf"),
            "net.ipv4.conf.*.rp_filter = 2\n-net.ipv4.conf.all.rp_filter\n",
        )
        .unwrap();

        let (applied, _skipped, errors) = apply_sysctl_in(&[d_usr.as_path()], &proc_sys);
        assert!(errors.is_empty());
        assert_eq!(applied, 2);
        assert_eq!(fs::read_to_string(proc_sys.join("net/ipv4/conf/all/rp_filter")).unwrap(), "0\n");
        assert_eq!(fs::read_to_string(proc_sys.join("net/ipv4/conf/default/rp_filter")).unwrap(), "2\n");
        assert_eq!(fs::read_to_string(proc_sys.join("net/ipv4/conf/wlo1/rp_filter")).unwrap(), "2\n");
    }

    #[test]
    fn backlight_clamping_and_oled_floor() {
        // Primary OLED: 5% safety floor (26/528) so it never boots near-black while keeping normal values exact
        assert_eq!(clamp_backlight(0, 528, 1, 5), 26);
        assert_eq!(clamp_backlight(5, 528, 1, 5), 26);
        assert_eq!(clamp_backlight(200, 528, 1, 5), 200);
        assert_eq!(clamp_backlight(9999, 528, 1, 5), 528);
        // ScreenPad / keyboard LED: allows 0
        assert_eq!(clamp_backlight(0, 255, 0, 0), 0);
        assert_eq!(clamp_backlight(3, 3, 0, 0), 3);
        assert_eq!(clamp_backlight(9, 3, 0, 0), 3);
    }

    #[test]
    fn rfkill_event_encoding_is_8_bytes() {
        assert_eq!(std::mem::size_of::<RfkillEvent>(), 8);
        assert_eq!(encode_rfkill_event(RFKILL_TYPE_BLUETOOTH, true), [0, 0, 0, 0, 2, 3, 1, 0]);
        assert_eq!(encode_rfkill_event(RFKILL_TYPE_WLAN, false), [0, 0, 0, 0, 1, 3, 0, 0]);
    }

    #[test]
    fn restore_spec_at_restores_and_skips_when_already_matching() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let state = tmp.path().join("state");
        let legacy = tmp.path().join("legacy");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        fs::write(sys.join("max_brightness"), "19200\n").unwrap();
        fs::write(sys.join("brightness"), "2000\n").unwrap();
        fs::write(sys.join("bl_power"), "0\n").unwrap();
        fs::write(state.join("intel_backlight"), "12000\n").unwrap();

        let spec = BACKLIGHTS
            .iter()
            .find(|s| s.kernel_name == "intel_backlight")
            .unwrap();
        assert_eq!(restore_spec_at(spec, &sys, &state, &legacy).unwrap(), RestoreOutcome::Restored);
        assert_eq!(fs::read_to_string(sys.join("brightness")).unwrap(), "12000\n");
        // Second call sees cur == target and performs no redundant sysfs write
        assert_eq!(restore_spec_at(spec, &sys, &state, &legacy).unwrap(), RestoreOutcome::AlreadyCurrent);
    }

    #[test]
    fn restore_one_stamp_prevents_mid_session_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let state = tmp.path().join("state");
        let legacy = tmp.path().join("legacy");
        let run = tmp.path().join("run");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        fs::write(sys.join("max_brightness"), "528\n").unwrap();
        fs::write(sys.join("brightness"), "100\n").unwrap();
        fs::write(sys.join("bl_power"), "0\n").unwrap();

        let spec = BACKLIGHTS
            .iter()
            .find(|s| s.kernel_name == "intel_backlight")
            .unwrap();
        // When state_dir is not yet mounted, restore is Deferred and stamp is removed so retry works
        assert!(!restore_one_once(spec, &sys, &state, &legacy, &run).unwrap());
        assert!(!run.join("restored-intel_backlight").exists());

        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("intel_backlight"), "528\n").unwrap();
        assert!(restore_one_once(spec, &sys, &state, &legacy, &run).unwrap());
        assert_eq!(fs::read_to_string(sys.join("brightness")).unwrap(), "528\n");

        // User lowers brightness mid-session; repeat udev add must NOT revert it
        fs::write(sys.join("brightness"), "250\n").unwrap();
        assert!(!restore_one_once(spec, &sys, &state, &legacy, &run).unwrap());
        assert_eq!(fs::read_to_string(sys.join("brightness")).unwrap(), "250\n");
    }

    #[test]
    fn restore_spec_falls_back_to_legacy_when_primary_empty_or_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let state = tmp.path().join("state");
        let legacy = tmp.path().join("legacy");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        fs::write(sys.join("max_brightness"), "528\n").unwrap();
        fs::write(sys.join("brightness"), "100\n").unwrap();
        fs::write(state.join("intel_backlight"), "   \n").unwrap();
        fs::write(legacy.join("pci-0000:00:02.0:backlight:intel_backlight"), "400\n").unwrap();

        let spec = BACKLIGHTS
            .iter()
            .find(|s| s.kernel_name == "intel_backlight")
            .unwrap();
        assert_eq!(restore_spec_at(spec, &sys, &state, &legacy).unwrap(), RestoreOutcome::Restored);
        assert_eq!(fs::read_to_string(sys.join("brightness")).unwrap(), "400\n");
    }

    #[test]
    fn save_and_restore_respect_bl_power_and_screenpad_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let sys_oled = tmp.path().join("oled");
        let sys_sp = tmp.path().join("screenpad");
        let state = tmp.path().join("state");
        let legacy = tmp.path().join("legacy");
        fs::create_dir_all(&sys_oled).unwrap();
        fs::create_dir_all(&sys_sp).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        let oled = BACKLIGHTS.iter().find(|s| s.state_key == "intel_backlight").unwrap();
        let sp = &BacklightSpec {
            state_key: "aux_panel",
            kernel_name: "aux_panel",
            legacy_systemd_key: "aux_panel",
            sysfs_dir: "/nonexistent",
            min_value: 0,
            min_percent: 0,
            skip_zero_restore: true,
            skip_zero_save: false,
        };

        // Blanked OLED must not overwrite saved brightness
        fs::write(state.join("intel_backlight"), "450\n").unwrap();
        fs::write(sys_oled.join("brightness"), "0\n").unwrap();
        fs::write(sys_oled.join("bl_power"), "4\n").unwrap();
        assert!(!save_spec_at(oled, &sys_oled, &state).unwrap());
        assert_eq!(fs::read_to_string(state.join("intel_backlight")).unwrap(), "450\n");

        // Even if bl_power==0, OLED brightness==0 during compositor blanking is skipped
        fs::write(sys_oled.join("bl_power"), "0\n").unwrap();
        assert!(!save_spec_at(oled, &sys_oled, &state).unwrap());
        assert_eq!(fs::read_to_string(state.join("intel_backlight")).unwrap(), "450\n");

        // ScreenPad saved==0 must not write brightness=0 (which powers panel ON in asus-wmi)
        fs::write(sys_sp.join("max_brightness"), "255\n").unwrap();
        fs::write(sys_sp.join("brightness"), "2\n").unwrap();
        fs::write(sys_sp.join("bl_power"), "0\n").unwrap();
        fs::write(state.join("aux_panel"), "0\n").unwrap();
        assert_eq!(restore_spec_at(sp, &sys_sp, &state, &legacy).unwrap(), RestoreOutcome::AlreadyCurrent);
        assert_eq!(fs::read_to_string(sys_sp.join("brightness")).unwrap(), "2\n");
    }
}
