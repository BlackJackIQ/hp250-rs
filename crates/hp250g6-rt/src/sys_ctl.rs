use hp250g6_core::hw::{read_cpu_temp, read_load1, read_rfkill_states};
use hp250g6_core::util::{
    read_text, read_text_or, run_out, run_out_success, run_out_with_status, write_atomic,
};
use regex::{Captures, NoExpand, Regex};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

const RAPL_UDEV: &str = "/etc/udev/rules.d/80-hp250g6-hw.rules";
const QUAD9_ON: &str = "/etc/systemd/resolved.conf.d/quad9.conf";
const QUAD9_OFF: &str = "/etc/systemd/resolved.conf.d/quad9.conf.disabled";
const MM_TMPF: &str = "/etc/tmpfiles.d/hp250-mm.conf";
const PKGCACHE_HOOK: &str = "/etc/pacman.d/hooks/95-hp250-clean-pkgcache.hook";

fn parse_switch(val: &str) -> Result<bool, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => Ok(true),
        "0" | "false" | "off" => Ok(false),
        other => Err(format!("invalid switch value '{other}' (expected 1|0|true|false|on|off)")),
    }
}

fn write_sysfs(path: &str, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("write {path}: {e}"))
}

fn read_cpu_freq_mhz() -> Option<i64> {
    let mut sum = 0.0f64;
    let mut cnt = 0usize;
    if let Ok(entries) = glob::glob("/sys/devices/system/cpu/cpufreq/policy*/scaling_cur_freq") {
        for p in entries.flatten() {
            if let Ok(v) = read_text(p).parse::<i64>() {
                sum += v as f64 / 1000.0;
                cnt += 1;
            }
        }
    }
    if cnt > 0 { Some((sum / cnt as f64).round() as i64) } else { None }
}

fn parse_rapl_w(path: &str) -> Option<i64> {
    read_text(path)
        .parse::<i64>()
        .ok()
        .map(|v| (v as f64 / 1_000_000.0).round() as i64)
}

fn update_thp_tmpfiles_text(cur: &str, mode: &str) -> String {
    let cur_trim = cur.trim();
    let re = Regex::new(
        r"(?m)^(w!?\s+/sys/kernel/mm/transparent_hugepage/defrag\s+-\s+-\s+-\s+-\s+).*$",
    )
    .unwrap();
    let next = if re.is_match(cur_trim) {
        re.replace_all(cur_trim, |c: &Captures| format!("{}{mode}", &c[1]))
            .into_owned()
    } else if cur_trim.is_empty() {
        format!("w! /sys/kernel/mm/transparent_hugepage/defrag - - - - {mode}")
    } else {
        format!("w! /sys/kernel/mm/transparent_hugepage/defrag - - - - {mode}\n{cur_trim}")
    };
    format!("{next}\n")
}

