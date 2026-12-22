use chrono::Local;
use hp250_core::util::{flock_file, home_dir, run_out_timeout, which};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::net::ToSocketAddrs;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const REBOOT_PKGS: &[&str] = &[
    "linux",
    "linux-headers",
    "linux-hp250g6",
    "linux-hp250g6-headers",
    "linux-hp250g6-2xz15es",
    "linux-hp250g6-2xz15es-headers",
    "intel-ucode",
    "mesa",
    "gnome-shell",
    "mutter",
    "systemd",
    "systemd-libs",
    "glibc",
];
const PIPEWIRE_PKGS: &[&str] = &[
    "pipewire",
    "libpipewire",
    "pipewire-pulse",
    "pipewire-alsa",
    "pipewire-audio",
    "wireplumber",
];

fn emit(v: Value) {
    println!("{v}");
    let _ = std::io::stdout().flush();
}

fn pkg_needs_reboot(name: &str) -> bool {
    REBOOT_PKGS.contains(&name) || name.starts_with("linux-firmware")
}

fn wait_network(timeout_secs: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(timeout_secs) {
        if ("archlinux.org", 443)
            .to_socket_addrs()
            .map(|mut it| it.next().is_some())
            .unwrap_or(false)
        {
            return true;
        }
        thread::sleep(Duration::from_secs(2));
    }
    false
}

fn parse_update_lines(out: &str) -> Vec<(String, String, String)> {
    let mut res = Vec::new();
    for ln in out.lines() {
        let parts: Vec<&str> = ln.split_whitespace().collect();
        if parts.len() >= 4 && parts[2] == "->" {
            res.push((parts[0].to_string(), parts[1].to_string(), parts[3].to_string()));
        }
    }
    res
}

fn parse_updates(prog: &str, args: &[&str]) -> Vec<(String, String, String)> {
    if which(prog).is_none() {
        return Vec::new();
    }
    let Some(out) = run_out_timeout(prog, args, 90) else {
        return Vec::new();
    };
    parse_update_lines(&out)
}

