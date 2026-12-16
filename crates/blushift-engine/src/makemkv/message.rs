//! `MSG` 行语义分类（信息 / 警告 / 错误 / 致命）。
//!
//! ## 为什么按 code 而不是按文本分类
//!
//! 在 Windows 中文环境下实测：robot 的 `MSG` 文本会被
//! **本地化**，例如启动消息是 `"MakeMKV v2.0.0 win(x64-release) 已启动"`、
//! 打开光盘失败是 `"打开光盘失败"`。因此诊断分支必须用 `MSG` 的 `code`
//! （官方 usage.txt：`code - unique message code, should be used to identify
//! particular string in language-neutral way.`），文本只用于展示/日志。
//!
//! 已知 code 表来源：ARM `arm/ripper/makemkv.py` 的 `MessageID` 枚举。
//! 表未覆盖的 code 默认按
//! [`MsgSeverity::Info`] 处理，绝不 panic。
//!
//! ## `MSG.flags` 兜底（`AP_UIMSG_xxx`）
//!
//! 官方 usage.txt 只说明 `flags` 是 `AP_UIMSG_xxx` 位掩码、未列具体值。硬编码表
//! 无法覆盖所有失败消息（LibreDrive 缺失、AACS2 volume key 未知、缺 JRE 等），
//! 因此 [`MessageInfo`] **保留 `flags`**，并对**未收录 code** 用
//! [`AP_UIMSG_OPERATION_FAILED`] 位做兜底：带失败位时提升为
//! [`MsgSeverity::Error`]。已收录 code 仍以 code 表为准，避免标志位语义复核前
//! 改变既有判定。`MSG:5004`（`%1 titles saved, %2 failed`）另按参数提升级别：
//! 失败数 > 0 或保存数为 0 时为 Error（0 保存等价整体失败）。
//!
//! ⚠ `AP_UIMSG_*` 取值是**占位值**（`apdefs.h` 未取得，usage.txt 未列值），
//! 待 M0 光驱窗口实测复核；若实测位不同只需改 [`AP_UIMSG_OPERATION_SUCCESS`] /
//! [`AP_UIMSG_OPERATION_FAILED`] 两个常量。

use serde::{Deserialize, Serialize};

