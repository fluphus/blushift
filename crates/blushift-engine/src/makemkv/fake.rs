//! MakeMKV 假轨道（fake title / playlist obfuscation）判定结果的解析。
//!
//! MakeMKV v2.0.0 自身带启发式判定，命中时在 robot 输出里发 `MSG`。二进制中的
//! 两条消息原文：
//!
//! - `Title #%1 declared length is %2 while its real length is %3 - assuming fake title`
//! - `Fake cells occupy %1%% of the title - assuming fake title`
//!
//! 我们的策略：**复用 MakeMKV 的判定结果，不重写判定算法**。
//! 本模块只做文本匹配 → [`FakeReport`]，由 [`crate::makemkv::model::DiscInfo`]
//! 给对应 `TitleInfo` 打 `suspected_fake = true` 并保留原始消息。
//!
//! ## ⚠ 本地化限制（实测）
//!
//! 在 Windows 中文环境实测到 robot `MSG` 文本被本地化
//! （`%1 已启动`、`打开光盘失败`）。因此本模块的英文文本匹配只在英文 UI 下
//! 必然命中；中文等其它语言下 MakeMKV 若翻译了这两条消息则不会命中。
//! **TODO(M0)**：拿到真实假标题碟的 robot 输出后确认这两条消息的 `code`，
//! 改为按 code 匹配（[`crate::makemkv::message`] 已有 code 分类的落点）。
//! 在此之前不误报（匹配不到就当未知），符合「只推荐不自动删」的产品原则。

use serde::{Deserialize, Serialize};

/// 假标题判定消息的公共后缀。
pub const FAKE_MARKER: &str = "assuming fake title";
/// 「声明时长与实际时长不符」变体的特征文本。
pub const FAKE_DECLARED_LENGTH: &str = "declared length is";
/// 「假 cell 占比」变体的特征文本。
pub const FAKE_CELLS: &str = "Fake cells occupy";

/// 「声明时长」字段的结束标记（R86：缺 ` while` 时兜底，避免把说明尾巴并进字段）。
///
/// 真机原文形如 `Title #N declared length is %2 while its real length is %3 - assuming
/// fake title`；` while` 之前就是时长。若日志被截断/改写导致没有 ` while`，则依次
/// 在 ` - assuming` / ` - ` / 公共后缀处截断。
const DECLARED_LENGTH_END_MARKERS: &[&str] =
    &[" while", " - assuming", " - ", " assuming fake title"];
/// 「实际时长」字段的结束标记。
const REAL_LENGTH_END_MARKERS: &[&str] = &[" - assuming", " - ", " assuming fake title"];

/// 假轨道判定的变体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FakeKind {
    /// `Title #N declared length is A while its real length is B - assuming fake title`
    DeclaredLengthMismatch,
    /// `Fake cells occupy N% of the title - assuming fake title`
    FakeCells,
    /// 带 `assuming fake title` 但无法细分变体。
    Other,
}

impl FakeKind {
    /// 用于 UI/日志的短标签。
    pub fn label(self) -> &'static str {
        match self {
            FakeKind::DeclaredLengthMismatch => "declared_length_mismatch",
            FakeKind::FakeCells => "fake_cells",
            FakeKind::Other => "other",
        }
    }
}

/// 一条假轨道判定记录（保留 MakeMKV 原始消息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FakeReport {
    /// 判定变体。
    pub kind: FakeKind,
    /// 原始 `MSG` 的 code（真实值待 M0 实测；消息文本被本地化时仍可用于扩展）。
    pub code: u32,
    /// **原样保留**的 MakeMKV 消息文本（可能已本地化）。
    pub message: String,
    /// 消息能明确归属到哪个 title（`Title #N` 出现在文本或参数中）。
    pub title_id: Option<u32>,
    /// `declared length is %2` 的原始字符串（如 `1:23:45`）。
    ///
    /// R86：即使消息缺少 ` while` 分隔（如被截断/本地化），也只取时长值本身，
    /// 不会把 ` - assuming fake title` 等说明尾巴混进来。
    pub declared_length: Option<String>,
    /// `real length is %3` 的原始字符串（如 `0:05:00`）。
    pub real_length: Option<String>,
    /// `Fake cells occupy N%` 的百分比。
    ///
    /// R86：**保证 0..=100**——超范围/异常数字按 100 夹紧（旧实现直接透传 `250%`）。
    pub fake_cells_percent: Option<u32>,
}

