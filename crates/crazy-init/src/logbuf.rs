//! Bounded in-memory log buffers for init and each service.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Keeps the newest lines up to a byte budget.
#[derive(Debug)]
pub(crate) struct LogBuffer {
    lines: VecDeque<String>,
    bytes: usize,
    max_bytes: usize,
}

impl LogBuffer {
    pub(crate) const fn new(max_bytes: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// Appends a line, dropping the oldest lines when over budget.
    pub(crate) fn push(&mut self, line: String) {
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        while self.bytes > self.max_bytes {
            let Some(old) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= old.len() + 1;
        }
    }

    /// Returns all lines joined with newlines.
    pub(crate) fn text(&self) -> String {
        let mut out = String::with_capacity(self.bytes);
        for line in &self.lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// A log buffer shared between writers and the HTTP server.
pub(crate) type SharedLog = Arc<Mutex<LogBuffer>>;

/// Creates a shared log buffer of `max_bytes`.
pub(crate) fn shared(max_bytes: usize) -> SharedLog {
    Arc::new(Mutex::new(LogBuffer::new(max_bytes)))
}

/// Appends a line to a shared buffer. A poisoned lock still holds valid lines.
pub(crate) fn push(log: &SharedLog, line: String) {
    log.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(line);
}

/// Returns the text of a shared buffer.
pub(crate) fn text(log: &SharedLog) -> String {
    log.lock().unwrap_or_else(PoisonError::into_inner).text()
}

enum ConsoleMsg {
    Line(String),
    Flush(SyncSender<()>),
}

fn console_queue() -> Option<&'static SyncSender<ConsoleMsg>> {
    static QUEUE: OnceLock<Option<SyncSender<ConsoleMsg>>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (tx, rx) = sync_channel::<ConsoleMsg>(1024);
            std::thread::Builder::new()
                .name("console".to_owned())
                .spawn(move || {
                    let mut err = io::stderr();
                    for msg in rx {
                        match msg {
                            ConsoleMsg::Line(line) => drop(writeln!(err, "{line}")),
                            ConsoleMsg::Flush(done) => drop(done.send(())),
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Writes a line to the console from a dedicated thread. A slow serial console or a stopped
/// terminal must not block the runtime that pets the watchdog, so lines are dropped when the
/// queue is full.
pub(crate) fn console(line: String) {
    if let Some(tx) = console_queue() {
        let _ = tx.try_send(ConsoleMsg::Line(line));
    }
}

/// Waits up to a second for queued console lines, so the last words before a reboot are shown.
pub(crate) fn flush_console() {
    let Some(tx) = console_queue() else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let (done, wait) = sync_channel(1);
    let mut msg = ConsoleMsg::Flush(done);
    // A stuck console must not stop the reboot, so neither step blocks past the deadline.
    while let Err(TrySendError::Full(back)) = tx.try_send(msg) {
        if std::time::Instant::now() >= deadline {
            return;
        }
        msg = back;
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = wait.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
}

/// `tracing` writer that copies init's own log to the console and to a [`SharedLog`].
#[derive(Clone)]
pub(crate) struct TeeWriter {
    log: SharedLog,
}

impl TeeWriter {
    pub(crate) const fn new(log: SharedLog) -> Self {
        Self { log }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        for line in text.lines() {
            console(line.to_owned());
            push(&self.log, line.to_owned());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_oldest_lines_over_budget() {
        let mut log = LogBuffer::new(10);
        log.push("aaaa".into());
        log.push("bbbb".into());
        assert_eq!(log.text(), "aaaa\nbbbb\n");
        log.push("cc".into());
        assert_eq!(log.text(), "bbbb\ncc\n");
        log.push("x".repeat(20));
        assert_eq!(log.text(), "");
    }
}