/// `MSG:1005`：`%1 started`（版本/启动信息）。
pub const MSG_VERSION_INFO: u32 = 1005;
/// `MSG:3007`：使用直接光盘访问模式（LibreDrive 直读提示，信息）。
pub const MSG_DIRECT_DISC_ACCESS: u32 = 3007;
/// `MSG:2003`：读错误（多为非致命；盘面/读速问题）。
pub const MSG_READ_ERROR: u32 = 2003;
/// `MSG:2019`：写错误（多为致命，目标路径/空间问题）。
pub const MSG_WRITE_ERROR: u32 = 2019;
/// `MSG:3024`：复杂复用（仅提示，处理较慢）。
pub const MSG_COMPLEX_MULTIPLEX: u32 = 3024;
/// `MSG:3025`：标题被跳过（`--minlength` / 假标题等）。
pub const MSG_TITLE_SKIPPED: u32 = 3025;
/// `MSG:3028`：标题加入转换队列。
pub const MSG_TITLE_ADDED: u32 = 3028;
/// `MSG:3030`：字幕与其它流重复被跳过。
pub const MSG_SUBTITLE_SKIPPED_IDENTICAL: u32 = 3030;
/// `MSG:3034`：空音轨被跳过。
pub const MSG_AUDIO_SKIPPED_EMPTY: u32 = 3034;
/// `MSG:3307`：文件加入为标题（真机日志给出 title id ↔ mpls/m2ts 映射）。
pub const MSG_FILE_ADDED: u32 = 3307;
/// `MSG:3338`：**开始下载最新 HK**（真机实测；HK 卡死问题起点，判定逻辑见
/// [`crate::makemkv::hk`]）。
pub const MSG_HK_DOWNLOAD_STARTED: u32 = 3338;
/// `MSG:3339`：**自动 HK 下载已禁用或失败**（真机实测；不是卡死，通常可继续）。
pub const MSG_HK_DOWNLOAD_FAILED: u32 = 3339;
/// `MSG:5003`：保存标题失败。
pub const MSG_RIP_TITLE_ERROR: u32 = 5003;
/// `MSG:5004`：`%1 titles saved, %2 failed`（0 保存时等价失败）。
pub const MSG_RIP_COMPLETED: u32 = 5004;
/// `MSG:5005`：`%1 titles saved`（真机 mkv 日志）。
pub const MSG_RIP_TITLES_SAVED: u32 = 5005;
/// `MSG:5010`：**打开光盘失败**（致命；实测空托盘出现此 code）。
pub const MSG_DISC_OPEN_FAILED: u32 = 5010;
/// `MSG:5011`：操作成功完成（robot `info`/`mkv` 通用完成提示）。
pub const MSG_OPERATION_COMPLETED: u32 = 5011;
/// `MSG:5014`：开始保存（`Saving %1 titles into directory %2`）。
pub const MSG_RIP_SUMMARY_BEFORE: u32 = 5014;
/// `MSG:5021`：程序版本过旧（致命）。
pub const MSG_EVALUATION_APP_TOO_OLD: u32 = 5021;
/// `MSG:5036`：复制完成汇总（真机 mkv 日志：`复制完成。%1 个标题已保存。`）。
pub const MSG_RIP_COPY_COMPLETED: u32 = 5036;
/// `MSG:5037`：复制完成汇总。
pub const MSG_RIP_SUMMARY_AFTER: u32 = 5037;
/// `MSG:5050`：试用版剩余天数（信息）。
pub const MSG_TRIAL_DAYS_LEFT: u32 = 5050;
/// `MSG:5085`：已载入哈希表（MakeMKV 将校验 M2TS 完整性，信息）。
pub const MSG_HASH_TABLE_LOADED: u32 = 5085;
/// `MSG:5052`：评估期已过（仍可用免费功能，警告）。
pub const MSG_EVALUATION_EXPIRED_INFO: u32 = 5052;
/// `MSG:5055`：评估期已过且共享软件功能不可用（错误）。
pub const MSG_EVALUATION_EXPIRED_SHAREWARE: u32 = 5055;
/// `MSG:5080`：备份模式失败。
pub const MSG_RIP_BACKUP_FAILED: u32 = 5080;
/// `MSG:5096`：备份失败（前置/中间步骤）。
pub const MSG_RIP_BACKUP_FAILED_PRE: u32 = 5096;

/// `MSG.flags` 位掩码（`AP_UIMSG_xxx`）：操作成功。
///
/// ⚠ **占位值**：`apdefs.h` 未取得，usage.txt 只说明存在 `AP_UIMSG_xxx`；
/// 待 `apdefs.h` / M0 实测复核（见模块文档）。
pub const AP_UIMSG_OPERATION_SUCCESS: u32 = 0x01;
/// `MSG.flags` 位掩码（`AP_UIMSG_xxx`）：操作失败。
///
/// 未收录 code 携带该位时，[`severity_of`] 兜底提升为 [`MsgSeverity::Error`]。
/// ⚠ **占位值**（同上，待 M0 复核）。
pub const AP_UIMSG_OPERATION_FAILED: u32 = 0x02;

/// 消息严重级别（可比较：`Info < Warning < Error < Fatal`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgSeverity {
    /// 普通信息（进度、标题加入、完成汇总等）。
    Info,
    /// 警告（可继续，但结果可能不完整）。
    Warning,
    /// 错误（当前操作失败，但进程/盘可能仍可用）。
    Error,
    /// 致命（无法完成当前任务，通常需要提示用户）。
    Fatal,
}

impl MsgSeverity {
    /// 是否算失败（`Error`/`Fatal`）。
    pub fn is_failure(self) -> bool {
        self >= MsgSeverity::Error
    }

    /// 用于日志/UI 的英文短标签。
    pub fn label(self) -> &'static str {
        match self {
            MsgSeverity::Info => "info",
            MsgSeverity::Warning => "warning",
            MsgSeverity::Error => "error",
            MsgSeverity::Fatal => "fatal",
        }
    }
}

/// 一条 `MSG` 的结构化记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MessageInfo {
    /// robot `MSG` 的 code（语言无关，用于分支）。
    pub code: u32,
    /// robot `MSG` 的 flags（`AP_UIMSG_xxx` 位掩码；保留供兜底判定与诊断）。
    pub flags: u32,
    /// 由 [`severity_of`] 判定的级别。
    pub severity: MsgSeverity,
    /// 已知 code 的语义短名（未知 code 为 `None`）。
    pub label: Option<String>,
    /// 已格式化的消息文本（可能被本地化）。
    pub text: String,
    /// 格式串参数（不含 format 字段）。
    pub params: Vec<String>,
}

