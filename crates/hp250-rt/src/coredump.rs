use flate2::Compression;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use hp250_core::util::{TempFileGuard, flock_file, write_atomic};

const DEFAULT_STORE_DIR: &str = "/var/lib/hp250-coredump";
const DEFAULT_LOCK_PATH: &str = "/run/hp250-coredump.lock";
const MAX_CORE_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB raw cap per crash
const MAX_DIR_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB total compressed quota
const KEEP_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB free-space floor
const IO_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreMeta {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub signal: i32,
    pub signal_name: String,
    pub timestamp: u64,
    pub rlimit_core: String,
    pub hostname: String,
    pub comm: String,
    pub exe: String,
    pub cmdline: String,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub truncated: bool,
    pub core_file: Option<String>,
    pub skipped_reason: Option<String>,
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        11 => "SIGSEGV",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        31 => "SIGSYS",
        _ => "SIG?",
    }
}

fn sanitize_comm(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for ch in raw.chars() {
        if out.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)?;
    f.sync_all()
}

fn available_bytes(dir: &Path) -> Option<u64> {
    let cpath = CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };
    Some((st.f_bavail as u64).saturating_mul(frsize as u64))
}

fn log_kmsg(line: &str) {
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/kmsg") {
        let msg = format!("<5>hp250-coredump: {line}\n");
        let _ = f.write_all(msg.as_bytes());
    } else {
        eprintln!("hp250-coredump: {line}");
    }
}

