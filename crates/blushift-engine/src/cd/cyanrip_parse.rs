//! cyanrip stdout 行解析（纯离线协议层，可在无光驱/无网络环境 `cargo test`）。
//!
//! ## 依据（2026-11 抓取的 cyanrip master 源码）
//!
//! cyanrip 把「日志」与「终端输出」同时写到 stdout（`cyanrip_log()` 内部
//! `vprintf + fflush(stdout)`），没有 JSON/状态文件，进度只能解析文本：
//!
//! - 进度行（`src/cyanrip_main.c::crip_progress_report()`）：用 `\r` 原地刷新、
//!   **不带 `\n`**：
//!
//!   ```text
//!   <action> track <N>, progress - <pct>%[, ETA - <...>][, errors - <N>]
//!   ```
//!
//!   `<action>` ∈ {`Ripping`, `Ripping and encoding`}；行尾会用空格补齐到历史最长
//!   行宽，因此解析前必须 `trim_end`。`ETA` 有 `s`/`m`/`h m` 三种形态；`errors`
//!   是**本轨自开始以来**的未修正错误数。`\r` 刷新行与 `\n` 行混排，所以本解析器
//!   同时按 `\r` / `\n` 切行（`\r\n` 视为一次切分，不产生空行）。
//!
//! - 单轨结束（`cyanrip_rip_track()` 尾部）：
//!   `Track <N> ripped and encoded successfully!` /
//!   `Track <N> ripped and encoded with errors.`（数据轨另有
//!   `Track <N> ripped successfully!` / `Track <N> ripped with errors.`，
//!   后端用 `-X` 跳过数据轨时不会出现）。
//!
//! - 读帧失败（`cyanrip_read_frame()` / 数据轨循环）：音频轨为
//!   `Frame read failed!`（**无 LSN**，无法定位扇区）；数据轨为
//!   `Frame read failed at LSN <L>!`。`cdio error: ...`、`Sector EDC mismatch at
//!   LSN <L>!` 行也视为错误诊断。
//!
//! - 结尾汇总：`Ripping errors: <N>`；`Paranoia status counts:` 块对非零计数
//!   打印带空格对齐的 `READERR: <N>`（底层短读，启用校验时可恢复）和
//!   `SKIP: <N>`（重试后仍缺数据，libcdio-paranoia 借用读块或补零）。
//!
//! - 每轨报告紧跟结束行之后，其中 `  Preemphasis:   none detected` /
//!   `present (TOC)` / `present (subcode)[ (deemphasis applied)]` 用来回填
//!   [`crate::cd::backend::CapturedDisc::pre_emphasis_tracks`]。
//!
//! - `-Z`（R95 已传）整轨重复抓取报告（R103）：每轮完整重读该轨后打印
//!   `\nRepeating ripping (<x> out of <N> matches for current checksum <CRC>)\n`
//!   或接受时 `\nDone; (<x> out of <N> matches for current checksum <CRC>)\n`；
//!   达到 `-r` 重复上限仍未一致时 `\nDone; (no matches found, but hit repeat
//!   limit of <R>)\n`。这些行不带轨道号，用最近一条进度行的轨道号关联
//!   （[`CyanripEvent::RepeatCheck`]）。依据：cyanrip `src/cyanrip_main.c:1163-1211`
//!   （v0.9.3.1 行为相同）；whipper `program/cdparanoia.py:344-391` 的 test&copy
//!   双读 CRC 一致性语义。**不是**数据库校验，最终以 AR/CTDB 为准。
//!   R226：行内 `current checksum` 是 cyanrip **未取反**的 running CRC，最终
//!   `EAC CRC32` 为 `raw ^ UINT32_MAX`；解析时已转换，见 [`parse_repeat_check`]。
//!
//! ## 未决（真实环境实测确认）
//!
//! 上述格式来自官方源码而非真实运行输出；解析器按「前缀 + 宽松数值」实现，
//! 未知行一律忽略（可扩展），真实输出若有方言差异只需在此文件补 fixture。

use std::fmt;

use super::backend::RepeatReadVerification;

/// 单轨进度事件。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackProgress {
    /// cyanrip 报告的 CD 轨道号（TOC 轨道号；Track 01 pregap 被 `-p 1=track`
    /// 拆出时为 0）。
    pub track_number: u8,
    /// 本轨完成百分比（0.0..=100.0）。
    pub percent: f64,
    /// 本轨自开始以来的未修正错误数（cyanrip 的 `errors - N` 字段）。
    pub errors: u32,
}

/// 诊断行严重级别（只用于日志/排序，具体错误分类在 `cyanrip.rs`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLevel {
    /// 致命（设备打开失败/TOC 非法/参数非法/中途换盘等）。
    Fatal,
    /// 一般错误（读帧失败/编码写文件失败/ffmpeg 错误等）。
    Error,
    /// 警告（`WARNING:` 前缀）。
    Warning,
}

/// 一条诊断行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticLine {
    /// 级别。
    pub level: DiagnosticLevel,
    /// 原始行（已 `trim_end`，内部空白保留）。
    pub text: String,
}

/// 每轨 pre-emphasis 状态（cyanrip 报告的 TOC/subcode 标志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreemphasisKind {
    /// `none detected`。
    None,
    /// `present (TOC)`。
    Toc,
    /// `present (subcode)`。
    Subcode,
}

/// cyanrip `-Z` 整轨重复抓取报告的类别（R103）。
///
/// 行为来源（仅行为/格式事实，无代码复制）：cyanrip `src/cyanrip_main.c:1163-1211`
/// 的重复抓轨循环；whipper `whipper/program/cdparanoia.py:344-391` 的 test&copy
/// 双读 CRC 一致性语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatRipKind {
    /// `Repeating ripping (x out of N matches for current checksum CRC)`：
    /// 本轮 CRC 已记录，cyanrip 将继续完整重读该轨。
    Repeating,
    /// `Done; (x out of N matches for current checksum CRC)`：当前轮 CRC 匹配至少
    /// N 个先前轮次，cyanrip 报告接受该轮。
    Done,
    /// `Done; (no matches found, but hit repeat limit of R)`：达到重复上限仍
    /// 未拿到一致 CRC（读盘不稳定；不能声称 test&copy 通过）。
    LimitReached,
}

