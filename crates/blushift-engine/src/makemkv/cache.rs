//! 标题列表结果缓存（R58：同一张盘短时间重复进入「抓取」页不重复读盘）。
//!
//! 缓存键 = `robot source + --minlength + --cache`（规范化后），条目带**注入时钟**的
//! 获取时间；超过 TTL（[`crate::makemkv::titles::TITLES_CACHE_TTL`]）即视为过期。
//! 命令层的 `forceRefresh` 会绕过读取但仍写回新结果。
//!
//! 设计约束：
//! - 纯内存、纯逻辑（单测注入 `Instant`，不 sleep、不访问光驱）；
//! - 缓存只影响「是否重新读盘」，**不改变** DTO 内容（`cached` 标记由命令层按命中情况
//!   覆写，避免同一份 DTO 在不同上下文里撒谎）；
//! - 盘片变化（插/弹盘）由 `disc://event` 触发前端重新探测（`forceRefresh=true`），
//!   命令层不做主动失效探测（不打开设备）。

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::makemkv::titles::{DiscTitlesDto, TITLES_CACHE_TTL};

/// 缓存条目上限（R63 Minor 12：防止长期运行累积无界）。
///
/// 实际使用场景最多 2–3 个来源 × 少量 minlength/cache 组合；上限取 16 已非常宽裕，
/// 超限时淘汰最早写入的条目（缓存只是「是否重新读盘」的优化，丢弃永远安全）。
pub const MAX_TITLES_CACHE_ENTRIES: usize = 16;

/// 单条缓存记录。
#[derive(Debug, Clone)]
struct CacheEntry {
    dto: DiscTitlesDto,
    fetched_at: Instant,
}

/// Minimal output bindings for an operator who spends longer than the probe
/// cache TTL editing a selection. No raw robot output, logs or stream details.
#[derive(Debug, Clone)]
pub(crate) struct CaptureTitle {
    pub id: u32,
    pub output_name: Option<String>,
    pub source_mpls: Option<u32>,
}

#[derive(Debug, Clone)]
pub(crate) struct CaptureTable {
    pub name: Option<String>,
    pub guide: crate::disc_guide::DiscGuide,
    pub titles: Vec<CaptureTitle>,
}

#[derive(Debug, Clone)]
struct Binding {
    key: String,
    source: String,
    drive: Option<String>,
    fetched_at: Instant,
    table: CaptureTable,
}

/// 标题列表缓存（进程级；`BdRipState` 内持有）。
#[derive(Debug, Clone)]
pub struct TitlesCache {
    ttl: Duration,
    entries: BTreeMap<String, CacheEntry>,
    bindings: VecDeque<Binding>,
}

impl TitlesCache {
    /// Bind a capture to the most recent probe of the same source, before the
    /// worker starts reading. A later disc change cannot lend it another layout.
    pub(crate) fn snapshot_for(
        &self,
        source: &str,
        drive: Option<&str>,
        expected: Option<&str>,
    ) -> Option<CaptureTable> {
        let latest = self
            .bindings
            .iter()
            .rev()
            .find(|b| b.drive.as_deref() == drive && (drive.is_some() || b.source == source))?;
        if latest.source != source {
            return None;
        }
        match expected {
            Some(key) if !key.is_empty() && latest.table.guide.layout_key == key => {}
            None if latest.fetched_at.elapsed() < self.ttl => {}
            _ => return None,
        }
        Some(latest.table.clone())
    }

