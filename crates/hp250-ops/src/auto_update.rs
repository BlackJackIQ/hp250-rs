use chrono::Local;
use hp250_core::util::{
    CmdOutput, DEFAULT_MAX_CMD_BYTES, flock_file, home_dir, run_cmd_bounded, run_out_timeout, which,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::ToSocketAddrs;
use std::path::Path;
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

/// sudo arguments that move a pacman transaction into its own system unit, outside the
/// gnome-shell cgroup: PID1 SIGKILLs everything left in user@.service on logout/reboot.
/// pacman dies on SIGTERM, hence the no-op KillSignal: shutdown waits for it to finish.
/// KillMode=mixed drops leftovers (e.g. gpg-agent) as soon as pacman itself exits.
const PACMAN_UNIT_SUDO_ARGS: &[&str] = &[
    "-n",
    "systemd-run",
    "--quiet",
    "--collect",
    "--wait",
    "--pipe",
    "--setenv=HOME=/root",
    "--property=KillMode=mixed",
    "--property=KillSignal=SIGCONT",
    "--property=TimeoutStopSec=15min",
    "--",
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

type Updates = Vec<(String, String, String)>;

/// `nothing_rc` is the exit code the tool uses for "no updates":
/// 2 for checkupdates (1 = fetch failed), 1 for `paru -Qua` (errors go to stderr).
fn classify_updates(prog: &str, nothing_rc: i32, out: &CmdOutput) -> Result<Updates, String> {
    let has_error = out.stderr.lines().any(|l| l.trim_start().starts_with("error:"));
    if out.code == 0 || (out.code == nothing_rc && !has_error) {
        return Ok(parse_update_lines(&out.stdout));
    }
    let msg = out.stderr.trim();
    Err(if msg.is_empty() {
        format!("{prog} exited with code {}", out.code)
    } else {
        format!("{prog} exited with code {}: {msg}", out.code)
    })
}

fn parse_updates(prog: &str, args: &[&str], nothing_rc: i32) -> Result<Updates, String> {
    if which(prog).is_none() {
        return Err(format!("{prog} not found"));
    }
    let out = run_cmd_bounded(prog, args, 90, DEFAULT_MAX_CMD_BYTES)?;
    classify_updates(prog, nothing_rc, &out)
}

fn emit_check_error(log_path: &Path, log_str: &str, err: &str) {
    if let Ok(mut lf) = OpenOptions::new().create(true).append(true).open(log_path) {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(lf, "\n=== Update check failed ({ts}) ===\n{err}");
    }
    emit(json!({
        "status": "error",
        "count": 0,
        "packages": [],
        "needs_reboot": false,
        "pacnew": [],
        "error": err,
        "log": log_str,
    }));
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

    let repo_up = match parse_updates("checkupdates", &[], 2) {
        Ok(v) => v,
        Err(e) => {
            emit_check_error(&log_path, &log_str, &e);
            return 0;
        }
    };
    // An AUR outage must not hold back repo updates: it is reported after them.
    let (aur_up, aur_err) = if aur && which("paru").is_some() {
        match parse_updates("paru", &["-Qua"], 1) {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        }
    } else {
        (Vec::new(), None)
    };

    let mut planned = Vec::new();
    planned.extend(repo_up.iter().cloned());
    planned.extend(aur_up.iter().cloned());

    if planned.is_empty() {
        if let Some(e) = &aur_err {
            emit_check_error(&log_path, &log_str, e);
            return 0;
        }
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
            let mut pac_args = PACMAN_UNIT_SUDO_ARGS.to_vec();
            pac_args.extend(["pacman", "-Syu", "--noconfirm"]);
            let _ = writeln!(lf, ">>> sudo {}", pac_args.join(" "));
            let rc = run_logged("sudo", &pac_args, &mut lf);
            if rc != 0 {
                errors.push(format!("pacman exited with code {rc}"));
            }
        }
        if !aur_up.is_empty() && errors.is_empty() {
            // paru runs `sudo <sudoflags> pacman ...`: builds stay in the session and may be
            // interrupted, only the pacman transactions get their own unit.
            let sudo_flags = PACMAN_UNIT_SUDO_ARGS.join(" ");
            let paru_args = [
                "-Sua",
                "--noconfirm",
                "--skipreview",
                "--removemake",
                "--cleanafter",
                "--sudoflags",
                &sudo_flags,
            ];
            let _ = writeln!(lf, "\n>>> paru {}", paru_args.join(" "));
            let rc = run_logged("paru", &paru_args, &mut lf);
            if rc != 0 {
                errors.push(format!("paru exited with code {rc}"));
            }
        }
        if let Some(e) = &aur_err {
            let _ = writeln!(lf, "\nAUR check failed: {e}");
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

    if let Some(e) = aur_err {
        errors.push(e);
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

    fn out(code: i32, stdout: &str, stderr: &str) -> CmdOutput {
        CmdOutput { code, stdout: stdout.into(), stderr: stderr.into() }
    }

    #[test]
    fn failed_check_is_not_reported_as_up_to_date() {
        // checkupdates: 0 = list, 2 = nothing, 1 = fetch failed
        let ok = out(0, "mesa 1-1 -> 2-1\n", "");
        assert_eq!(classify_updates("checkupdates", 2, &ok).unwrap().len(), 1);
        assert!(classify_updates("checkupdates", 2, &out(2, "", "")).unwrap().is_empty());
        let err = classify_updates("checkupdates", 2, &out(1, "", "==> ERROR: Cannot fetch updates\n"));
        assert!(err.unwrap_err().contains("Cannot fetch updates"));
        // paru -Qua: 1 = nothing unless it printed an error
        assert!(classify_updates("paru", 1, &out(1, "", "")).unwrap().is_empty());
        assert!(classify_updates("paru", 1, &out(1, "", "warning: x not in AUR\n")).is_ok());
        assert!(classify_updates("paru", 1, &out(1, "", "error: failed to query AUR\n")).is_err());
        assert!(parse_updates("hp250-no-such-tool", &[], 2).is_err());
    }

    #[test]
    fn pacman_runs_in_its_own_unit_and_survives_sigterm() {
        for need in ["systemd-run", "--wait", "--property=KillMode=mixed", "--property=KillSignal=SIGCONT"] {
            assert!(PACMAN_UNIT_SUDO_ARGS.contains(&need), "missing {need}");
        }
        assert_eq!(PACMAN_UNIT_SUDO_ARGS.last(), Some(&"--"));
        // paru splits --sudoflags on whitespace
        assert!(PACMAN_UNIT_SUDO_ARGS.iter().all(|a| !a.contains(char::is_whitespace)));
    }

    #[test]
    fn detects_reboot_pkgs_for_hp250() {
        assert!(pkg_needs_reboot("linux-hp250g6"));
        assert!(pkg_needs_reboot("linux-hp250g6-2xz15es"));
        assert!(pkg_needs_reboot("linux-firmware-intel"));
        assert!(!pkg_needs_reboot("zen-twilight-bin"));
    }
}
