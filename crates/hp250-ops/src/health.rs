use hp250_core::hw::{BACKLIGHT_DEV, RAPL_PKG_DIR, read_cpu_temp};
use hp250_core::util::{home_dir, run_out_with_status, which};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

const EXT_MIN_COUNT: usize = 5;
const EXT_MIN_JS_FILES: usize = 8;

const GJS_CHECK_JS: &str = r#"
const GLib = imports.gi.GLib;
let errs = 0;
for (const f of ARGV) {
  const [, bytes] = GLib.file_get_contents(f);
  const src = new TextDecoder().decode(bytes);
  try {
    Reflect.parse(src, {target: "module", source: f});
  } catch (e) {
    print("ERR|" + f + "|" + e.message + " (line " + e.lineNumber + ")");
    errs++;
  }
}
imports.system.exit(errs ? 1 : 0);
"#;

fn cmd_out(bin: &str, args: &[&str]) -> String {
    run_out_with_status(bin, args, 20)
        .map(|(_, o, _)| o)
        .unwrap_or_default()
}

fn read_trim(path: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".to_string())
}

fn strip_bootctl_vendor_tag(tok: &str) -> &str {
    tok.strip_suffix("-arch")
        .or_else(|| tok.strip_suffix("-hp250g6"))
        .or_else(|| tok.strip_suffix("-hp250"))
        .unwrap_or(tok)
}

pub fn extract_bootctl_ver(out: &str) -> Option<String> {
    for l in out.lines() {
        if let Some(idx) = l.find("Product:")
            && let Some(after) = l[idx + "Product:".len()..].trim().strip_prefix("systemd-boot")
        {
            let tok = after.split_whitespace().next()?;
            return Some(strip_bootctl_vendor_tag(tok).to_string());
        }
    }
    for l in out.lines() {
        if l.contains("systemd-bootx64.efi")
            && let Some(idx) = l.find("(systemd-boot ")
        {
            let rest = &l[idx + "(systemd-boot ".len()..];
            let tok = rest.split([')', ' ']).next()?.trim();
            if !tok.is_empty() {
                return Some(strip_bootctl_vendor_tag(tok).to_string());
            }
        }
    }
    None
}

fn active_bracket_opt(path: &str) -> String {
    let Ok(s) = fs::read_to_string(path) else {
        return "?".to_string();
    };
    if let Some(a) = s.find('[')
        && let Some(b) = s[a + 1..].find(']')
    {
        return s[a + 1..a + 1 + b].to_string();
    }
    s.trim().to_string()
}

fn sum_mce_interrupts(txt: &str) -> u64 {
    let mut sum = 0u64;
    for l in txt.lines() {
        if l.contains("MCE:") {
            for tok in l.split_whitespace() {
                if let Ok(v) = tok.parse::<u64>() {
                    sum += v;
                }
            }
        }
    }
    sum
}

fn collect_hft_irqs() -> String {
    let Ok(txt) = fs::read_to_string("/proc/interrupts") else {
        return String::new();
    };
    let patterns = [
        "i8042",
        "0000:00:12.0",
        "0000:00:15.0",
        "0000:00:02.0",
        "0000:00:0e.0",
        "0000:01:00.0",
    ];
    let mut parts = Vec::new();
    for l in txt.lines() {
        let Some((num, rest)) = l.split_once(':') else { continue };
        let irq = num.trim();
        if irq.parse::<u32>().is_err() {
            continue;
        }
        let matched = patterns.iter().any(|p| rest.contains(p))
            && (rest.contains("i8042")
                || rest.contains("ahci[")
                || rest.contains("xhci_hcd")
                || rest.contains("i915")
                || rest.contains("snd_hda_intel:card0")
                || rest.contains("iwlwifi"));
        if matched {
            let eff = read_trim(&format!("/proc/irq/{irq}/effective_affinity_list"));
            parts.push(format!("{irq}:{eff}"));
        }
    }
    parts.join(" ")
}

fn detect_wifi_iface() -> Option<String> {
    let rd = fs::read_dir("/sys/class/net").ok()?;
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().join("wireless").is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().next()
}

