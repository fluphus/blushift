//! 版本号解析与比较（依赖探测的状态判定基础）。
//!
//! 设计约束：
//! - **纯函数、零系统访问**：所有输入都是固定字符串，便于单测；
//! - 不引入 `semver` / `regex`（项目依赖最小化），版本语法只覆盖探测实际会遇到的形态：
//!   `0.42.0`、`v0.42.0`、`0.42.0-UNKNOWN`、`2.0.0`、`1.8.0_512`、`8u512`、`8u512-b09`、`jdk-17.0.2`；
//! - 比较**只看数字段**（后缀如 `-UNKNOWN` 仅展示/提示，不参与大小判定，避免把开发版误判成旧版）。

use std::cmp::Ordering;

/// 可比较的版本号：数字段 + 非数字后缀。
///
/// 例：`"v0.42.0"` → `Version { raw: "0.42.0", parts: [0, 42, 0], suffix: "" }`；
/// `"0.42.0-UNKNOWN"` → `{ raw: "0.42.0-UNKNOWN", parts: [0, 42, 0], suffix: "-UNKNOWN" }`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// 规范化后的原始文本（去首尾空白、去前缀 `v`/`V`）。
    pub raw: String,
    /// 数字段（按 `.` 切分；如 `0.42.0` → `[0, 42, 0]`）。
    pub parts: Vec<u64>,
    /// 数字段之后的剩余文本（如 `-UNKNOWN`；正式版为空串）。
    pub suffix: String,
}

impl Version {
    /// 从文本中解析版本号；数字段缺省/非法（如 `1..2`）返回 `None`。
    ///
    /// 规则：跳过前导空白与单个 `v`/`V` 前缀 → 取开头连续的 `数字(.数字)*` → 其余为后缀。
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        let body = match trimmed.as_bytes()[0] {
            b'v' | b'V' => &trimmed[1..],
            _ => trimmed,
        };
        if body.is_empty() {
            return None;
        }

        let numeric_len = body
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_digit() || *ch == '.'))
            .map(|(idx, _)| idx)
            .unwrap_or(body.len());
        let numeric = &body[..numeric_len];
        if numeric.is_empty() || !numeric.as_bytes()[0].is_ascii_digit() {
            return None;
        }

        let mut parts = Vec::new();
        for segment in numeric.split('.') {
            if segment.is_empty() {
                return None;
            }
            parts.push(segment.parse::<u64>().ok()?);
        }
        if parts.is_empty() {
            return None;
        }

        let suffix = body[numeric_len..].trim().to_string();
        Some(Version {
            raw: body.trim().to_string(),
            parts,
            suffix,
        })
    }

    /// 仅按数字段比较（缺的段视为 0）：`0.9.0 < 0.42.0`，`0.42.0 == 0.42.0-UNKNOWN`。
    pub fn cmp_numeric(&self, other: &Version) -> Ordering {
        let len = self.parts.len().max(other.parts.len());
        for index in 0..len {
            let left = self.parts.get(index).copied().unwrap_or(0);
            let right = other.parts.get(index).copied().unwrap_or(0);
            match left.cmp(&right) {
                Ordering::Equal => continue,
                other => return other,
            }
        }
        Ordering::Equal
    }

    /// 是否 `>= min`；任一不可解析时返回 `None`（调用方据此给 `Warn` 而不是误判）。
    pub fn at_least(&self, min: &str) -> Option<bool> {
        let min = Version::parse(min)?;
        Some(self.cmp_numeric(&min) != Ordering::Less)
    }
}

/// 文本版本比较结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionStatus {
    /// 与期望版本一致（数字段相同）。
    Matches,
    /// 低于期望版本。
    Older,
    /// 高于期望版本（固定版本产品里通常意味着「未经测试」）。
    Newer,
    /// 至少一方无法解析。
    Unknown,
}

/// 比较 `found` 与 `expected`（数字段；无法解析返回 [`VersionStatus::Unknown`]）。
pub fn compare_text(found: &str, expected: &str) -> VersionStatus {
    let Some(found) = Version::parse(found) else {
        return VersionStatus::Unknown;
    };
    let Some(expected) = Version::parse(expected) else {
        return VersionStatus::Unknown;
    };
    match found.cmp_numeric(&expected) {
        Ordering::Equal => VersionStatus::Matches,
        Ordering::Less => VersionStatus::Older,
        Ordering::Greater => VersionStatus::Newer,
    }
}

