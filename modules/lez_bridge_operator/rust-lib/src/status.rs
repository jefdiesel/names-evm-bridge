//! Operator status types, UTC timestamp formatting, and `status.json` persistence.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const STATUS_FILE_NAME: &str = "status.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Stopped,
    Running,
    Stopping,
    Error,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Stopped => "stopped",
            JobState::Running => "running",
            JobState::Stopping => "stopping",
            JobState::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastStep {
    pub time: String,
    pub detail: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatus {
    pub state: JobState,
    pub interval_s: u64,
    pub ticks: u64,
    pub last_step: Option<LastStep>,
    pub next_run: Option<String>,
    pub last_error: Option<JobError>,
    /// outbound_watch: the last tick's `status.json` (at, level, line, window_left_s, digest, check_exit, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Value>,
    /// outbound_prep: the last tick's `status.json` (at, level, line, checkpoint_tip, checkpoint_msg, ready, anchor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep: Option<Value>,
    /// claim_relay: the relay's last snapshot (listening, payer, records by state, in flight, the start's checks,
    /// the payer's account last read, the last decision).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<Value>,
}

impl JobStatus {
    pub fn new(interval_s: u64) -> Self {
        Self {
            state: JobState::Stopped,
            interval_s,
            ticks: 0,
            last_step: None,
            next_run: None,
            last_error: None,
            watch: None,
            prep: None,
            relay: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperatorStatus {
    pub ok: bool,
    pub chain_id: i64,
    pub password_file_set: bool,
    pub updated_at: String,
    pub jobs: BTreeMap<String, JobStatus>,
}

/// Format Unix epoch milliseconds as UTC RFC3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_rfc3339_ms(epoch_ms: u64) -> String {
    let total_secs = epoch_ms / 1_000;
    let millis = epoch_ms % 1_000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, minute, second, millis
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 -> (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Atomically write `status.json` into `dir`.
pub fn write_status_to_dir(dir: &Path, status: &OperatorStatus) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create persistence dir: {e}"))?;
    let data = serde_json::to_string_pretty(status)
        .map_err(|e| format!("failed to serialize status: {e}"))?;
    let target = dir.join(STATUS_FILE_NAME);
    let tmp = dir.join(format!("{STATUS_FILE_NAME}.tmp.{}", std::process::id()));
    fs::write(&tmp, data).map_err(|e| format!("failed to write temp status: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| format!("failed to replace status.json: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rfc3339_timestamps_accurately() {
        assert_eq!(format_rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z (leap day): 1709210096789 ms
        assert_eq!(
            format_rfc3339_ms(1_709_210_096_789),
            "2024-02-29T12:34:56.789Z"
        );
        // 2026-12-23T00:00:00.000Z: 1797984000000 ms
        assert_eq!(
            format_rfc3339_ms(1_797_984_000_000),
            "2026-12-23T00:00:00.000Z"
        );
    }

    #[test]
    fn serializes_job_states_as_lowercase_names() {
        assert_eq!(serde_json::to_string(&JobState::Stopped).unwrap(), "\"stopped\"");
        assert_eq!(serde_json::to_string(&JobState::Running).unwrap(), "\"running\"");
        assert_eq!(serde_json::to_string(&JobState::Stopping).unwrap(), "\"stopping\"");
        assert_eq!(serde_json::to_string(&JobState::Error).unwrap(), "\"error\"");
    }
}
