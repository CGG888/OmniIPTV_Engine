//! Log writer fan-out: forwards each completed log line to the `/ws` log bus
//! while writing the original output unchanged (WS-LIVE2 phase 1).
//!
//! Wraps any `tracing_subscriber::fmt::writer::MakeWriter` (the existing
//! file+stderr tee) so the formatted stream reaches the file/stderr exactly as
//! before, and each `\n`-terminated line is additionally mirrored to
//! `omni_web_api::log_stream::emit`. Partial (non-newline) writes are buffered;
//! forwarding is fire-and-forget and can never block or alter the log bytes.

use std::io::{self, Write};

use tracing_subscriber::fmt::writer::MakeWriter;

/// `MakeWriter` wrapper around another make-writer (typically the tee of the
/// non-blocking daily file writer and stderr).
pub struct FanOut<W> {
    inner: W,
}

impl<W> FanOut<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<'a, W> MakeWriter<'a> for FanOut<W>
where
    W: MakeWriter<'a>,
{
    type Writer = FanWriter<'a, W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        FanWriter {
            inner: self.inner.make_writer(),
            pending: Vec::new(),
        }
    }
}

/// One event's writer: writes through to the inner writer and mirrors every
/// completed line to the shared log bus.
pub struct FanWriter<'a, IW> {
    inner: IW,
    pending: Vec<u8>,
}

impl<'a, IW> Write for FanWriter<'a, IW>
where
    IW: Write,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            let end = pos + 1;
            let line = String::from_utf8_lossy(&self.pending[..pos]);
            omni_web_api::log_stream::emit(&line);
            self.inner.write_all(&self.pending[..end])?;
            self.pending.drain(..end);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            // Trailing line without a newline (process shutdown): forward it
            // as-is and mirror it once so the bus still shows the last line.
            let line = String::from_utf8_lossy(&self.pending);
            omni_web_api::log_stream::emit(&line);
            self.inner.write_all(&self.pending)?;
            self.pending.clear();
        }
        self.inner.flush()
    }
}
