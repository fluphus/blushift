//! MakeMKV robot 输出行解析器（增量、容错）。
//!
//! 协议来源：
//! - 官方 `usage.txt`（存档 `research/tmp/makemkv-usage.txt`）：行类型与字段顺序；
//! - MakeMKV v2.0.0 本机字符串与第三方核对；
//! - ARM `arm/ripper/makemkv.py` / `arm_wiki/MakeMKV-Codes.md`：长期维护的解析参考；
//! - 实测（BDR-211M 空托盘，Windows）：`TCOUNT` 行名、`DRV` 第 7
//!   字段为盘符、`MSG` 文本被本地化（中文）。
//!
//! ## 解析规则
//!
//! - 行式输出，行末 flush；字符串一律双引号包裹，引号/反斜杠以 `\` 转义；
//! - 行前缀大小写不敏感（规范为大写，容错接受 `msg:` / `Drv:` 等）；
//! - 标题数行真实为 `TCOUNT:`（官方文档写作 `TCOUT:`，两者都接受）；
//! - `DRV` 在 Windows 上实际是 7 字段（第 7 字段为盘符 `F:`）；Linux 为 `/dev/srN`；
//!   6 字段旧形态也接受（`device_path = None`），第 8+ 字段为未来扩展、当前忽略；
//! - 未知/畸形行**不 panic**：由 [`RobotParser`] 计入 `unknown_lines`，并保留最后
//!   一条未知行便于日志排查；
//! - 空行忽略（不计入 unknown）；
//! - `feed` 的未成行缓冲有上限（[`MAX_PENDING_BYTES`]）：异常子进程持续输出无换行
//!   数据时按一条未知行丢弃，避免内存无限增长。
//!
//! ## `TINFO` / `SINFO` 的字段
//!
//! robot 行是 `TINFO:<title>,<id>,<code>,<value>` 与
//! `SINFO:<title>,<stream>,<id>,<code>,<value>`：`id` 是 attribute id（见
//! `apdefs.h` 的 `AP_ItemAttributeId`），`code` 是「值若为常量字符串时的消息码」。
//! 事件里两者都保留（`code` 可能被本地化时用 `code=6201/6202/6203` 判别
//! Video/Audio/Subtitles；见 [`crate::makemkv::model::STREAM_TYPE_*`]）。

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::makemkv::model::DriveEntry;

/// 进度标题行类型：`PRGC` = 当前操作，`PRGT` = 总进度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    /// `PRGC:<code>,<id>,<name>`
    Current,
    /// `PRGT:<code>,<id>,<name>`
    Total,
}

/// robot 输出的一行（强类型事件）。
///
/// 每个变体对应一种行类型；行内字符串已完成转义解码。序列化用
/// `{"kind": "...", "data": ...}` 的 adjacent tagging（JSON 化给前端用；
/// 这样 `TitleCount(u32)` 这类 newtype 变体也能正确序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum RobotEvent {
    /// `MSG:code,flags,count,message,format,param0,param1,...`
    ///
    /// - `text`：已格式化后的可展示文本（**可能被 MakeMKV UI 语言本地化**）；
    /// - `params`：格式串参数（不含 format 字段本身），长度一般等于 `count`，
    ///   但**不强制相等**（以 MakeMKV 输出为准，不因 count 不符而丢行）。
    Msg {
        code: u32,
        flags: u32,
        count: u32,
        text: String,
        params: Vec<String>,
    },
    /// `PRGV:current,total,max`
    ///
    /// 语义按官方 usage：`current` = 当前进度值，`total` = 总进度值，
    /// `max` = 进度条最大常量（常见 65535）。注意官方把第二字段叫 total，容易
    /// 误读成「总上限」；百分比计算见 [`crate::makemkv::model::Progress`]。
    Progress { current: u64, total: u64, max: u64 },
    /// `PRGC:` / `PRGT:`（当前/总进度标题）
    ProgressStage {
        kind: StageKind,
        code: u32,
        id: u32,
        text: String,
    },
    /// `DRV:index,visible,enabled,flags,drive name,disc name[,device path]`
    Drive(DriveEntry),
    /// `TCOUNT:<count>`（官方文档别名 `TCOUT:<count>`）
    TitleCount(u32),
    /// `CINFO:<id>,<code>,<value>`
    CInfo { id: u32, code: u32, value: String },
    /// `TINFO:<title>,<id>,<code>,<value>`
    TInfo {
        title_id: u32,
        id: u32,
        code: u32,
        value: String,
    },
    /// `SINFO:<title>,<stream>,<id>,<code>,<value>`
    SInfo {
        title_id: u32,
        stream_id: u32,
        id: u32,
        code: u32,
        value: String,
    },
}