/// 从 `mpv --version` 的标准输出里解析版本（如第一行 `mpv 0.42.0 Copyright ...`）。
///
/// 只认 `mpv <version>` 行（避免把 `FFmpeg version: n7.1.1` 之类当成 mpv 版本）；
/// 逐行扫描：前导空行/启动告警/`mpv` 字样之外的行都跳过，**不能在第一行失败时就放弃**。
/// 返回规范化数字版本 `"0.42.0"`。
pub fn parse_mpv_version(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let line = line.trim_start();
        let Some(rest) = line
            .strip_prefix("mpv ")
            .or_else(|| line.strip_prefix("mpv\t"))
        else {
            continue;
        };
        let Some(token) = rest.split_whitespace().next() else {
            continue;
        };
        let Some(version) = Version::parse(token) else {
            continue;
        };
        return Some(numeric_version(&version));
    }
    None
}

/// 是否为「全零占位版本」（数字段全为 0，如 WebView2 的 `pv = "0.0.0.0"`）。
///
/// 微软 WebView2 检测规范约定 `pv` 为空、`null` 或 `"0.0.0.0"` 都表示运行时**未安装**，
/// 因此调用方（见 [`super::webview2`]）不能把全零版本当成有效安装。
pub fn is_zero_version(text: &str) -> bool {
    Version::parse(text.trim()).is_some_and(|version| version.parts.iter().all(|&part| part == 0))
}

/// 从任意文本里提取第一个版本号（如注册表 `DisplayVersion`、WebView2 `pv`）。
///
/// 返回规范化数字版本（`v2.0.0` → `2.0.0`、`158.0.4370.33` → 原样）。
/// 用于 MakeMKV `DisplayVersion` / WebView2 `pv` 等**已确认是版本字段**的短文本。
pub fn parse_version_token(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let start = trimmed.find(|ch: char| ch.is_ascii_digit())?;
    let rest = &trimmed[start..];
    let version = Version::parse(rest)?;
    Some(numeric_version(&version))
}

/// 数字版本的规范文本（`[0, 42, 0]` → `"0.42.0"`）。
fn numeric_version(version: &Version) -> String {
    version
        .parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// Java 版本（只关心主版本号是否为 8；label 用于展示，update 用于多版本排序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaVersion {
    /// 主版本：`1.8.0_512` / `8u512` → 8；`17.0.2` → 17。
    pub major: u32,
    /// 展示用版本标签（如 `"1.8.0_512"`、`"8u512-b09"`）。
    pub label: String,
    /// 更新号：`8u512` / `jdk8u512-b09-jre` / `1.8.0_412` → `Some(512/412)`；无法识别 → `None`。
    ///
    /// 用于 `deps\jre8\*` 多版本目录排序（`8u512` 必须优先于 `8u412`）。
    pub update: Option<u64>,
}

/// 裸数字主版本的合理上界。
///
/// 目前最新为 Java 25（每半年一个特性版本，上界留出余量）；裸数字超过此值只可能是
/// `64`/`32`/`86` 之类的位数标记，而不是 Java 主版本（审查 Major：`jre64`/`x64`/`win64`
/// 曾被贪婪解析成 `Java 64` → 误判 `Outdated` 而拒选合法 JRE8）。
const MAX_PLAUSIBLE_JAVA_MAJOR: u32 = 40;