fn cmd_status() -> i32 {
    let temp = read_cpu_temp();
    let mut igpu = crate::igpu_stat::sample();
    if igpu.starts_with("--%") {
        thread::sleep(Duration::from_millis(160));
        igpu = crate::igpu_stat::sample();
    }

    let cmdline = read_text("/proc/cmdline");
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    let re_br = Regex::new(r"\[([^\]]+)\]").unwrap();

    let thp_raw = read_text("/sys/kernel/mm/transparent_hugepage/defrag");
    let thp_active = re_br.captures(&thp_raw).map(|c| c[1].to_string()).unwrap_or(thp_raw);
    let sata_raw = read_text("/sys/block/sda/queue/scheduler");
    let sata_sched = re_br.captures(&sata_raw).map(|c| c[1].to_string()).unwrap_or_else(|| "?".into());

    let zram = run_out_success(
        "zramctl",
        &["--noheadings", "--output", "NAME,ALGORITHM,DISKSIZE,DATA,COMPR"],
        5,
    )
    .unwrap_or_default();
    let j_usage = run_out_success("journalctl", &["--disk-usage"], 5).unwrap_or_default();
    let j_size = Regex::new(r"(?:take up|занимают)\s+([0-9.,]+\s*[A-Za-zА-Яа-я]+)")
        .ok()
        .and_then(|re| re.captures(&j_usage))
        .map(|c| c[1].trim().to_string())
        .unwrap_or(j_usage);

    let regdom = run_out_success("iw", &["reg", "get"], 5).unwrap_or_default();
    let reg_code = Regex::new(r"country\s+([A-Z0-9]+):")
        .ok()
        .and_then(|re| re.captures(&regdom))
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "?".into());

    let dns_stat = run_out_success("resolvectl", &["status"], 5).unwrap_or_default();
    let dot_active = dns_stat.contains("+DNSOverTLS");
    let rmem_max_mb = read_text("/proc/sys/net/core/rmem_max")
        .parse::<i64>()
        .ok()
        .map(|v| (v as f64 / (1024.0 * 1024.0)).round() as i64);

    let bt_conf = read_text("/etc/bluetooth/main.conf");
    let bt_fast = bt_conf.lines().any(|raw| {
        let line = raw.split('#').next().unwrap_or("").trim();
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        compact.eq_ignore_ascii_case("FastConnectable=true")
    });
    let (wifi_blocked, bt_blocked) = read_rfkill_states();
    let paccache_timer_active = matches!(
        run_out_with_status("systemctl", &["is-active", "paccache.timer"], 3),
        Some((0, ref s, _)) if s.trim() == "active"
    );
    let cores = glob::glob("/sys/devices/system/cpu/cpufreq/policy*")
        .map(|it| it.flatten().count())
        .unwrap_or(4);
    let no_turbo = read_text("/sys/devices/system/cpu/intel_pstate/no_turbo") == "1";

    let data = json!({
        "cpu": {
            "driver": read_text_or("/sys/devices/system/cpu/cpu0/cpufreq/scaling_driver", "?"),
            "governor": read_text_or("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor", "?"),
            "no_turbo": no_turbo,
            "temp_c": temp.as_ref().map(|(_, t)| (*t * 10.0).round() / 10.0),
            "thermal_zone": temp.map(|(z, _)| z),
            "freq_mhz": read_cpu_freq_mhz(),
            "pl1_w": parse_rapl_w("/sys/class/powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "pl2_w": parse_rapl_w("/sys/class/powercap/intel-rapl:0/constraint_1_power_limit_uw"),
            "load1": (read_load1() * 100.0).round() / 100.0,
            "cores": cores,
            "igpu": igpu,
        },
        "system": {
            "quad9_enabled": Path::new(QUAD9_ON).exists(),
            "dot_active": dot_active,
            "tcp_cc": read_text("/proc/sys/net/ipv4/tcp_congestion_control"),
            "qdisc": read_text("/proc/sys/net/core/default_qdisc"),
            "tcp_slow_start": read_text("/proc/sys/net/ipv4/tcp_slow_start_after_idle"),
            "tcp_mtu_probing": read_text("/proc/sys/net/ipv4/tcp_mtu_probing"),
            "rmem_max_mb": rmem_max_mb,
            "wifi_regdom": reg_code,
            "wifi_powersave": read_text_or("/sys/module/iwlwifi/parameters/power_save", "?"),
            "wifi_blocked": wifi_blocked,
            "bt_blocked": bt_blocked,
            "thp_defrag": thp_active,
            "wm_boost": read_text("/proc/sys/vm/watermark_boost_factor"),
            "compaction": read_text("/proc/sys/vm/compaction_proactiveness"),
            "zram": zram,
            "sata_sched": sata_sched,
            "efi_noruntime": tokens.contains(&"efi=noruntime"),
            "rmi4_device": Path::new("/sys/bus/rmi4/devices/rmi4-00").exists(),
            "nowatchdog": tokens.contains(&"nowatchdog"),
            "zswap_off": tokens.contains(&"zswap.enabled=0"),
            "paccache_active": paccache_timer_active,
            "pkgcache_hook_enabled": Path::new(PKGCACHE_HOOK).is_file(),
            "journal_size": j_size,
            "bt_fast_connect": bt_fast,
            "kernel": run_out("uname", &["-r"]),
        }
    });
    println!("{data}");
    0
}