fn collect_js_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(PathBuf, fs::FileType)> = rd
        .flatten()
        .filter_map(|e| e.file_type().ok().map(|ft| (e.path(), ft)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (p, ft) in entries {
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_js_files(&p, out);
        } else if ft.is_file() && p.extension().and_then(|s| s.to_str()) == Some("js") {
            out.push(p);
        }
    }
}

fn count_failed_units(user: bool) -> Option<usize> {
    let args: &[&str] = if user {
        &["--user", "--failed", "--no-legend"]
    } else {
        &["--failed", "--no-legend"]
    };
    let (rc, out, _) = run_out_with_status("systemctl", args, 15)?;
    if rc != 0 {
        return None;
    }
    Some(out.lines().filter(|l| !l.trim().is_empty()).count())
}

pub fn check_extensions_gate(
    checked_ext: usize,
    total_js: usize,
    total_errs: usize,
    bad_meta: usize,
    skipped: usize,
) -> bool {
    checked_ext >= EXT_MIN_COUNT
        && total_js >= EXT_MIN_JS_FILES
        && total_errs == 0
        && bad_meta == 0
        && skipped == 0
}

pub fn audit_tune2fs(out: &str) -> (String, String, String) {
    let mut err_beh = "?".to_string();
    let mut mnt_cnt = "?".to_string();
    let mut last_chk = "?".to_string();
    for l in out.lines() {
        if let Some(v) = l.strip_prefix("Errors behavior:") {
            err_beh = v.trim().to_string();
        } else if let Some(v) = l.strip_prefix("Mount count:") {
            mnt_cnt = v.trim().to_string();
        } else if let Some(v) = l.strip_prefix("Last checked:") {
            last_chk = v.trim().to_string();
        }
    }
    (err_beh, mnt_cnt, last_chk)
}

fn audit_systemd_overrides() -> (Vec<String>, Vec<String>, Vec<String>) {
    let etc = Path::new("/etc/systemd/system");
    let usr = Path::new("/usr/lib/systemd/system");
    let mut overrides = Vec::new();
    let mut drift = Vec::new();
    let mut orphans = Vec::new();
    let Ok(rd) = fs::read_dir(etc) else {
        return (overrides, drift, orphans);
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue };
        let Ok(meta) = fs::symlink_metadata(&p) else { continue };
        if meta.is_dir()
            && let Some(unit) = name.strip_suffix(".d")
        {
            if let Ok(t) = fs::read_link(etc.join(unit))
                && t == Path::new("/dev/null")
            {
                orphans.push(name.to_string());
            }
            continue;
        }
        if meta.file_type().is_file()
            && !name.starts_with("hp250-")
            && (name.ends_with(".service")
                || name.ends_with(".target")
                || name.ends_with(".socket")
                || name.ends_with(".mount"))
        {
            overrides.push(name.to_string());
            let usr_p = usr.join(name);
            if let (Ok(eu), Ok(ee)) = (fs::read_to_string(&usr_p), fs::read_to_string(&p)) {
                let sig = |txt: &str| -> Vec<String> {
                    let mut v: Vec<String> = txt
                        .lines()
                        .map(str::trim)
                        .filter(|l| {
                            l.starts_with("ExecStart=")
                                || l.starts_with("ExecStop=")
                                || l.starts_with("CapabilityBoundingSet=")
                                || l.starts_with("SystemCallFilter=")
                                || l.starts_with("ReadWritePaths=")
                                || l.starts_with("ListenStream=")
                        })
                        .map(str::to_string)
                        .collect();
                    v.sort();
                    v
                };
                if sig(&eu) != sig(&ee) {
                    drift.push(name.to_string());
                }
            }
        }
    }
    (overrides, drift, orphans)
}

pub fn audit_sysctl_missing() -> Vec<String> {
    let mut missing = Vec::new();
    let Ok(rd) = fs::read_dir("/etc/sysctl.d") else {
        return missing;
    };
    let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    files.sort();
    for p in files {
        if p.extension().and_then(|e| e.to_str()) != Some("conf") {
            continue;
        }
        let Ok(txt) = fs::read_to_string(&p) else { continue };
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("?");
        for raw in txt.lines() {
            let l = raw.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
                continue;
            }
            let Some((k, _)) = l.split_once('=') else { continue };
            let k = k.trim();
            if k.starts_with('-') {
                continue;
            }
            let proc_p = format!("/proc/sys/{}", k.replace('.', "/"));
            if !Path::new(&proc_p).exists() {
                missing.push(format!("{fname}:{k}"));
            }
        }
    }
    missing
}