fn list_pacnew() -> BTreeSet<String> {
    if which("pacdiff").is_none() {
        return BTreeSet::new();
    }
    run_out_timeout("pacdiff", &["-o"], 15)
        .unwrap_or_default()
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn installed_versions() -> BTreeMap<String, String> {
    let out = run_out_timeout("pacman", &["-Q"], 30).unwrap_or_default();
    let mut map = BTreeMap::new();
    for ln in out.lines() {
        let mut it = ln.split_whitespace();
        if let (Some(k), Some(v), None) = (it.next(), it.next(), it.next()) {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn run_logged(prog: &str, args: &[&str], log: &mut File) -> i32 {
    let _ = log.flush();
    let Ok(out_f) = log.try_clone() else { return 1; };
    let Ok(err_f) = log.try_clone() else { return 1; };
    Command::new(prog)
        .args(args)
        .env("CARGO_TARGET_DIR", "/tmp/cargo-target")
        .env("BUILDDIR", "/tmp/makepkg")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_f))
        .stderr(Stdio::from(err_f))
        .status()
        .map(|s| s.code().unwrap_or(1))
        .unwrap_or(1)
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--interactive") {
        let st = Command::new("paru")
            .arg("-Syu")
            .env("CARGO_TARGET_DIR", "/tmp/cargo-target")
            .env("BUILDDIR", "/tmp/makepkg")
            .status();
        return if st.is_ok_and(|s| s.success()) { 0 } else { 1 };
    }

    let mut mode = "auto".to_string();
    let mut aur = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode = args[i + 1].clone();
                i += 2;
            }
            s if s.starts_with("--mode=") => {
                mode = s["--mode=".len()..].to_string();
                i += 1;
            }
            "--aur" if i + 1 < args.len() => {
                aur = args[i + 1] != "0";
                i += 2;
            }
            s if s.starts_with("--aur=") => {
                aur = &s["--aur=".len()..] != "0";
                i += 1;
            }
            "--force" => {
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: hp250-auto-update [--mode auto|check] [--aur 0|1] [--force] [--interactive]");
                return 0;
            }
            other => {
                eprintln!("hp250-auto-update: unknown argument '{other}'");
                return 2;
            }
        }
    }
    if !matches!(mode.as_str(), "auto" | "check") {
        eprintln!("hp250-auto-update: invalid --mode '{mode}' (expected auto|check)");
        return 2;
    }

    let cache_dir = home_dir().join(".cache");
    let _ = fs::create_dir_all(&cache_dir);
    let log_path = cache_dir.join("hp250-updater.log");
    let log_str = log_path.to_string_lossy().into_owned();
    let lock_path = cache_dir.join("hp250-updater.lock");

    let Ok(_lock) = flock_file(&lock_path, true) else {
        emit(json!({ "status": "busy", "log": log_str }));
        return 0;
    };

    if !wait_network(60) {
        emit(json!({ "status": "offline", "log": log_str }));
        return 0;
    }

    let repo_up = parse_updates("checkupdates", &[]);
    let aur_up = if aur && which("paru").is_some() {
        parse_updates("paru", &["-Qua"])
    } else {
        Vec::new()
    };

    let mut planned = Vec::new();
    planned.extend(repo_up.iter().cloned());
    planned.extend(aur_up.iter().cloned());

    if planned.is_empty() {
        emit(json!({
            "status": "up_to_date",
            "count": 0,
            "packages": [],
            "needs_reboot": false,
            "pacnew": [],
            "log": log_str,
        }));
        return 0;
    }

    let planned_list: Vec<String> = planned
        .iter()
        .map(|(p, o, n)| format!("{p} {o} → {n}"))
        .collect();
    let planned_reboot = planned.iter().any(|(p, _, _)| pkg_needs_reboot(p));

    if mode == "check" {
        emit(json!({
            "status": "available",
            "count": planned_list.len(),
            "packages": planned_list,
            "needs_reboot": planned_reboot,
            "pacnew": [],
            "log": log_str,
        }));
        return 0;
    }

    let before = installed_versions();
    let pacnew_before = list_pacnew();
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut errors = Vec::new();

    if let Ok(mut lf) = File::create(&log_path) {
        let fmt_names = |v: &[(String, String, String)]| -> String {
            if v.is_empty() { "none".into() } else { v.iter().map(|x| x.0.as_str()).collect::<Vec<_>>().join(", ") }
        };
        let _ = writeln!(lf, "=== HP 250 G6 Auto-Update ({ts}) ===");
        let _ = writeln!(lf, "Planned repo ({}): {}", repo_up.len(), fmt_names(&repo_up));
        let _ = writeln!(lf, "Planned AUR  ({}): {}\n", aur_up.len(), fmt_names(&aur_up));

        if !repo_up.is_empty() {
            let pac_args = ["-n", "pacman", "-Syu", "--noconfirm"];
            let _ = writeln!(lf, ">>> sudo {}", pac_args.join(" "));
            let rc = run_logged("sudo", &pac_args, &mut lf);
            if rc != 0 {
                errors.push(format!("pacman exited with code {rc}"));
            }
        }
        if !aur_up.is_empty() && errors.is_empty() {
            let _ = writeln!(lf, "\n>>> paru -Sua --noconfirm --skipreview --removemake --cleanafter");
            let rc = run_logged(
                "paru",
                &["-Sua", "--noconfirm", "--skipreview", "--removemake", "--cleanafter"],
                &mut lf,
            );
            if rc != 0 {
                errors.push(format!("paru exited with code {rc}"));
            }
        }
        let _ = writeln!(lf, "\n=== Finished ({}) ===", Local::now().format("%H:%M:%S"));
    } else {
        errors.push("cannot open log file".into());
    }

    let after = installed_versions();
    let pacnew_after = list_pacnew();
    let new_pacnew: Vec<String> = pacnew_after.difference(&pacnew_before).cloned().collect();

    let mut updated = Vec::new();
    let mut updated_names = BTreeSet::new();
    for (pkg, new_v) in &after {
        match before.get(pkg) {
            None => {
                updated.push(format!("+{pkg} {new_v}"));
                updated_names.insert(pkg.clone());
            }
            Some(old_v) if old_v != new_v => {
                updated.push(format!("{pkg} {old_v} → {new_v}"));
                updated_names.insert(pkg.clone());
            }
            _ => {}
        }
    }

    let need_pw_restart = updated_names.iter().any(|p| PIPEWIRE_PKGS.contains(&p.as_str()));
    if errors.is_empty() && need_pw_restart {
        let _ = Command::new("systemctl")
            .args(["--user", "restart", "pipewire", "pipewire-pulse", "wireplumber"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let needs_reboot = updated_names.iter().any(|p| pkg_needs_reboot(p));
    if !errors.is_empty() {
        emit(json!({
            "status": "error",
            "count": updated.len(),
            "packages": updated,
            "needs_reboot": needs_reboot,
            "pacnew": new_pacnew,
            "error": errors.join("; "),
            "log": log_str,
        }));
    } else if updated.is_empty() {
        emit(json!({
            "status": "up_to_date",
            "count": 0,
            "packages": [],
            "needs_reboot": false,
            "pacnew": new_pacnew,
            "log": log_str,
        }));
    } else {
        emit(json!({
            "status": "updated",
            "count": updated.len(),
            "packages": updated,
            "needs_reboot": needs_reboot,
            "pacnew": new_pacnew,
            "log": log_str,
        }));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_checkupdates_arrow_format() {
        let raw = "zen-twilight-bin 1.28t.2026.12.19-1 -> 1.28t.2026.12.21-1\nnoise line\n";
        assert_eq!(
            parse_update_lines(raw),
            vec![(
                "zen-twilight-bin".into(),
                "1.28t.2026.12.19-1".into(),
                "1.28t.2026.12.21-1".into()
            )]
        );
    }

    #[test]
    fn detects_reboot_pkgs_for_hp250() {
        assert!(pkg_needs_reboot("linux-hp250g6"));
        assert!(pkg_needs_reboot("linux-hp250g6-2xz15es"));
        assert!(pkg_needs_reboot("linux-firmware-intel"));
        assert!(!pkg_needs_reboot("zen-twilight-bin"));
    }
}
