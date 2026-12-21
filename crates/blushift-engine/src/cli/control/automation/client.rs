//! Local-only IPC client. No service start, configuration repair, token arguments,
//! redirected credentials, proxy use or generic IPC passthrough.
use super::super::Failure;
use crate::cli::{EXIT_OPERATION_FAILED, EXIT_SOURCE};
use crate::deps::env::ProbeEnv;
use crate::webui;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) struct LocalClient {
    agent: ureq::Agent,
    url: String,
    token: String,
}

fn unavailable() -> Failure {
    Failure(EXIT_SOURCE,"[WEBUI_UNAVAILABLE] 无法连接本机服务。请检查 WebUI 是否已开启、端口和当前用户的配置。写操作超时后请先查看 automation status。".into())
}
pub(super) fn incompatible() -> Failure {
    Failure(
        EXIT_SOURCE,
        "[WEBUI_INCOMPATIBLE] 服务响应不完整或版本不兼容，请确认正在运行的 Blushift 版本。".into(),
    )
}

impl LocalClient {
    pub(super) fn new(port: Option<u16>) -> Result<Self, Failure> {
        let path = webui::settings_path(&ProbeEnv::from_process());
        let settings=webui::read_settings(&path).ok().flatten()
            .filter(|s|webui::is_valid_token(&s.token))
            .ok_or_else(||Failure(EXIT_SOURCE,"[WEBUI_SETTINGS_UNAVAILABLE] 未找到此用户的有效 WebUI 配置。请先启用本机服务。".into()))?;
        let port = port.unwrap_or(settings.port);
        if !webui::is_valid_port(port) {
            return Err(unavailable());
        }
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(4)))
            .timeout_global(Some(Duration::from_secs(20)))
            .build()
            .into();
        Ok(Self {
            agent,
            url: format!("http://127.0.0.1:{port}/api/v1/ipc"),
            token: settings.token,
        })
    }

    pub(super) fn request(&self, cmd: &str, args: Value) -> Result<Value, Failure> {
        let body = json!({"cmd":cmd,"args":args}).to_string();
        let mut auth = ureq::http::HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| unavailable())?;
        auth.set_sensitive(true);
        let request = self
            .agent
            .post(&self.url)
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .header("X-Blushift-Confirm", "true");
        // Manual runs can include a synchronous disc probe. A timeout is never retried.
        let mut response = if cmd == "headless_run_now" {
            request
                .config()
                .timeout_global(Some(Duration::from_secs(900)))
                .build()
                .send(body.as_str())
        } else {
            request.send(body.as_str())
        }
        .map_err(|_| unavailable())?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(Failure(
                EXIT_SOURCE,
                "[WEBUI_UNAUTHORIZED] 本机服务拒绝访问，请确认端口与配置属于同一实例。".into(),
            ));
        }
        if (300..400).contains(&status) {
            return Err(incompatible());
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(32 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| unavailable())?;
        decode(
            status,
            serde_json::from_slice(&bytes).map_err(|_| incompatible())?,
        )
    }
}

fn decode(status: u16, mut body: Value) -> Result<Value, Failure> {
    if status == 200 && body["ok"] == true && body["data"].is_object() {
        return Ok(body["data"].take());
    }
    // Server diagnostics may contain URLs, tool output or configuration values.
    let message = match body["error"]["code"].as_str().unwrap_or("") {
        "headless_review_stale" => {
            "[HEADLESS_REVIEW_STALE] 选片已失效，请重新查看 automation status。"
        }
        "headless_settings_conflict" => {
            "[HEADLESS_SETTINGS_CONFLICT] 设置已更改，请重新读取后再保存。"
        }
        "headless_invalid_title_ids" => {
            "[HEADLESS_INVALID_TITLE_IDS] 选片编号缺失、重复或属于疑似假轨。"
        }
        "headless_no_active_job" => "[HEADLESS_NO_ACTIVE_JOB] 没有匹配的等待或活动任务。",
        "headless_no_disc" => "[HEADLESS_NO_DISC] 没有可处理的光盘。",
        "headless_invalid" => "[HEADLESS_INVALID] 设置或参数无效。",
        "headless_invalid_drive" => "[HEADLESS_INVALID_DRIVE] 光驱编号无效。",
        "headless_busy" => "[HEADLESS_BUSY] 光驱或任务正在使用中。",
        "headless_review_required" => "[HEADLESS_REVIEW_REQUIRED] 请先查看并处理待选任务。",
        "headless_output_missing" => "[HEADLESS_OUTPUT_MISSING] 请先设置输出目录。",
        "invalid_arguments" | "invalid_path" => {
            "[WEBUI_INVALID_ARGUMENTS] 请核对设置、路径和参数。"
        }
        "command_not_allowed" => "[WEBUI_COMMAND_NOT_ALLOWED] 服务不支持当前操作。",
        "dry_run_read_only" => "[DRY_RUN_READ_ONLY] 服务处于只读预演模式。",
        "" => return Err(incompatible()),
        _ => "[WEBUI_OPERATION_FAILED] 服务未接受本次操作，请检查服务状态与日志。",
    };
    Err(Failure(EXIT_OPERATION_FAILED, message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostics_and_redirects_never_become_cli_data() {
        let marker = "private-test-value";
        for (status, code) in [
            (200, "headless_review_stale"),
            (403, "dry_run_read_only"),
            (200, marker),
        ] {
            let err = decode(
                status,
                json!({"ok":false,"error":{"code":code,"message":marker}}),
            )
            .unwrap_err();
            assert!(!err.1.contains(marker));
        }
        assert!(decode(302, json!({"ok":true,"data":{"settings":{}}})).is_err());
        assert!(decode(200, json!({"ok":true})).is_err());
    }
}