fn read_proc_meta(pid: u32) -> (String, String) {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let exe = fs::read_link(proc_dir.join("exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cmdline = fs::read(proc_dir.join("cmdline"))
        .map(|b| {
            b.split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    (exe, cmdline)
}

fn is_stale_tmp_name(name: &str) -> bool {
    name.starts_with(".core.") && name.ends_with(".tmp")
}

/// Removes leftovers of interrupted captures. Must be called with the store lock held:
/// a live capture owns the lock, so any `.core.*.tmp` seen here has no writer.
fn remove_stale_tmp(store_dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(store_dir) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_stale_tmp_name))
        .filter(|e| fs::remove_file(e.path()).is_ok())
        .count()
}

fn enforce_quota(store_dir: &Path, max_bytes: u64, keep_stem: Option<&str>) -> io::Result<usize> {
    let mut entries: Vec<(u64, String, Vec<PathBuf>, u64)> = Vec::new();
    let mut map: std::collections::BTreeMap<String, (u64, Vec<PathBuf>, u64)> =
        std::collections::BTreeMap::new();
    for ent in fs::read_dir(store_dir)?.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("core.") {
            continue;
        }
        let stem = if let Some(s) = name.strip_suffix(".core.gz") {
            s.to_string()
        } else if let Some(s) = name.strip_suffix(".json") {
            s.to_string()
        } else {
            continue;
        };
        let Ok(md) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !md.file_type().is_file() {
            continue;
        }
        let ts = stem
            .strip_prefix("core.")
            .and_then(|rest| rest.split('.').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        let entry = map.entry(stem).or_insert((ts, Vec::new(), 0));
        entry.1.push(p);
        entry.2 = entry.2.saturating_add(md.len());
    }
    let mut total: u64 = 0;
    for (stem, (ts, paths, sz)) in map {
        total = total.saturating_add(sz);
        entries.push((ts, stem, paths, sz));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut evicted = 0usize;
    for (_, stem, paths, sz) in entries {
        if total <= max_bytes {
            break;
        }
        if keep_stem == Some(stem.as_str()) {
            continue;
        }
        for p in paths {
            let _ = fs::remove_file(&p);
        }
        total = total.saturating_sub(sz);
        evicted += 1;
    }
    if evicted > 0 {
        let _ = fsync_dir(store_dir);
    }
    Ok(evicted)
}

#[allow(clippy::too_many_arguments)]
fn capture_from_reader<R: Read>(
    store_dir: &Path,
    lock_path: &Path,
    mut reader: R,
    pid: u32,
    uid: u32,
    gid: u32,
    sig: i32,
    ts: u64,
    rlimit_core: String,
    hostname: String,
    comm_raw: String,
    exe: String,
    cmdline: String,
    max_core_bytes: u64,
    max_dir_bytes: u64,
    keep_free_bytes: u64,
) -> io::Result<CoreMeta> {
    fs::create_dir_all(store_dir)?;
    let _ = fs::set_permissions(store_dir, fs::Permissions::from_mode(0o755));
    let _lock = flock_file(lock_path, false)?;
    // SIGKILL/power loss skips TempFileGuard, so sweep before measuring free space.
    remove_stale_tmp(store_dir);

    let safe_comm = sanitize_comm(&comm_raw);
    let stem = format!("core.{ts}.{pid}.{safe_comm}");
    let core_name = format!("{stem}.core.gz");
    let json_name = format!("{stem}.json");
    let core_path = store_dir.join(&core_name);
    let json_path = store_dir.join(&json_name);

    let avail = available_bytes(store_dir);
    let skip_reason = if let Some(free) = avail
        && free < keep_free_bytes
    {
        Some(format!(
            "low disk space ({} MiB free < {} MiB keep_free)",
            free / (1024 * 1024),
            keep_free_bytes / (1024 * 1024)
        ))
    } else if rlimit_core == "0" {
        Some("RLIMIT_CORE=0".to_string())
    } else {
        None
    };

    let (raw_bytes, compressed_bytes, truncated, core_file) = if skip_reason.is_some() {
        // Drain stdin so kernel pipe closes cleanly without SIGPIPE
        let mut sink = [0u8; 8192];
        while let Ok(n) = reader.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
        (0u64, 0u64, false, None)
    } else {
        let tmp_name = format!(".{stem}.{}.tmp", std::process::id());
        let tmp_path = store_dir.join(&tmp_name);
        let tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(&tmp_path)?;
        let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

        let mut enc = GzEncoder::new(tmp_file, Compression::fast());
        let mut buf = vec![0u8; IO_CHUNK];
        let mut written: u64 = 0;
        let mut trunc = false;

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if written < max_core_bytes {
                let take = ((max_core_bytes - written) as usize).min(n);
                enc.write_all(&buf[..take])?;
                written = written.saturating_add(take as u64);
                if take < n {
                    trunc = true;
                }
            } else {
                trunc = true;
            }
        }
        let f: File = enc.finish()?;
        let comp_sz = f.metadata()?.len();
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &core_path)?;
        tmp_guard.disarm();
        let _ = fsync_dir(store_dir);
        (written, comp_sz, trunc, Some(core_name))
    };

    let meta = CoreMeta {
        pid,
        uid,
        gid,
        signal: sig,
        signal_name: signal_name(sig).to_string(),
        timestamp: ts,
        rlimit_core,
        hostname,
        comm: comm_raw,
        exe,
        cmdline,
        raw_bytes,
        compressed_bytes,
        truncated,
        core_file,
        skipped_reason: skip_reason,
    };

    let json_bytes = serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?;
    write_atomic(&json_path, &json_bytes, Some(0o644))?;
    let _ = enforce_quota(store_dir, max_dir_bytes, Some(&stem));
    Ok(meta)
}

fn load_metas(store_dir: &Path) -> Vec<(PathBuf, CoreMeta)> {
    let Ok(rd) = fs::read_dir(store_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read(&p)
            && let Ok(meta) = serde_json::from_slice::<CoreMeta>(&raw)
        {
            out.push((p, meta));
        }
    }
    out.sort_by(|a, b| {
        a.1.timestamp
            .cmp(&b.1.timestamp)
            .then_with(|| a.1.pid.cmp(&b.1.pid))
    });
    out
}

fn dir_usage_bytes(store_dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(store_dir) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| fs::symlink_metadata(e.path()).ok())
        .filter(|m| m.file_type().is_file())
        .map(|m| m.len())
        .sum()
}

fn cmd_list(store_dir: &Path) -> i32 {
    let metas = load_metas(store_dir);
    let used = dir_usage_bytes(store_dir);
    if metas.is_empty() {
        println!(
            "hp250-coredump: no dumps in {} (used: {:.2} MiB / {} MiB)",
            store_dir.display(),
            used as f64 / (1024.0 * 1024.0),
            MAX_DIR_BYTES / (1024 * 1024)
        );
        return 0;
    }
    for (_, m) in &metas {
        let trunc = if m.truncated { " [TRUNC]" } else { "" };
        let skip = m
            .skipped_reason
            .as_deref()
            .map(|r| format!(" [SKIP: {r}]"))
            .unwrap_or_default();
        let target = if m.exe.is_empty() { &m.comm } else { &m.exe };
        println!(
            "ts={} pid={} uid={} sig={}({}) raw={}B gz={}B {}{}{}",
            m.timestamp,
            m.pid,
            m.uid,
            m.signal,
            m.signal_name,
            m.raw_bytes,
            m.compressed_bytes,
            target,
            trunc,
            skip
        );
    }
    println!(
        "Total: {} dump(s), {:.2} MiB / {} MiB",
        metas.len(),
        used as f64 / (1024.0 * 1024.0),
        MAX_DIR_BYTES / (1024 * 1024)
    );
    0
}

