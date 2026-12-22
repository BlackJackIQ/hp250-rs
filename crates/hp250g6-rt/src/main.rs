mod coredump;
mod early;
mod hw_tune;
mod igpu_stat;
mod sys_ctl;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }
    let mut all_args = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let argv0 = all_args.next().unwrap_or_default();
    let rest: Vec<String> = all_args.collect();
    let bin = Path::new(&argv0).file_name().and_then(|s| s.to_str()).unwrap_or("hp250g6-rt");

    let (cmd, args): (&str, &[String]) = if bin == "hp250g6-rt" {
        if rest.is_empty() {
            println!("hp250g6-rt {} (coredump, early, hw-tune, igpu-stat, sys-ctl)", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        (rest[0].as_str(), &rest[1..])
    } else {
        (bin, &rest[..])
    };

    let code = match cmd {
        "--version" | "-V" | "version" => { println!("hp250g6-rt {}", env!("CARGO_PKG_VERSION")); 0 }
        "hp250g6-coredump" | "coredump" => coredump::run(args),
        "hp250g6-early" | "early" => early::run(args),
        "hp250g6-hw-tune" | "hw-tune" => hw_tune::run(args),
        "hp250g6-igpu-stat" | "igpu-stat" => igpu_stat::run(args),
        "hp250g6-sys-ctl" | "sys-ctl" => sys_ctl::run(args),
        other => { eprintln!("hp250g6-rt: unknown applet '{other}'"); 2 }
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}
