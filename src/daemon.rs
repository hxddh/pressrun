use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use notify::{Event, EventKind};

use crate::error::{PressrunError, Result};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// Installs async-signal-safe `SIGTERM` and `SIGINT` handlers so `launchctl bootout` or `Ctrl-C`
/// wakes `--watch` within `<= 1s`, checkpoints SQLite WAL, and exits with status `0`.
///
/// `SA_RESTART` is deliberately NOT set: a slow blocking socket read returns `EINTR` immediately
/// instead of being transparently restarted, so long upstream requests abort promptly on shutdown.
pub fn install_shutdown_signal_handlers() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    TEST_SHUTDOWN.with(|f| f.set(false));
    #[cfg(unix)]
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

thread_local! {
    /// Simulated shutdown for tests, scoped to the calling thread so parallel tests never observe it.
    static TEST_SHUTDOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn is_shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst) || TEST_SHUTDOWN.with(|f| f.get())
}

/// Simulates a pending `SIGTERM` on the current thread only (cleared by
/// [`install_shutdown_signal_handlers`] or [`clear_shutdown_for_test`]).
pub fn request_shutdown_for_test() {
    TEST_SHUTDOWN.with(|f| f.set(true));
}

pub fn clear_shutdown_for_test() {
    TEST_SHUTDOWN.with(|f| f.set(false));
}

/// Exclusive non-blocking OS file lock (`flock`) preventing duplicate `--watch` daemons from running concurrently.
pub struct DaemonLock {
    _file: File,
}

impl DaemonLock {
    pub fn acquire(lock_path: &Path) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(PressrunError::at(parent))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(PressrunError::at(lock_path))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return Err(PressrunError::Config(format!(
                    "Another pressrun --watch daemon is already running (lock held on {})",
                    lock_path.display()
                )));
            }
        }

        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.sync_all();

        Ok(Self { _file: file })
    }
}

/// Probes whether a `--watch` daemon currently holds the exclusive `flock` on `lock_path`.
pub fn probe_active_daemon_pid(lock_path: &Path) -> Option<Option<u32>> {
    if !lock_path.exists() {
        return None;
    }
    let Ok(mut file) = OpenOptions::new().read(true).write(true).open(lock_path) else {
        return None;
    };

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return None;
        }
        let mut pid_str = String::new();
        let _ = file.read_to_string(&mut pid_str);
        Some(pid_str.trim().parse::<u32>().ok())
    }

    #[cfg(not(unix))]
    {
        let mut pid_str = String::new();
        let _ = file.read_to_string(&mut pid_str);
        Some(pid_str.trim().parse::<u32>().ok())
    }
}

/// Forces `O_APPEND` on a raw file descriptor so `copytruncate` log rotation (`f.set_len(0)`)
/// never leaves the kernel file offset stranded at the pre-truncation byte position.
#[cfg(unix)]
pub fn enable_fd_append_mode(fd: libc::c_int) -> bool {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        if (flags & libc::O_APPEND) != 0 {
            return true;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND) == 0
    }
}

#[cfg(not(unix))]
pub fn enable_fd_append_mode(_fd: i32) -> bool {
    true
}

pub fn ensure_stdio_append_mode() {
    #[cfg(unix)]
    {
        let _ = enable_fd_append_mode(libc::STDOUT_FILENO);
        let _ = enable_fd_append_mode(libc::STDERR_FILENO);
    }
}

#[derive(Debug, Clone)]
pub struct SyncScheduler {
    base_interval_secs: u64,
    consecutive_failures: u32,
    next_due_wall_ts: i64,
    next_rollover_probe_ts: i64,
}

impl SyncScheduler {
    pub fn new(base_interval_secs: u64, now_wall_ts: i64) -> Self {
        let clamped = base_interval_secs.max(900);
        Self {
            base_interval_secs: clamped,
            consecutive_failures: 0,
            next_due_wall_ts: now_wall_ts + clamped as i64,
            next_rollover_probe_ts: 0,
        }
    }

    pub fn is_due(&self, now_wall_ts: i64) -> bool {
        now_wall_ts >= self.next_due_wall_ts
    }

    pub fn should_sync(
        &self,
        now_wall_ts: i64,
        pinned_date: Option<&str>,
        current_utc_day: &str,
        active_date: &str,
    ) -> bool {
        if self.is_due(now_wall_ts) {
            return true;
        }
        if pinned_date.is_none()
            && current_utc_day != active_date
            && now_wall_ts >= self.next_rollover_probe_ts
        {
            return true;
        }
        false
    }