impl Default for MessageInfo {
    fn default() -> Self {
        Self {
            code: 0,
            flags: 0,
            severity: MsgSeverity::Info,
            label: None,
            text: String::new(),
            params: Vec::new(),
        }
    }
}

impl MessageInfo {
    /// 由 `MSG` 行字段构造。
    ///
    /// `severity` 由 [`severity_of`] 结合 code / flags / params 判定（例如
    /// `MSG:5004` 的失败数、未收录 code 的 `AP_UIMSG_OPERATION_FAILED` 兜底）。
    pub fn new(code: u32, flags: u32, text: impl Into<String>, params: Vec<String>) -> Self {
        Self {
            code,
            flags,
            severity: severity_of(code, flags, &params),
            label: label(code).map(str::to_string),
            text: text.into(),
            params,
        }
    }

    /// 是否是「打开光盘失败」（`MSG:5010`）。
    pub fn is_disc_open_failure(&self) -> bool {
        self.code == MSG_DISC_OPEN_FAILED
    }

    /// 是否算失败（错误/致命）。
    pub fn is_failure(&self) -> bool {
        self.severity.is_failure()
    }
}

/// 由 `MSG` code 判定基础严重级别（不看 flags/params）。
///
/// 未收录的 code 返回 [`MsgSeverity::Info`]（保守：不误报为错误）；
/// `MSG:5004` 的上下文相关级别见 [`severity_of`]。
pub fn severity(code: u32) -> MsgSeverity {
    match code {
        MSG_READ_ERROR
        | MSG_COMPLEX_MULTIPLEX
        | MSG_TITLE_SKIPPED
        | MSG_SUBTITLE_SKIPPED_IDENTICAL
        | MSG_AUDIO_SKIPPED_EMPTY
        | MSG_HK_DOWNLOAD_FAILED
        | MSG_EVALUATION_EXPIRED_INFO => MsgSeverity::Warning,
        MSG_WRITE_ERROR
        | MSG_RIP_TITLE_ERROR
        | MSG_EVALUATION_EXPIRED_SHAREWARE
        | MSG_RIP_BACKUP_FAILED
        | MSG_RIP_BACKUP_FAILED_PRE => MsgSeverity::Error,
        MSG_DISC_OPEN_FAILED | MSG_EVALUATION_APP_TOO_OLD => MsgSeverity::Fatal,
        // 1005 / 3007 / 3338 / 3307 / 5004 / 5005 / 5011 / 5014 / 5036 / 5037 / 5050 /
        // 5085 / 其余：信息（3338 只是「开始下载 HK」，卡死判定见 `makemkv::hk`）。
        _ => MsgSeverity::Info,
    }
}

/// 由 `MSG` code + flags + 参数判定最终严重级别（[`MessageInfo::new`] 使用）。
///
/// 1. 已收录 code 按 [`severity`] 表（**flags 不改变已收录判定**，避免标志位语义
///    复核前引入回归）；
/// 2. `MSG:5004` 按参数提升：失败数 > 0 或保存数为 0 → [`MsgSeverity::Error`]
///    （0 保存等价整体失败）；
/// 3. 未收录 code 且 flags 带 [`AP_UIMSG_OPERATION_FAILED`] 位 → Error
///    （LibreDrive 缺失、AACS2 volume key 未知、缺 JRE 等未硬编码 code 的失败
///    消息靠这一层兜底）；
/// 4. 其余保持 Info（保守，不误报）。
pub fn severity_of(code: u32, flags: u32, params: &[String]) -> MsgSeverity {
    if code == MSG_RIP_COMPLETED {
        let base = rip_completed_severity(params);
        return raise_for_failed_flag(base, flags);
    }
    let base = severity(code);
    if label(code).is_none() {
        return raise_for_failed_flag(base, flags);
    }
    base
}

/// `MSG:5004` 完成汇总的严重级别（参数：保存数、失败数）。
fn rip_completed_severity(params: &[String]) -> MsgSeverity {
    let saved = params.first().and_then(|param| parse_count(param));
    let failed = params.get(1).and_then(|param| parse_count(param));
    if failed.is_some_and(|failed| failed > 0) || saved == Some(0) {
        MsgSeverity::Error
    } else {
        MsgSeverity::Info
    }
}