impl Default for FakeReport {
    fn default() -> Self {
        Self {
            kind: FakeKind::Other,
            code: 0,
            message: String::new(),
            title_id: None,
            declared_length: None,
            real_length: None,
            fake_cells_percent: None,
        }
    }
}

impl FakeReport {
    /// 是否属于「声明时长与实际时长不符」。
    pub fn is_declared_length(&self) -> bool {
        self.kind == FakeKind::DeclaredLengthMismatch
    }

    /// 是否属于「假 cell 占比」。
    pub fn is_fake_cells(&self) -> bool {
        self.kind == FakeKind::FakeCells
    }
}

/// 是否是假标题判定消息（含任一特征文本）。
pub fn is_fake_title_message(text: &str) -> bool {
    kind_of(text).is_some()
}

/// 判断消息文本属于哪类假标题判定。
///
/// **先校验公共后缀 [`FAKE_MARKER`]（`assuming fake title`），再细分变体**：
/// 只凭 `declared length is` / `Fake cells occupy` 命中会误报（文件名、片名等
/// 无关文本可能包含这些片段），误报会让用户误以为标题是假的。
pub fn kind_of(text: &str) -> Option<FakeKind> {
    if find_ascii_ci(text, FAKE_MARKER).is_none() {
        return None;
    }
    if find_ascii_ci(text, FAKE_DECLARED_LENGTH).is_some() {
        Some(FakeKind::DeclaredLengthMismatch)
    } else if find_ascii_ci(text, FAKE_CELLS).is_some() {
        Some(FakeKind::FakeCells)
    } else {
        Some(FakeKind::Other)
    }
}

/// 把一条 `MSG` 分类为假轨道报告；不是假标题消息返回 `None`。
///
/// `params` 用于补充 title id：正常情况下格式化后的文本里已有 `Title #N`；
/// 若某变体的格式化文本不带 title 编号，尝试在参数里找 `#N`/`Title #N`。
pub fn classify_msg(code: u32, text: &str, params: &[String]) -> Option<FakeReport> {
    let kind = kind_of(text)?;
    // 文件名、章节号和百分数也会出现在 MSG 参数里。只有明确的标题编号才可用于排除标题。
    let mut ids = std::iter::once(text)
        .chain(params.iter().map(String::as_str))
        .filter_map(extract_title_id);
    let title_id = ids
        .next()
        .filter(|id| kind != FakeKind::Other && ids.all(|other| other == *id));
    let (declared_length, real_length) = if kind == FakeKind::DeclaredLengthMismatch {
        (
            extract_between(text, FAKE_DECLARED_LENGTH, DECLARED_LENGTH_END_MARKERS),
            extract_between(text, "real length is", REAL_LENGTH_END_MARKERS),
        )
    } else {
        (None, None)
    };
    let fake_cells_percent = if kind == FakeKind::FakeCells {
        extract_cells_percent(text)
    } else {
        None
    };
    Some(FakeReport {
        kind,
        code,
        message: text.to_string(),
        title_id,
        declared_length,
        real_length,
        fake_cells_percent,
    })
}

/// 从文本中提取 `Title #N` / `#N` 的 N。
pub fn extract_title_id(text: &str) -> Option<u32> {
    let text = text.trim();
    if let Some(number) = text.strip_prefix('#') {
        return number.parse().ok();
    }
    let marker = "title #";
    if !text
        .as_bytes()
        .get(..marker.len())?
        .eq_ignore_ascii_case(marker.as_bytes())
    {
        return None;
    }
    let rest = &text[marker.len()..];
    let end = rest.bytes().take_while(u8::is_ascii_digit).count();
    let suffix = &rest[end..];
    if !suffix.is_empty() && !suffix.starts_with(char::is_whitespace) {
        return None;
    }
    rest[..end].parse().ok()
}

/// ASCII 大小写不敏感子串查找（返回字节偏移；marker 为 ASCII）。
pub(crate) fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    if ndl.is_empty() {
        return Some(0);
    }
    if hay.len() < ndl.len() {
        return None;
    }
    (0..=hay.len() - ndl.len()).find(|&i| hay[i..i + ndl.len()].eq_ignore_ascii_case(ndl))
}

