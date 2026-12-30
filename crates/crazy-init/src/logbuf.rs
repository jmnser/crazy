//! Bounded in-memory log buffers for init and each service.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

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
        // Console errors are ignored: a missing console must not stop init.
        let _ = io::stderr().write_all(buf);
        let text = String::from_utf8_lossy(buf);
        for line in text.lines() {
            push(&self.log, line.to_owned());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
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