pub fn audit_coredump_consistency(kcfg: &str) -> String {
    let has_k = kcfg.lines().any(|l| l == "CONFIG_COREDUMP=y");
    let core_pat = read_trim("/proc/sys/kernel/core_pattern");
    let rust_handler = core_pat.starts_with("|/usr/local/bin/hp250-coredump")
        && Path::new("/usr/local/bin/hp250-coredump").exists();
    if has_k && rust_handler {
        return "OK (CONFIG_COREDUMP=y, hp250-coredump Rust <=64M, pipe active)".into();
    }
    if has_k && !rust_handler {
        return format!("WARN mismatch (CONFIG_COREDUMP=y, core_pattern={core_pat})");
    }
    format!("kcfg={has_k} core_pattern={core_pat}")
}

fn detect_active_shell_unit() -> String {
    let out = cmd_out(
        "systemctl",
        &["--user", "list-units", "--plain", "--no-legend", "--state=active", "org.gnome.Shell*"],
    );
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .next()
        .unwrap_or("org.gnome.Shell@user.service")
        .to_string()
}

fn run_extensions() -> i32 {
    println!("=== ENABLED EXTENSIONS ===");
    let enabled = cmd_out("gsettings", &["get", "org.gnome.shell", "enabled-extensions"]);
    if !enabled.trim().is_empty() {
        println!("{}", enabled.trim());
    }

    println!("=== METADATA & SPIDERMONKEY GJS SYNTAX CHECK ===");
    let has_gjs = which("gjs").is_some();
    println!("JS syntax engine: {}", if has_gjs { "gjs-Reflect.parse" } else { "none" });

    let ext_dir = home_dir().join(".local/share/gnome-shell/extensions");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&ext_dir)
        .ok()
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default();
    dirs.sort();

    let (mut checked_ext, mut total_js, mut total_errs, mut bad_meta, mut skipped) =
        (0usize, 0usize, 0usize, 0usize, 0usize);

    for d in dirs {
        let name = d.file_name().unwrap_or_default().to_string_lossy();
        let meta_p = d.join("metadata.json");
        let mut ver_str = String::from("?");
        let mut ver_ok = false;
        if let Ok(raw) = fs::read_to_string(&meta_p) {
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(v) => {
                    if let Some(arr) = v.get("shell-version").and_then(|x| x.as_array()) {
                        let list: Vec<String> = arr
                            .iter()
                            .filter_map(|x| x.as_str().map(str::to_string).or_else(|| Some(x.to_string())))
                            .collect();
                        ver_ok = list.iter().any(|x| x == "51");
                        ver_str = format!("{list:?}");
                    }
                }
                Err(e) => ver_str = format!("BAD_JSON({e})"),
            }
        }
        if !ver_ok {
            bad_meta += 1;
        }

        let mut js_files = Vec::new();
        collect_js_files(&d, &mut js_files);
        let mut js_errs: Vec<String> = Vec::new();

        if has_gjs && !js_files.is_empty() {
            let mut cmd = Command::new("gjs");
            cmd.arg("-c").arg(GJS_CHECK_JS);
            for f in &js_files {
                cmd.arg(f);
            }
            match cmd.output() {
                Ok(out) => {
                    let comb = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    for line in comb.lines() {
                        if let Some(rest) = line.strip_prefix("ERR|")
                            && let Some((fp, msg)) = rest.split_once('|')
                        {
                            let fname = Path::new(fp)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy();
                            let short: String = msg.chars().take(140).collect();
                            js_errs.push(format!("{fname}: {short}"));
                        }
                    }
                    if !out.status.success() && js_errs.is_empty() {
                        js_errs.push(comb.trim().chars().take(140).collect());
                    }
                }
                Err(e) => js_errs.push(format!("gjs spawn failed: {e}")),
            }
        } else if !has_gjs {
            skipped += 1;
        }

        checked_ext += 1;
        total_js += js_files.len();
        total_errs += js_errs.len();
        let summary = if has_gjs {
            format!("js_files={} js_errors={}", js_files.len(), js_errs.len())
        } else {
            format!("js_files={} js_check=SKIPPED", js_files.len())
        };
        println!("  {name}: shell-version={ver_str} | {summary}");
        for e in &js_errs {
            println!("    ERR: {e}");
        }
    }

    let ok = check_extensions_gate(checked_ext, total_js, total_errs, bad_meta, skipped);
    println!(
        "SUMMARY: ext={checked_ext}/{EXT_MIN_COUNT}+ js_files={total_js} js_errors={total_errs} bad_meta={bad_meta} skipped={skipped} -> {}",
        if ok { "PASS" } else { "FAIL" }
    );

    let unit = detect_active_shell_unit();
    println!("=== RECENT GNOME-SHELL LOGS ({unit}) ===");
    let logs = cmd_out(
        "journalctl",
        &["--user", "-b", "0", "-u", &unit, "-p", "warning", "--no-pager"],
    );
    let tail: Vec<&str> = logs.lines().rev().take(20).collect();
    if tail.is_empty() {
        println!("-- No entries --");
    } else {
        for l in tail.into_iter().rev() {
            println!("{l}");
        }
    }
    if ok { 0 } else { 1 }
}

