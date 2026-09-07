//! Local-timezone daily log file writer + timestamp formatter.
//!
//! Replaces `tracing_appender::rolling::daily`, which rotates on **UTC**
//! midnight (file names carry the UTC date). This writer opens
//! `omniiptv.log.YYYY-MM-DD` using the device's **local** date and rolls the
//! file at local midnight, so log files match the operator's calendar day.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

const PREFIX: &str = "omniiptv.log";

/// Rolling writer whose file name follows the local calendar date.
///
/// Owned exclusively by the non-blocking appender worker thread, so no locking
/// is needed; `&mut self` writes are already serialized there.
pub struct DailyLocal {
    dir: PathBuf,
    current: Option<(String, File)>,
}

impl DailyLocal {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            current: None,
        }
    }
}

impl io::Write for DailyLocal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let needs_open = match &self.current {
            Some((date, _)) => *date != today,
            None => true,
        };
        if needs_open {
            fs::create_dir_all(&self.dir)?;
            let path = self.dir.join(format!("{PREFIX}.{today}"));
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            self.current = Some((today, file));
        }
        let file = &mut self.current.as_mut().expect("file just opened").1;
        file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some((_, file)) = &mut self.current {
            file.flush()?;
        }
        Ok(())
    }
}

/// Formats event timestamps in local time with the zone offset, e.g.
/// `2026-09-07T22:10:11.123456+08:00`.
#[derive(Clone, Copy, Debug)]
pub struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(
        &self,
        w: &mut tracing_subscriber::fmt::format::Writer<'_>,
    ) -> core::fmt::Result {
        let now = chrono::Local::now();
        write!(w, "{}", now.format("%Y-%m-%dT%H:%M:%S%.6f%:z"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_creates_date_file() {
        let dir = std::env::temp_dir().join("omniiptv_log_local_test");
        let _ = fs::remove_dir_all(&dir);
        let mut w = DailyLocal::new(&dir);
        w.write_all(b"hello\n").expect("write");
        w.flush().expect("flush");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(dir.join(format!("{PREFIX}.{today}")).is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
