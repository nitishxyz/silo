//! Recovers from a GPU process macOS stopped running work for.
//!
//! When a Metal command buffer runs too long (a heavy WebGL page, say),
//! macOS kills it with `kIOGPUCommandBufferCallbackErrorTimeout`, and after
//! that ignores every later submission from the process
//! (`kIOGPUCommandBufferCallbackErrorSubmissionsIgnored`). Chromium doesn't
//! take that for a lost context: the GPU process lives on, every frame it
//! composites is dropped, and every browser shows blank until the app quits.
//! The errors reach only `cef.log` (ANGLE logs them), so a thread tails it,
//! and on that error kills the GPU process the line came from, once it is
//! one of ours. Chromium starts a new one ("Reinitialized the GPU process
//! after a crash", in well under a second), and [`take_restarted`] tells
//! the pump to repaint every page once it is up.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The error macOS reports once it stops running a process's GPU work.
const POISONED: &str = "kIOGPUCommandBufferCallbackErrorSubmissionsIgnored";

/// How often the log is read.
const PERIOD: Duration = Duration::from_secs(1);

/// At most this much of the log is read per period; a burst beyond it is
/// skipped (the poisoned process logs every frame, so the tail suffices).
const MAX_READ: u64 = 1 << 20;

/// Pages repaint this long after the kill, once Chromium has a new GPU process.
const REPAINT_AFTER: Duration = Duration::from_secs(1);

/// When a GPU process was last killed, until the pages repainted.
static KILLED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether every page needs a new frame now: a GPU process was killed at
/// least [`REPAINT_AFTER`] ago, and this hasn't said so yet (UI thread).
pub(crate) fn take_restarted() -> bool {
    let mut killed = KILLED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    killed.take_if(|at| at.elapsed() >= REPAINT_AFTER).is_some()
}

/// Starts tailing `log` from its current end.
pub(crate) fn start(log: PathBuf) {
    let spawned = std::thread::Builder::new().name("silo-web-gpu-watch".into()).spawn(move || watch(&log));
    if let Err(err) = spawned {
        tracing::warn!("silo-web: GPU watch not started: {err}");
    }
}

fn watch(log: &std::path::Path) {
    let mut tail = Tail::at_end(log);
    let mut killed = HashSet::new();
    loop {
        std::thread::sleep(PERIOD);
        for pid in poisoned_pids(&tail.read(log)) {
            if killed.insert(pid) {
                recover(pid);
            }
        }
    }
}

/// Reads the whole lines appended to a log since the last read.
struct Tail {
    pos: u64,
    /// The start of a line not finished yet.
    partial: Vec<u8>,
    /// Drop everything up to the next newline (the read began mid-line).
    resync: bool,
}

impl Tail {
    fn at_end(log: &std::path::Path) -> Tail {
        let pos = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        Tail { pos, partial: Vec::new(), resync: false }
    }

    fn read(&mut self, log: &std::path::Path) -> String {
        let Ok(mut file) = std::fs::File::open(log) else { return String::new() };
        let Ok(len) = file.metadata().map(|m| m.len()) else { return String::new() };
        if len < self.pos {
            // Truncated or replaced: start over.
            *self = Tail { pos: 0, partial: Vec::new(), resync: false };
        }
        if len - self.pos > MAX_READ {
            *self = Tail { pos: len - MAX_READ, partial: Vec::new(), resync: true };
        }
        let mut chunk = Vec::new();
        if file.seek(SeekFrom::Start(self.pos)).is_err() || file.take(len - self.pos).read_to_end(&mut chunk).is_err() {
            return String::new();
        }
        self.pos += chunk.len() as u64;
        self.partial.extend_from_slice(&chunk);
        if self.resync {
            let Some(newline) = self.partial.iter().position(|&b| b == b'\n') else {
                self.partial.clear();
                return String::new();
            };
            self.partial.drain(..=newline);
            self.resync = false;
        }
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else { return String::new() };
        let lines: Vec<u8> = self.partial.drain(..=end).collect();
        String::from_utf8_lossy(&lines).into_owned()
    }
}

/// The processes of `text`'s lines reporting [`POISONED`], in order, once each.
fn poisoned_pids(text: &str) -> Vec<i32> {
    let mut pids = Vec::new();
    for pid in text.lines().filter(|line| line.contains(POISONED)).filter_map(line_pid) {
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    }
    pids
}