/// 从 Java 版本文本（目录名 / 注册表 `CurrentVersion`）解析主版本。
///
/// 支持：`1.8.0_512`、`jre1.8.0_512`、`8u512`、`jdk8u512-b09-jre`、`zulu8.98.0.201`、`jdk-17.0.2`。
///
/// 只接受「像 Java 版本」的数字段起点（审查 Major：位数标记不得当主版本）：
/// - 数字段后紧跟 `.数字`（`1.8` / `17.0.2`）或 `u`/`_` + 数字（`8u512` / `1.8.0_512`）→ 版本起点；
/// - 裸数字（后面无版本分隔）只有 `1..=MAX_PLAUSIBLE_JAVA_MAJOR` 才算版本；`jre64`/`x64`/
///   `win64`/`amd64`/`x86_64` 里的 `64`/`32`/`86`/`128` 一律跳过。
pub fn parse_java_version(text: &str) -> Option<JavaVersion> {
    let trimmed = text.trim();
    let start = java_version_start(trimmed)?;
    let rest = &trimmed[start..];
    let update = java_update_number(rest);

    // 旧式 `1.x`：主版本是第二段。
    if let Some(after_one) = rest.strip_prefix("1.") {
        let digits: String = after_one
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        let major = digits.parse::<u32>().ok()?;
        let label: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '.' || *ch == '_')
            .collect();
        return Some(JavaVersion {
            major,
            label,
            update,
        });
    }

    let leading: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    let major = leading.parse::<u32>().ok()?;
    let mut label: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+' | 'u'))
        .collect();
    for suffix in [".jre", ".jdk", "-jre", "-jdk"] {
        if label.to_ascii_lowercase().ends_with(suffix) {
            let keep = label.len() - suffix.len();
            label.truncate(keep);
        }
    }
    Some(JavaVersion {
        major,
        label,
        update,
    })
}

/// 找到 Java 版本号的起点（返回字节偏移；后续按 [`parse_java_version`] 的既有规则解析）。
///
/// 逐个数字段尝试，既要满足版本形态，又要排除位数标记：
/// - 版本形态：数字段后紧跟 `.数字` / `u`/`_` + 数字（见 [`has_version_continuation`]）；
/// - 位数标记：`32`/`64`/`86`/`128` 这类常见位数（`jre64`、`x64`、`win64`、`amd64`、`x86_64`）
///   直接跳过，绝不作为主版本（审查 Major）；
/// - 裸数字：只有落在 `1..=MAX_PLAUSIBLE_JAVA_MAJOR` 才认（`jre8` 合法、`jre64` 非法）。
fn java_version_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        if !bytes[cursor].is_ascii_digit() {
            cursor += 1;
            continue;
        }
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        let digits = &text[start..cursor];
        if matches!(digits, "32" | "64" | "86" | "128") {
            // 常见位数标记（含 `x86_64` 的 `86` 段）：不是 Java 主版本。
            continue;
        }
        if has_version_continuation(&text[cursor..]) {
            return Some(start);
        }
        if digits
            .parse::<u32>()
            .is_ok_and(|major| (1..=MAX_PLAUSIBLE_JAVA_MAJOR).contains(&major))
        {
            return Some(start);
        }
    }
    None
}

/// 数字段之后是否还有版本延续标记：`.数字`（`1.8` / `17.0.2`）或 `u`/`U`/`_` + 数字（`8u512`）。
fn has_version_continuation(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        Some('.') | Some('u') | Some('U') | Some('_') => {
            chars.next().is_some_and(|ch| ch.is_ascii_digit())
        }
        _ => false,
    }
}

