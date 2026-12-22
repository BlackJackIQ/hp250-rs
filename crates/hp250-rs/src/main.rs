use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

fn target_bin(cmd: &str) -> Option<&'static str> {
    match cmd {
        "hp250-coredump" | "coredump"
        | "hp250-early" | "early"
        | "hp250-hw-tune" | "hw-tune"
        | "hp250-igpu-stat" | "igpu-stat"
        | "hp250-sys-ctl" | "sys-ctl" => Some("/usr/local/bin/hp250-rt"),

        "hp250-auto-update" | "auto-update"
        | "hp250-health" | "health"
        | "hp250-why" | "why" | "witr" => Some("/usr/local/bin/hp250-ops"),

        _ => None,
    }
}

fn main() -> ExitCode {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }
    let mut all_args = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let argv0 = all_args.next().unwrap_or_default();
    let rest: Vec<String> = all_args.collect();
    let bin = Path::new(&argv0).file_name().and_then(|s| s.to_str()).unwrap_or("hp250-rs");

    let (cmd, args): (&str, &[String]) = if bin == "hp250-rs" {
        if rest.is_empty() {
            println!("hp250-rs {} (workspace router -> hp250-rt, hp250-ops)", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        (rest[0].as_str(), &rest[1..])
    } else {
        (bin, &rest[..])
    };

    if matches!(cmd, "--version" | "-V" | "version") {
        println!("hp250-rs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let Some(target) = target_bin(cmd) else {
        eprintln!("hp250-rs: unknown applet '{cmd}'");
        return ExitCode::from(2);
    };
    let err = Command::new(target).arg(cmd).args(args).exec();
    eprintln!("hp250-rs: failed to exec {target}: {err}");
    ExitCode::from(127)
}