/// 行解析错误（[`RobotParser`] 内部计数后丢弃，不向上传播）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// 空行（`RobotParser` 直接忽略，不计 unknown）。
    EmptyLine,
    /// 缺少 `:`
    MissingType(String),
    /// 未知行类型（已转大写；如 `BINF`、乱码行）。
    UnknownType(String),
    /// 字段数不足/过多。
    WrongFieldCount {
        expected: usize,
        got: usize,
        context: &'static str,
    },
    /// 数字字段无法解析（含空字段、负数、溢出）。
    BadNumber {
        index: usize,
        value: String,
        context: &'static str,
    },
    /// 引号未闭合。
    UnterminatedQuote,
    /// 引号闭合后紧跟非 `,` 字符。
    TrailingCharacters(usize),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::EmptyLine => write!(f, "空行"),
            ParseError::MissingType(line) => write!(f, "缺少行类型前缀：{line:?}"),
            ParseError::UnknownType(kind) => write!(f, "未知行类型：{kind}"),
            ParseError::WrongFieldCount {
                expected,
                got,
                context,
            } => write!(f, "{context} 字段数应为 {expected}，实际 {got}"),
            ParseError::BadNumber {
                index,
                value,
                context,
            } => write!(f, "{context} 第 {index} 个字段不是数字：{value:?}"),
            ParseError::UnterminatedQuote => write!(f, "字符串引号未闭合"),
            ParseError::TrailingCharacters(pos) => {
                write!(f, "引号闭合后存在多余字符（字节偏移 {pos}）")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// 增量解析器：把 makemkvcon 的 stdout 逐行喂入，得到 [`RobotEvent`]。
///
/// ```ignore
/// let mut parser = RobotParser::new();
/// for line in stdout_lines {
///     for event in parser.push_line(&line) { model.apply_event(&event); }
/// }
/// // 或处理任意 chunk 分片：
/// for event in parser.feed(chunk) { ... }
/// ```
#[derive(Debug, Default)]
pub struct RobotParser {
    /// `feed` 模式下尚未成行的残留文本。
    buffer: String,
    unknown_lines: u64,
    parsed_lines: u64,
    total_lines: u64,
    last_unknown: Option<String>,
}

/// `feed` 未成行缓冲的最大字节数（1 MiB）。
///
/// 正常 robot 行都很短；超限的残行不可能是合法行，直接按一条未知行丢弃，
/// 防止异常子进程持续输出无换行数据把内存吃满。
pub const MAX_PENDING_BYTES: usize = 1024 * 1024;

impl RobotParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一行（可带行尾 `\r?\n`；若字符串内含多个换行则逐行解析）。
    ///
    /// 返回该行（或多行）产生的事件；无法解析的行返回空 Vec 并计入
    /// [`RobotParser::unknown_lines`]。空行直接忽略。
    pub fn push_line(&mut self, line: &str) -> Vec<RobotEvent> {
        let mut events = Vec::new();
        for raw in line.split('\n') {
            parse_and_count(
                raw,
                &mut self.total_lines,
                &mut self.parsed_lines,
                &mut self.unknown_lines,
                &mut self.last_unknown,
                &mut events,
            );
        }
        events
    }

    /// 推入任意长度的字节/字符分片（按 `\n` 切行；最后不完整的一行留在缓冲区，
    /// 由下一次 `feed` 或 [`RobotParser::finish`] 补齐）。
    ///
    /// 先扫描缓冲里所有完整行、解析完再一次性删除已消费前缀（逐行 `drain` 对大
    /// chunk 是 O(N²) 内存搬移）；未成行残行受 [`MAX_PENDING_BYTES`] 限制。
    pub fn feed(&mut self, chunk: &str) -> Vec<RobotEvent> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        let buffer = std::mem::take(&mut self.buffer);
        let mut consumed = 0usize;
        for (newline, _) in buffer.match_indices('\n') {
            parse_and_count(
                &buffer[consumed..newline],
                &mut self.total_lines,
                &mut self.parsed_lines,
                &mut self.unknown_lines,
                &mut self.last_unknown,
                &mut events,
            );
            consumed = newline + 1;
        }
        if consumed == 0 {
            // 没有完整行：原样归还缓冲（move，无拷贝）。
            self.buffer = buffer;
        } else {
            self.buffer.push_str(&buffer[consumed..]);
        }
        self.enforce_buffer_limit();
        events
    }

    /// 结束输入：解析缓冲区中最后一段没有换行结尾的内容。
    pub fn finish(&mut self) -> Vec<RobotEvent> {
        self.enforce_buffer_limit();
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let rest = std::mem::take(&mut self.buffer);
        self.push_line(&rest)
    }

    /// 未成行缓冲超限保护：视为一条未知行丢弃并计数。
    fn enforce_buffer_limit(&mut self) {
        if self.buffer.len() <= MAX_PENDING_BYTES {
            return;
        }
        let bytes = self.buffer.len();
        self.buffer.clear();
        self.total_lines += 1;
        self.unknown_lines += 1;
        self.last_unknown = Some(format!("<oversized line: {bytes} bytes>"));
    }

    /// 无法解析而被丢弃的行数。
    pub fn unknown_lines(&self) -> u64 {
        self.unknown_lines
    }

    /// 成功解析的行数。
    pub fn parsed_lines(&self) -> u64 {
        self.parsed_lines
    }

    /// 处理过的非空行数（= parsed + unknown）。
    pub fn total_lines(&self) -> u64 {
        self.total_lines
    }

    /// 最后一条未知行（用于诊断日志；不含换行）。
    pub fn last_unknown_line(&self) -> Option<&str> {
        self.last_unknown.as_deref()
    }

    /// 是否收到过无法解析的行。
    pub fn has_unknown(&self) -> bool {
        self.unknown_lines > 0
    }

    /// 重置解析状态（事件计数与缓冲）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 解析一行（不含行尾换行）并更新计数/事件：去 CRLF/BOM、忽略空行、错误计入