    /// 指定 TTL 构造空缓存。
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: BTreeMap::new(),
            bindings: VecDeque::new(),
        }
    }

    /// 默认 TTL（[`TITLES_CACHE_TTL`]）。
    pub fn with_default_ttl() -> Self {
        Self::new(TITLES_CACHE_TTL)
    }

    /// TTL。
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// 当前条目数（含已过期未清理条目）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 取未过期条目；过期条目顺带删除（惰性清理）。
    pub fn get(&mut self, key: &str, now: Instant) -> Option<&DiscTitlesDto> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.fetched_at) >= self.ttl);
        if expired {
            self.entries.remove(key);
            return None;
        }
        self.entries.get(key).map(|entry| &entry.dto)
    }

    /// 写入/覆盖条目（R63 Minor 12：顺带清理过期项；超过容量上限时淘汰最旧条目）。
    pub fn insert(&mut self, key: String, dto: DiscTitlesDto, now: Instant) {
        self.prune(now);
        self.bindings.retain(|b| {
            b.key != key
                && (b.drive != dto.drive || (dto.drive.is_none() && b.source != dto.source))
        });
        if self.bindings.len() >= MAX_TITLES_CACHE_ENTRIES {
            self.bindings.pop_front();
        }
        self.bindings.push_back(Binding {
            key: key.clone(),
            source: dto.source.clone(),
            drive: dto.drive.clone(),
            fetched_at: now,
            table: CaptureTable {
                name: dto.disc.name.clone(),
                guide: dto.guide.clone(),
                titles: dto
                    .titles
                    .iter()
                    .map(|t| CaptureTitle {
                        id: t.id,
                        output_name: t.output_name.clone(),
                        source_mpls: t.source_mpls,
                    })
                    .collect(),
            },
        });
        let is_new = !self.entries.contains_key(&key);
        if is_new && self.entries.len() >= MAX_TITLES_CACHE_ENTRIES {
            // 淘汰 fetched_at 最早的条目（TTL 很短，最旧即最不可能再命中）。
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            key,
            CacheEntry {
                dto,
                fetched_at: now,
            },
        );
    }

    /// 使单条失效。
    pub fn invalidate(&mut self, key: &str) {
        self.entries.remove(key);
        self.bindings.retain(|binding| binding.key != key);
    }

    /// 按谓词批量失效（R63 Major 7：`disc://event` 插/弹盘时按盘符清缓存键）。
    pub fn invalidate_where(&mut self, mut predicate: impl FnMut(&str) -> bool) {
        self.entries.retain(|key, _| !predicate(key));
        self.bindings.retain(|binding| !predicate(&binding.key));
    }

    /// 清空（退出/换盘时可选）。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bindings.clear();
    }

    /// 清理所有过期条目。
    pub fn prune(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.fetched_at) < ttl);
    }
}

impl Default for TitlesCache {
    fn default() -> Self {
        Self::with_default_ttl()
    }
}