/// 一行 cyanrip `-Z` 重复抓取报告（R103）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatRipCheck {
    /// 关联的 CD 轨道号（取最近一条进度行的轨道号；关联不上时为 `None`）。
    pub track_number: Option<u8>,
    /// 报告类别。
    pub kind: RepeatRipKind,
    /// 与当前轮 CRC 一致的既往轮数（`LimitReached` 为 0）。
    pub matches: u32,
    /// `-Z N` 要求匹配的先前轮数（`LimitReached` 为 0）。
    pub required: u32,
    /// 本轮完整读取的 EAC CRC32（已从 cyanrip 行内 running CRC 取反转换；
    /// `LimitReached` 或报告与已观察轮次矛盾时为 `None`）。
    pub crc: Option<u32>,
    /// `LimitReached` 时的重复上限（其余为 `None`）。
    pub repeat_limit: Option<u32>,
}

/// 当前轨的报告历史，用来核对 cyanrip 声明的匹配次数。
#[derive(Debug, Default)]
struct RepeatReadHistory {
    required: Option<u32>,
    crcs: Vec<u32>,
    finished: bool,
}

impl RepeatReadHistory {
    fn check(&mut self, report: &mut RepeatRipCheck) {
        let already_finished = self.finished;
        self.finished |= report.kind != RepeatRipKind::Repeating;
        let Some(crc) = report.crc else {
            return;
        };
        let required = *self.required.get_or_insert(report.required);
        let prior_matches = self.crcs.iter().filter(|&&prior| prior == crc).count();
        let done = report.kind == RepeatRipKind::Done;
        if already_finished
            || required == 0
            || report.required != required
            || usize::try_from(report.matches).ok() != Some(prior_matches)
            || done != (report.matches >= required)
            || self.crcs.len() >= RepeatReadVerification::MAX_CRCS
        {
            // 保留该轮事件和计数，缺失 CRC 将使后端的完整性检查失败。
            report.crc = None;
        } else {
            self.crcs.push(crc);
        }
    }
}

/// 解析出的 stdout 事件。
#[derive(Debug, Clone, PartialEq)]
pub enum CyanripEvent {
    /// 进度刷新（每帧一行）。
    Progress(TrackProgress),
    /// 单轨完成。
    TrackFinished {
        /// CD 轨道号。
        track_number: u8,
        /// cyanrip 是否走了音频编码路径（`ripped and encoded` 为 `true`，
        /// 数据轨为 `false`）。
        encoded: bool,
        /// 本轨是否报告了错误（`with errors`）。
        had_errors: bool,
    },
    /// 读帧失败（音频轨无 LSN → `None`）。
    ReadFailure {
        /// 失败扇区 LSN（仅数据轨能给出）。
        lsn: Option<u32>,
    },
    /// 每轨 pre-emphasis 报告（`track_number` 为最近一次结束行对应的轨道号；
    /// `-I` 信息模式下没有结束行，为 `None`）。
    Preemphasis {
        /// 关联的 CD 轨道号。
        track_number: Option<u8>,
        /// 状态。
        kind: PreemphasisKind,
    },
    /// cyanrip `-Z` 整轨重复抓取报告（R103：test&copy 多读 CRC 一致性）。
    RepeatCheck(RepeatRipCheck),
    /// 结尾汇总 `Ripping errors: <N>`。
    RippingErrors(u32),
    /// paranoia 统计里的 `READERR: <N>`，计数单位为底层短读回调。
    ReadErrCount(u64),
    /// paranoia 统计里的 `SKIP: <N>`，计数单位为放弃重试回调。
    SkipCount(u64),
    /// 诊断行。
    Diagnostic(DiagnosticLine),
}

impl CyanripEvent {
    fn diagnostic(level: DiagnosticLevel, text: &str) -> Self {
        Self::Diagnostic(DiagnosticLine {
            level,
            text: text.to_string(),
        })
    }
}

impl fmt::Display for DiagnosticLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}] {}", self.level, self.text)
    }
}

/// 单个「残行」上限：正常行（含元数据）远小于此值；超过说明对端输出没有
/// 行分隔符，直接丢弃避免内存无界增长（不 panic）。
const MAX_PARTIAL_LINE_BYTES: usize = 64 * 1024;

/// 致命前缀（cyanrip 源码中的原始措辞）。
const FATAL_PREFIXES: &[&str] = &[
    "Unable to open device",
    "No device specified",
    "Unable to init cddap",
    "Unable to init paranoia",
    "Invalid number of tracks",
    "Invalid paranoia level",
    "Invalid format",
    "Invalid rip index",
    "Invalid track number",
    "Offset is unset",
    "Drive media changed",
    "Stopping, ripping incomplete",
    "Trying to quit",
    "Force quitting",
    "CDIO returned invalid track",
    "Invalid folder name",
];

/// 一般错误前缀。
const ERROR_PREFIXES: &[&str] = &[
    "Error ",
    "Error:",
    "Couldn't ",
    "Frame read failed",
    "Sector EDC mismatch",
    "cdio error",
    "Unable to read track",
];