/// unknown（不 panic、不向上传播）。
fn parse_and_count(
    raw: &str,
    total_lines: &mut u64,
    parsed_lines: &mut u64,
    unknown_lines: &mut u64,
    last_unknown: &mut Option<String>,
    events: &mut Vec<RobotEvent>,
) {
    let raw = raw.strip_suffix('\r').unwrap_or(raw);
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if raw.trim().is_empty() {
        return;
    }
    *total_lines += 1;
    match parse_line(raw) {
        Ok(event) => {
            *parsed_lines += 1;
            events.push(event);
        }
        Err(_) => {
            *unknown_lines += 1;
            *last_unknown = Some(raw.to_string());
        }
    }
}

/// 解析单行 robot 输出。
///
/// 前缀大小写不敏感；`TCOUNT` 与 `TCOUT` 等价。未知行返回
/// [`ParseError::UnknownType`]（调用方一般只计数，不 panic）。
pub fn parse_line(line: &str) -> Result<RobotEvent, ParseError> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    if line.trim().is_empty() {
        return Err(ParseError::EmptyLine);
    }
    let (raw_kind, body) = match line.split_once(':') {
        Some(parts) => parts,
        None => return Err(ParseError::MissingType(line.to_string())),
    };
    // 前缀大小写不敏感；容忍前缀两侧空白（真实输出无空白，仅作容错）。
    let kind = raw_kind.trim().to_ascii_uppercase();
    match kind.as_str() {
        "MSG" => parse_msg(body),
        "PRGV" => parse_prgv(body),
        "PRGC" => parse_prg_stage(body, StageKind::Current),
        "PRGT" => parse_prg_stage(body, StageKind::Total),
        "DRV" => parse_drv(body),
        "TCOUNT" | "TCOUT" => parse_title_count(body),
        "CINFO" => parse_cinfo(body),
        "TINFO" => parse_tinfo(body),
        "SINFO" => parse_sinfo(body),
        _ => Err(ParseError::UnknownType(kind)),
    }
}