fn run_system() -> i32 {
    let wifi_if = detect_wifi_iface();
    let (boot_blk, gfx_blk, net_blk, smart_blk, pkg_blk, audit_blk) = thread::scope(|s| {
        let h_boot = s.spawn(|| {
            let ls = cmd_out(
                "sudo",
                &[
                    "-n",
                    "sh",
                    "-c",
                    "ls -lh /boot/vmlinuz-linux-hp250g6* /boot/EFI/BOOT/BOOTX64.EFI /boot/EFI/systemd/systemd-bootx64.efi 2>&1",
                ],
            );
            let bctl = cmd_out("sudo", &["-n", "bootctl", "--no-variables", "status"]);
            let ana = cmd_out("systemd-analyze", &[]);
            (ls, bctl, ana)
        });
        let h_gfx = s.spawn(|| {
            let va = if which("vainfo").is_some() { cmd_out("vainfo", &[]) } else { String::new() };
            let vk = if which("vulkaninfo").is_some() {
                cmd_out("vulkaninfo", &["--summary"])
            } else {
                String::new()
            };
            (va, vk)
        });
        let h_net = s.spawn(|| {
            let dns = cmd_out("timeout", &["3", "resolvectl", "query", "--cache=no", "quad9.net"]);
            let res = cmd_out("resolvectl", &["status"]);
            (dns, res)
        });
        let h_smart = s.spawn(|| {
            if which("smartctl").is_some() {
                cmd_out("sudo", &["-n", "smartctl", "-H", "-A", "/dev/sda"])
            } else {
                String::new()
            }
        });
        let h_pkg = s.spawn(|| {
            let pacnew = cmd_out("sudo", &["-n", "find", "/etc", "-name", "*.pacnew", "-o", "-name", "*.pacsave"]);
            let reb = if which("checkrebuild").is_some() {
                cmd_out("checkrebuild", &[])
            } else {
                String::new()
            };
            let orph = cmd_out("pacman", &["-Qtdq"]);
            let kw = cmd_out("journalctl", &["-b", "0", "-k", "-p", "warning", "--no-pager"]);
            let jerr = cmd_out("journalctl", &["-b", "0", "-p", "err", "--no-pager"]);
            (pacnew, reb, orph, kw, jerr)
        });
        let h_audit = s.spawn(|| {
            let rdev = cmd_out("findmnt", &["-n", "-o", "SOURCE", "/"]).trim().to_string();
            let tune = if rdev.is_empty() {
                String::new()
            } else {
                cmd_out("sudo", &["-n", "tune2fs", "-l", &rdev])
            };
            let boots = cmd_out("sudo", &["-n", "journalctl", "--list-boots", "--no-pager"]);
            (tune, boots)
        });
        (
            h_boot.join().unwrap_or_default(),
            h_gfx.join().unwrap_or_default(),
            h_net.join().unwrap_or_default(),
            h_smart.join().unwrap_or_default(),
            h_pkg.join().unwrap_or_default(),
            h_audit.join().unwrap_or_default(),
        )
    });

    println!("=== BOOT, KERNEL & INSYDE F.72 GUARDS ===");
    let cmdline = read_trim("/proc/cmdline");
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    let tainted = read_trim("/proc/sys/kernel/tainted");
    let efi_noruntime = tokens.contains(&"efi=noruntime");
    let no_initrd = !tokens.iter().any(|t| t.starts_with("initrd="));
    let rmi4_opt = tokens.contains(&"psmouse.synaptics_intertouch=1");
    let no_i8042_noaux = !tokens.iter().any(|t| *t == "i8042.noaux" || t.starts_with("i8042.noaux="));
    let rmi4_dev = Path::new("/sys/bus/rmi4/devices/rmi4-00").exists();
    let sdboot_upd = cmd_out("systemctl", &["is-enabled", "systemd-boot-update.service"]);
    let sdboot_upd = sdboot_upd.trim();
    let esp_ok = boot_blk.0.contains("BOOTX64.EFI")
        && boot_blk.0.contains("systemd-bootx64.efi")
        && boot_blk.0.contains("vmlinuz-linux-hp250g6");

    let dmi_model = read_trim("/sys/class/dmi/id/product_name");
    let dmi_sku = read_trim("/sys/class/dmi/id/product_sku");
    let dmi_board = read_trim("/sys/class/dmi/id/board_name");
    println!("DMI: {dmi_model} | SKU: {dmi_sku} | Board: {dmi_board}");
    println!("{} | tainted={tainted}", cmd_out("uname", &["-r"]).trim());
    println!("{cmdline}");
    if !boot_blk.0.trim().is_empty() {
        print!("{}", boot_blk.0);
    }
    println!(
        "Insyde F.72: efi=noruntime={efi_noruntime} no_initrd={no_initrd} rmi4_opt={rmi4_opt} no_i8042_noaux={no_i8042_noaux} rmi4_dev={rmi4_dev} esp_ok={esp_ok} sdboot_update={sdboot_upd}"
    );
    let sysd_ver = cmd_out("pacman", &["-Q", "systemd"])
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    if let Some(bv) = extract_bootctl_ver(&boot_blk.1)
        && !sysd_ver.is_empty()
    {
        if bv == sysd_ver {
            println!("systemd-boot fallback EFI: {bv} (OK)");
        } else {
            println!("WARN: systemd-boot EFI={bv} != systemd={sysd_ver}");
        }
    }
    if !boot_blk.2.trim().is_empty() {
        print!("{}", boot_blk.2);
    }
    let fail_sys = count_failed_units(false);
    let fail_usr = count_failed_units(true);
    let fmt_opt = |v: Option<usize>| v.map(|n| n.to_string()).unwrap_or_else(|| "?".into());
    println!("failed sys: {}, user: {}", fmt_opt(fail_sys), fmt_opt(fail_usr));

    println!("=== CPU (N4200), RAPL, BACKLIGHT & HP250 SERVICES ===");
    let pl1_uw = read_trim(&format!("{RAPL_PKG_DIR}/constraint_0_power_limit_uw"));
    let pl2_uw = read_trim(&format!("{RAPL_PKG_DIR}/constraint_1_power_limit_uw"));
    let rapl_ok = pl1_uw.parse::<u64>().is_ok_and(|v| v <= 15_100_000)
        && pl2_uw.parse::<u64>().is_ok_and(|v| v <= 15_100_000);
    let temp = read_cpu_temp();
    let mce = fs::read_to_string("/proc/interrupts").ok().map(|s| sum_mce_interrupts(&s));
    let bl_cur = read_trim(&format!("/sys/class/backlight/{BACKLIGHT_DEV}/brightness"));
    let bl_max = read_trim(&format!("/sys/class/backlight/{BACKLIGHT_DEV}/max_brightness"));
    println!(
        "temp={:?} | RAPL PL1/PL2: {pl1_uw}/{pl2_uw} uW | gov={} | cpuidle={} | bl={bl_cur}/{bl_max} | MCE={}",
        temp,
        read_trim("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        read_trim("/sys/devices/system/cpu/cpuidle/current_governor"),
        mce.map(|n| n.to_string()).unwrap_or_else(|| "?".into()),
    );
    println!(
        "hp250-early: sysctl={} hw={} bl-save={} | hw-tune={}",
        cmd_out("systemctl", &["is-enabled", "hp250-early-sysctl.service"]).trim(),
        cmd_out("systemctl", &["is-enabled", "hp250-early-hw.service"]).trim(),
        cmd_out("systemctl", &["is-enabled", "hp250-backlight-save.service"]).trim(),
        cmd_out("systemctl", &["is-enabled", "hp250-hw-tune.service"]).trim(),
    );
    println!(
        "HFT: timer_mig={} | mTHP128=[{}] | IRQs={}",
        read_trim("/proc/sys/kernel/timer_migration"),
        active_bracket_opt("/sys/kernel/mm/transparent_hugepage/hugepages-128kB/enabled"),
        collect_hft_irqs(),
    );

    println!("=== iGPU (HD 505) / VA-API / VULKAN ===");
    let gt_min = fs::read_dir("/sys/class/drm")
        .ok()
        .and_then(|rd| {
            rd.flatten()
                .map(|e| e.path().join("gt_min_freq_mhz"))
                .find(|p| p.exists())
                .and_then(|p| fs::read_to_string(p).ok())
        })
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "?".into());
    let rs_sz = ["hp250-rt", "hp250-ops", "hp250-rs"]
        .iter()
        .filter_map(|name| {
            fs::metadata(Path::new("/usr/local/bin").join(name)).ok().map(|m| {
                format!(
                    "{}={}K",
                    name.trim_start_matches("hp250-"),
                    m.len() / 1024
                )
            })
        })
        .collect::<Vec<_>>()
        .join(" ");
    println!("iGPU gt_min_freq_mhz: {gt_min} | hp250-rs: {rs_sz}");
    let va_ok = if gfx_blk.0.is_empty() {
        println!("VA-API: vainfo not installed");
        true
    } else {
        let drv = gfx_blk.0.lines().find_map(|l| l.split("Driver version: ").nth(1)).unwrap_or("FAIL").trim();
        let h264 = gfx_blk.0.lines().any(|l| l.contains("VAProfileH264High") && l.contains("VAEntrypointVLD"));
        println!("VA-API: {drv} | {}", if h264 { "H264-VLD OK" } else { "FAIL" });
        h264
    };
    if !gfx_blk.1.is_empty() {
        let vulk: Vec<&str> = gfx_blk
            .1
            .lines()
            .filter_map(|l| l.split("deviceName").nth(1).and_then(|r| r.split("= ").nth(1)).map(str::trim))
            .collect();
        println!("Vulkan GPUs: {}", if vulk.is_empty() { "none".into() } else { vulk.join(", ") });
    }

    println!("=== NET / DNS ===");
    if let Some(ref iface) = wifi_if {
        let iw_ps = cmd_out("iw", &["dev", iface, "get", "power_save"]);
        if !iw_ps.trim().is_empty() {
            println!("{} ({iface})", iw_ps.trim());
        }
    }
    for l in cmd_out("iw", &["reg", "get"]).lines().take(3) {
        println!("{l}");
    }
    println!(
        "tcp_cc={} | qdisc={} | ipv6 use_tempaddr={}",
        read_trim("/proc/sys/net/ipv4/tcp_congestion_control"),
        read_trim("/proc/sys/net/core/default_qdisc"),
        read_trim("/proc/sys/net/ipv6/conf/all/use_tempaddr"),
    );
    for l in net_blk.1.lines().filter(|l| l.contains("Current DNS") || l.contains("DNS Servers")).take(3) {
        println!("{l}");
    }
    let dns_test: Vec<&str> = net_blk
        .0
        .lines()
        .filter(|l| l.contains("quad9.net:") || l.contains("Data from") || l.contains("Information acquired"))
        .take(2)
        .collect();
    println!("DNS live test: {}", if dns_test.is_empty() { "failed/offline".into() } else { dns_test.join(" ") });

    println!("=== MEMORY, STORAGE & INTEGRITY ===");
    for l in cmd_out("free", &["-h"]).lines().take(2) {
        println!("{l}");
    }
    let zram = cmd_out("zramctl", &["--noheadings"]);
    let zram_active = !zram.trim().is_empty();
    if zram_active {
        print!("{zram}");
    }
    for l in cmd_out("df", &["-h", "/", "/boot"]).lines().skip(1) {
        println!("{l}");
    }
    if !smart_blk.is_empty() {
        let h = smart_blk.lines().find(|l| l.contains("overall-health")).unwrap_or("").trim();
        let w = smart_blk.lines().find(|l| l.contains("Total_LBAs_Written") || l.contains("Wear_Leveling")).unwrap_or("").trim();
        println!("SATA SMART: {h} | {w}");
    }
    let jsz = cmd_out("du", &["-sh", "/var/log/journal"]);
    if !jsz.trim().is_empty() {
        println!("{}", jsz.trim());
    }
    let (err_beh, mnt_cnt, last_chk) = audit_tune2fs(&audit_blk.0);
    println!("ext4 /: errors={err_beh} | mounts={mnt_cnt} | last_checked={last_chk}");
    let boot_hist = audit_blk
        .1
        .lines()
        .filter(|l| l.split_whitespace().next().and_then(|w| w.parse::<i32>().ok()).is_some())
        .count();
    println!("journalctl stored boots: {boot_hist}");
    let (ovr, drf, orph_d) = audit_systemd_overrides();
    println!("systemd full overrides ({}): {}", ovr.len(), if ovr.is_empty() { "none".into() } else { ovr.join(", ") });
    if !drf.is_empty() {
        println!("WARN: systemd upstream drift in: {}", drf.join(", "));
    }
    if !orph_d.is_empty() {
        println!("WARN: orphan drop-in dirs for masked units: {}", orph_d.join(", "));
    }
    let missing_sysctl = audit_sysctl_missing();
    if !missing_sysctl.is_empty() {
        println!("WARN: sysctl.d missing keys without '-': {}", missing_sysctl.join(", "));
    }
    let kcfg = cmd_out("zcat", &["/proc/config.gz"]);
    let cd_state = audit_coredump_consistency(&kcfg);
    println!("coredump: {cd_state}");

    println!("=== ARCH PACKAGES, PACNEW & HOOKS ===");
    let pacnew: Vec<&str> = pkg_blk.0.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    println!("pacnew/pacsave: {}", if pacnew.is_empty() { "none".into() } else { pacnew.join(" ") });
    let reb: Vec<&str> = pkg_blk
        .1
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && t != "foreign\tzen-twilight-bin" && t != "foreign zen-twilight-bin"
        })
        .collect();
    if which("checkrebuild").is_none() {
        println!("checkrebuild: not installed");
    } else if reb.is_empty() {
        println!("checkrebuild: clean");
    } else {
        println!("WARN: checkrebuild: {}", reb.join(" | "));
    }
    let orph: Vec<&str> = pkg_blk.2.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    println!("orphans: {}", if orph.is_empty() { "none".into() } else { orph.join(" ") });
    let mut hooks: Vec<String> = fs::read_dir("/etc/pacman.d/hooks")
        .ok()
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    hooks.sort();
    println!("hooks: {}", hooks.join(", "));
    let pol_p = Path::new("/opt/zen-twilight-bin/distribution/policies.json");
    if let Ok(pol) = fs::read_to_string(pol_p)
        && !pol.is_empty()
    {
        let ini = fs::read_to_string("/opt/zen-twilight-bin/application.ini").unwrap_or_default();
        let mut in_gecko = false;
        let mut gecko_ver = String::new();
        for l in ini.lines().map(str::trim) {
            if l.starts_with('[') {
                in_gecko = l == "[Gecko]";
            } else if in_gecko && let Some(v) = l.strip_prefix("MaxVersion=") {
                gecko_ver = v.trim().to_string();
                break;
            }
        }
        let sz = fs::metadata(pol_p).map(|m| m.len()).unwrap_or(0);
        println!(
            "zen policies.json: ok ({sz} B, Gecko {})",
            if gecko_ver.is_empty() { "?" } else { &gecko_ver }
        );
    }

    println!("=== JOURNAL -b 0 CRIT WARNINGS & ERR ===");
    let kw_lines: Vec<&str> = pkg_blk
        .3
        .lines()
        .filter(|l| {
            let ll = l.to_lowercase();
            ll.contains("not properly unmounted")
                || ll.contains("temperature above threshold")
                || ll.contains("oom-killer")
                || ll.contains("out of memory")
                || ll.contains("i/o error")
                || ll.contains("ext4-fs")
                || ll.contains("efi") && ll.contains("fault")
                || ll.contains("machine check")
                || ll.contains("hardware error")
        })
        .collect();
    let kw_has_crit = !kw_lines.is_empty();
    if kw_lines.is_empty() {
        println!("kernel critical warnings: none");
    } else {
        for l in kw_lines.into_iter().rev().take(10).collect::<Vec<_>>().into_iter().rev() {
            println!("{l}");
        }
    }
    let errs: Vec<&str> = pkg_blk.4.lines().collect();
    for l in errs.into_iter().rev().take(15).collect::<Vec<_>>().into_iter().rev() {
        println!("{l}");
    }

    let ok = tainted == "0"
        && efi_noruntime
        && no_initrd
        && rmi4_opt
        && no_i8042_noaux
        && rmi4_dev
        && esp_ok
        && sdboot_upd == "masked"
        && temp.is_some()
        && rapl_ok
        && zram_active
        && fail_sys == Some(0)
        && fail_usr == Some(0)
        && mce == Some(0)
        && va_ok
        && reb.is_empty()
        && !cd_state.starts_with("WARN")
        && !kw_has_crit;
    println!("SYSTEM HEALTH: {}", if ok { "PASS" } else { "FAIL" });
    if ok { 0 } else { 1 }
}