/// cyanrip stdout 增量解析器。
///
/// 用法：把每次 `Read` 到的**字节**喂给 [`CyanripStdoutParser::feed_bytes`]，
/// 返回本次完整行产生的事件（残行留在内部，等下一个块补齐）。`\r` / `\n`
/// 都是行结束符；`\r\n` 只切一次。
#[derive(Debug, Default)]
pub struct CyanripStdoutParser {
    partial: Vec<u8>,
    /// 残行超过 [`MAX_PARTIAL_LINE_BYTES`] 后置位：丢弃同一行的剩余字节，直到
    /// 下一个 `\r`/`\n` 再复位（避免把行中段当成新行第 0 列误匹配事件）。
    discarding_line: bool,
    /// 最近一次 `Track <N> ripped ...` 的轨道号（用于关联后续 pre-emphasis 行）。
    last_finished_track: Option<u8>,
    /// 最近一条进度行的轨道号（用于关联 `-Z` 重复抓取报告行；R103）。
    current_track: Option<u8>,
    repeat_history: RepeatReadHistory,
}

impl CyanripStdoutParser {
    /// 新建解析器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一个 UTF-8 文本块（测试/静态 fixture 用）。
    pub fn feed_str(&mut self, chunk: &str) -> Vec<CyanripEvent> {
        self.feed_bytes(chunk.as_bytes())
    }

    /// 喂入任意字节块；按 `\r` / `\n` 切行后交给行解析。
    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<CyanripEvent> {
        let mut events = Vec::new();
        for &byte in bytes {
            match byte {
                b'\r' | b'\n' => {
                    if self.discarding_line {
                        // 超长行到此结束：复位，下一行从头解析。
                        self.discarding_line = false;
                        continue;
                    }
                    if self.partial.is_empty() {
                        // `\r\n` 的第二个字符（或空行）：不产生事件。
                        continue;
                    }
                    let line = std::mem::take(&mut self.partial);
                    self.handle_line_bytes(&line, &mut events);
                }
                _ => {
                    if self.discarding_line {
                        continue;
                    }
                    if self.partial.len() >= MAX_PARTIAL_LINE_BYTES {
                        // 防御：无行分隔符的超长输出，丢弃整行（含后续字节），
                        // 避免行中段被当作新行误触发解析。
                        self.partial.clear();
                        self.discarding_line = true;
                        continue;
                    }
                    self.partial.push(byte);
                }
            }
        }
        events
    }

    /// 输出结束：把最后一个没有换行符的残行也解析掉。
    pub fn finish(&mut self) -> Vec<CyanripEvent> {
        let mut events = Vec::new();
        self.discarding_line = false;
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.handle_line_bytes(&line, &mut events);
        }
        events
    }

    fn handle_line_bytes(&mut self, line: &[u8], events: &mut Vec<CyanripEvent>) {
        // cyanrip 在 Windows 上 `setlocale(LC_ALL, ".UTF8")`，stdout 按 UTF-8 输出。
        let line = String::from_utf8_lossy(line);
        self.handle_line(line.trim_end(), events);
    }

    fn handle_line(&mut self, line: &str, events: &mut Vec<CyanripEvent>) {
        if line.is_empty() {
            return;
        }

        if let Some(progress) = parse_progress_line(line) {
            // R103：记录当前轨号，供后续 `-Z` 重复抓取报告行关联（该行不带轨号）。
            if self.current_track != Some(progress.track_number) {
                self.repeat_history = RepeatReadHistory::default();
            }
            self.current_track = Some(progress.track_number);
            // 新轨进度开始说明上一轨的结束行已过时：清空关联，避免异常输出
            // （下一轨没有 TrackFinished 行）时 `Preemphasis:` 串到上一轨。
            if self
                .last_finished_track
                .is_some_and(|last| last != progress.track_number)
            {
                self.last_finished_track = None;
            }
            events.push(CyanripEvent::Progress(progress));
            return;
        }

        if let Some((track_number, encoded, had_errors)) = parse_track_finished(line) {
            self.last_finished_track = Some(track_number);
            events.push(CyanripEvent::TrackFinished {
                track_number,
                encoded,
                had_errors,
            });
            return;
        }

        if let Some(lsn) = parse_read_failure(line) {
            events.push(CyanripEvent::ReadFailure { lsn });
            events.push(CyanripEvent::diagnostic(DiagnosticLevel::Error, line));
            return;
        }

        if let Some(kind) = parse_preemphasis(line) {
            events.push(CyanripEvent::Preemphasis {
                track_number: self.last_finished_track,
                kind,
            });
            return;
        }

        if let Some(errors) = line
            .trim()
            .strip_prefix("Ripping errors:")
            .and_then(|rest| parse_leading_u32(rest.trim()))
        {
            events.push(CyanripEvent::RippingErrors(errors));
            // 只有 N > 0 才作为错误诊断：让 `cyanrip.rs` 的退出码分类能命中
            // 「仅 Ripping errors: N、没有 Frame read failed」的场景（归 ReadError）。
            if errors > 0 {
                events.push(CyanripEvent::diagnostic(DiagnosticLevel::Error, line));
            }
            return;
        }

        let paranoia_count = match line.trim_start().split_once(':') {
            Some(("READERR", count)) => count.trim().parse().ok().map(CyanripEvent::ReadErrCount),
            Some(("SKIP", count)) => count.trim().parse().ok().map(CyanripEvent::SkipCount),
            _ => None,
        };
        if let Some(event) = paranoia_count {
            events.push(event);
            return;
        }

        // R103：`-Z` 整轨重复抓取报告（不带轨道号 → 用最近进度行的轨号关联）。
        if let Some(mut check) = parse_repeat_check(line) {
            check.track_number = self.current_track;
            self.repeat_history.check(&mut check);
            events.push(CyanripEvent::RepeatCheck(check));
            return;
        }

        if let Some(level) = classify_diagnostic(line) {
            events.push(CyanripEvent::diagnostic(level, line));
        }
        // 其余行（版本横幅/Drive used/Outputs/Gaps/每轨 Properties 报告等）忽略。
    }
}