/// 把一行 `:` 之后的逗号分隔记录切成字段，双引号内允许逗号。
///
/// 返回的字段均已去掉转义与包裹引号；空字段（`""` 或连续逗号）保留为空串。
pub(crate) fn split_fields(input: &str) -> Result<Vec<String>, ParseError> {
    let bytes = input.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0usize;
    loop {
        if i >= bytes.len() {
            fields.push(String::new());
            break;
        }
        match bytes[i] {
            b'"' => {
                let (value, next) = parse_quoted(input, i)?;
                fields.push(value);
                i = next;
                if i >= bytes.len() {
                    break;
                }
                if bytes[i] != b',' {
                    return Err(ParseError::TrailingCharacters(i));
                }
                i += 1;
                if i >= bytes.len() {
                    fields.push(String::new());
                    break;
                }
            }
            b',' => {
                fields.push(String::new());
                i += 1;
                if i >= bytes.len() {
                    fields.push(String::new());
                    break;
                }
            }
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b',' {
                    i += 1;
                }
                fields.push(input[start..i].trim().to_string());
                if i >= bytes.len() {
                    break;
                }
                i += 1;
                if i >= bytes.len() {
                    fields.push(String::new());
                    break;
                }
            }
        }
    }
    Ok(fields)
}

/// 解析一个双引号字符串，返回（解码后的值，闭合引号之后的下标）。
fn parse_quoted(input: &str, start: usize) -> Result<(String, usize), ParseError> {
    let bytes = input.as_bytes();
    // 调用方保证 bytes[start] == b'"'。
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(ParseError::UnterminatedQuote);
                }
                let ch = input[i..]
                    .chars()
                    .next()
                    .ok_or(ParseError::UnterminatedQuote)?;
                match ch {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '0' => out.push('\0'),
                    // 其它转义按 `\`+字符原样保留，避免吞掉协议外数据。
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                i += ch.len_utf8();
            }
            _ => {
                let ch = input[i..]
                    .chars()
                    .next()
                    .ok_or(ParseError::UnterminatedQuote)?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Err(ParseError::UnterminatedQuote)
}

fn require_exact(
    fields: &[String],
    expected: usize,
    context: &'static str,
) -> Result<(), ParseError> {
    if fields.len() == expected {
        Ok(())
    } else {
        Err(ParseError::WrongFieldCount {
            expected,
            got: fields.len(),
            context,
        })
    }
}

fn parse_u32(fields: &[String], index: usize, context: &'static str) -> Result<u32, ParseError> {
    let raw = fields
        .get(index)
        .map(String::as_str)
        .unwrap_or_default()
        .trim();
    raw.parse::<u32>().map_err(|_| ParseError::BadNumber {
        index,
        value: raw.to_string(),
        context,
    })
}

fn parse_u64(fields: &[String], index: usize, context: &'static str) -> Result<u64, ParseError> {
    let raw = fields
        .get(index)
        .map(String::as_str)
        .unwrap_or_default()
        .trim();
    raw.parse::<u64>().map_err(|_| ParseError::BadNumber {
        index,
        value: raw.to_string(),
        context,
    })
}

fn parse_msg(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    if fields.len() < 4 {
        return Err(ParseError::WrongFieldCount {
            expected: 4,
            got: fields.len(),
            context: "MSG",
        });
    }
    let code = parse_u32(&fields, 0, "MSG")?;
    let flags = parse_u32(&fields, 1, "MSG")?;
    let count = parse_u32(&fields, 2, "MSG")?;
    let text = fields[3].clone();
    // fields[4] 是本地化 format 串（不保留）；之后的 paramX 才是参数。
    let params = if fields.len() > 5 {
        fields[5..].to_vec()
    } else {
        Vec::new()
    };
    Ok(RobotEvent::Msg {
        code,
        flags,
        count,
        text,
        params,
    })
}

fn parse_prgv(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    require_exact(&fields, 3, "PRGV")?;
    Ok(RobotEvent::Progress {
        current: parse_u64(&fields, 0, "PRGV")?,
        total: parse_u64(&fields, 1, "PRGV")?,
        max: parse_u64(&fields, 2, "PRGV")?,
    })
}

fn parse_prg_stage(body: &str, kind: StageKind) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    let context = if kind == StageKind::Current {
        "PRGC"
    } else {
        "PRGT"
    };
    require_exact(&fields, 3, context)?;
    Ok(RobotEvent::ProgressStage {
        kind,
        code: parse_u32(&fields, 0, context)?,
        id: parse_u32(&fields, 1, context)?,
        text: fields[2].clone(),
    })
}