fn cmd_set_rapl(pl1_s: &str, pl2_s: &str) -> Result<(), String> {
    let pl1_w = pl1_s.parse::<u64>().map_err(|_| "bad pl1")?.clamp(6, 15);
    let pl2_w = pl2_s.parse::<u64>().map_err(|_| "bad pl2")?.clamp(pl1_w, 15);
    let (eff1, eff2) = crate::hw_tune::apply_rapl(pl1_w, pl2_w)?;
    let (u1, u2) = (eff1 * 1_000_000, eff2 * 1_000_000);

    if Path::new(RAPL_UDEV).exists() {
        let mut txt = fs::read_to_string(RAPL_UDEV).map_err(|e| format!("read {RAPL_UDEV}: {e}"))?;
        let r0 = Regex::new(r#"ATTR\{constraint_0_power_limit_uw\}="\d+""#).unwrap();
        let r1 = Regex::new(r#"ATTR\{constraint_1_power_limit_uw\}="\d+""#).unwrap();
        if !r0.is_match(&txt) || !r1.is_match(&txt) {
            return Err(format!("{RAPL_UDEV} missing expected constraint_0/constraint_1 attributes"));
        }
        let s0 = format!(r#"ATTR{{constraint_0_power_limit_uw}}="{u1}""#);
        let s1 = format!(r#"ATTR{{constraint_1_power_limit_uw}}="{u2}""#);
        txt = r0.replace_all(&txt, NoExpand(&s0)).into_owned();
        txt = r1.replace_all(&txt, NoExpand(&s1)).into_owned();
        write_atomic(RAPL_UDEV, format!("{}\n", txt.trim_end_matches('\n')).as_bytes(), Some(0o644))
            .map_err(|e| e.to_string())?;
    }
    let st = Command::new("udevadm")
        .args(["control", "--reload-rules"])
        .status()
        .map_err(|e| format!("udevadm reload-rules: {e}"))?;
    if !st.success() {
        return Err(format!("udevadm control --reload-rules exited {:?}", st.code()));
    }
    println!("RAPL applied: PL1={eff1}W PL2={eff2}W");
    Ok(())
}

fn cmd_set_turbo(val: &str) -> Result<i32, String> {
    let en = match parse_switch(val) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("hp250g6-sys-ctl: {e}");
            return Ok(2);
        }
    };
    let v = if en { "0" } else { "1" };
    let path = "/sys/devices/system/cpu/intel_pstate/no_turbo";
    write_sysfs(path, &format!("{v}\n"))?;
    let actual = read_text(path);
    if actual != v {
        return Err(format!("no_turbo verify mismatch: expected {v}, got {actual}"));
    }
    println!("Turbo Boost={}", if en { "on" } else { "off" });
    Ok(0)
}

fn cmd_set_gov(gov: &str) -> Result<i32, String> {
    if !matches!(gov, "schedutil" | "performance" | "powersave") {
        return Ok(2);
    }
    let entries: Vec<_> = glob::glob("/sys/devices/system/cpu/cpufreq/policy*/scaling_governor")
        .map_err(|e| format!("glob cpufreq policies: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("enumerate cpufreq policies: {e}"))?;
    if entries.is_empty() {
        return Err("no cpufreq policy*/scaling_governor found".into());
    }
    for p in &entries {
        write_sysfs(&p.to_string_lossy(), &format!("{gov}\n"))?;
        let actual = read_text(p);
        if actual != gov {
            return Err(format!(
                "governor verify mismatch on {}: expected {gov}, got {actual}",
                p.display()
            ));
        }
    }
    println!("CPU governor={gov} (policies={})", entries.len());
    Ok(0)
}

fn cmd_set_quad9(val: &str) -> Result<i32, String> {
    let en = match parse_switch(val) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("hp250g6-sys-ctl: {e}");
            return Ok(2);
        }
    };
    let on_exists = Path::new(QUAD9_ON).exists();
    let off_exists = Path::new(QUAD9_OFF).exists();
    if on_exists && off_exists {
        return Err(format!("conflicting state: both {QUAD9_ON} and {QUAD9_OFF} exist"));
    }
    let mut renamed: Option<(&str, &str)> = None;
    if en {
        if !on_exists {
            if off_exists {
                fs::rename(QUAD9_OFF, QUAD9_ON).map_err(|e| e.to_string())?;
                renamed = Some((QUAD9_ON, QUAD9_OFF));
            } else {
                return Err(format!("neither {QUAD9_ON} nor {QUAD9_OFF} exists"));
            }
        }
    } else if on_exists {
        fs::rename(QUAD9_ON, QUAD9_OFF).map_err(|e| e.to_string())?;
        renamed = Some((QUAD9_OFF, QUAD9_ON));
    }

    let st = Command::new("systemctl")
        .args(["restart", "systemd-resolved"])
        .status()
        .map_err(|e| e.to_string())?;
    let active = matches!(
        run_out_with_status("systemctl", &["is-active", "systemd-resolved"], 5),
        Some((0, ref out, _)) if out.trim() == "active"
    );
    if !st.success() || !active {
        if let Some((cur, prev)) = renamed {
            let _ = fs::rename(cur, prev);
            let _ = Command::new("systemctl").args(["restart", "systemd-resolved"]).status();
        }
        return Err("restart systemd-resolved failed (Quad9 state rolled back)".into());
    }
    println!("Quad9 DoT={}", if en { "True" } else { "False" });
    Ok(0)
}

fn cmd_set_thp(mode: &str) -> Result<i32, String> {
    if !matches!(mode, "defer+madvise" | "madvise") {
        return Ok(2);
    }
    write_sysfs("/sys/kernel/mm/transparent_hugepage/defrag", &format!("{mode}\n"))?;
    let cur = match fs::read_to_string(MM_TMPF) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read {MM_TMPF}: {e}")),
    };
    let next = update_thp_tmpfiles_text(&cur, mode);
    write_atomic(MM_TMPF, next.as_bytes(), Some(0o644)).map_err(|e| e.to_string())?;
    println!("THP defrag={mode}");
    Ok(0)
}

fn cmd_set_paccache(val: &str) -> Result<i32, String> {
    let en = match parse_switch(val) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("hp250g6-sys-ctl: {e}");
            return Ok(2);
        }
    };
    let act = if en { "enable" } else { "disable" };
    let st = Command::new("systemctl")
        .args([act, "--now", "paccache.timer"])
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("systemctl paccache.timer failed".into());
    }
    println!("paccache.timer={act}");
    Ok(0)
}

