use serde::Serialize;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const RAPL_PKG_DIR: &str = "/sys/class/powercap/intel-rapl:0";
pub const RAPL_LIMIT_UW: u64 = 15_000_000;
pub const BACKLIGHT_DEV: &str = "intel_backlight";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysctlEntry {
    pub key: String,
    pub val: String,
    pub ignore_errors: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RaplInfo {
    pub pl1_uw: Option<u64>,
    pub pl2_uw: Option<u64>,
    pub energy_uj: Option<u64>,
    pub max_energy_uj: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CpuFreqState {
    pub driver: String,
    pub governor: String,
    pub no_turbo: Option<bool>,
    pub avg_mhz: Option<u32>,
    pub cores: usize,
}

pub fn read_trimmed(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

pub fn read_u64(path: &Path) -> io::Result<u64> {
    read_trimmed(path)?
        .parse::<u64>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn read_i64(path: &Path) -> io::Result<i64> {
    read_trimmed(path)?
        .parse::<i64>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn write_str_atomic(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

pub fn parse_sysctl_line(raw: &str) -> Option<SysctlEntry> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (ignore_errors, rest) = if let Some(stripped) = line.strip_prefix('-') {
        (true, stripped.trim_start())
    } else {
        (false, line)
    };
    let (k, v) = rest.split_once('=')?;
    let key = k.trim().replace('.', "/");
    let val = v.trim().to_string();
    if key.is_empty() {
        return None;
    }
    Some(SysctlEntry {
        key,
        val,
        ignore_errors,
    })
}

pub fn find_cpu_thermal_zone(sys_thermal_root: &Path) -> Option<(String, PathBuf, i64)> {
    let mut zones: Vec<(u32, String, PathBuf)> = Vec::new();
    let entries = fs::read_dir(sys_thermal_root).ok()?;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(num_s) = name.strip_prefix("thermal_zone")
            && let Ok(num) = num_s.parse::<u32>()
        {
            zones.push((num, name, e.path()));
        }
    }
    zones.sort_by_key(|z| z.0);

    let mut fallback: Option<(String, PathBuf, i64)> = None;
    for (_, name, dir) in zones {
        let Ok(ztype) = read_trimmed(&dir.join("type")) else {
            continue;
        };
        let temp_path = dir.join("temp");
        let Ok(mc) = read_i64(&temp_path) else {
            continue;
        };
        if ztype == "x86_pkg_temp" {
            return Some((name, temp_path, mc));
        }
        if ztype == "TCPU" && fallback.is_none() {
            fallback = Some((name, temp_path, mc));
        }
    }
    fallback
}

pub fn read_cpu_temp() -> Option<(String, f64)> {
    let (zone, _, mc) = find_cpu_thermal_zone(Path::new("/sys/class/thermal"))?;
    Some((zone, (mc as f64) / 1000.0))
}

pub fn read_rapl_info() -> RaplInfo {
    let root = Path::new(RAPL_PKG_DIR);
    RaplInfo {
        pl1_uw: read_u64(&root.join("constraint_0_power_limit_uw")).ok(),
        pl2_uw: read_u64(&root.join("constraint_1_power_limit_uw")).ok(),
        energy_uj: read_u64(&root.join("energy_uj")).ok(),
        max_energy_uj: read_u64(&root.join("max_energy_range_uj")).ok(),
    }
}

pub fn read_cpufreq_state() -> CpuFreqState {
    let base = Path::new("/sys/devices/system/cpu/cpufreq");
    let driver = read_trimmed(&base.join("policy0/scaling_driver")).unwrap_or_else(|_| "unknown".into());
    let governor = read_trimmed(&base.join("policy0/scaling_governor")).unwrap_or_else(|_| "unknown".into());
    let no_turbo = read_u64(Path::new("/sys/devices/system/cpu/intel_pstate/no_turbo"))
        .ok()
        .map(|v| v != 0);

    let mut sum_khz = 0u64;
    let mut cores = 0usize;
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("policy")
                && let Ok(khz) = read_u64(&e.path().join("scaling_cur_freq"))
            {
                sum_khz += khz;
                cores += 1;
            }
        }
    }
    let avg_mhz = if cores > 0 {
        Some((sum_khz / (cores as u64) / 1000) as u32)
    } else {
        None
    };

    CpuFreqState {
        driver,
        governor,
        no_turbo,
        avg_mhz,
        cores,
    }
}

pub fn read_load1() -> f64 {
    read_trimmed(Path::new("/proc/loadavg"))
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

pub fn read_rfkill_states() -> (Option<bool>, Option<bool>) {
    let mut wifi_blocked = None;
    let mut bt_blocked = None;
    if let Ok(rd) = fs::read_dir("/sys/class/rfkill") {
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ty) = read_trimmed(&p.join("type")) else {
                continue;
            };
            let soft = read_u64(&p.join("soft")).unwrap_or(0) != 0;
            let hard = read_u64(&p.join("hard")).unwrap_or(0) != 0;
            let blocked = soft || hard;
            match ty.as_str() {
                "wlan" => wifi_blocked = Some(blocked),
                "bluetooth" => bt_blocked = Some(blocked),
                _ => {}
            }
        }
    }
    (wifi_blocked, bt_blocked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn thermal_zone_prefers_x86_pkg_temp_and_skips_int3400() {
        let dir = tempdir().unwrap();
        for (idx, ty, temp) in [
            (0, "acpitz", "26800"),
            (2, "x86_pkg_temp", "41500"),
            (3, "INT3400 Thermal", "20000"),
            (4, "TCPU", "39000"),
        ] {
            let z = dir.path().join(format!("thermal_zone{idx}"));
            fs::create_dir_all(&z).unwrap();
            fs::write(z.join("type"), format!("{ty}\n")).unwrap();
            fs::write(z.join("temp"), format!("{temp}\n")).unwrap();
        }
        let (zone, _, mc) = find_cpu_thermal_zone(dir.path()).unwrap();
        assert_eq!(zone, "thermal_zone2");
        assert_eq!(mc, 41500);
    }

    #[test]
    fn thermal_zone_falls_back_to_tcpu() {
        let dir = tempdir().unwrap();
        for (idx, ty, temp) in [
            (0, "acpitz", "26800"),
            (3, "INT3400 Thermal", "20000"),
            (4, "TCPU", "43000"),
        ] {
            let z = dir.path().join(format!("thermal_zone{idx}"));
            fs::create_dir_all(&z).unwrap();
            fs::write(z.join("type"), format!("{ty}\n")).unwrap();
            fs::write(z.join("temp"), format!("{temp}\n")).unwrap();
        }
        let (zone, _, mc) = find_cpu_thermal_zone(dir.path()).unwrap();
        assert_eq!(zone, "thermal_zone4");
        assert_eq!(mc, 43000);
    }

    #[test]
    fn parse_sysctl_handles_dash_and_comments() {
        assert_eq!(parse_sysctl_line("# comment"), None);
        assert_eq!(parse_sysctl_line("  ; semi"), None);
        assert_eq!(parse_sysctl_line("   "), None);
        let e = parse_sysctl_line("-net.core.default_qdisc = fq").unwrap();
        assert!(e.ignore_errors);
        assert_eq!(e.key, "net/core/default_qdisc");
        assert_eq!(e.val, "fq");

        let e2 = parse_sysctl_line("vm.swappiness=100").unwrap();
        assert!(!e2.ignore_errors);
        assert_eq!(e2.key, "vm/swappiness");
        assert_eq!(e2.val, "100");
    }

    #[test]
    fn atomic_write_roundtrip() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("sub/state");
        write_str_atomic(&p, "9600\n").unwrap();
        assert_eq!(read_trimmed(&p).unwrap(), "9600");
    }
}