fn parse_drv(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    // 6 字段（旧文档形态，无设备路径）或 ≥7 字段（Windows 盘符 / Linux 设备名）
    // 都接受；第 8+ 字段为未来扩展，当前直接忽略。第 7 字段为空串时视作未知。
    if fields.len() < 6 {
        return Err(ParseError::WrongFieldCount {
            expected: 6,
            got: fields.len(),
            context: "DRV",
        });
    }
    let device_path = fields.get(6).filter(|s| !s.is_empty()).cloned();
    Ok(RobotEvent::Drive(DriveEntry {
        index: parse_u32(&fields, 0, "DRV")?,
        visible: parse_u32(&fields, 1, "DRV")?,
        enabled: parse_u32(&fields, 2, "DRV")?,
        flags: parse_u32(&fields, 3, "DRV")?,
        drive_name: fields[4].clone(),
        disc_name: fields[5].clone(),
        device_path,
    }))
}

fn parse_title_count(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    require_exact(&fields, 1, "TCOUNT")?;
    Ok(RobotEvent::TitleCount(parse_u32(&fields, 0, "TCOUNT")?))
}

fn parse_cinfo(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    require_exact(&fields, 3, "CINFO")?;
    Ok(RobotEvent::CInfo {
        id: parse_u32(&fields, 0, "CINFO")?,
        code: parse_u32(&fields, 1, "CINFO")?,
        value: fields[2].clone(),
    })
}

fn parse_tinfo(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    require_exact(&fields, 4, "TINFO")?;
    Ok(RobotEvent::TInfo {
        title_id: parse_u32(&fields, 0, "TINFO")?,
        id: parse_u32(&fields, 1, "TINFO")?,
        code: parse_u32(&fields, 2, "TINFO")?,
        value: fields[3].clone(),
    })
}

