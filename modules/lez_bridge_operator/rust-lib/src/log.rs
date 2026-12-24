//! Structured JSON-lines logger writing to stderr and `operator.log` with 5 MB rotation.

use crate::status::format_rfc3339_ms;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const LOG_FILE_NAME: &str = "operator.log";
pub const LOG_OLD_FILE_NAME: &str = "operator.log.1";
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

struct LoggerInner {
    persistence_dir: Option<PathBuf>,
    max_bytes: u64,
    write_stderr: bool,
}

pub struct Logger {
    inner: Mutex<LoggerInner>,
}

impl Logger {
    pub fn new(persistence_dir: Option<PathBuf>) -> Self {
        Self::with_options(persistence_dir, MAX_LOG_BYTES, true)
    }

    pub fn with_options(
        persistence_dir: Option<PathBuf>,
        max_bytes: u64,
        write_stderr: bool,
    ) -> Self {
        Self {
            inner: Mutex::new(LoggerInner {
                persistence_dir,
                max_bytes: max_bytes.max(1),
                write_stderr,
            }),
        }
    }

    pub fn set_persistence_dir(&self, dir: PathBuf) {
        let mut guard = self.inner.lock().unwrap();
        guard.persistence_dir = Some(dir);
    }

    pub fn log(&self, ts_ms: u64, job: &str, level: &str, event: &str, fields: Value) {
        let record = json!({
            "ts": format_rfc3339_ms(ts_ms),
            "job": job,
            "level": level,
            "event": event,
            "fields": fields,
        });
        let mut line = match serde_json::to_string(&record) {
            Ok(s) => s,
            Err(_) => return,
        };
        line.push('\n');

        let guard = self.inner.lock().unwrap();
        if guard.write_stderr {
            let mut stderr = std::io::stderr();
            let _ = stderr.write_all(line.as_bytes());
        }
        if let Some(dir) = &guard.persistence_dir {
            let _ = append_with_rotation(dir, line.as_bytes(), guard.max_bytes);
        }
    }
}

fn append_with_rotation(dir: &Path, line: &[u8], max_bytes: u64) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let log_path = dir.join(LOG_FILE_NAME);
    let old_path = dir.join(LOG_OLD_FILE_NAME);

    let current_len = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    if current_len > 0 && current_len.saturating_add(line.len() as u64) > max_bytes {
        let _ = fs::remove_file(&old_path);
        let _ = fs::rename(&log_path, &old_path);
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    file.write_all(line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lez_bridge_op_log_{label}_{}_{}",
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotates_past_max_bytes_and_keeps_one_old_file() {
        let dir = temp_dir("rotate");
        let logger = Logger::with_options(Some(dir.clone()), 256, false);

        for i in 0..20 {
            logger.log(
                1_797_984_000_000 + i * 1_000,
                "noop",
                "info",
                "step_done",
                json!({"tick": i, "pad": "0123456789abcdef0123456789abcdef"}),
            );
        }

        let current = fs::read_to_string(dir.join(LOG_FILE_NAME)).unwrap();
        let old = fs::read_to_string(dir.join(LOG_OLD_FILE_NAME)).unwrap();
        assert!(!current.is_empty());
        assert!(!old.is_empty());
        assert!(current.len() <= 256);
        assert!(old.len() <= 256);

        // Every line in both files must be valid JSON with required keys.
        for content in [&current, &old] {
            for line in content.lines() {
                let v: Value = serde_json::from_str(line).unwrap();
                assert!(v.get("ts").and_then(Value::as_str).is_some());
                assert_eq!(v.get("job").and_then(Value::as_str), Some("noop"));
                assert_eq!(v.get("level").and_then(Value::as_str), Some("info"));
                assert_eq!(v.get("event").and_then(Value::as_str), Some("step_done"));
                assert!(v.get("fields").is_some());
            }
        }

        // Only active log and one old file exist in the directory.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