fn cmd_info(store_dir: &Path, query: &str) -> i32 {
    let metas = load_metas(store_dir);
    let found = if query == "latest" {
        metas.last()
    } else if let Ok(pid) = query.parse::<u32>() {
        metas.iter().rev().find(|(_, m)| m.pid == pid)
    } else {
        metas.iter().rev().find(|(_, m)| m.comm.contains(query) || m.exe.contains(query))
    };
    match found {
        Some((p, m)) => {
            println!("meta: {}", p.display());
            if let Some(ref cf) = m.core_file {
                println!("core: {}", store_dir.join(cf).display());
            }
            if let Ok(js) = serde_json::to_string_pretty(m) {
                println!("{js}");
            }
            0
        }
        None => {
            eprintln!("hp250-coredump: no dump matching '{query}'");
            1
        }
    }
}

fn cmd_clean(store_dir: &Path, lock_path: &Path) -> i32 {
    if !store_dir.exists() {
        println!("hp250-coredump: nothing to clean");
        return 0;
    }
    let _lock = match flock_file(lock_path, false) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hp250-coredump: lock failed: {e}");
            return 1;
        }
    };
    let mut removed = remove_stale_tmp(store_dir);
    let Ok(rd) = fs::read_dir(store_dir) else {
        return 1;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("core.") && (name.ends_with(".core.gz") || name.ends_with(".json"))
            && fs::remove_file(&p).is_ok()
        {
            removed += 1;
        }
    }
    let _ = fsync_dir(store_dir);
    println!("hp250-coredump: removed {removed} file(s) from {}", store_dir.display());
    0
}

fn cmd_status(store_dir: &Path) -> i32 {
    let pat = fs::read_to_string("/proc/sys/kernel/core_pattern")
        .unwrap_or_default()
        .trim()
        .to_string();
    let active = pat.starts_with("|/usr/local/bin/hp250-coredump");
    let metas = load_metas(store_dir);
    let used = dir_usage_bytes(store_dir);
    println!(
        "hp250-coredump: {} | core_pattern={} | dumps={} | used={:.2} MiB / {} MiB",
        if active { "ACTIVE" } else { "INACTIVE" },
        pat,
        metas.len(),
        used as f64 / (1024.0 * 1024.0),
        MAX_DIR_BYTES / (1024 * 1024)
    );
    if active { 0 } else { 1 }
}