fn parse_sinfo(body: &str) -> Result<RobotEvent, ParseError> {
    let fields = split_fields(body)?;
    require_exact(&fields, 5, "SINFO")?;
    Ok(RobotEvent::SInfo {
        title_id: parse_u32(&fields, 0, "SINFO")?,
        stream_id: parse_u32(&fields, 1, "SINFO")?,
        id: parse_u32(&fields, 2, "SINFO")?,
        code: parse_u32(&fields, 3, "SINFO")?,
        value: fields[4].clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_fields_with_commas_and_escapes() {
        let fields = split_fields(r#"0,1,2,"a, b","c \"quoted\" d","e\\f""#).unwrap();
        assert_eq!(
            fields,
            vec!["0", "1", "2", "a, b", "c \"quoted\" d", "e\\f"]
        );
    }

    #[test]
    fn empty_fields_are_preserved() {
        assert_eq!(split_fields(r#",,"#).unwrap(), vec!["", "", ""]);
        assert_eq!(
            split_fields(r#"6,256,999,0,"","""#).unwrap(),
            vec!["6", "256", "999", "0", "", ""]
        );
        assert_eq!(split_fields("").unwrap(), vec![""]);
    }

    #[test]
    fn quoted_field_may_be_empty_or_contain_colon() {
        assert_eq!(split_fields(r#""",0,"#).unwrap(), vec!["", "0", ""]);
        assert_eq!(split_fields(r#""F:\\Video""#).unwrap(), vec![r"F:\Video"]);
    }

    #[test]
    fn unknown_escape_is_kept_verbatim() {
        let fields = split_fields(r#""x\qy""#).unwrap();
        assert_eq!(fields, vec![r"x\qy"]);
    }

    #[test]
    fn unterminated_quote_is_error_not_panic() {
        assert_eq!(split_fields(r#""abc"#), Err(ParseError::UnterminatedQuote));
        assert!(split_fields(r#""a"b"#).is_err());
    }

    #[test]
    fn prefix_is_case_insensitive_and_aliases_work() {
        let lower = parse_line(r#"msg:1005,0,1,"x","%1","x""#).unwrap();
        assert!(matches!(lower, RobotEvent::Msg { code: 1005, .. }));
        let tcout = parse_line("TCOUT:7").unwrap();
        assert_eq!(tcout, RobotEvent::TitleCount(7));
        let tcount = parse_line("TCOUNT:7").unwrap();
        assert_eq!(tcount, RobotEvent::TitleCount(7));
    }

    #[test]
    fn crlf_and_bom_are_tolerated() {
        let mut parser = RobotParser::new();
        let events = parser.push_line("\u{feff}TCOUNT:0\r\n");
        assert_eq!(events, vec![RobotEvent::TitleCount(0)]);
        assert_eq!(parser.unknown_lines(), 0);
    }

    #[test]
    fn unknown_lines_are_counted_not_fatal() {
        let mut parser = RobotParser::new();
        assert!(parser.push_line("garbage without colon").is_empty());
        assert!(parser.push_line("MSG:bad,line").is_empty());
        assert!(parser.push_line("BINF:1,2,3,4").is_empty());
        assert!(parser.push_line("TINFO:0").is_empty());
        assert!(parser.push_line("").is_empty());
        assert_eq!(parser.unknown_lines(), 4);
        assert_eq!(parser.parsed_lines(), 0);
        assert_eq!(parser.total_lines(), 4);
        assert!(parser.has_unknown());
        assert_eq!(parser.last_unknown_line(), Some("TINFO:0"));
    }

    #[test]
    fn feed_handles_partial_lines_across_chunks() {
        let mut parser = RobotParser::new();
        let mut events = Vec::new();
        events.extend(parser.feed("TCO"));
        events.extend(parser.feed("UNT:2\r\nPRGV:1,2,3\nTC"));
        events.extend(parser.feed("OUNT:0"));
        // 最后一段没有换行，仍在缓冲区，finish 后产出。
        assert_eq!(events.len(), 2);
        events.extend(parser.finish());
        assert_eq!(
            events,
            vec![
                RobotEvent::TitleCount(2),
                RobotEvent::Progress {
                    current: 1,
                    total: 2,
                    max: 3
                },
                RobotEvent::TitleCount(0),
            ]
        );
        assert_eq!(parser.unknown_lines(), 0);
    }

    #[test]
    fn feed_consumes_many_lines_and_drops_oversized_pending_line() {
        let mut parser = RobotParser::new();
        // 一次喂入多行：应全部按序解析（不依赖逐行 drain）。
        let chunk = "TCOUNT:1\r\nPRGV:5,6,7\nBOGUS\r\nTCOUNT:2\n";
        let events = parser.feed(chunk);
        assert_eq!(
            events,
            vec![
                RobotEvent::TitleCount(1),
                RobotEvent::Progress {
                    current: 5,
                    total: 6,
                    max: 7
                },
                RobotEvent::TitleCount(2),
            ]
        );
        assert_eq!(parser.unknown_lines(), 1);
        assert_eq!(parser.last_unknown_line(), Some("BOGUS"));

        // 无换行的超长残行：按一条未知行丢弃，缓冲清空后仍可继续解析。
        let huge = "x".repeat(MAX_PENDING_BYTES + 16);
        assert!(parser.feed(&huge).is_empty());
        assert_eq!(parser.unknown_lines(), 2);
        assert_eq!(parser.total_lines(), 5);
        assert_eq!(parser.feed("TCOUNT:9\n"), vec![RobotEvent::TitleCount(9)]);
        assert_eq!(parser.unknown_lines(), 2);

        // 半行 + 超长续块：整段残行（含旧半行）一起丢弃，不留下已消费的残片。
        assert!(parser.feed("TCO").is_empty());
        assert!(parser.feed(&huge).is_empty());
        assert_eq!(parser.unknown_lines(), 3);
        assert_eq!(parser.feed("TCOUNT:3\n"), vec![RobotEvent::TitleCount(3)]);
    }

    #[test]
    fn drv_field_count_and_extra_fields() {
        // 少于 6 字段：报错 expected=6（兼容旧 6 字段形态，review Nit 14）。
        match parse_line("DRV:0,1,2") {
            Err(ParseError::WrongFieldCount { expected, got, .. }) => {
                assert_eq!(expected, 6);
                assert_eq!(got, 3);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 第 8+ 字段当前忽略，不影响前 7 字段解析。
        match parse_line(r#"DRV:1,2,999,12,"BD","DISC","F:","ignored""#).unwrap() {
            RobotEvent::Drive(drive) => {
                assert_eq!(drive.index, 1);
                assert_eq!(drive.device_path.as_deref(), Some("F:"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 第 7 字段为空串 → 无设备路径。
        match parse_line(r#"DRV:2,0,999,0,"BD","","""#).unwrap() {
            RobotEvent::Drive(drive) => assert!(drive.device_path.is_none()),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn msg_params_do_not_depend_on_count() {
        let event = parse_line(
            r#"MSG:3026,0,3,"Title #2 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title","Title #%1 declared length is %2 while its real length is %3 - assuming fake title","2","0:02:11","1:47:23""#,
        )
        .unwrap();
        match event {
            RobotEvent::Msg {
                code,
                flags,
                count,
                text,
                params,
            } => {
                assert_eq!(code, 3026);
                assert_eq!(flags, 0);
                assert_eq!(count, 3);
                assert!(text.starts_with("Title #2 declared length is"));
                assert_eq!(params, vec!["2", "0:02:11", "1:47:23"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn msg_without_params_has_empty_params() {
        let event = parse_line(r#"MSG:5010,0,0,"打开光盘失败","打开光盘失败""#).unwrap();
        match event {
            RobotEvent::Msg { code, params, .. } => {
                assert_eq!(code, 5010);
                assert!(params.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn localized_utf8_text_is_preserved() {
        let event = parse_line(
            r#"MSG:1005,0,1,"MakeMKV v2.0.0 win(x64-release) 已启动","%1 已启动","MakeMKV v2.0.0 win(x64-release)""#,
        )
        .unwrap();
        match event {
            RobotEvent::Msg { text, .. } => assert!(text.contains("已启动")),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_progress_and_stage_lines() {
        assert_eq!(
            parse_line("PRGV:16384,32768,65535").unwrap(),
            RobotEvent::Progress {
                current: 16384,
                total: 32768,
                max: 65535
            }
        );
        assert_eq!(
            parse_line(r#"PRGC:5014,0,"Saving 1 titles into directory F:\\Video""#).unwrap(),
            RobotEvent::ProgressStage {
                kind: StageKind::Current,
                code: 5014,
                id: 0,
                text: r"Saving 1 titles into directory F:\Video".to_string()
            }
        );
        assert!(matches!(
            parse_line(r#"PRGT:5014,0,"Saving 1 titles into directory F:\\Video""#).unwrap(),
            RobotEvent::ProgressStage {
                kind: StageKind::Total,
                ..
            }
        ));
    }

    #[test]
    fn parses_drv_with_seven_fields() {
        // 在 BDR-211M 空托盘上的真实输出。
        let event = parse_line(
            r#"DRV:0,0,999,0,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","","F:""#,
        )
        .unwrap();
        match event {
            RobotEvent::Drive(drive) => {
                assert_eq!(drive.index, 0);
                assert_eq!(drive.visible, 0);
                assert_eq!(drive.enabled, 999);
                assert_eq!(drive.flags, 0);
                assert_eq!(
                    drive.drive_name,
                    "BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001"
                );
                assert!(drive.disc_name.is_empty());
                assert_eq!(drive.device_path.as_deref(), Some("F:"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // 6 字段旧形态（无设备路径）也接受。
        let legacy =
            parse_line(r#"DRV:3,2,999,1,"DVD-ROM TEAC DV-28SV","WRATH_OF_THE_TITANS""#).unwrap();
        match legacy {
            RobotEvent::Drive(drive) => assert!(drive.device_path.is_none()),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn malformed_numeric_fields_are_errors() {
        assert!(matches!(
            parse_line("PRGV:1,2"),
            Err(ParseError::WrongFieldCount { .. })
        ));
        assert!(matches!(
            parse_line("PRGV:1,x,3"),
            Err(ParseError::BadNumber { index: 1, .. })
        ));
        assert!(matches!(
            parse_line("TCOUNT:"),
            Err(ParseError::BadNumber { .. })
        ));
        assert!(matches!(
            parse_line("CINFO:1,6209"),
            Err(ParseError::WrongFieldCount { .. })
        ));
        assert!(matches!(
            parse_line("SINFO:0,1,1"),
            Err(ParseError::WrongFieldCount { .. })
        ));
        assert!(matches!(
            parse_line("NOPE:1,2,3"),
            Err(ParseError::UnknownType(_))
        ));
    }

    #[test]
    fn parser_reset_clears_counters() {
        let mut parser = RobotParser::new();
        parser.push_line("bogus");
        parser.push_line("TCOUNT:1");
        assert_eq!(parser.unknown_lines(), 1);
        parser.reset();
        assert_eq!(parser.unknown_lines(), 0);
        assert_eq!(parser.parsed_lines(), 0);
        assert!(parser.last_unknown_line().is_none());
    }
}