/// 提取 Java 更新号（`8u512` 的 `u`、`1.8.0_512` 的 `_` 之后紧跟的连续数字）。
///
/// 只认前一个字符是数字的标记位，避免把 `zulu8.98...` 里的 `u` 当成更新号标记。
fn java_update_number(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(*byte, b'u' | b'U' | b'_') && index > 0 && bytes[index - 1].is_ascii_digit() {
            let digits: String = text[index + 1..]
                .chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect();
            if !digits.is_empty() {
                return digits.parse::<u64>().ok();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_and_prefixed_versions() {
        let version = Version::parse("0.42.0").unwrap();
        assert_eq!(version.parts, vec![0, 42, 0]);
        assert_eq!(version.suffix, "");
        assert_eq!(version.raw, "0.42.0");

        let prefixed = Version::parse(" v0.42.0 ").unwrap();
        assert_eq!(prefixed.parts, vec![0, 42, 0]);
        assert_eq!(prefixed.raw, "0.42.0");

        let with_suffix = Version::parse("0.42.0-UNKNOWN").unwrap();
        assert_eq!(with_suffix.parts, vec![0, 42, 0]);
        assert_eq!(with_suffix.suffix, "-UNKNOWN");

        let java_style = Version::parse("8u512").unwrap();
        assert_eq!(java_style.parts, vec![8]);
        assert_eq!(java_style.suffix, "u512");
    }

    #[test]
    fn parse_rejects_garbage() {
        for text in ["", " ", "v", "abc", ".1", "1..2", "1.", "-1.0"] {
            assert!(Version::parse(text).is_none(), "应拒绝: {text:?}");
        }
    }

    #[test]
    fn numeric_compare_ignores_suffix_and_missing_segments() {
        let compare = |left: &str, right: &str| {
            Version::parse(left)
                .unwrap()
                .cmp_numeric(&Version::parse(right).unwrap())
        };
        assert_eq!(compare("0.9.0", "0.42.0"), Ordering::Less);
        assert_eq!(compare("0.42.0", "0.42.0-UNKNOWN"), Ordering::Equal);
        assert_eq!(compare("0.42", "0.42.0"), Ordering::Equal);
        assert_eq!(compare("1.0.0", "0.99.99"), Ordering::Greater);
        // `8u512` 这类 Java 风格版本只解析出主版本 8（更新号由 `parse_java_version` 处理），
        // 因此这里只比较主版本相等；Java 8 的更新号排序不在探测判定范围内。
        assert_eq!(compare("8u512", "8u514"), Ordering::Equal);
        assert_eq!(compare("8u512", "9"), Ordering::Less);
    }

    #[test]
    fn compare_text_classifies_status() {
        assert_eq!(compare_text("0.42.0", "0.42.0"), VersionStatus::Matches);
        assert_eq!(compare_text("0.41.0", "0.42.0"), VersionStatus::Older);
        assert_eq!(compare_text("0.43.0", "0.42.0"), VersionStatus::Newer);
        assert_eq!(compare_text("unknown", "0.42.0"), VersionStatus::Unknown);
    }

    #[test]
    fn at_least_min_version() {
        let version = Version::parse("2.0.0").unwrap();
        assert_eq!(version.at_least("2.0.0"), Some(true));
        assert_eq!(version.at_least("1.18.3"), Some(true));
        assert_eq!(version.at_least("2.0.1"), Some(false));
        assert_eq!(version.at_least("garbage"), None);
    }

    #[test]
    fn mpv_version_from_real_output_shape() {
        // mpv --version 的真实输出形态（只取第一行版本号，不依赖构建信息）。
        let output = "mpv 0.42.0 Copyright © 2000-2025 mpv/MPlayer/mplayer2 projects\n\
 built on Nov 20 2025 11:00:00\n\
 libplacebo version: v7.349.0\n\
 FFmpeg version: n7.1.1\n\
 FFmpeg library versions:\n\
    libavcodec      61.19.100\n";
        assert_eq!(parse_mpv_version(output), Some("0.42.0".to_string()));
    }

    #[test]
    fn mpv_version_tolerates_plain_and_v_prefixed_shapes() {
        assert_eq!(
            parse_mpv_version("mpv 0.42.0 Copyright"),
            Some("0.42.0".to_string())
        );
        assert_eq!(
            parse_mpv_version("mpv v0.42.0 Copyright"),
            Some("0.42.0".to_string())
        );
        assert_eq!(
            parse_mpv_version("mpv 0.42.0-UNKNOWN Copyright"),
            Some("0.42.0".to_string())
        );
        // 只有其它库版本、没有 mpv 行 → None（避免误把 FFmpeg 版本当 mpv）。
        assert_eq!(parse_mpv_version("FFmpeg version: n7.1.1"), None);
        assert_eq!(parse_mpv_version(""), None);
    }

    #[test]
    fn mpv_version_scans_past_leading_blank_and_warning_lines() {
        // 回归：循环内误用 `?` 时，只要首行不是 `mpv <ver>` 就直接返回 None。
        let output = "\n\
                      [warning] some startup warning\n\
                      mpv 0.42.0 Copyright © 2000-2025\n\
                      FFmpeg version: n7.1.1\n";
        assert_eq!(parse_mpv_version(output), Some("0.42.0".to_string()));

        // 首行带缩进的 mpv 行也能识别（`trim_start` 后匹配）。
        assert_eq!(
            parse_mpv_version("  \t mpv 0.42.0 Copyright"),
            Some("0.42.0".to_string())
        );
        // `mpv` 前缀但后面不是版本号：跳过该行继续扫描。
        let output = "mpv unknown build info\nmpv 0.42.0 Copyright\n";
        assert_eq!(parse_mpv_version(output), Some("0.42.0".to_string()));
        // 完全无有效行 → None。
        assert_eq!(parse_mpv_version("mpv\nmpv also-not-a-version\n"), None);
    }

    #[test]
    fn zero_version_detects_webview2_sentinel() {
        assert!(is_zero_version("0.0.0.0"));
        assert!(is_zero_version(" 0.0.0 "));
        assert!(is_zero_version("v0.0.0.0"));
        assert!(!is_zero_version("158.0.4370.33"));
        assert!(!is_zero_version("0.0.0.1"));
        assert!(!is_zero_version(""));
        assert!(!is_zero_version("null"));
    }

    #[test]
    fn version_token_for_registry_fields() {
        assert_eq!(parse_version_token("2.0.0"), Some("2.0.0".to_string()));
        assert_eq!(parse_version_token("v2.0.0"), Some("2.0.0".to_string()));
        assert_eq!(
            parse_version_token("158.0.4370.33"),
            Some("158.0.4370.33".to_string())
        );
        assert_eq!(parse_version_token("unknown"), None);
        assert_eq!(parse_version_token(""), None);
    }

    #[test]
    fn java_major_from_various_label_shapes() {
        let cases = [
            ("1.8.0_512", 8u32, "1.8.0_512", Some(512u64)),
            ("jre1.8.0_512", 8, "1.8.0_512", Some(512)),
            ("1.8", 8, "1.8", None),
            ("8u512", 8, "8u512", Some(512)),
            ("jdk8u512-b09-jre", 8, "8u512-b09", Some(512)),
            ("zulu8.98.0.201", 8, "8.98.0.201", None),
            ("jdk-17.0.2", 17, "17.0.2", None),
            ("21.0.1+12", 21, "21.0.1+12", None),
        ];
        for (text, major, label, update) in cases {
            let parsed = parse_java_version(text).unwrap_or_else(|| panic!("解析失败: {text}"));
            assert_eq!(parsed.major, major, "{text}");
            assert_eq!(parsed.label, label, "{text}");
            assert_eq!(parsed.update, update, "{text}");
        }
        assert!(parse_java_version("no digits here").is_none());
    }

    /// 回归（Major）：目录名里的位数标记（`jre64` / `x64` / `win64` …）不得解析成 Java 主版本。
    ///
    /// 旧实现贪婪取首个连续数字，`jre64` → `major = 64`，会让注册表/外层目录明确指明的
    /// Java 8 被误判成 `Java 64`（`Outdated`）而拒选。
    #[test]
    fn java_version_ignores_bitness_markers_in_directory_names() {
        for text in [
            "jre64", "JRE64", "jre-x64", "x64", "win64", "amd64", "x86_64", "x86", "jre32",
            "win32", "32bit", "64bit", "128bit",
        ] {
            assert!(
                parse_java_version(text).is_none(),
                "位数标记不得解析为 Java 版本: {text:?}"
            );
        }

        // 位数标记与真实版本共存：必须跳过位数标记、取真实版本。
        let cases = [
            ("jre8-x64", 8u32),
            ("jre-x64-1.8.0_512", 8),
            ("x64/jre1.8.0_512", 8),
            ("win64-jdk-17.0.2", 17),
            ("8u512-x64", 8),
            ("64bit-jre8u512", 8),
        ];
        for (text, major) in cases {
            let parsed = parse_java_version(text).unwrap_or_else(|| panic!("解析失败: {text}"));
            assert_eq!(parsed.major, major, "{text}");
        }

        // 裸数字目录名（`jre8` / `8`）仍是合法版本提示；`jre8` 的 update 不应被位数标记干扰。
        assert_eq!(parse_java_version("jre8").unwrap().major, 8);
        assert_eq!(parse_java_version("8").unwrap().major, 8);
        assert_eq!(parse_java_version("8").unwrap().update, None);
    }
}