fn cmd_vacuum_journal() -> Result<(), String> {
    let st = Command::new("journalctl")
        .arg("--vacuum-size=20M")
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("journalctl vacuum failed".into());
    }
    Ok(())
}

pub fn run(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        return 2;
    };
    let res: Result<i32, String> = match (cmd, args.len()) {
        ("status", 1) => Ok(cmd_status()),
        ("set-rapl", 3) => cmd_set_rapl(&args[1], &args[2]).map(|_| 0),
        ("set-turbo", 2) => cmd_set_turbo(&args[1]),
        ("set-gov" | "set-governor", 2) => cmd_set_gov(&args[1]),
        ("set-quad9", 2) => cmd_set_quad9(&args[1]),
        ("set-thp", 2) => cmd_set_thp(&args[1]),
        ("set-paccache", 2) => cmd_set_paccache(&args[1]),
        ("vacuum-journal", 1) => cmd_vacuum_journal().map(|_| 0),
        _ => {
            eprintln!("Invalid arguments");
            return 2;
        }
    };
    match res {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hp250g6-sys-ctl: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_switch_strictly() {
        assert!(parse_switch("1").unwrap());
        assert!(parse_switch("on").unwrap());
        assert!(parse_switch("true").unwrap());
        assert!(!parse_switch("0").unwrap());
        assert!(!parse_switch("off").unwrap());
        assert!(!parse_switch("false").unwrap());
        assert!(parse_switch("yes").is_err());
    }

    #[test]
    fn updates_only_defrag_line_in_mm_tmpfiles() {
        let cur = "w! /sys/kernel/mm/transparent_hugepage/defrag - - - - defer+madvise\n\
                   w! /sys/kernel/mm/lru_gen/min_ttl_ms - - - - 1000\n";
        let out = update_thp_tmpfiles_text(cur, "madvise");
        assert!(out.contains("transparent_hugepage/defrag - - - - madvise\n"));
        assert!(out.contains("lru_gen/min_ttl_ms - - - - 1000\n"));
    }
}