/// The pid of a Chromium log line, `[pid:tid:date/time:LEVEL:file(line)] …`.
fn line_pid(line: &str) -> Option<i32> {
    let rest = line.strip_prefix('[')?;
    rest[..rest.find(':')?].parse().ok().filter(|&pid| pid > 0)
}

fn recover(pid: i32) {
    if parent_of(pid) != Some(std::process::id() as i32) {
        // Not a helper of this app (a previous run's line, or a reused pid).
        return;
    }
    tracing::warn!(pid, "browser engine: macOS stopped running the GPU process's work (browsers draw blank); restarting it");
    // SAFETY: plain syscall on a child process we just checked.
    if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
        *KILLED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    } else {
        tracing::warn!(pid, "browser engine: could not kill the GPU process: {}", std::io::Error::last_os_error());
    }
}

fn parent_of(pid: i32) -> Option<i32> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is a writable `proc_bsdinfo` of `size` bytes.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    // SAFETY: fully written when the call returns its size.
    (got == size).then(|| unsafe { info.assume_init() }.pbi_ppid as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IGNORED: &str = "[2203:6594973:1130/075136.002146:ERROR:ui/gl/angle_platform_impl.cc:34] mtl_command_buffer.mm:690 \
        (onCommandBufferCompleted): Completed MTLCommandBuffer failed, and error is Ignored (for causing prior/excessive GPU errors) \
        (00000004:kIOGPUCommandBufferCallbackErrorSubmissionsIgnored)";
    const TIMEOUT: &str = "[2203:6549092:1130/070245.959853:ERROR:ui/gl/angle_platform_impl.cc:34] mtl_command_buffer.mm:690 \
        (onCommandBufferCompleted): Completed MTLCommandBuffer failed, and error is Caused GPU Timeout Error \
        (00000002:kIOGPUCommandBufferCallbackErrorTimeout)";

    #[test]
    fn finds_the_poisoned_process() {
        assert_eq!(line_pid(IGNORED), Some(2203));
        assert_eq!(line_pid("no prefix"), None);
        assert_eq!(line_pid("[abc:1] x"), None);
        let other = IGNORED.replacen("2203", "77", 1);
        let text = [TIMEOUT, IGNORED, "[92471:1:x:INFO:CONSOLE:0] hi", IGNORED, &other].join("\n");
        assert_eq!(poisoned_pids(&text), vec![2203, 77], "timeouts alone are transient; one entry per process");
    }

    #[test]
    fn tails_whole_new_lines() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("cef.log");
        std::fs::write(&log, format!("{IGNORED}\n")).unwrap();
        let mut tail = Tail::at_end(&log);
        assert_eq!(tail.read(&log), "", "what was there before isn't read");
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"one\ntw").unwrap();
        assert_eq!(tail.read(&log), "one\n");
        file.write_all(b"o\n").unwrap();
        assert_eq!(tail.read(&log), "two\n", "a line split across reads comes whole");
        std::fs::write(&log, "fresh\n").unwrap();
        assert_eq!(tail.read(&log), "fresh\n", "a truncated log is read from the start");
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(&vec![b'x'; MAX_READ as usize + 10]).unwrap();
        file.write_all(b"\nlast\n").unwrap();
        assert_eq!(tail.read(&log), "last\n", "a burst is skipped to its tail, from a line start");
    }

    #[test]
    fn recovering_kills_a_child_and_repaints() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        recover(child.id() as i32);
        let status = child.wait().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(libc::SIGKILL));
        assert!(!take_restarted(), "not before the new GPU process is up");
        std::thread::sleep(REPAINT_AFTER);
        assert!(take_restarted());
        assert!(!take_restarted(), "once");
        recover(std::os::unix::process::parent_id() as i32);
        assert!(KILLED_AT.lock().unwrap().is_none(), "not a child: left alone");
    }

    #[test]
    fn only_children_are_ours() {
        assert_eq!(parent_of(std::process::id() as i32), Some(std::os::unix::process::parent_id() as i32));
        let child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert_eq!(parent_of(child.id() as i32), Some(std::process::id() as i32));
        let mut child = child;
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