    pub fn record_success(&mut self, now_wall_ts: i64) {
        self.consecutive_failures = 0;
        self.next_due_wall_ts = now_wall_ts + self.base_interval_secs as i64;
        self.next_rollover_probe_ts = 0;
    }

    pub fn record_sync_for_day(
        &mut self,
        now_wall_ts: i64,
        current_utc_day: &str,
        resolved_date: &str,
    ) {
        self.consecutive_failures = 0;
        self.next_due_wall_ts = now_wall_ts + self.base_interval_secs as i64;
        if resolved_date != current_utc_day {
            self.next_rollover_probe_ts = now_wall_ts + 300;
        } else {
            self.next_rollover_probe_ts = 0;
        }
    }

    pub fn record_failure(&mut self, now_wall_ts: i64) -> u64 {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let exp_shift = (self.consecutive_failures - 1).min(4) * 2;
        let retry_secs = 15u64
            .saturating_mul(1u64 << exp_shift)
            .min(300)
            .min(self.base_interval_secs);
        self.next_due_wall_ts = now_wall_ts + retry_secs as i64;
        self.next_rollover_probe_ts = now_wall_ts + retry_secs as i64;
        retry_secs
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

pub fn align_utf8_log_tail(raw_tail: &[u8]) -> &[u8] {
    if raw_tail.is_empty() {
        return raw_tail;
    }
    let mut idx = 0usize;
    while idx < raw_tail.len() && idx < 4 && (raw_tail[idx] & 0b1100_0000) == 0b1000_0000 {
        idx += 1;
    }
    let utf8_aligned = &raw_tail[idx..];
    let search_window = utf8_aligned.len().min(512);
    if let Some(nl_rel) = utf8_aligned[..search_window]
        .iter()
        .position(|&b| b == b'\n')
    {
        if nl_rel + 1 < utf8_aligned.len() {
            return &utf8_aligned[nl_rel + 1..];
        }
    }
    utf8_aligned
}

pub fn rotate_logs_if_needed(log_dir: &Path, max_bytes: u64) -> Result<usize> {
    if max_bytes == 0 || !log_dir.exists() {
        return Ok(0);
    }
    let mut rotated = 0usize;
    let keep_tail_bytes: u64 = 64 * 1024;

    for entry in fs::read_dir(log_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("log") {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() <= max_bytes {
            continue;
        }

        let mut f = OpenOptions::new().read(true).write(true).open(&path)?;
        let len = f.metadata()?.len();
        let tail_start = len.saturating_sub(keep_tail_bytes);
        f.seek(SeekFrom::Start(tail_start))?;
        let mut raw_tail = Vec::with_capacity((len - tail_start) as usize);
        f.read_to_end(&mut raw_tail)?;

        let clean_tail = if tail_start > 0 {
            align_utf8_log_tail(&raw_tail)
        } else {
            raw_tail.as_slice()
        };

        let backup_path = path.with_extension("log.1");
        fs::write(&backup_path, clean_tail)?;

        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(clean_tail)?;
        f.sync_all()?;
        rotated += 1;
    }

    Ok(rotated)
}

pub fn is_relevant_briefing_event(event: &Event, watched_file: &Path) -> bool {
    if matches!(event.kind, EventKind::Access(_) | EventKind::Remove(_)) {
        return false;
    }
    let target_name = watched_file.file_name();
    event
        .paths
        .iter()
        .any(|p| p == watched_file || (target_name.is_some() && p.file_name() == target_name))
}

/// True when an event may carry an edit of a file in `archive/`.
pub fn touches_archive(event: &Event) -> bool {
    !matches!(event.kind, EventKind::Access(_) | EventKind::Remove(_))
        && event.paths.iter().any(|p| {
            p.extension().is_some_and(|e| e == "md")
                && p.parent()
                    .is_some_and(|d| d.file_name().is_some_and(|n| n == "archive"))
        })
}

/// Folds a debounce batch of watcher events into `(touched_today, touched_saved)`. Every queued
/// event counts, so a `saved.md` edit that lands right behind a `today.md` event is never drained
/// away unseen.
pub fn fold_briefing_events<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    today_file: &Path,
    saved_file: &Path,
) -> (bool, bool) {
    events.into_iter().fold((false, false), |(t, s), ev| {
        (
            t || is_relevant_briefing_event(ev, today_file),
            s || is_relevant_briefing_event(ev, saved_file),
        )
    })
}
