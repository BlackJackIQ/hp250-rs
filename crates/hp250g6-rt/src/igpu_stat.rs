use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

fn read_u64(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn check_i915_card(idx: u32) -> Option<String> {
    let uevent = format!("/sys/class/drm/card{idx}/device/uevent");
    let text = fs::read_to_string(uevent).ok()?;
    if text.contains("DRIVER=i915") {
        Some(format!("/sys/class/drm/card{idx}"))
    } else {
        None
    }
}

fn find_i915_card() -> String {
    for idx in 0..8 {
        if let Some(c) = check_i915_card(idx) {
            return c;
        }
    }
    "/sys/class/drm/card0".into()
}

fn check_uncore_domain(idx: u32) -> Option<String> {
    let name_path = format!("/sys/class/powercap/intel-rapl:0:{idx}/name");
    let text = fs::read_to_string(name_path).ok()?;
    if text.starts_with("uncore") {
        Some(format!("/sys/class/powercap/intel-rapl:0:{idx}/energy_uj"))
    } else {
        None
    }
}

fn find_uncore_energy() -> Option<String> {
    if let Some(p) = check_uncore_domain(1) {
        return Some(p);
    }
    for idx in 0..4 {
        if idx == 1 {
            continue;
        }
        if let Some(p) = check_uncore_domain(idx) {
            return Some(p);
        }
    }
    None
}

fn now_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

fn write_state(path: &str, data: &str) -> bool {
    let tmp = format!("{path}.tmp.{}", std::process::id());
    let _ = fs::remove_file(&tmp);
    let res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data.as_bytes()))
        .and_then(|_| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn format_line(busy: i32, freq: Option<u64>, dw: i32) -> String {
    match (busy >= 0, freq, dw >= 0) {
        (true, Some(f), true) => format!("{busy:2}% {f:4}MHz {:2}.{}W", dw / 10, dw % 10),
        (true, Some(f), false) => format!("{busy:2}% {f:4}MHz"),
        (false, Some(f), _) => format!("--% {f:4}MHz"),
        _ => "--".into(),
    }
}

pub fn sample() -> String {
    let card = find_i915_card();
    let rc6_path = format!("{card}/gt/gt0/rc6_residency_ms");
    let freq_path = format!("{card}/gt_act_freq_mhz");
    let pwr_path = find_uncore_energy();

    let rc6_opt = read_u64(&rc6_path);
    let freq_opt = read_u64(&freq_path);
    let eng_opt = pwr_path.as_deref().and_then(read_u64);
    let rc6 = rc6_opt.unwrap_or(0);
    let eng = eng_opt.unwrap_or(0);
    let t = now_ms();

    let uid = unsafe { libc::getuid() };
    let state_shm = format!("/dev/shm/hp250g6_igpu_{uid}.state");
    let state_tmp = format!("/tmp/hp250g6_igpu_{uid}.state");

    let (state_text, use_tmp) = match fs::read_to_string(&state_shm) {
        Ok(s) if !s.is_empty() => (Some(s), false),
        _ => match fs::read_to_string(&state_tmp) {
            Ok(s) if !s.is_empty() => (Some(s), true),
            _ => (None, false),
        },
    };

    let mut prev_t = 0u64;
    let mut prev_rc6 = 0u64;
    let mut prev_eng = 0u64;
    let mut prev_busy = -1i32;
    let mut prev_dw = -1i32;

    if let Some(s) = state_text {
        let mut it = s.split_whitespace();
        if let (Some(a), Some(b), Some(c)) = (it.next(), it.next(), it.next())
            && let (Ok(pt), Ok(pr), Ok(pe)) = (a.parse::<u64>(), b.parse::<u64>(), c.parse::<u64>())
            {
                prev_t = pt;
                prev_rc6 = pr;
                prev_eng = pe;
                if let Some(d) = it.next().and_then(|v| v.parse::<i32>().ok()) {
                    prev_busy = d;
                }
                if let Some(e) = it.next().and_then(|v| v.parse::<i32>().ok()) {
                    prev_dw = e;
                }
            }
    }

    let mut busy = prev_busy;
    let mut dw = prev_dw;
    let dt = if prev_t > 0 && t > prev_t {
        t - prev_t
    } else {
        0
    };

    if dt >= 150 || prev_t == 0 || t < prev_t {
        if dt >= 150 {
            if rc6_opt.is_some() && rc6 >= prev_rc6 {
                let drc6 = rc6 - prev_rc6;
                let b = 100i64 - ((drc6.saturating_mul(100) + dt / 2) / dt) as i64;
                busy = b.clamp(0, 100) as i32;
            }
            if eng_opt.is_some() {
                if eng >= prev_eng {
                    let deng = eng - prev_eng;
                    let denom = dt.saturating_mul(100);
                    let d = ((deng + denom / 2) / denom).min(999);
                    dw = d as i32;
                } else {
                    dw = -1;
                }
            }
        }
        let out = format!("{t} {rc6} {eng} {busy} {dw}\n");
        let primary = if use_tmp { &state_tmp } else { &state_shm };
        if !write_state(primary, &out) && !use_tmp {
            let _ = write_state(&state_tmp, &out);
        }
    }

    format_line(busy, freq_opt, dw)
}

pub fn run(_args: &[String]) -> i32 {
    println!("{}", sample());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_igpu_lines() {
        assert_eq!(format_line(0, Some(350), 2), " 0%  350MHz  0.2W");
        assert_eq!(format_line(47, Some(1150), 125), "47% 1150MHz 12.5W");
        assert_eq!(format_line(5, Some(450), -1), " 5%  450MHz");
        assert_eq!(format_line(-1, Some(350), -1), "--%  350MHz");
        assert_eq!(format_line(-1, None, -1), "--");
    }
}
