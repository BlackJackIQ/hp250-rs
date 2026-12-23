#![allow(dead_code)]

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
pub const DEFAULT_MAX_CMD_BYTES: usize = 16 * 1024 * 1024;

pub struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn fsync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)?;
    dir.sync_all()
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn runtime_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    let uid = std::env::var("SUDO_UID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let euid = unsafe { libc::geteuid() };
            if euid == 0 { 1000 } else { euid }
        });
    let run_user = PathBuf::from(format!("/run/user/{uid}"));
    if run_user.is_dir() {
        return run_user;
    }
    PathBuf::from("/tmp")
}

pub fn read_text<P: AsRef<Path>>(path: P) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn read_text_or<P: AsRef<Path>>(path: P, default: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| default.to_string())
}

pub fn read_raw<P: AsRef<Path>>(path: P) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn write_atomic<P: AsRef<Path>>(path: P, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    let path = path.as_ref();
    let existing_mode = match fs::symlink_metadata(path) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to atomically overwrite symlink {}", path.display()),
                ));
            }
            if m.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("cannot atomically write over directory {}", path.display()),
                ));
            }
            Some(m.mode() & 0o7777)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{}.ux581.tmp.{}.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        seq
    ));

    // Create temp exclusively with 0600; guard is only armed AFTER create_new succeeds
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut guard = TempFileGuard::new(tmp.clone());

    let final_mode = mode.or(existing_mode).unwrap_or(0o644);
    f.write_all(data)?;
    f.set_permissions(fs::Permissions::from_mode(final_mode))?;
    f.sync_all()?;
    drop(f);

    fs::rename(&tmp, path)?;
    guard.disarm();

    fsync_parent_dir(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("published {} but parent dir fsync failed: {e}", path.display()),
        )
    })
}