/// 取 `marker` 之后、任一结束标记之前的内容（两端 trim）。
fn extract_between(text: &str, marker: &str, end_markers: &[&str]) -> Option<String> {
    let start = find_ascii_ci(text, marker)? + marker.len();
    let rest = &text[start..];
    let end = end_markers
        .iter()
        .filter_map(|m| find_ascii_ci(rest, m))
        .min()
        .unwrap_or(rest.len());
    let value = rest[..end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// 从 `Fake cells occupy N%` 提取 N（R86：结果夹紧到 0..=100）。
fn extract_cells_percent(text: &str) -> Option<u32> {
    let idx = find_ascii_ci(text, "occupy")? + "occupy".len();
    let rest = &text[idx..];
    let pct = rest.find('%')?;
    // `%` 前可能有空格（如 `78 %`）：先 trim_end 再取尾部数字。
    let digits = rest[..pct]
        .trim_end()
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<char>>();
    if digits.is_empty() {
        return None;
    }
    // R86：文档承诺 0..=100；异常输出（如 `250%`）按 100 夹紧，超长数字用饱和累加
    // 避免 parse 溢出直接丢掉诊断信息。
    let value = digits
        .into_iter()
        .rev()
        .fold(0u32, |acc, digit| {
            acc.saturating_mul(10)
                .saturating_add(digit.to_digit(10).unwrap_or(0))
        })
        .min(100);
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECLARED: &str = "Title #2 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title";
    const CELLS: &str = "Fake cells occupy 78% of the title - assuming fake title";

    #[test]
    fn recognizes_declared_length_mismatch() {
        assert!(is_fake_title_message(DECLARED));
        let report = classify_msg(3026, DECLARED, &[]).expect("fake report");
        assert_eq!(report.kind, FakeKind::DeclaredLengthMismatch);
        assert_eq!(report.title_id, Some(2));
        assert_eq!(report.declared_length.as_deref(), Some("0:02:11"));
        assert_eq!(report.real_length.as_deref(), Some("1:47:23"));
        assert_eq!(report.fake_cells_percent, None);
        // 原消息必须保留。
        assert_eq!(report.message, DECLARED);
    }

    #[test]
    fn recognizes_fake_cells() {
        assert!(is_fake_title_message(CELLS));
        let report = classify_msg(3026, CELLS, &["78".to_string()]).expect("fake report");
        assert_eq!(report.kind, FakeKind::FakeCells);
        assert_eq!(report.fake_cells_percent, Some(78));
        assert_eq!(report.title_id, None);
        assert!(report.is_fake_cells());
        assert!(!report.is_declared_length());
        assert_eq!(report.message, CELLS);
    }

    #[test]
    fn title_id_can_come_from_params() {
        let text = "Fake cells occupy 12% of the title - assuming fake title";
        let params = vec!["12".to_string(), "Title #5".to_string()];
        let report = classify_msg(3026, text, &params).expect("fake report");
        assert_eq!(report.title_id, Some(5));
        assert_eq!(report.fake_cells_percent, Some(12));
    }

    #[test]
    fn unrelated_messages_are_ignored() {
        assert!(!is_fake_title_message("Saving 1 titles into directory"));
        assert!(classify_msg(1005, "%1 started", &[]).is_none());
        assert_eq!(kind_of("打开光盘失败"), None);
    }

    #[test]
    fn fake_marker_is_required_for_classification() {
        // review Major 5：没有 `assuming fake title` 公共后缀时不能因特征片段误报。
        assert_eq!(
            kind_of("Title #2 declared length is 0:02:11 while its real length is 1:47:23"),
            None
        );
        assert_eq!(kind_of("Fake cells occupy 78% of the title"), None);
        assert!(classify_msg(3026, "Fake cells occupy 78% of the title", &[]).is_none());
        // 含公共后缀但无法细分 → Other。
        assert_eq!(
            kind_of("Assuming fake title due to playlist obfuscation"),
            Some(FakeKind::Other)
        );
    }

    #[test]
    fn fake_cells_percent_tolerates_space_before_percent() {
        let text = "Fake cells occupy 78 % of the title - assuming fake title";
        let report = classify_msg(3026, text, &[]).expect("fake report");
        assert_eq!(report.kind, FakeKind::FakeCells);
        assert_eq!(report.fake_cells_percent, Some(78));
    }

    #[test]
    fn title_id_extraction_handles_plain_hash() {
        assert_eq!(extract_title_id("title #12 ..."), Some(12));
        // MakeMKV 的格式化文本没有空格（`Title #%1`）；带空格视为无法归属。
        assert_eq!(extract_title_id("Title # 7 ..."), None);
        assert_eq!(extract_title_id("nothing here"), None);
        assert_eq!(extract_title_id("Title #x"), None);
    }

    #[test]
    fn filename_numbers_and_conflicting_ids_cannot_exclude_a_title() {
        assert_eq!(extract_title_id("#12"), Some(12));
        assert_eq!(extract_title_id("File #12.m2ts"), None);
        assert_eq!(extract_title_id("Title #12.m2ts"), None);
        assert_eq!(
            classify_msg(0, DECLARED, &["Title #5".into()])
                .unwrap()
                .title_id,
            None
        );
        assert_eq!(
            classify_msg(0, CELLS, &["clip #12".into()])
                .unwrap()
                .title_id,
            None
        );
    }

    #[test]
    fn case_insensitive_matching() {
        let text = "TITLE #0 DECLARED LENGTH IS 0:01:00 WHILE ITS REAL LENGTH IS 0:02:00 - ASSUMING FAKE TITLE";
        let report = classify_msg(1, text, &[]).expect("fake report");
        assert_eq!(report.declared_length.as_deref(), Some("0:01:00"));
        assert_eq!(report.real_length.as_deref(), Some("0:02:00"));
    }

    // ── R86 W1：缺 ` while` 时时长字段不得混入说明尾巴 ─────────────────────

    #[test]
    fn declared_length_without_while_does_not_include_tail() {
        // 无 ` while`、有 ` - assuming` 尾巴。
        let dashed = classify_msg(
            3026,
            "Title #2 declared length is 0:02:11 - assuming fake title",
            &[],
        )
        .expect("fake report");
        assert_eq!(dashed.kind, FakeKind::DeclaredLengthMismatch);
        assert_eq!(dashed.declared_length.as_deref(), Some("0:02:11"));
        assert_eq!(dashed.real_length, None);

        // 无 ` while`、无 ` - `，直接跟公共后缀。
        let plain = classify_msg(
            3026,
            "Title #2 declared length is 0:02:11 assuming fake title",
            &[],
        )
        .expect("fake report");
        assert_eq!(plain.declared_length.as_deref(), Some("0:02:11"));
        assert_eq!(plain.real_length, None);

        // 正常消息仍按 ` while` 截断（回归）。
        let normal = classify_msg(
            3026,
            "Title #2 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title",
            &[],
        )
        .expect("fake report");
        assert_eq!(normal.declared_length.as_deref(), Some("0:02:11"));
        assert_eq!(normal.real_length.as_deref(), Some("1:47:23"));
    }

    // ── R86 W2：fake cells 百分比夹紧 0..=100 ──────────────────────────────

    #[test]
    fn fake_cells_percent_is_clamped_to_0_100() {
        let percent = |text: &str| classify_msg(3026, text, &[]).map(|r| r.fake_cells_percent);
        assert_eq!(
            percent("Fake cells occupy 250% of the title - assuming fake title"),
            Some(Some(100)),
            "超过 100 必须夹紧到 100"
        );
        assert_eq!(
            percent("Fake cells occupy 100% of the title - assuming fake title"),
            Some(Some(100))
        );
        assert_eq!(
            percent("Fake cells occupy 0% of the title - assuming fake title"),
            Some(Some(0))
        );
        // 超长数字：饱和累加后夹紧到 100，不 panic、不丢诊断。
        assert_eq!(
            percent("Fake cells occupy 99999999999999999999% of the title - assuming fake title"),
            Some(Some(100))
        );
        // 没有数字 → None（不被当成 0）。
        assert_eq!(
            percent("Fake cells occupy % of the title - assuming fake title"),
            Some(None)
        );
    }
}