pub fn run(args: &[String]) -> i32 {
    let store_dir = PathBuf::from(
        std::env::var("HP250_COREDUMP_DIR").unwrap_or_else(|_| DEFAULT_STORE_DIR.to_string()),
    );
    let lock_path = PathBuf::from(
        std::env::var("HP250_COREDUMP_LOCK").unwrap_or_else(|_| DEFAULT_LOCK_PATH.to_string()),
    );

    match args.first().map(|s| s.as_str()).unwrap_or("list") {
        "capture" => {
            // Expected: capture %P %u %g %s %t %c %h %e
            if args.len() < 9 {
                log_kmsg(&format!("invalid capture args (got {})", args.len()));
                return 2;
            }
            let pid = args[1].parse::<u32>().unwrap_or(0);
            let uid = args[2].parse::<u32>().unwrap_or(0);
            let gid = args[3].parse::<u32>().unwrap_or(0);
            let sig = args[4].parse::<i32>().unwrap_or(0);
            let ts = args[5].parse::<u64>().unwrap_or(0);
            let rlimit = args[6].clone();
            let host = args[7].clone();
            let comm = args[8..].join(" ");
            let (exe, cmdline) = if pid > 0 {
                read_proc_meta(pid)
            } else {
                (String::new(), String::new())
            };

            let stdin = io::stdin();
            match capture_from_reader(
                &store_dir,
                &lock_path,
                stdin.lock(),
                pid,
                uid,
                gid,
                sig,
                ts,
                rlimit,
                host,
                comm,
                exe,
                cmdline,
                MAX_CORE_BYTES,
                MAX_DIR_BYTES,
                KEEP_FREE_BYTES,
            ) {
                Ok(m) => {
                    let target = if m.exe.is_empty() { &m.comm } else { &m.exe };
                    log_kmsg(&format!(
                        "saved pid={} uid={} sig={}({}) raw={}B gz={}B trunc={} exe={} file={}",
                        m.pid,
                        m.uid,
                        m.signal,
                        m.signal_name,
                        m.raw_bytes,
                        m.compressed_bytes,
                        m.truncated,
                        target,
                        m.core_file.as_deref().unwrap_or("none")
                    ));
                    0
                }
                Err(e) => {
                    log_kmsg(&format!("capture failed for pid={pid}: {e}"));
                    1
                }
            }
        }
        "list" => cmd_list(&store_dir),
        "info" => cmd_info(&store_dir, args.get(1).map(|s| s.as_str()).unwrap_or("latest")),
        "clean" => cmd_clean(&store_dir, &lock_path),
        "status" => cmd_status(&store_dir),
        "-h" | "--help" => {
            println!("Usage: hp250-coredump {{list|info [pid|latest]|clean|status|capture %P %u %g %s %t %c %h %e}}");
            0
        }
        other => {
            eprintln!("hp250-coredump: unknown subcommand '{other}'");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_comm("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_comm("///"), "unknown");
        assert_eq!(sanitize_comm("hp250-ctx"), "hp250-ctx");
    }

    #[test]
    fn capture_compress_truncate_and_evict() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("dumps");
        let lock = tmp.path().join("cd.lock");

        // 1) Normal capture
        let payload = vec![b'A'; 16 * 1024];
        let m1 = capture_from_reader(
            &store,
            &lock,
            Cursor::new(payload),
            101,
            1000,
            1000,
            6,
            1_700_000_001,
            "18446744073709551615".into(),
            "ux581".into(),
            "demo/bin".into(),
            "/usr/bin/demo".into(),
            "demo --test".into(),
            64 * 1024,
            1024 * 1024,
            0,
        )
        .unwrap();
        assert_eq!(m1.raw_bytes, 16 * 1024);
        assert!(!m1.truncated);
        assert!(m1.compressed_bytes > 0 && m1.compressed_bytes < 512);
        assert_eq!(m1.core_file.as_deref(), Some("core.1700000001.101.demo_bin.core.gz"));

        // 2) Truncation when exceeding max_core_bytes + quota eviction of oldest
        let big: Vec<u8> = (0..(10 * 1024)).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let m2 = capture_from_reader(
            &store,
            &lock,
            Cursor::new(big),
            202,
            1000,
            1000,
            11,
            1_700_000_002,
            "18446744073709551615".into(),
            "ux581".into(),
            "bigproc".into(),
            "/usr/bin/bigproc".into(),
            "bigproc".into(),
            4096, // force truncation
            500,  // force eviction of m1 while keeping m2
            0,
        )
        .unwrap();
        assert_eq!(m2.raw_bytes, 4096);
        assert!(m2.truncated);
        let metas = load_metas(&store);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].1.pid, 202);

        // 3) Clean removes all dumps
        assert_eq!(cmd_clean(&store, &lock), 0);
        assert!(load_metas(&store).is_empty());
    }

    struct FailingReader(usize);

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::other("simulated read failure"));
            }
            self.0 -= 1;
            buf.fill(b'A');
            Ok(buf.len())
        }
    }

    fn capture_demo<R: Read>(store: &Path, lock: &Path, reader: R) -> io::Result<CoreMeta> {
        capture_from_reader(
            store,
            lock,
            reader,
            303,
            1000,
            1000,
            11,
            1_700_000_003,
            "18446744073709551615".into(),
            "hp250".into(),
            "demo".into(),
            String::new(),
            String::new(),
            1024 * 1024,
            1024 * 1024,
            0,
        )
    }

    fn file_names(store: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(store)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn interrupted_capture_leaves_no_tmp_and_stale_tmp_is_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("dumps");
        let lock = tmp.path().join("cd.lock");

        // 1) Error in the middle of a capture removes its own temp file
        assert!(capture_demo(&store, &lock, FailingReader(3)).is_err());
        assert!(file_names(&store).is_empty());

        // 2) Leftover of a killed handler is swept by the next capture
        let stale = store.join(".core.1700000001.4243.demo.339369.tmp");
        fs::write(&stale, b"partial").unwrap();
        fs::write(store.join("notes.txt"), b"keep").unwrap();
        capture_demo(&store, &lock, Cursor::new(vec![b'A'; 4096])).unwrap();
        assert_eq!(
            file_names(&store),
            [
                "core.1700000003.303.demo.core.gz",
                "core.1700000003.303.demo.json",
                "notes.txt"
            ]
        );

        // 3) ... and by an explicit clean; foreign files stay
        fs::write(&stale, b"partial").unwrap();
        assert_eq!(cmd_clean(&store, &lock), 0);
        assert_eq!(file_names(&store), ["notes.txt"]);
    }
}
