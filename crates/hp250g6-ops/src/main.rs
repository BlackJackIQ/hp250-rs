mod auto_update;
mod health;
mod why;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }
    let mut all_args = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let argv0 = all_args.next().unwrap_or_default();
    let rest: Vec<String> = all_args.collect();
    let bin = Path::new(&argv0).file_name().and_then(|s| s.to_str()).unwrap_or("hp250g6-ops");

    let (cmd, args): (&str, &[String]) = if bin == "hp250g6-ops" {
        if rest.is_empty() {
            println!("hp250g6-ops {} (auto-update, health, why, witr)", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        (rest[0].as_str(), &rest[1..])
    } else {
        (bin, &rest[..])
    };

    let code = match cmd {
        "--version" | "-V" | "version" => { println!("hp250g6-ops {}", env!("CARGO_PKG_VERSION")); 0 }
        "hp250g6-auto-update" | "auto-update" => auto_update::run(args),
        "hp250g6-health" | "health" => health::run(args),
        "hp250g6-why" | "why" | "witr" => why::run(args),
        other => { eprintln!("hp250g6-ops: unknown applet '{other}'"); 2 }
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}