pub fn which(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        if is_exec(&p) {
            return Some(p);
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if is_exec(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_exec(p: &Path) -> bool {
    if !p.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn kill_child_group(child: &mut std::process::Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn drain_pipe_nonblock(
    pipe_opt: &mut Option<impl Read>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<(), String> {
    let Some(pipe) = pipe_opt.as_mut() else {
        return Ok(());
    };
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => {
                *pipe_opt = None;
                return Ok(());
            }
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    return Err(format!("command output exceeded limit ({max_bytes} bytes)"));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("pipe read failed: {e}")),
        }
    }
}

pub fn run_cmd_bounded(
    prog: &str,
    args: &[&str],
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<CmdOutput, String> {
    let mut child = Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {prog}: {e}"))?;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(ref s) = stdout
        && let Err(e) = set_nonblocking(s.as_raw_fd())
    {
        kill_child_group(&mut child);
        return Err(format!("nonblock stdout: {e}"));
    }
    if let Some(ref s) = stderr
        && let Err(e) = set_nonblocking(s.as_raw_fd())
    {
        kill_child_group(&mut child);
        return Err(format!("nonblock stderr: {e}"));
    }

    let deadline = Instant::now()
        .checked_add(Duration::from_secs(timeout_secs))
        .unwrap_or_else(Instant::now);
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut exit_status = None;

    loop {
        let mut fds = [
            libc::pollfd {
                fd: stdout.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let now = Instant::now();
        if now >= deadline {
            kill_child_group(&mut child);
            return Err(format!("{prog} timed out after {timeout_secs}s"));
        }

        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(25) as libc::c_int;

        if fds[0].fd >= 0 || fds[1].fd >= 0 {
            let prc = unsafe { libc::poll(fds.as_mut_ptr(), 2, rem_ms) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    kill_child_group(&mut child);
                    return Err(format!("poll {prog}: {err}"));
                }
            }
            if let Err(e) = drain_pipe_nonblock(&mut stdout, &mut out_buf, max_bytes) {
                kill_child_group(&mut child);
                return Err(format!("{prog}: {e}"));
            }
            if let Err(e) = drain_pipe_nonblock(&mut stderr, &mut err_buf, max_bytes) {
                kill_child_group(&mut child);
                return Err(format!("{prog}: {e}"));
            }
        } else if exit_status.is_none() {
            thread::sleep(Duration::from_millis(rem_ms.max(1) as u64));
        }

        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    // One immediate non-blocking drain after exit
                    if let Err(e) = drain_pipe_nonblock(&mut stdout, &mut out_buf, max_bytes) {
                        kill_child_group(&mut child);
                        return Err(format!("{prog}: {e}"));
                    }
                    if let Err(e) = drain_pipe_nonblock(&mut stderr, &mut err_buf, max_bytes) {
                        kill_child_group(&mut child);
                        return Err(format!("{prog}: {e}"));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    kill_child_group(&mut child);
                    return Err(format!("wait {prog}: {e}"));
                }
            }
        }

        if let Some(st) = exit_status
            && stdout.is_none()
            && stderr.is_none()
        {
            let code = st
                .code()
                .or_else(|| st.signal().map(|s| 128 + s))
                .unwrap_or(1);
            return Ok(CmdOutput {
                code,
                stdout: String::from_utf8_lossy(&out_buf).into_owned(),
                stderr: String::from_utf8_lossy(&err_buf).into_owned(),
            });
        }
    }
}

pub fn run_out_with_status(
    prog: &str,
    args: &[&str],
    timeout_secs: u64,
) -> Option<(i32, String, String)> {
    run_cmd_bounded(prog, args, timeout_secs, DEFAULT_MAX_CMD_BYTES)
        .ok()
        .map(|o| (o.code, o.stdout, o.stderr))
}

pub fn run_out_success(prog: &str, args: &[&str], timeout_secs: u64) -> Result<String, String> {
    let out = run_cmd_bounded(prog, args, timeout_secs, DEFAULT_MAX_CMD_BYTES)?;
    if out.code != 0 {
        return Err(format!(
            "{prog} exited {}: {}",
            out.code,
            out.stderr.trim()
        ));
    }
    Ok(out.stdout.trim().to_string())
}

pub fn run_out_timeout(prog: &str, args: &[&str], timeout_secs: u64) -> Option<String> {
    run_cmd_bounded(prog, args, timeout_secs, DEFAULT_MAX_CMD_BYTES)
        .ok()
        .map(|o| o.stdout.trim().to_string())
}

pub fn run_out(prog: &str, args: &[&str]) -> String {
    run_out_timeout(prog, args, 10).unwrap_or_default()
}

pub fn spawn_reaped(mut cmd: Command) {
    if let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub fn flock_file<P: AsRef<Path>>(path: P, nonblocking: bool) -> io::Result<File> {
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("lock path {} is not a regular file", path.display()),
        ));
    }
    let op = if nonblocking {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    loop {
        let rc = unsafe { libc::flock(f.as_raw_fd(), op) };
        if rc == 0 {
            return Ok(f);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

pub fn flock_file_wait<P: AsRef<Path>>(path: P, wait: Duration) -> io::Result<File> {
    let deadline = Instant::now().checked_add(wait);
    loop {
        match flock_file(&path, true) {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    return Err(e);
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e),
        }
    }
}

fn notify_transient_impl(sync_key: &str, title: &str, body: &str, icon: &str, timeout_ms: u32) {
    let safe_key: String = sync_key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let state_path = runtime_dir().join(format!("hp250-notify-{safe_key}.id"));
    let lock_path = runtime_dir().join(format!("hp250-notify-{safe_key}.lock"));

    // Never mutate shared notification state without actually holding the lock
    let Ok(_lock) = flock_file_wait(&lock_path, Duration::from_secs(2)) else {
        let _ = run_out_timeout(
            "notify-send",
            &[
                "-a",
                "HP250",
                "-e",
                "-h",
                "string:sound-name:message-new-instant",
                "-i",
                icon,
                "-t",
                &timeout_ms.to_string(),
                "--",
                title,
                body,
            ],
            5,
        );
        return;
    };

    let prev_id = read_text(&state_path)
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);

    let mut args_vec: Vec<String> = vec!["-a".into(), "HP250".into(), "-e".into(), "-p".into()];
    if prev_id > 0 {
        args_vec.extend(["-r".into(), prev_id.to_string()]);
    }
    args_vec.extend([
        "-h".into(),
        "string:sound-name:message-new-instant".into(),
        "-i".into(),
        icon.into(),
        "-t".into(),
        timeout_ms.to_string(),
        "--".into(),
        title.into(),
        body.into(),
    ]);
    let arg_refs: Vec<&str> = args_vec.iter().map(String::as_str).collect();
    let Ok(out_s) = run_out_success("notify-send", &arg_refs, 5) else {
        return;
    };
    let id = out_s.trim().parse::<u32>().unwrap_or(0);
    if id == 0 {
        return;
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let token = format!("{id} {nonce}");
    if write_atomic(&state_path, token.as_bytes(), Some(0o600)).is_err() {
        return;
    }
    drop(_lock);

    // Delayed closer acquires the SAME lock before validating token & closing notification
    let close_delay_ms = u64::from(timeout_ms).saturating_add(900);
    let delay_s = format!("{:.3}", (close_delay_ms as f64) / 1000.0);
    let mut closer = Command::new("sh");
    closer.args([
        "-c",
        "sleep \"$1\"; flock -w 2 \"$5\" sh -c \
         '[ \"$(cat \"$1\" 2>/dev/null)\" = \"$2\" ] && { \
         gdbus call --session --dest org.freedesktop.Notifications \
         --object-path /org/freedesktop/Notifications \
         --method org.freedesktop.Notifications.CloseNotification \"$3\" >/dev/null 2>&1; \
         rm -f \"$1\"; }' _ \"$2\" \"$3\" \"$4\"",
        "_",
        &delay_s,
        &state_path.to_string_lossy(),
        &token,
        &id.to_string(),
        &lock_path.to_string_lossy(),
    ]);
    spawn_reaped(closer);
}

pub fn notify(sync_key: &str, title: &str, body: &str, icon: &str, timeout_ms: u32) {
    notify_transient_impl(sync_key, title, body, icon, timeout_ms);
}

pub fn notify_wait(sync_key: &str, title: &str, body: &str, icon: &str, timeout_ms: u32) {
    notify_transient_impl(sync_key, title, body, icon, timeout_ms);
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn collect_files_sorted(
    cur: &Path,
    skip_id: Option<(u64, u64)>,
    out: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_dir() {
            dirs.push(p);
        } else if ft.is_file() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str())
                && name.contains(".ux581.tmp.")
            {
                continue;
            }
            if let Some(target_id) = skip_id
                && let Ok(meta) = fs::symlink_metadata(&p)
                && (meta.dev(), meta.ino()) == target_id
            {
                continue;
            }
            files.push(p);
        }
    }
    dirs.sort();
    files.sort();
    for f in files {
        out.push(f);
    }
    for d in dirs {
        collect_files_sorted(&d, skip_id, out)?;
    }
    Ok(())
}

pub fn write_zip_stored(src_dir: &Path, dst_zip: &Path) -> Result<usize, String> {
    let skip_id = fs::symlink_metadata(dst_zip)
        .ok()
        .map(|m| (m.dev(), m.ino()));
    let mut files = Vec::new();
    collect_files_sorted(src_dir, skip_id, &mut files)
        .map_err(|e| format!("walk failed: {e}"))?;
    if files.len() >= u16::MAX as usize {
        return Err("too many files for standard ZIP32".into());
    }

    // Validate strict UTF-8, no backslashes, and uniqueness before creating output
    let mut normalized: Vec<(PathBuf, String)> = Vec::with_capacity(files.len());
    let mut seen_names: HashSet<String> = HashSet::with_capacity(files.len());
    for full in files {
        let rel_path = full.strip_prefix(src_dir).map_err(|e| e.to_string())?;
        let rel = rel_path
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 path in ZIP source: {}", full.display()))?;
        if rel.contains('\\') {
            return Err(format!("unsupported backslash in ZIP member name: {rel}"));
        }
        let rel_owned = rel.to_string();
        if !seen_names.insert(rel_owned.clone()) {
            return Err(format!("duplicate ZIP member name: {rel_owned}"));
        }
        normalized.push((full, rel_owned));
    }

    if let Some(parent) = dst_zip.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir zip parent: {e}"))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_zip = dst_zip.with_file_name(format!(
        ".{}.ux581.tmp.{}.{}",
        dst_zip.file_name().and_then(|s| s.to_str()).unwrap_or("zip"),
        std::process::id(),
        seq
    ));

    let out_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_zip)
        .map_err(|e| format!("create zip: {e}"))?;
    let mut guard = TempFileGuard::new(tmp_zip.clone());

    let mut w = io::BufWriter::new(out_file);
    let mut cd = Vec::with_capacity(normalized.len() * 80);
    let mut offset: u64 = 0;

    for (full, rel) in &normalized {
        let meta = fs::symlink_metadata(full)
            .map_err(|e| format!("stat {}: {e}", full.display()))?;
        if meta.len() > u64::from(u32::MAX) {
            return Err(format!("file > 4GiB: {}", full.display()));
        }
        let name_b = rel.as_bytes();
        let nlen = u16::try_from(name_b.len()).map_err(|_| "filename too long")?;
        let data = fs::read(full).map_err(|e| format!("read {}: {e}", full.display()))?;
        let crc = crc32(&data);
        let sz = u32::try_from(data.len()).map_err(|_| "file > 4GiB")?;
        let off32 = u32::try_from(offset).map_err(|_| "archive > 4GiB")?;

        let mut lfh = [0u8; 30];
        lfh[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        lfh[4..6].copy_from_slice(&20u16.to_le_bytes());
        lfh[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
        lfh[12..14].copy_from_slice(&0x0021u16.to_le_bytes());
        lfh[14..18].copy_from_slice(&crc.to_le_bytes());
        lfh[18..22].copy_from_slice(&sz.to_le_bytes());
        lfh[22..26].copy_from_slice(&sz.to_le_bytes());
        lfh[26..28].copy_from_slice(&nlen.to_le_bytes());

        w.write_all(&lfh).map_err(|e| e.to_string())?;
        w.write_all(name_b).map_err(|e| e.to_string())?;
        w.write_all(&data).map_err(|e| e.to_string())?;
        offset = offset
            .checked_add(30 + name_b.len() as u64 + data.len() as u64)
            .ok_or("archive size overflow")?;

        let mut cdfh = [0u8; 46];
        cdfh[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        cdfh[4..6].copy_from_slice(&20u16.to_le_bytes());
        cdfh[6..8].copy_from_slice(&20u16.to_le_bytes());
        cdfh[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
        cdfh[14..16].copy_from_slice(&0x0021u16.to_le_bytes());
        cdfh[16..20].copy_from_slice(&crc.to_le_bytes());
        cdfh[20..24].copy_from_slice(&sz.to_le_bytes());
        cdfh[24..28].copy_from_slice(&sz.to_le_bytes());
        cdfh[28..30].copy_from_slice(&nlen.to_le_bytes());
        cdfh[42..46].copy_from_slice(&off32.to_le_bytes());
        cd.extend_from_slice(&cdfh);
        cd.extend_from_slice(name_b);
    }

    let total_size = offset
        .checked_add(cd.len() as u64)
        .and_then(|v| v.checked_add(22))
        .ok_or("total ZIP size overflow")?;
    if total_size > u64::from(u32::MAX) {
        return Err("total ZIP size exceeds ZIP32 4GiB limit".into());
    }

    let cd_offset = u32::try_from(offset).map_err(|_| "cd offset > 4GiB")?;
    let cd_size = u32::try_from(cd.len()).map_err(|_| "cd size > 4GiB")?;
    let count = normalized.len() as u16;

    w.write_all(&cd).map_err(|e| e.to_string())?;
    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&count.to_le_bytes());
    eocd[10..12].copy_from_slice(&count.to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    w.write_all(&eocd).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    let inner = w.into_inner().map_err(|e| e.to_string())?;
    inner
        .set_permissions(fs::Permissions::from_mode(0o644))
        .map_err(|e| e.to_string())?;
    inner.sync_all().map_err(|e| e.to_string())?;
    drop(inner);

    fs::rename(&tmp_zip, dst_zip).map_err(|e| format!("rename zip: {e}"))?;
    guard.disarm();
    fsync_parent_dir(dst_zip).map_err(|e| format!("fsync zip parent: {e}"))?;
    Ok(normalized.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    #[test]
    fn test_crc32_ieee() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn atomic_write_preserves_existing_mode_and_refuses_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cfg.conf");
        fs::write(&target, "old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

        write_atomic(&target, b"new", None).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);

        let link = dir.path().join("link.conf");
        symlink(&target, &link).unwrap();
        assert!(write_atomic(&link, b"hijack", Some(0o644)).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    }

    #[test]
    fn command_nonzero_with_stdout_is_not_success() {
        let err = run_out_success("sh", &["-c", "echo partial; exit 3"], 5).unwrap_err();
        assert!(err.contains("exited 3"));
        let ok = run_out_success("sh", &["-c", "echo clean"], 5).unwrap();
        assert_eq!(ok, "clean");
    }

    #[test]
    fn command_timeout_after_parent_exit_and_size_bound() {
        // Parent exits immediately while grandchild keeps stdout open: must time out cleanly, never hang
        let err = run_cmd_bounded("sh", &["-c", "sleep 20 & echo started"], 1, 1024).unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");

        // Bounded output cap must fail cleanly
        let err2 =
            run_cmd_bounded("sh", &["-c", "head -c 4096 /dev/zero"], 5, 512).unwrap_err();
        assert!(err2.contains("exceeded limit"), "unexpected error: {err2}");
    }

    #[test]
    fn flock_creates_0600_refuses_symlink_and_distinguishes_busy() {
        let dir = tempfile::tempdir().unwrap();
        let lp = dir.path().join("sub/test.lock");
        let f1 = flock_file(&lp, true).unwrap();
        assert_eq!(fs::metadata(&lp).unwrap().mode() & 0o777, 0o600);
        let busy = flock_file(&lp, true).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
        drop(f1);

        let sym = dir.path().join("sym.lock");
        symlink(&lp, &sym).unwrap();
        let sym_err = flock_file(&sym, true).unwrap_err();
        assert_ne!(sym_err.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn test_zip_stored_roundtrip_and_rejects_bad_names_and_self_embed() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("test.ftl"), "key = Привет\n").unwrap();
        // Writing zip inside src_dir twice must never embed previous zip
        let zpath = sub.join("out.zip");
        assert_eq!(write_zip_stored(&sub, &zpath).unwrap(), 1);
        assert_eq!(write_zip_stored(&sub, &zpath).unwrap(), 1);
        let bytes = fs::read(&zpath).unwrap();
        assert_eq!(&bytes[0..4], &0x0403_4b50u32.to_le_bytes());
        if which("unzip").is_some() {
            let st = Command::new("unzip")
                .args(["-tq", zpath.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(st.success());
        }

        // Backslash rejected
        let bs_dir = dir.path().join("bs");
        fs::create_dir(&bs_dir).unwrap();
        fs::write(bs_dir.join(r"a\b.txt"), b"x").unwrap();
        assert!(write_zip_stored(&bs_dir, &dir.path().join("bs.zip")).is_err());

        // Non-UTF-8 rejected
        let non_utf8_dir = dir.path().join("nu");
        fs::create_dir(&non_utf8_dir).unwrap();
        let bad_name = OsStr::from_bytes(b"bad_\xff.txt");
        fs::write(non_utf8_dir.join(bad_name), b"x").unwrap();
        assert!(write_zip_stored(&non_utf8_dir, &dir.path().join("nu.zip")).is_err());
    }
}