/// 未收录 code 的 flags 兜底：`Info` 且带失败位时提升为 Error。
fn raise_for_failed_flag(base: MsgSeverity, flags: u32) -> MsgSeverity {
    if base == MsgSeverity::Info && flags & AP_UIMSG_OPERATION_FAILED != 0 {
        MsgSeverity::Error
    } else {
        base
    }
}

fn parse_count(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok()
}

/// 已知 code 的语义短名（用于日志/UI 角标；未知返回 `None`）。
pub fn label(code: u32) -> Option<&'static str> {
    match code {
        MSG_VERSION_INFO => Some("version_info"),
        MSG_DIRECT_DISC_ACCESS => Some("direct_disc_access"),
        MSG_READ_ERROR => Some("read_error"),
        MSG_WRITE_ERROR => Some("write_error"),
        MSG_COMPLEX_MULTIPLEX => Some("complex_multiplex"),
        MSG_TITLE_SKIPPED => Some("title_skipped"),
        MSG_TITLE_ADDED => Some("title_added"),
        MSG_SUBTITLE_SKIPPED_IDENTICAL => Some("subtitle_skipped_identical"),
        MSG_AUDIO_SKIPPED_EMPTY => Some("audio_skipped_empty"),
        MSG_FILE_ADDED => Some("file_added"),
        MSG_HK_DOWNLOAD_STARTED => Some("hk_download_started"),
        MSG_HK_DOWNLOAD_FAILED => Some("hk_download_failed"),
        MSG_RIP_TITLE_ERROR => Some("rip_title_error"),
        MSG_RIP_COMPLETED => Some("rip_completed"),
        MSG_RIP_TITLES_SAVED => Some("rip_titles_saved"),
        MSG_DISC_OPEN_FAILED => Some("disc_open_failed"),
        MSG_OPERATION_COMPLETED => Some("operation_completed"),
        MSG_RIP_SUMMARY_BEFORE => Some("rip_summary_before"),
        MSG_EVALUATION_APP_TOO_OLD => Some("evaluation_app_too_old"),
        MSG_RIP_COPY_COMPLETED => Some("rip_copy_completed"),
        MSG_RIP_SUMMARY_AFTER => Some("rip_summary_after"),
        MSG_TRIAL_DAYS_LEFT => Some("trial_days_left"),
        MSG_HASH_TABLE_LOADED => Some("hash_table_loaded"),
        MSG_EVALUATION_EXPIRED_INFO => Some("evaluation_expired_info"),
        MSG_EVALUATION_EXPIRED_SHAREWARE => Some("evaluation_expired_shareware"),
        MSG_RIP_BACKUP_FAILED => Some("rip_backup_failed"),
        MSG_RIP_BACKUP_FAILED_PRE => Some("rip_backup_failed_pre"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_open_failed_is_fatal() {
        assert_eq!(severity(MSG_DISC_OPEN_FAILED), MsgSeverity::Fatal);
        let info = MessageInfo::new(MSG_DISC_OPEN_FAILED, 0, "打开光盘失败", vec![]);
        assert_eq!(info.flags, 0);
        assert!(info.is_disc_open_failure());
        assert!(info.is_failure());
        assert_eq!(info.label.as_deref(), Some("disc_open_failed"));

        // flags 不影响已收录 code 的基础判定（4010 之类未知码才用 flags 兜底）。
        let flagged = MessageInfo::new(
            MSG_DISC_OPEN_FAILED,
            AP_UIMSG_OPERATION_FAILED,
            "打开光盘失败",
            vec![],
        );
        assert_eq!(flagged.severity, MsgSeverity::Fatal);
    }

    #[test]
    fn severity_ordering_and_unknown_codes() {
        assert!(MsgSeverity::Warning > MsgSeverity::Info);
        assert!(MsgSeverity::Fatal > MsgSeverity::Error);
        assert_eq!(severity(999_999), MsgSeverity::Info);
        assert!(label(999_999).is_none());
        assert_eq!(severity(MSG_TITLE_SKIPPED), MsgSeverity::Warning);
        assert_eq!(severity(MSG_RIP_BACKUP_FAILED), MsgSeverity::Error);
    }

    #[test]
    fn rip_completed_5004_is_error_when_failures_or_zero_saved() {
        // 2 保存 / 1 失败 → Error。
        let partial = MessageInfo::new(
            MSG_RIP_COMPLETED,
            0,
            "2 titles saved, 1 failed",
            vec!["2".into(), "1".into()],
        );
        assert_eq!(partial.label.as_deref(), Some("rip_completed"));
        assert_eq!(partial.severity, MsgSeverity::Error);
        assert!(partial.is_failure());

        // 0 保存 → Error（review Major 7：0 保存等价整体失败）。
        let zero = MessageInfo::new(
            MSG_RIP_COMPLETED,
            0,
            "0 titles saved, 0 failed",
            vec!["0".into(), "0".into()],
        );
        assert_eq!(zero.severity, MsgSeverity::Error);

        // 全部成功 → Info。
        let ok = MessageInfo::new(
            MSG_RIP_COMPLETED,
            0,
            "3 titles saved, 0 failed",
            vec!["3".into(), "0".into()],
        );
        assert_eq!(ok.severity, MsgSeverity::Info);

        // 参数缺失/畸形：保持 Info，除非 flags 明确失败。
        assert_eq!(severity_of(MSG_RIP_COMPLETED, 0, &[]), MsgSeverity::Info);
        assert_eq!(
            severity_of(MSG_RIP_COMPLETED, AP_UIMSG_OPERATION_FAILED, &[]),
            MsgSeverity::Error
        );
    }

    #[test]
    fn unknown_code_with_failed_flag_falls_back_to_error() {
        // LibreDrive/AACS/JRE 等未收录失败消息：code 表外，靠 AP_UIMSG 失败位兜底。
        let msg = MessageInfo::new(
            5099,
            AP_UIMSG_OPERATION_FAILED,
            "The volume key is unknown for this disc",
            vec![],
        );
        assert_eq!(msg.severity, MsgSeverity::Error);
        assert!(msg.is_failure());
        assert!(msg.label.is_none());

        // 无失败位 → 保守 Info；成功位不影响。
        assert_eq!(severity_of(5099, 0, &[]), MsgSeverity::Info);
        assert_eq!(
            severity_of(5099, AP_UIMSG_OPERATION_SUCCESS, &[]),
            MsgSeverity::Info
        );
        // 已收录信息类 code 即使带失败位也不改判定。
        assert_eq!(
            severity_of(MSG_VERSION_INFO, AP_UIMSG_OPERATION_FAILED, &[]),
            MsgSeverity::Info
        );
    }

    #[test]
    fn hk_download_codes_from_real_logs_are_classified() {
        // 光盘信息样本的中文消息。
        let started = MessageInfo::new(
            MSG_HK_DOWNLOAD_STARTED,
            0,
            "正在下载最新 HK 至 C:\\Users\\ExampleUser/.MakeMKV ...",
            vec!["HK".into(), "C:\\Users\\ExampleUser/.MakeMKV".into()],
        );
        assert_eq!(started.severity, MsgSeverity::Info);
        assert!(!started.is_failure());
        assert_eq!(started.label.as_deref(), Some("hk_download_started"));

        let failed = MessageInfo::new(
            MSG_HK_DOWNLOAD_FAILED,
            0,
            "自动 HK 下载已禁用或者失败。",
            vec![],
        );
        assert_eq!(failed.severity, MsgSeverity::Warning);
        assert!(!failed.is_failure(), "3339 是警告而不是致命失败");
        assert_eq!(failed.label.as_deref(), Some("hk_download_failed"));

        // mkv-short-rip.log 的完成/保存提示不得被误判为失败。
        for code in [
            MSG_OPERATION_COMPLETED,
            MSG_RIP_TITLES_SAVED,
            MSG_RIP_COPY_COMPLETED,
            MSG_RIP_SUMMARY_BEFORE,
            MSG_HASH_TABLE_LOADED,
            MSG_TRIAL_DAYS_LEFT,
            MSG_DIRECT_DISC_ACCESS,
        ] {
            assert_eq!(severity(code), MsgSeverity::Info, "code={code}");
            assert!(label(code).is_some(), "code={code} 应有语义短名");
        }
        assert_eq!(
            severity_of(MSG_HK_DOWNLOAD_FAILED, AP_UIMSG_OPERATION_FAILED, &[]),
            MsgSeverity::Warning,
            "已收录 code 的级别不被 flags 覆盖（保持既有约定）"
        );
    }
}
