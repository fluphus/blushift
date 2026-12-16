//! Headless webhook contract: strict URL validation, credential-safe redaction and the V2
//! job-finished payload (same field names as the Linux daemon).

use serde::Serialize;

/// Payload sent once at a terminal job state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessWebhookPayload {
    pub event: String,
    pub platform: String,
    pub drive: String,
    pub disc_kind: String,
    pub label: Option<String>,
    pub mode: String,
    pub outcome: String,
    pub destination: Option<String>,
    pub ejected: bool,
    pub error: Option<String>,
    pub elapsed_seconds: u64,
    pub finished_at: String,
}

impl HeadlessWebhookPayload {
    /// Build the canonical `headless_job_finished` payload.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        platform: impl Into<String>,
        drive: impl Into<String>,
        disc_kind: impl Into<String>,
        label: Option<String>,
        mode: impl Into<String>,
        outcome: impl Into<String>,
        destination: Option<String>,
        ejected: bool,
        error: Option<String>,
        elapsed_seconds: u64,
        finished_at: impl Into<String>,
    ) -> Self {
        Self {
            event: "headless_job_finished".to_string(),
            platform: platform.into(),
            drive: drive.into(),
            disc_kind: disc_kind.into(),
            label,
            mode: mode.into(),
            outcome: outcome.into(),
            destination,
            ejected,
            error,
            elapsed_seconds,
            finished_at: finished_at.into(),
        }
    }

    /// Serialize to the JSON body used by the webhook POST.
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Validate a webhook URL (pure function).
///
/// - Empty → `Ok(None)` (notifications disabled).
/// - Must be `http://` or `https://` with a non-empty host.
/// - Rejects whitespace/control characters.
/// - Returns the trimmed URL.
pub fn validate_webhook_url(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!(
            "webhookUrl 含空白/控制字符，已忽略：{trimmed:?}（URL 必须单行且不能有空格）"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(format!(
            "webhookUrl=`{trimmed}` 非法（只支持 http:// 或 https://），已忽略"
        ));
    }
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() {
        return Err(format!("webhookUrl=`{trimmed}` 缺少主机名，已忽略"));
    }
    Ok(Some(trimmed.to_string()))
}

/// Log-safe webhook URL: scheme + host only, no path/query/credentials.
///
/// `https://user:pass@example.test/hook?token=secret` →
/// `https://example.test/<redacted>`.
pub fn redact_webhook_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid-url>".to_string();
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim();
    // Strip URL userinfo (user:pass@host): logs must never contain credentials.
    let host = host.rsplit_once('@').map(|(_, host)| host).unwrap_or(host);
    if host.is_empty() {
        format!("{scheme}://<invalid-host>/<redacted>")
    } else {
        format!("{scheme}://{host}/<redacted>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_validation_is_strict() {
        assert_eq!(validate_webhook_url("").expect("empty"), None);
        assert_eq!(
            validate_webhook_url(" https://example.test/hook ")
                .expect("trimmed")
                .as_deref(),
            Some("https://example.test/hook")
        );
        assert_eq!(
            validate_webhook_url("http://127.0.0.1:8080/x")
                .expect("loopback")
                .as_deref(),
            Some("http://127.0.0.1:8080/x")
        );
        for invalid in [
            "ftp://example.test/hook",
            "example.test/hook",
            "https://",
            "https:///path",
            "https://example.test/hook with space",
            "https://example.test/hook\nnext",
        ] {
            assert!(
                validate_webhook_url(invalid).is_err(),
                "expected rejection: {invalid:?}"
            );
        }
    }

    #[test]
    fn webhook_url_redaction_hides_path_query_and_credentials() {
        assert_eq!(
            redact_webhook_url("https://example.test/hook?token=secret"),
            "https://example.test/<redacted>"
        );
        assert_eq!(
            redact_webhook_url("http://user:pass@host:8080/a/b"),
            "http://host:8080/<redacted>"
        );
        assert_eq!(redact_webhook_url("not-a-url"), "<invalid-url>");
        assert_eq!(
            redact_webhook_url("https://"),
            "https://<invalid-host>/<redacted>"
        );
    }

    #[test]
    fn payload_matches_v2_field_names() {
        let payload = HeadlessWebhookPayload::new(
            "linux",
            "/dev/sr0",
            "bd",
            Some("Movie".to_string()),
            "mkv",
            "success",
            Some("/output/Movie".to_string()),
            true,
            None,
            321,
            "2026-01-02T03:04:05Z",
        );
        let value = serde_json::to_value(&payload).expect("serialize");
        assert_eq!(value["event"], "headless_job_finished");
        assert_eq!(value["platform"], "linux");
        assert_eq!(value["discKind"], "bd");
        assert_eq!(value["mode"], "mkv");
        assert_eq!(value["outcome"], "success");
        assert_eq!(value["elapsedSeconds"], 321);
        assert_eq!(value["finishedAt"], "2026-01-02T03:04:05Z");
        assert!(value["error"].is_null());
        assert!(value.get("disc_kind").is_none());
        let body = payload.to_json_string().expect("json body");
        assert!(body.contains("\"headless_job_finished\""));
    }
}
