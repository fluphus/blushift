//! Headless V2 domain rules shared by the desktop daemon and the Linux headless daemon.
//!
//! This module contains **no archive dependency**: settings normalisation, staging layout,
//! ScreenPass protection and webhook payloads are pure data/logic.

pub mod config;
pub mod screenpass;
pub mod staging;
pub mod webhook;

pub use config::{HeadlessSettings, NormalizedSettings};
pub use screenpass::{detect_screenpass, ScreenPassDetection};
pub use staging::{auto_min_free_bytes, DiscKind};
pub use webhook::HeadlessWebhookPayload;

/// Headless V2 schema version (settings / webhook contracts).
pub const HEADLESS_SCHEMA_VERSION: u32 = 2;

/// Stable error codes for headless configuration and jobs.
pub mod codes {
    pub const HEADLESS_CONFIG_INVALID: &str = "HEADLESS_CONFIG_INVALID";
    pub const HEADLESS_CONFIG_DEPRECATED: &str = "HEADLESS_CONFIG_DEPRECATED";
    pub const HEADLESS_DRYRUN_REMOVED: &str = "HEADLESS_DRYRUN_REMOVED";
    pub const HEADLESS_CONFIG_IO: &str = "HEADLESS_CONFIG_IO";
    pub const HEADLESS_CONFIG_PARSE: &str = "HEADLESS_CONFIG_PARSE";
    pub const HEADLESS_OUTPUT_DIR_MISSING: &str = "HEADLESS_OUTPUT_DIR_MISSING";
    pub const HEADLESS_OUTPUT_NOT_DIRECTORY: &str = "HEADLESS_OUTPUT_NOT_DIRECTORY";
    pub const HEADLESS_OUTPUT_CREATE_FAILED: &str = "HEADLESS_OUTPUT_CREATE_FAILED";
    pub const HEADLESS_TOOL_MISSING: &str = "HEADLESS_TOOL_MISSING";
    pub const HEADLESS_TOOL_NOT_EXECUTABLE: &str = "HEADLESS_TOOL_NOT_EXECUTABLE";
    pub const HEADLESS_STAGING_MOVE_FAILED: &str = "HEADLESS_STAGING_MOVE_FAILED";
    pub const HEADLESS_DISK_STAT_FAILED: &str = "HEADLESS_DISK_STAT_FAILED";
    pub const HEADLESS_SCREENPASS_DETECTED: &str = "HEADLESS_SCREENPASS_DETECTED";
    pub const HEADLESS_WEBHOOK_FAILED: &str = "HEADLESS_WEBHOOK_FAILED";
    pub const HEADLESS_LOCK_FAILED: &str = "HEADLESS_LOCK_FAILED";
    pub const HEADLESS_EXEC_SPAWN_FAILED: &str = "HEADLESS_EXEC_SPAWN_FAILED";
    pub const HEADLESS_EXEC_WAIT_FAILED: &str = "HEADLESS_EXEC_WAIT_FAILED";
    pub const HEADLESS_MAKEMKV_FAILED: &str = "HEADLESS_MAKEMKV_FAILED";
    pub const HEADLESS_CYANRIP_FAILED: &str = "HEADLESS_CYANRIP_FAILED";
    pub const HEADLESS_CD_WHOLE_IMAGE_FAILED: &str = "HEADLESS_CD_WHOLE_IMAGE_FAILED";
    pub const HEADLESS_TOC_READ_FAILED: &str = "HEADLESS_TOC_READ_FAILED";
    pub const HEADLESS_MUSICBRAINZ_FAILED: &str = "HEADLESS_MUSICBRAINZ_FAILED";
    pub const HEADLESS_EJECT_FAILED: &str = "HEADLESS_EJECT_FAILED";
}

/// Prefix a message with its stable `[CODE]` marker.
pub(crate) fn coded(code: &str, message: impl Into<String>) -> String {
    format!("[{code}] {}", message.into())
}

// ---------------------------------------------------------------------------
// Time helpers (no chrono dependency; UTC only)
// ---------------------------------------------------------------------------

/// Unix seconds → UTC civil date/time.
pub fn civil_from_unix_seconds(seconds: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;

    // Howard Hinnant: inverse of days_from_civil.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    let year = (if month <= 2 { year + 1 } else { year }) as i32;
    (year, month, day, hour, minute, second)
}

/// `YYYY-MM-DD HH:MM:SSZ` (log format).
pub fn format_utc(seconds: i64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(seconds);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

/// `YYYY-MM-DDTHH:MM:SSZ` (webhook `finishedAt`, ISO-8601 UTC).
pub fn format_utc_iso(seconds: i64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(seconds);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// `YYYYMMDD-HHMMSS` (backup directory name token).
pub fn timestamp_token(seconds: i64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(seconds);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// `HHMMSS` (CD default directory name).
pub fn time_token(seconds: i64) -> String {
    let (_, _, _, hour, minute, second) = civil_from_unix_seconds(seconds);
    format!("{hour:02}{minute:02}{second:02}")
}

/// `YYYY-MM-DD` (CD session directory date).
pub fn session_date(seconds: i64) -> String {
    let (year, month, day, _, _, _) = civil_from_unix_seconds(seconds);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Current Unix seconds (0 if the clock is unavailable; never panics).
pub fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting_matches_known_epochs() {
        assert_eq!(civil_from_unix_seconds(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(format_utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(86_399), "1970-01-01 23:59:59Z");
        assert_eq!(timestamp_token(0), "19700101-000000");
        assert_eq!(time_token(3_661), "010101");
        assert_eq!(session_date(0), "1970-01-01");
        // 2000-01-01T00:00:00Z
        assert_eq!(format_utc_iso(946_684_800), "2000-01-01T00:00:00Z");
    }

    #[test]
    fn coded_prefix_is_stable() {
        assert_eq!(
            coded(codes::HEADLESS_DRYRUN_REMOVED, "x"),
            "[HEADLESS_DRYRUN_REMOVED] x"
        );
    }
}