/// 规范化缓存键：`source|minlength|cache_mb`（去空白、统一小写，Windows 路径大小写
/// 不敏感；盘符/ISO 路径混用时也能命中）。
pub fn titles_cache_key(source: &str, minlength: u32, cache_mb: u32) -> String {
    format!(
        "{}|{minlength}|{cache_mb}",
        source.trim().to_ascii_lowercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::model::DiscInfo;
    use crate::makemkv::model::MediaKind;
    use crate::makemkv::titles::build_titles_dto;
    use crate::makemkv::titles::{
        DiscHeaderDto, DiscTitlesDto, HkDownloadDto, ParserStatsDto, TitlesContext,
    };

    fn sample_dto(source: &str) -> DiscTitlesDto {
        let disc = DiscInfo::new();
        let context = TitlesContext {
            drive: Some('F'),
            disc_index: Some(0),
            source: source.to_string(),
            cached: false,
            elapsed: Duration::from_secs(3),
            timed_out: false,
            hk: Default::default(),
        
            kill_unconfirmed: false,
            probe_attempts: 1,
            probe_retry_rounds: 0,
            salvaged: false,
        };
        let dto = build_titles_dto(&disc, &ParserStatsDto::default(), &context);
        // 保证结构确实来自 builder（避免测试构造出与生产不同的 DTO）。
        assert_eq!(dto.disc.media_kind, MediaKind::Unknown);
        assert!(dto.titles.is_empty());
        dto
    }

    #[test]
    fn receipt_binding_outlives_probe_cache_only_for_the_explicit_layout() {
        let mut cache = TitlesCache::new(Duration::ZERO);
        let dto = sample_dto("disc:0");
        let expected = dto.guide.layout_key.clone();
        cache.insert("letter:f|0|0".into(), dto, Instant::now());
        cache.prune(Instant::now());
        assert!(cache.is_empty());
        assert!(cache.snapshot_for("disc:0", Some("F"), None).is_none());
        assert!(
            cache
                .snapshot_for("disc:0", Some("F"), Some(&expected))
                .is_some()
        );
        assert!(
            cache
                .snapshot_for("disc:0", Some("G"), Some(&expected))
                .is_none()
        );
        assert!(
            cache
                .snapshot_for("disc:1", Some("F"), Some(&expected))
                .is_none()
        );
        let mut changed = sample_dto("disc:0");
        changed.guide.layout_key = "v1:changed".into();
        cache.insert("letter:f|8|128".into(), changed, Instant::now());
        assert!(
            cache
                .snapshot_for("disc:0", Some("F"), Some(&expected))
                .is_none()
        );
        cache.invalidate_where(|key| key.starts_with("letter:f|"));
        assert!(
            cache
                .snapshot_for("disc:0", Some("F"), Some("v1:changed"))
                .is_none()
        );
    }

    #[test]
    fn cache_hit_within_ttl_and_miss_after() {
        let mut cache = TitlesCache::new(Duration::from_secs(60));
        let start = Instant::now();
        let key = titles_cache_key("disc:0", 0, 128);
        assert!(cache.get(&key, start).is_none());
        cache.insert(key.clone(), sample_dto("disc:0"), start);
        assert!(cache.get(&key, start + Duration::from_secs(59)).is_some());
        // 到 TTL 边界即过期，并被惰性清理。
        assert!(cache.get(&key, start + Duration::from_secs(60)).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn cache_key_is_normalized_and_distinguishes_options() {
        assert_eq!(
            titles_cache_key(" DISC:0 ", 0, 128),
            titles_cache_key("disc:0", 0, 128)
        );
        assert_ne!(
            titles_cache_key("disc:0", 0, 128),
            titles_cache_key("disc:0", 120, 128)
        );
        assert_ne!(
            titles_cache_key("disc:0", 0, 128),
            titles_cache_key("disc:0", 0, 1024)
        );
        // Windows 盘符/路径大小写不敏感：同一张盘的 iso 源应命中同一键。
        assert_eq!(
            titles_cache_key(r"iso:D:\Movies\A.ISO", 0, 128),
            titles_cache_key(r"ISO:d:\movies\a.iso", 0, 128)
        );
    }

    #[test]
    fn insert_overwrites_and_invalidate_clears_single_entry() {
        let mut cache = TitlesCache::with_default_ttl();
        let now = Instant::now();
        let key = titles_cache_key("disc:0", 0, 128);
        cache.insert(key.clone(), sample_dto("disc:0"), now);
        let other = titles_cache_key("disc:1", 0, 128);
        cache.insert(other.clone(), sample_dto("disc:1"), now);
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key, now + Duration::from_secs(1)).is_some());
        cache.invalidate(&key);
        assert!(cache.get(&key, now + Duration::from_secs(1)).is_none());
        assert!(cache.get(&other, now + Duration::from_secs(1)).is_some());
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn prune_removes_only_expired_entries() {
        let mut cache = TitlesCache::new(Duration::from_secs(30));
        let now = Instant::now();
        let old = titles_cache_key("disc:0", 0, 128);
        let fresh = titles_cache_key("disc:1", 0, 128);
        cache.insert(old.clone(), sample_dto("disc:0"), now);
        cache.insert(
            fresh.clone(),
            sample_dto("disc:1"),
            now + Duration::from_secs(20),
        );
        cache.prune(now + Duration::from_secs(31));
        assert!(!cache.is_empty(), "fresh 未过期");
        assert!(cache.get(&fresh, now + Duration::from_secs(31)).is_some());
        assert!(cache.get(&old, now + Duration::from_secs(31)).is_none());
        cache.prune(now + Duration::from_secs(52));
        assert!(cache.is_empty());
    }

    #[test]
    fn insert_prunes_expired_and_caps_entries() {
        // R63 Minor 12：insert 顺带 prune；超过上限淘汰最旧，缓存绝不无界增长。
        let mut cache = TitlesCache::new(Duration::from_secs(30));
        let now = Instant::now();
        let expired = titles_cache_key("disc:9", 0, 128);
        cache.insert(expired.clone(), sample_dto("disc:9"), now);
        // 30s 后写入新条目：过期项应被顺带清理。
        let fresh = titles_cache_key("disc:1", 0, 128);
        cache.insert(
            fresh.clone(),
            sample_dto("disc:1"),
            now + Duration::from_secs(31),
        );
        assert!(cache.get(&expired, now + Duration::from_secs(31)).is_none());
        assert_eq!(cache.len(), 1, "过期条目应在 insert 时被 prune");

        // 容量上限：逐个写入 > 上限的条目，最终不超过 MAX。
        let mut many = TitlesCache::new(Duration::from_secs(300));
        for index in 0..(MAX_TITLES_CACHE_ENTRIES + 8) {
            many.insert(
                titles_cache_key(&format!("disc:{index}"), 0, 128),
                sample_dto("disc:x"),
                now + Duration::from_millis(index as u64),
            );
        }
        assert_eq!(many.len(), MAX_TITLES_CACHE_ENTRIES);
        // 最新写入的一定还在，最早的被淘汰。
        assert!(
            many.get(
                &titles_cache_key("disc:0", 0, 128),
                now + Duration::from_secs(1)
            )
            .is_none(),
            "最旧条目应被淘汰"
        );
        assert!(
            many.get(
                &titles_cache_key(&format!("disc:{MAX_TITLES_CACHE_ENTRIES}"), 0, 128),
                now + Duration::from_secs(1)
            )
            .is_some()
        );
    }

    #[test]
    fn invalidate_where_removes_matching_keys_only() {
        // R63 Major 7：换盘/弹盘按盘符清缓存（`letter:f|…` / `auto|…`），不动其它盘。
        let mut cache = TitlesCache::with_default_ttl();
        let now = Instant::now();
        for source in ["letter:f", "letter:g", "iso:d:\\a.iso", "auto"] {
            cache.insert(titles_cache_key(source, 0, 128), sample_dto(source), now);
        }
        cache.invalidate_where(|key| key.starts_with("letter:f|") || key.starts_with("auto|"));
        assert_eq!(cache.len(), 2);
        assert!(
            cache
                .get(&titles_cache_key("letter:g", 0, 128), now)
                .is_some()
        );
        assert!(
            cache
                .get(&titles_cache_key("iso:d:\\a.iso", 0, 128), now)
                .is_some()
        );
        assert!(
            cache
                .get(&titles_cache_key("letter:f", 0, 128), now)
                .is_none()
        );
        assert!(cache.get(&titles_cache_key("auto", 0, 128), now).is_none());
    }

    #[test]
    fn default_ttl_matches_titles_constant() {
        assert_eq!(TitlesCache::default().ttl(), TITLES_CACHE_TTL);
        // 抓取页会频繁切页；TTL 不应太长（避免盘片替换后长时间展示旧标题）。
        assert!(TITLES_CACHE_TTL <= Duration::from_secs(120));
        // 也不应短到每次切页都重新读盘。
        assert!(TITLES_CACHE_TTL >= Duration::from_secs(20));
    }

    #[test]
    fn header_dto_and_hk_defaults_are_not_faked() {
        let dto = sample_dto("disc:0");
        assert_eq!(dto.disc.titles_count, None);
        assert!(!dto.disc.has_titles);
        assert!(!dto.hk.attempted);
        assert_eq!(dto.hk, HkDownloadDto::default());
        assert_eq!(
            dto.disc,
            DiscHeaderDto {
                name: None,
                disc_type: None,
                media_kind: MediaKind::Unknown,
                disc_id: None,
                language_code: None,
                language_name: None,
                titles_count: None,
                drive_name: None,
                has_titles: false,
            }
        );
    }
}