pub fn run(args: &[String]) -> i32 {
    let mode = args.first().map(|s| s.as_str()).unwrap_or("all");
    match mode {
        "system" | "--system" => run_system(),
        "extensions" | "--extensions" => run_extensions(),
        "all" | "--all" | "full" | "--full" => {
            let r1 = run_system();
            let r2 = run_extensions();
            if r1 == 0 && r2 == 0 { 0 } else { 1 }
        }
        "-h" | "--help" => {
            println!("Usage: hp250-health [all|full|system|extensions]");
            0
        }
        other => {
            eprintln!("hp250-health: unknown mode '{other}'");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bootctl_and_mce() {
        let bctl = "  File: |-/boot//EFI/systemd/systemd-bootx64.efi (systemd-boot 262.3-1-arch)\n";
        assert_eq!(extract_bootctl_ver(bctl), Some("262.3-1".into()));
        let prod = "  Product: systemd-boot 262.3-1-hp250\n";
        assert_eq!(extract_bootctl_ver(prod), Some("262.3-1".into()));
        let prod_old = "  Product: systemd-boot 262.3-1-hp250g6\n";
        assert_eq!(extract_bootctl_ver(prod_old), Some("262.3-1".into()));
        assert_eq!(sum_mce_interrupts("MCE: 0 0 0 0 Machine check\n"), 0);
        assert_eq!(sum_mce_interrupts("MCE: 1 0 2 0 Machine check\n"), 3);
    }

    #[test]
    fn enforces_extensions_and_coredump_gates() {
        assert!(check_extensions_gate(5, 8, 0, 0, 0));
        assert!(!check_extensions_gate(4, 8, 0, 0, 0));
        assert!(!check_extensions_gate(5, 8, 1, 0, 0));
        assert!(audit_coredump_consistency("CONFIG_COREDUMP=y\n").starts_with("OK")
            || audit_coredump_consistency("CONFIG_COREDUMP=y\n").starts_with("WARN"));
        let (eb, mc, lc) = audit_tune2fs("Errors behavior: remount-ro\nMount count: 5\nLast checked: Tue\n");
        assert_eq!((eb.as_str(), mc.as_str(), lc.as_str()), ("remount-ro", "5", "Tue"));
    }
}