/// 解析进度刷新行，返回轨道号/百分比/本轨错误数。
///
/// 兼容行尾补齐空格；`percent` 超出 0..=100 视为非进度行（避免把畸形数字
/// 传给 UI）。`ETA` 字段内容不解析（cyanrip 的 ETA 依赖滑动窗口，只作展示）。
pub fn parse_progress_line(line: &str) -> Option<TrackProgress> {
    let line = line.trim_end();
    let rest = line
        .strip_prefix("Ripping and encoding track ")
        .or_else(|| line.strip_prefix("Ripping track "))?;
    let (track, rest) = rest.split_once(", progress - ")?;
    let track_number: u8 = track.trim().parse().ok()?;
    let (percent, rest) = rest.split_once('%')?;
    let percent: f64 = percent.trim().parse().ok()?;
    if !(0.0..=100.0).contains(&percent) {
        return None;
    }
    let errors = rest
        .split_once(", errors - ")
        .and_then(|(_, tail)| parse_leading_u32(tail.trim_start()))
        .unwrap_or(0);
    Some(TrackProgress {
        track_number,
        percent,
        errors,
    })
}

/// 取文本开头的连续 ASCII 数字（允许其后跟随其它字段，如 `, ETA - ...`）。
///
/// cyanrip 的进度行未来若在 `errors - N` 后再加字段，这里不会因整段
/// `parse::<u32>()` 失败而静默回退成 0。
fn parse_leading_u32(text: &str) -> Option<u32> {
    let digits: String = text
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// 解析单轨结束行：返回 `(轨道号, 是否编码路径, 是否报错)`。
fn parse_track_finished(line: &str) -> Option<(u8, bool, bool)> {
    let rest = line.strip_prefix("Track ")?;
    let (number, rest) = rest.split_once(' ')?;
    let track_number: u8 = number.parse().ok()?;
    match rest {
        "ripped and encoded successfully!" => Some((track_number, true, false)),
        "ripped and encoded with errors." => Some((track_number, true, true)),
        "ripped successfully!" => Some((track_number, false, false)),
        "ripped with errors." => Some((track_number, false, true)),
        _ => None,
    }
}

/// 解析读帧失败行；返回 `Some(lsn)`（音频轨无 LSN 时 `None`）。
fn parse_read_failure(line: &str) -> Option<Option<u32>> {
    if let Some(rest) = line.strip_prefix("Frame read failed at LSN ") {
        let lsn = rest
            .trim_end_matches('!')
            .trim()
            .parse::<u32>()
            .map_err(|_| ())
            .ok();
        return Some(lsn);
    }
    if line.strip_prefix("Frame read failed").is_some() {
        return Some(None);
    }
    None
}

/// 解析每轨 pre-emphasis 报告行。
fn parse_preemphasis(line: &str) -> Option<PreemphasisKind> {
    let rest = line.trim().strip_prefix("Preemphasis:")?.trim();
    if rest.starts_with("none detected") {
        return Some(PreemphasisKind::None);
    }
    if rest.starts_with("present (subcode)") {
        return Some(PreemphasisKind::Subcode);
    }
    if rest.starts_with("present (TOC)") || rest.starts_with("present") {
        return Some(PreemphasisKind::Toc);
    }
    None
}

/// 解析 cyanrip `-Z` 整轨重复抓取报告行（R103）。
///
/// 三种真实形态（`src/cyanrip_main.c:1163-1211`，行首可能带 `\n` 已由切行去掉）：
///
/// ```text
/// Repeating ripping (0 out of 2 matches for current checksum 1234ABCD)
/// Done; (2 out of 2 matches for current checksum 1234ABCD)
/// Done; (no matches found, but hit repeat limit of 10)
/// ```
///
/// 返回 `track_number = None`（关联由调用方用最近进度行补）；未知行返回 `None`。
///
/// **CRC 语义（R226 真机修正）**：行内 `current checksum` 是 cyanrip 内部
/// **未取反**的 running CRC（`checksums.h`：初始化 `UINT32_MAX`，`av_crc` 累加，
/// 重复比较也用该原值）；最终 `EAC CRC32:` 报告值是 `raw ^ UINT32_MAX`
/// （`crip_finalize_checksums`：`t->eac_crc = s->eac_crc ^ UINT32_MAX`）。因此这里
/// 解析后先 XOR 成 EAC CRC32 再交给上层，否则会与本地 PCM 的 Copy CRC 假性不一致。
/// 真机向量（ASUS H: CD-RW，`-Z 2`）：track1 raw `39761847` → EAC CRC `C689E7B8`；
/// track2 raw `EFFAE598` → EAC CRC `10051A67`（与 `EAC CRC32:` 行及本地计算一致）。
fn parse_repeat_check(line: &str) -> Option<RepeatRipCheck> {
    let line = line.trim_start();
    let (kind, rest) = if let Some(rest) = line.strip_prefix("Repeating ripping (") {
        (RepeatRipKind::Repeating, rest)
    } else if let Some(rest) = line.strip_prefix("Done; (") {
        if let Some(limit) = rest
            .strip_prefix("no matches found, but hit repeat limit of ")
            .and_then(|tail| tail.split(')').next())
        {
            return Some(RepeatRipCheck {
                track_number: None,
                kind: RepeatRipKind::LimitReached,
                matches: 0,
                required: 0,
                crc: None,
                repeat_limit: limit.trim().parse::<u32>().ok(),
            });
        }
        (RepeatRipKind::Done, rest)
    } else {
        return None;
    };
    // `<matches> out of <required> matches for current checksum <CRC>`
    let (matches, rest) = rest.split_once(" out of ")?;
    let matches: u32 = matches.trim().parse().ok()?;
    let (required, rest) = rest.split_once(" matches for current checksum ")?;
    let required: u32 = required.trim().parse().ok()?;
    let crc_text = rest.strip_suffix(')')?.trim();
    if crc_text.len() != 8 || !crc_text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    // cyanrip 行内为 running CRC（未取反）；EAC CRC32 = raw ^ UINT32_MAX。
    let raw_crc = u32::from_str_radix(crc_text, 16).ok()?;
    let crc = raw_crc ^ u32::MAX;
    Some(RepeatRipCheck {
        track_number: None,
        kind,
        matches,
        required,
        crc: Some(crc),
        repeat_limit: None,
    })
}

/// 前缀分类（未知行返回 `None`，由调用方忽略）。
fn classify_diagnostic(line: &str) -> Option<DiagnosticLevel> {
    let line = line.trim();
    if line.starts_with("WARNING:") {
        return Some(DiagnosticLevel::Warning);
    }
    if FATAL_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
        return Some(DiagnosticLevel::Fatal);
    }
    if ERROR_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
        return Some(DiagnosticLevel::Error);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress_events(events: &[CyanripEvent]) -> Vec<TrackProgress> {
        events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Progress(progress) => Some(*progress),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn parses_progress_variants() {
        let parser_line = |line: &str| parse_progress_line(line).unwrap();

        let simple = parser_line("Ripping track 3, progress - 42.50%");
        assert_eq!(simple.track_number, 3);
        assert!((simple.percent - 42.5).abs() < f64::EPSILON);
        assert_eq!(simple.errors, 0);

        let encoding = parser_line("Ripping and encoding track 12, progress - 100.00%, ETA - 0s");
        assert_eq!(encoding.track_number, 12);
        assert!((encoding.percent - 100.0).abs() < f64::EPSILON);

        // 行尾补齐空格（crip_progress_report 会补到历史最长行宽）。
        let padded = parser_line("Ripping track 1, progress - 0.00%, ETA - 5m      ");
        assert_eq!(padded.track_number, 1);
        assert!((padded.percent - 0.0).abs() < f64::EPSILON);

        let with_errors =
            parser_line("Ripping and encoding track 9, progress - 7.25%, ETA - 1h 2m, errors - 17");
        assert_eq!(with_errors.errors, 17);
        assert!((with_errors.percent - 7.25).abs() < f64::EPSILON);

        // 非法 / 非进度行
        assert_eq!(
            parse_progress_line("Ripping track 1, progress - 101.00%"),
            None
        );
        assert_eq!(
            parse_progress_line("Ripping track 1, progress - nan%"),
            None
        );
        // u8 轨道号溢出（300）→ 解析失败而不是回绕成 44。
        assert_eq!(
            parse_progress_line("Ripping track 300, progress - 1%"),
            None
        );
        // 缩进行不是 cyanrip 的真实输出形态（真实行从第 0 列开始）。
        assert_eq!(
            parse_progress_line("  Ripping track 1, progress - 50.00%"),
            None
        );
        assert_eq!(parse_progress_line("Track 1 ripped successfully!"), None);
    }

    #[test]
    fn crate_progress_lines_can_be_cr_terminated_and_padded() {
        // 真实 stdout 是一连串 `\r` 刷新行（没有 \n），且行尾补齐空格。
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "\rRipping track 1, progress - 0.00%, ETA - 1m      \r\
             Ripping track 1, progress - 50.00%, ETA - 30s     \r\
             Ripping track 1, progress - 100.00%, ETA - 0s     \r",
        );
        let progress = progress_events(&events);
        assert_eq!(progress.len(), 3);
        assert_eq!(progress[2].track_number, 1);
        assert!((progress[2].percent - 100.0).abs() < f64::EPSILON);

        // `\r\n` 混排只切一次，不产生空事件。
        let mut crlf = CyanripStdoutParser::new();
        let events = crlf
            .feed_str("Ripping track 2, progress - 1.00%\r\nRipping track 2, progress - 2.00%\n");
        assert_eq!(progress_events(&events).len(), 2);
    }

    #[test]
    fn partial_lines_survive_chunk_boundaries() {
        let mut parser = CyanripStdoutParser::new();
        let mut events = parser.feed_bytes(b"Ripping track 1, pro");
        assert!(events.is_empty(), "半行不应产生事件");
        events.extend(parser.feed_bytes(b"gress - 33.33%\r"));
        let progress = progress_events(&events);
        assert_eq!(progress.len(), 1);
        assert!((progress[0].percent - 33.33).abs() < 1e-9);

        // 多字节 UTF-8 跨块也不能破坏后续行。
        let mut parser = CyanripStdoutParser::new();
        let mut events = parser.feed_bytes("Album: 测试".as_bytes()[..8].as_ref());
        assert!(events.is_empty());
        events.extend(parser.feed_bytes("测试\nTrack 1 ripped successfully!\r".as_bytes()));
        let finished: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::TrackFinished {
                    track_number,
                    encoded,
                    had_errors,
                } => Some((*track_number, *encoded, *had_errors)),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![(1, false, false)]);
    }

    #[test]
    fn finish_flushes_trailing_line_without_newline() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str("Ripping track 1, progress - 99.00%");
        assert!(events.is_empty());
        let tail = parser.finish();
        assert_eq!(progress_events(&tail).len(), 1);
        // finish 之后内部残行已清空，再调用不会重复产出。
        assert!(parser.finish().is_empty());
    }

    #[test]
    fn parses_track_finished_variants() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "Track 1 ripped and encoded successfully!\n\
             Track 2 ripped and encoded with errors.\n\
             Track 3 ripped successfully!\n\
             Track 4 ripped with errors.\n\
             Track 5 is data, skipping:\n\
             Track 6 is data:\n",
        );
        let finished: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::TrackFinished {
                    track_number,
                    encoded,
                    had_errors,
                } => Some((*track_number, *encoded, *had_errors)),
                _ => None,
            })
            .collect();
        assert_eq!(
            finished,
            vec![
                (1, true, false),
                (2, true, true),
                (3, false, false),
                (4, false, true)
            ],
            "数据轨行不应产生 TrackFinished 事件"
        );
    }

    #[test]
    fn parses_read_failures_and_diagnostics() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "\nFrame read failed!\n\
             Frame read failed at LSN 12345!\n\
             cdio error: Sector not found\n\
             Sector EDC mismatch at LSN 99!\n\
             Ordering: 123\n",
        );
        let lsn: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::ReadFailure { lsn } => Some(*lsn),
                _ => None,
            })
            .collect();
        assert_eq!(lsn, vec![None, Some(12_345)]);

        let diagnostics: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Diagnostic(line) => Some(line.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(diagnostics.contains(&"Frame read failed!"));
        assert!(diagnostics.contains(&"Frame read failed at LSN 12345!"));
        assert!(diagnostics.contains(&"cdio error: Sector not found"));
        assert!(diagnostics.contains(&"Sector EDC mismatch at LSN 99!"));
        assert!(
            !diagnostics.iter().any(|line| line.contains("Ordering")),
            "无关行不应成为诊断"
        );
    }

    #[test]
    fn parses_padded_paranoia_summary_counts() {
        let mut parser = CyanripStdoutParser::new();
        let mut events = parser.feed_str(concat!(
            "Paranoia status counts:\r\n",
            "  READ:          1000\r\n",
            "  FIXUP_EDGE:    2\r\n",
            "  SK",
        ));
        events.extend(parser.feed_str(concat!(
            "IP:          4294967296\r\n",
            "  READERR:       7\r\n",
            "\r\nRipping errors: 0\r\n",
        )));
        assert_eq!(
            events,
            vec![
                CyanripEvent::SkipCount(4_294_967_296),
                CyanripEvent::ReadErrCount(7),
                CyanripEvent::RippingErrors(0),
            ],
        );
    }

    #[test]
    fn preemphasis_is_associated_with_last_finished_track() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "Track 1 ripped and encoded successfully!\n\
             \n  Preemphasis:   present (TOC) (deemphasis applied)\n\
             Track 2 ripped and encoded successfully!\n\
             \n  Preemphasis:   none detected\n\
             Track 3 ripped and encoded successfully!\n\
             \n  Preemphasis:   present (subcode)\n",
        );
        let pre: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Preemphasis { track_number, kind } => Some((*track_number, *kind)),
                _ => None,
            })
            .collect();
        assert_eq!(
            pre,
            vec![
                (Some(1), PreemphasisKind::Toc),
                (Some(2), PreemphasisKind::None),
                (Some(3), PreemphasisKind::Subcode),
            ]
        );
    }

    #[test]
    fn fatal_and_warning_lines_are_classified() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "Unable to open device: E:\n\
             No device specified and unable to get default device!\n\
             Invalid number of tracks: 0!\n\
             Offset is unset! To continue with an offset of 0, run with -s 0!\n\
             Couldn't open path \"x\" for writing: no space!\n\
             WARNING: tracks 1 and 2 resolve to the same file\n\
             Drive used: PIONEER BD-RW\n",
        );
        let levels: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Diagnostic(line) => Some((line.level, line.text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(levels.len(), 6);
        assert!(
            levels
                .iter()
                .any(|(level, text)| *level == DiagnosticLevel::Fatal
                    && text.starts_with("Unable to open device"))
        );
        assert!(
            levels
                .iter()
                .any(|(level, _)| *level == DiagnosticLevel::Fatal)
        );
        assert!(
            levels
                .iter()
                .any(|(level, text)| *level == DiagnosticLevel::Error
                    && text.starts_with("Couldn't open path"))
        );
        assert!(levels.iter().any(
            |(level, text)| *level == DiagnosticLevel::Warning && text.starts_with("WARNING:")
        ));
        assert!(!levels.iter().any(|(_, text)| text.contains("Drive used")));
    }

    #[test]
    fn oversized_partial_line_is_dropped_without_panic() {
        let mut parser = CyanripStdoutParser::new();
        let huge = "x".repeat(MAX_PARTIAL_LINE_BYTES + 1);
        assert!(parser.feed_str(&huge).is_empty());
        // 残行已被丢弃，后续完整行仍能解析。
        let events = parser.feed_str("\nTrack 1 ripped successfully!\n");
        assert!(events.iter().any(|event| matches!(
            event,
            CyanripEvent::TrackFinished {
                track_number: 1,
                ..
            }
        )));
    }

    #[test]
    fn oversized_line_tail_cannot_forge_a_new_event() {
        let mut parser = CyanripStdoutParser::new();
        let huge = "x".repeat(MAX_PARTIAL_LINE_BYTES + 10);
        assert!(parser.feed_str(&huge).is_empty());
        // 同一行（尚未遇到换行）继续输出伪造的结束行文本：必须继续丢弃，
        // 不能从行中段按第 0 列重新匹配。
        let events = parser.feed_str("Track 9 ripped successfully!");
        assert!(
            !events.iter().any(|event| matches!(
                event,
                CyanripEvent::TrackFinished { .. } | CyanripEvent::Progress(_)
            )),
            "超长行尾部不得伪造事件：{events:?}"
        );
        // 换行后恢复正常解析。
        let events = parser.feed_str("\nTrack 1 ripped successfully!\n");
        assert!(events.iter().any(|event| matches!(
            event,
            CyanripEvent::TrackFinished {
                track_number: 1,
                ..
            }
        )));
    }

    #[test]
    fn progress_errors_tolerates_trailing_fields() {
        // `errors - N` 之后若出现其它字段，仍应取到 N（不能静默回退成 0）。
        let progress = parse_progress_line(
            "Ripping and encoding track 3, progress - 42.00%, errors - 7, speed - 24.0x",
        )
        .unwrap();
        assert_eq!(progress.errors, 7);
        assert_eq!(
            parse_progress_line("Ripping track 1, progress - 5.00%")
                .unwrap()
                .errors,
            0
        );
        // 先 ETA 再 errors 的真实形态。
        assert_eq!(
            parse_progress_line("Ripping track 2, progress - 50.00%, ETA - 12s, errors - 4")
                .unwrap()
                .errors,
            4
        );
    }

    #[test]
    fn preemphasis_association_resets_when_next_track_progress_starts() {
        // 轨 2 有进度但没有结束行（异常输出）：Preemphasis 不能串到轨 1。
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "Track 1 ripped and encoded successfully!\n\
             Ripping track 2, progress - 10.00%\n\
             \n  Preemphasis:   present (TOC)\n",
        );
        let pre: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Preemphasis { track_number, .. } => Some(*track_number),
                _ => None,
            })
            .collect();
        assert_eq!(pre, vec![None]);

        // 同一轨完成后再收到该轨进度（100%）不清空关联。
        let mut same_track = CyanripStdoutParser::new();
        let events = same_track.feed_str(
            "Track 1 ripped and encoded successfully!\n\
             Ripping track 1, progress - 100.00%\n\
             \n  Preemphasis:   present (TOC)\n",
        );
        let pre: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Preemphasis { track_number, .. } => Some(*track_number),
                _ => None,
            })
            .collect();
        assert_eq!(pre, vec![Some(1)]);
    }

    #[test]
    fn parses_repeat_rip_reports_and_associates_track() {
        // R103：`-Z` 重复抓取报告行不带轨道号 → 用最近进度行的轨号关联。
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(
            "Ripping track 1, progress - 100.00%, errors - 0\r\n\
             \r\nRepeating ripping (0 out of 2 matches for current checksum AAAAAAAA)\r\n\
             Ripping track 1, progress - 100.00%, errors - 0\r\n\
             \r\nRepeating ripping (0 out of 2 matches for current checksum BBBBBBBB)\r\n\
             Ripping track 1, progress - 100.00%, errors - 0\r\n\
             \r\nRepeating ripping (0 out of 2 matches for current checksum 1234ABCD)\r\n\
             Ripping track 1, progress - 100.00%, errors - 0\r\n\
             \r\nRepeating ripping (1 out of 2 matches for current checksum 1234ABCD)\r\n\
             Ripping track 1, progress - 100.00%, errors - 0\r\n\
             \r\nDone; (2 out of 2 matches for current checksum 1234ABCD)\r\n\
             Track 1 ripped and encoded successfully!\r\n\
             Ripping track 2, progress - 100.00%, errors - 0\r\n\
             \r\nDone; (no matches found, but hit repeat limit of 10)\r\n",
        );
        let checks: Vec<RepeatRipCheck> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::RepeatCheck(check) => Some(*check),
                _ => None,
            })
            .collect();
        assert_eq!(checks.len(), 6, "6 条 -Z 报告行：{checks:?}");
        for (check, (matches, raw_crc)) in checks[..4].iter().zip([
            (0, 0xAAAA_AAAA),
            (0, 0xBBBB_BBBB),
            (0, 0x1234_ABCD),
            (1, 0x1234_ABCD),
        ]) {
            assert_eq!(check.track_number, Some(1));
            assert_eq!(check.kind, RepeatRipKind::Repeating);
            assert_eq!(check.matches, matches);
            assert_eq!(check.required, 2);
            assert_eq!(check.crc, Some(!raw_crc));
        }
        assert_eq!(checks[4].track_number, Some(1));
        assert_eq!(checks[4].kind, RepeatRipKind::Done);
        assert_eq!(checks[4].matches, 2);
        assert_eq!(checks[4].crc, Some(0xEDCB_5432));
        assert_eq!(checks[5].track_number, Some(2));
        assert_eq!(checks[5].kind, RepeatRipKind::LimitReached);
        assert_eq!(checks[5].repeat_limit, Some(10));
        assert_eq!(checks[5].crc, None);
        // `-Z` 报告行不应被误分类为诊断（否则会把成功抓轨当成错误）。
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CyanripEvent::Diagnostic(_))),
            "-Z 行不应产生诊断：{events:?}"
        );

        // 未知/畸形行忽略而不是 panic。
        assert_eq!(parse_repeat_check("Done; (oops)"), None);
        assert_eq!(
            parse_repeat_check("Repeating ripping (x out of 2 matches ...)"),
            None
        );
        assert_eq!(parse_repeat_check("Track 1 ripped successfully!"), None);
        assert_eq!(
            parse_repeat_check("Done; (2 out of 2 matches for current checksum 1234ABCD"),
            None
        );
    }

    #[test]
    fn repeat_rip_done_requires_matching_report_history() {
        for (prior, terminal_matches) in [
            (vec![], 2),
            (vec![(0, 2), (0, 2)], 2),
            (vec![(0, 2), (1, 2)], 1),
            (vec![(0, 3), (1, 3)], 2),
        ] {
            let mut parser = CyanripStdoutParser::new();
            parser.feed_str("Ripping track 1, progress - 100.00%, errors - 0\n");
            for (matches, required) in prior {
                parser.feed_str(&format!(
                    "Repeating ripping ({matches} out of {required} matches for current checksum 1234ABCD)\n"
                ));
            }
            let events = parser.feed_str(&format!(
                "Done; ({terminal_matches} out of 2 matches for current checksum 1234ABCD)\n"
            ));
            assert!(matches!(
                events.as_slice(),
                [CyanripEvent::RepeatCheck(RepeatRipCheck {
                    kind: RepeatRipKind::Done,
                    crc: None,
                    ..
                })]
            ));
        }
    }

    #[test]
    fn repeat_rip_running_crc_is_converted_to_eac_crc() {
        // R226 真机向量（ASUS H: CD-RW，cyanrip -Z 2）：行内 `current checksum` 是
        // 未取反的 running CRC；最终 `EAC CRC32:` 报告值是 raw ^ UINT32_MAX。
        // 若不转换，会与本地解码 PCM 的 Copy CRC 假性不一致（真机曾把两轨标成
        // Copy NOT OK + “编码/解码链路异常” warning）。
        let track1 =
            parse_repeat_check("Done; (2 out of 2 matches for current checksum 39761847)")
                .expect("Done 行");
        assert_eq!(
            track1.crc,
            Some(0xC689_E7B8),
            "39761847 ^ FFFFFFFF = C689E7B8（真机 track1 EAC CRC32）"
        );
        let track2 = parse_repeat_check(
            "Repeating ripping (1 out of 2 matches for current checksum EFFAE598)",
        )
        .expect("Repeating 行");
        assert_eq!(
            track2.crc,
            Some(0x1005_1A67),
            "EFFAE598 ^ FFFFFFFF = 10051A67（真机 track2 EAC CRC32）"
        );
        // 达到重复上限时无 CRC 可转换。
        let limit = parse_repeat_check("Done; (no matches found, but hit repeat limit of 10)")
            .expect("LimitReached 行");
        assert_eq!(limit.crc, None);
    }

    #[test]
    fn ripping_errors_positive_count_is_emitted_as_error_diagnostic() {
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str("Ripping errors: 2\n");
        assert!(events.contains(&CyanripEvent::RippingErrors(2)));
        assert!(
            events.iter().any(|event| matches!(
                event,
                CyanripEvent::Diagnostic(line)
                    if line.level == DiagnosticLevel::Error && line.text == "Ripping errors: 2"
            )),
            "Ripping errors: 2 必须产出错误诊断（供退出码分类）：{events:?}"
        );

        // 0 是成功汇总：只记录计数，不产诊断。
        let mut success = CyanripStdoutParser::new();
        let events = success.feed_str("Ripping errors: 0\n");
        assert!(events.contains(&CyanripEvent::RippingErrors(0)));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CyanripEvent::Diagnostic(_)))
        );
    }

    #[test]
    fn parses_realistic_full_session_fixture() {
        // 按 cyanrip 源码（cyanrip_log_start_report → crip_progress_report →
        // cyanrip_log_track_end → cyanrip_log_finish_report）的顺序拼出的完整
        // stdout fixture：进度行以 `\r` 无换行刷新、行尾补齐空格；真实运行输出
        // 待实机确认（见模块文档「未决」），这里钉死解析语义。
        let fixture = concat!(
            "cyanrip 0.9.3.1 (v0.9.3.1-1-gabcdef)\r\n",
            "Drive used:     PIONEER BD-RW   BDR-211M 1.53\r\n",
            "System device:  E:\r\n",
            "Offset:         +667 samples\r\n",
            "Paranoia level: max\r\n",
            "Frame retries:  10\r\n",
            "Outputs:        WAV\r\n",
            "Disc tracks:    2\r\n",
            "Tracks to rip:  all\r\n",
            "Gaps:\r\n",
            "    None signalled\r\n",
            "\rRipping and encoding track 1, progress - 0.00%, ETA - 30s      ",
            "\rRipping and encoding track 1, progress - 50.00%, ETA - 15s      ",
            "\rRipping and encoding track 1, progress - 100.00%, ETA - 0s      \r\n",
            "Track 1 ripped and encoded successfully!\r\n",
            "\r\n  Preemphasis:   present (TOC)\r\n",
            "  EAC CRC32:     1234ABCD\r\n",
            "\r\n  Metadata:\r\n    album: Unknown disc\r\n    track: 1\r\n",
            "\r\n  File(s):\r\n    pcm/01.wav\r\n\r\n",
            "\rRipping and encoding track 2, progress - 0.00%, ETA - 15s      ",
            "\rRipping and encoding track 2, progress - 100.00%, ETA - 0s      \r\n",
            "Track 2 ripped and encoded successfully!\r\n",
            "\r\n  Preemphasis:   none detected\r\n",
            "Paranoia status counts:\r\n  READ: 100\r\n  VERIFY: 3\r\n",
            "  FIXUP_EDGE: 1\r\n  READERR: 0\r\n",
            "Ripping errors: 0\r\n",
            "Ripping finished at 2026-11-28T00:00:00\r\n",
        );
        let mut parser = CyanripStdoutParser::new();
        let events = parser.feed_str(fixture);

        let progress = progress_events(&events);
        assert_eq!(progress.len(), 5, "5 条进度刷新：{progress:?}");
        assert_eq!(progress[0].track_number, 1);
        assert!((progress[0].percent - 0.0).abs() < f64::EPSILON);
        assert!((progress[2].percent - 100.0).abs() < f64::EPSILON);
        assert_eq!(progress[4].track_number, 2);

        let finished: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::TrackFinished {
                    track_number,
                    encoded,
                    had_errors,
                } => Some((*track_number, *encoded, *had_errors)),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![(1, true, false), (2, true, false)]);

        let pre: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CyanripEvent::Preemphasis { track_number, kind } => Some((*track_number, *kind)),
                _ => None,
            })
            .collect();
        assert_eq!(
            pre,
            vec![
                (Some(1), PreemphasisKind::Toc),
                (Some(2), PreemphasisKind::None)
            ]
        );

        assert!(events.contains(&CyanripEvent::ReadErrCount(0)));
        assert!(events.contains(&CyanripEvent::RippingErrors(0)));
        // 头部报告/元数据/文件列表行不应产生诊断。
        assert!(!events.iter().any(|event| matches!(
            event,
            CyanripEvent::Diagnostic(line) if line.text.contains("EAC CRC32")
        )));
    }

    #[test]
    fn parsers_are_extensible_for_unknown_progress_actions() {
        // 未知 action 行（未来 cyanrip 新增模式）应被忽略而不是误报进度/诊断。
        let mut parser = CyanripStdoutParser::new();
        let events =
            parser.feed_str("Verifying track 1, progress - 50.00%\nTrack 1 ripped successfully!\n");
        assert!(progress_events(&events).is_empty());
        assert!(events.iter().any(|event| matches!(
            event,
            CyanripEvent::TrackFinished {
                track_number: 1,
                ..
            }
        )));
    }

    #[test]
    fn diagnostic_line_display_is_stable() {
        let line = DiagnosticLine {
            level: DiagnosticLevel::Error,
            text: "boom".to_string(),
        };
        assert!(line.to_string().contains("Error"));
        assert!(line.to_string().contains("boom"));
    }
}
