use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SocketBind {
    pub proto: String,
    pub addr: String,
    pub port: u16,
    pub state: String,
    pub is_public: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcNode {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub state: char,
    pub uid: u32,
    pub user: String,
    pub rss_mib: f64,
    pub start_secs: u64,
    pub unit: Option<String>,
    pub exe: Option<String>,
    pub cwd: Option<String>,
    pub cmdline: String,
    pub sockets: Vec<SocketBind>,
    pub warnings: Vec<String>,
}

pub fn parse_proc_stat(stat_line: &str) -> Option<(u32, String, char, u32, u64)> {
    let lpar = stat_line.find('(')?;
    let rpar = stat_line.rfind(')')?;
    if rpar <= lpar {
        return None;
    }
    let pid = stat_line[..lpar].trim().parse::<u32>().ok()?;
    let comm = stat_line[lpar + 1..rpar].to_string();
    let fields: Vec<&str> = stat_line[rpar + 1..].split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    let starttime = fields.get(19)?.parse::<u64>().ok()?;
    Some((pid, comm, state, ppid, starttime))
}

pub fn extract_systemd_unit(cgroup_txt: &str) -> Option<String> {
    for line in cgroup_txt.lines() {
        let Some((_, path)) = line.split_once("::") else {
            continue;
        };
        for seg in path.split('/').rev() {
            if seg.ends_with(".service") || seg.ends_with(".scope") {
                return Some(seg.to_string());
            }
        }
    }
    None
}

pub fn parse_hex_socket_addr(hex_ip_port: &str) -> Option<(String, u16, bool)> {
    let (ip_hex, port_hex) = hex_ip_port.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    let addr = match ip_hex.len() {
        8 => {
            let v = u32::from_str_radix(ip_hex, 16).ok()?;
            Ipv4Addr::from(v.to_le_bytes()).to_string()
        }
        32 => {
            let mut bytes = [0u8; 16];
            for i in 0..4 {
                let chunk = u32::from_str_radix(&ip_hex[i * 8..(i + 1) * 8], 16).ok()?;
                bytes[i * 4..(i + 1) * 4].copy_from_slice(&chunk.to_le_bytes());
            }
            Ipv6Addr::from(bytes).to_string()
        }
        _ => return None,
    };
    let is_public = addr == "0.0.0.0" || addr == "::";
    Some((addr, port, is_public))
}

fn collect_socket_map() -> HashMap<u64, SocketBind> {
    let mut map = HashMap::new();
    let sources = [
        ("tcp", "/proc/net/tcp"),
        ("tcp6", "/proc/net/tcp6"),
        ("udp", "/proc/net/udp"),
        ("udp6", "/proc/net/udp6"),
    ];
    for (proto, path) in sources {
        let Ok(txt) = fs::read_to_string(path) else {
            continue;
        };
        for line in txt.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            let st_hex = cols[3];
            let state = match (proto.starts_with("tcp"), st_hex) {
                (true, "0A") => "LISTEN",
                (true, "01") => "ESTAB",
                (false, "07") => "UNCONN",
                (false, "01") => "ESTAB",
                _ => continue,
            };
            let Ok(inode) = cols[9].parse::<u64>() else {
                continue;
            };
            if inode == 0 {
                continue;
            }
            if let Some((addr, port, is_public)) = parse_hex_socket_addr(cols[1]) {
                map.insert(
                    inode,
                    SocketBind {
                        proto: proto.to_string(),
                        addr,
                        port,
                        state: state.to_string(),
                        is_public,
                    },
                );
            }
        }
    }
    map
}

static PASSWD_MAP: LazyLock<HashMap<u32, String>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    if let Ok(pw) = fs::read_to_string("/etc/passwd") {
        for l in pw.lines() {
            let mut it = l.split(':');
            if let (Some(name), Some(_), Some(u)) = (it.next(), it.next(), it.next())
                && let Ok(uid) = u.parse::<u32>()
            {
                map.entry(uid).or_insert_with(|| name.to_string());
            }
        }
    }
    map
});

fn uid_to_name(uid: u32) -> String {
    PASSWD_MAP
        .get(&uid)
        .cloned()
        .unwrap_or_else(|| uid.to_string())
}

fn read_boot_and_hz() -> (u64, u64) {
    let btime = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("btime "))
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    (btime, hz)
}

fn read_proc_node(
    pid: u32,
    btime: u64,
    hz: u64,
    sock_map: &HashMap<u64, SocketBind>,
) -> Option<ProcNode> {
    let pdir = Path::new("/proc").join(pid.to_string());
    let stat_txt = fs::read_to_string(pdir.join("stat")).ok()?;
    let (_, comm, state, ppid, start_ticks) = parse_proc_stat(&stat_txt)?;

    let cmdline = fs::read(pdir.join("cmdline"))
        .ok()
        .map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("[{comm}]"));

    let status_txt = fs::read_to_string(pdir.join("status")).ok()?;
    let uid = status_txt
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse::<u32>().ok())?;
    let rss_kb = status_txt
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);

    let unit = fs::read_to_string(pdir.join("cgroup"))
        .ok()
        .and_then(|c| extract_systemd_unit(&c));
    let exe = fs::read_link(pdir.join("exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let cwd = fs::read_link(pdir.join("cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    let mut sockets = Vec::new();
    if let Ok(fds) = fs::read_dir(pdir.join("fd")) {
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                let s = target.to_string_lossy();
                if let Some(ino_s) = s.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']'))
                    && let Ok(ino) = ino_s.parse::<u64>()
                    && let Some(sb) = sock_map.get(&ino)
                    && !sockets.contains(sb)
                {
                    sockets.push(sb.clone());
                }
            }
        }
    }
    sockets.sort_by_key(|s| (s.port, s.proto.clone()));

    let mut warnings = Vec::new();
    if uid == 0 && pid != 1 {
        warnings.push("running as root (uid=0)".to_string());
    }
    if let Some(ref e) = exe
        && e.ends_with(" (deleted)")
    {
        warnings.push("executable was replaced/deleted on disk".to_string());
    }
    for sb in &sockets {
        if sb.is_public && (sb.state == "LISTEN" || sb.state == "UNCONN") {
            warnings.push(format!("public bind {}:{} ({})", sb.addr, sb.port, sb.proto));
        }
    }

    Some(ProcNode {
        pid,
        ppid,
        comm,
        state,
        uid,
        user: uid_to_name(uid),
        rss_mib: rss_kb / 1024.0,
        start_secs: btime + (start_ticks / hz),
        unit,
        exe,
        cwd,
        cmdline,
        sockets,
        warnings,
    })
}

fn find_all_pids() -> Vec<u32> {
    let self_pid = std::process::id();
    let parent_pid = unsafe { libc::getppid() } as u32;
    let skip_parent = fs::read(format!("/proc/{parent_pid}/cmdline"))
        .ok()
        .map(|raw| {
            let s = String::from_utf8_lossy(&raw);
            s.contains("hp250g6-why") || s.contains("witr") || (s.contains("hp250g6-ops") && s.contains("why"))
        })
        .unwrap_or(false);
    let mut pids = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for ent in rd.flatten() {
            if let Ok(pid) = ent.file_name().to_string_lossy().parse::<u32>()
                && pid != self_pid
                && !(skip_parent && pid == parent_pid)
            {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids
}

fn build_chain(
    target_pid: u32,
    btime: u64,
    hz: u64,
    sock_map: &HashMap<u64, SocketBind>,
) -> Vec<ProcNode> {
    let mut chain = Vec::new();
    let mut cur = target_pid;
    let mut seen = Vec::new();
    for _ in 0..32 {
        if cur == 0 || seen.contains(&cur) {
            break;
        }
        seen.push(cur);
        let Some(node) = read_proc_node(cur, btime, hz, sock_map) else {
            break;
        };
        let next = node.ppid;
        chain.push(node);
        if cur == 1 {
            break;
        }
        cur = next;
    }
    chain.reverse();
    chain
}

fn print_chain(chain: &[ProcNode]) {
    let Some(target) = chain.last() else { return };
    println!(
        "Target  : {} (pid {}, {}, {:.1} MiB RSS, user={}, unit={})",
        target.comm,
        target.pid,
        target.state,
        target.rss_mib,
        target.user,
        target.unit.as_deref().unwrap_or("-"),
    );
    println!("Command : {}", target.cmdline);
    if let Some(ref e) = target.exe {
        println!("Exe     : {e}");
    }
    if let Some(ref c) = target.cwd {
        println!("Cwd     : {c}");
    }
    println!("WhyChain:");
    for (idx, n) in chain.iter().enumerate() {
        let indent = "  ".repeat(idx);
        let glyph = if idx + 1 == chain.len() { "└─►" } else { "├─" };
        let unit_tag = n
            .unit
            .as_deref()
            .map(|u| format!(" [{u}]"))
            .unwrap_or_default();
        println!(
            "  {indent}{glyph} {} (pid {}, user={}, {:.1}M){unit_tag}",
            n.comm, n.pid, n.user, n.rss_mib
        );
    }
    if !target.sockets.is_empty() {
        println!("Sockets :");
        for sb in &target.sockets {
            println!("  - {} {}:{} ({})", sb.proto, sb.addr, sb.port, sb.state);
        }
    }
    if !target.warnings.is_empty() {
        println!("Warnings:");
        for w in &target.warnings {
            println!("  ! {w}");
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let mut json_mode = false;
    let mut port_filter: Option<u16> = None;
    let mut query: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("Usage: hp250g6-why [--json] {{<pid>|<name>|--port <port>}}");
                return 0;
            }
            "--json" => json_mode = true,
            "-p" | "--port" => {
                i += 1;
                let Some(p) = args.get(i).and_then(|s| s.parse::<u16>().ok()) else {
                    eprintln!("hp250g6-why: invalid --port");
                    return 2;
                };
                port_filter = Some(p);
            }
            s if s.starts_with("--port=") || s.starts_with("-p=") => {
                let raw = s.split_once('=').map(|(_, v)| v).unwrap_or("");
                let Ok(p) = raw.parse::<u16>() else {
                    eprintln!("hp250g6-why: invalid --port");
                    return 2;
                };
                port_filter = Some(p);
            }
            other => query = Some(other.to_string()),
        }
        i += 1;
    }

    if port_filter.is_none() && query.is_none() {
        eprintln!("Usage: hp250g6-why [--json] {{<pid>|<name>|--port <port>}}");
        return 2;
    }

    let (btime, hz) = read_boot_and_hz();
    let sock_map = collect_socket_map();
    let mut targets: Vec<u32> = Vec::new();

    if let Some(port) = port_filter {
        let matching_inodes: Vec<u64> = sock_map
            .iter()
            .filter(|(_, sb)| sb.port == port)
            .map(|(&ino, _)| ino)
            .collect();
        for pid in find_all_pids() {
            if let Ok(fds) = fs::read_dir(Path::new("/proc").join(pid.to_string()).join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(t) = fs::read_link(fd.path()) {
                        let s = t.to_string_lossy();
                        if let Some(ino_s) = s.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']'))
                            && let Ok(ino) = ino_s.parse::<u64>()
                            && matching_inodes.contains(&ino)
                        {
                            targets.push(pid);
                            break;
                        }
                    }
                }
            }
        }
    } else if let Some(ref q) = query {
        if let Ok(pid) = q.parse::<u32>() {
            if Path::new("/proc").join(pid.to_string()).exists() {
                targets.push(pid);
            }
        } else {
            let ql = q.to_lowercase();
            for pid in find_all_pids() {
                if let Some(n) = read_proc_node(pid, btime, hz, &sock_map)
                    && (n.comm.to_lowercase().contains(&ql)
                        || n.cmdline.to_lowercase().contains(&ql))
                {
                    targets.push(pid);
                }
            }
        }
    }

    if targets.is_empty() {
        eprintln!("hp250g6-why: no matching processes found");
        return 1;
    }

    let chains: Vec<Vec<ProcNode>> = targets
        .into_iter()
        .take(8)
        .map(|pid| build_chain(pid, btime, hz, &sock_map))
        .filter(|c| !c.is_empty())
        .collect();

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&chains).unwrap_or_else(|_| "[]".into()));
    } else {
        for (idx, c) in chains.iter().enumerate() {
            if idx > 0 {
                println!("---");
            }
            print_chain(c);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens() {
        let line = "883 (GNOME Shell (1)) S 806 806 806 0 -1 4194560 1 0 0 0 100 20 0 0 20 0 12 0 12345 1000 500";
        let (pid, comm, st, ppid, start) = parse_proc_stat(line).unwrap();
        assert_eq!(pid, 883);
        assert_eq!(comm, "GNOME Shell (1)");
        assert_eq!(st, 'S');
        assert_eq!(ppid, 806);
        assert_eq!(start, 12345);
    }

    #[test]
    fn parses_ipv4_and_ipv6_proc_net_addrs() {
        assert_eq!(
            parse_hex_socket_addr("0100007F:1F90"),
            Some(("127.0.0.1".into(), 8080, false))
        );
        assert_eq!(
            parse_hex_socket_addr("00000000:0035"),
            Some(("0.0.0.0".into(), 53, true))
        );
        assert_eq!(
            parse_hex_socket_addr("00000000000000000000000001000000:01BB"),
            Some(("::1".into(), 443, false))
        );
    }

    #[test]
    fn extracts_systemd_unit_from_cgroup() {
        let cg = "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service\n";
        assert_eq!(
            extract_systemd_unit(cg),
            Some("org.gnome.Shell@user.service".into())
        );
    }
}
