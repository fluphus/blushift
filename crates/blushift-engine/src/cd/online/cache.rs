//! 在线查询结果的内存缓存（key → 值 + 写入时刻 + TTL）。
//!
//! 在线协议的响应在「同一张盘/同一个 release」的短时间内是稳定的，缓存可以：
//! - 避免重复查询触发 AccurateRip / MusicBrainz 的「风暴」；
//! - 断网后仍能复用最近一次成功结果：`get` 严格按 TTL 过期，
//!   [`MemoryCache::get_ignore_ttl`] 读最近一次结果（可能过期），供**离线降级**
//!   使用；各协议客户端在网络/服务器失败时调用它，并在结果消息里带
//!   [`STALE_CACHE_MARKER`] 标记，编排层据此写 warning/log（绝不静默把过期
//!   数据当成新鲜结论）。
//!
//! 时钟可注入：单测用 [`super::clock::TestClock`] 推进虚拟时间验证 TTL，
//! 无需真的等缓存过期。

/// 过期缓存回退标记（写进协议报告 `message`）。
///
/// 编排层（[`super::DiscOnlineReport::stale_fallback_warnings`]）据此识别
/// 「离线回退过期缓存」并写入 warnings/log，避免把旧数据当新结论。
pub const STALE_CACHE_MARKER: &str = "[stale-cache-fallback]";

/// 构造「离线回退过期缓存」的说明文本（含标记 + 缓存年龄）。
pub fn stale_cache_note(age: Duration) -> String {
    let hours = age.as_secs_f64() / 3600.0;
    format!(
        "{STALE_CACHE_MARKER} 网络/服务器失败，回退 {hours:.1} 小时前的过期缓存结果（可能过期，仅供参考）"
    )
}

/// `message` 是否带过期缓存回退标记。
pub fn is_stale_cache_note(message: &str) -> bool {
    message.contains(STALE_CACHE_MARKER)
}

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::clock::{SharedClock, SystemClock};

/// 默认缓存 TTL：24 小时（同一张盘/同一 release 的元数据在一天内不会变）。
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// 默认缓存条目上限（防止长时间运行积累无限条目）。
pub const DEFAULT_CACHE_CAPACITY: usize = 256;

/// 一次命中的缓存值 + 其年龄/写入时刻。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedValue<V> {
    /// 缓存的值（克隆返回，调用方可自由持有）。
    pub value: V,
    /// 写入时刻（单调时间）。
    pub stored_at: Instant,
    /// 从写入到现在经过的时间（命中时的快照）。
    pub age: Duration,
}

#[derive(Debug)]
struct CacheEntry<V> {
    value: V,
    stored_at: Instant,
}

/// 线程安全的内存缓存。
///
/// `V` 需要 `Clone`（读取时克隆返回，调用方无需持有锁）。
pub struct MemoryCache<V> {
    ttl: Duration,
    capacity: usize,
    clock: SharedClock,
    entries: Mutex<HashMap<String, CacheEntry<V>>>,
}

impl<V: Clone> MemoryCache<V> {
    /// 用系统时钟 + 默认容量构造。
    pub fn new(ttl: Duration) -> Self {
        Self::with_clock(ttl, Arc::new(SystemClock))
    }

    /// 用自定义时钟构造（测试注入）。
    pub fn with_clock(ttl: Duration, clock: SharedClock) -> Self {
        Self {
            ttl,
            capacity: DEFAULT_CACHE_CAPACITY,
            clock,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// 修改条目上限（builder 风格）。
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// 缓存 TTL。
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// 读取未过期的缓存值。
    ///
    /// 注意：过期条目**不一定**在此删除——保留它是为了让 [`MemoryCache::get_ignore_ttl`]
    /// 在后续网络失败时仍能回退最近一次成功结果（R85 W2）。过期条目最终由容量
    /// 淘汰（[`MemoryCache::insert`]）或 [`MemoryCache::clear`] 清理。
    pub fn get(&self, key: &str) -> Option<CachedValue<V>> {
        let entries = self.lock();
        let now = self.clock.now();
        match entries.get(key) {
            Some(entry) if now.saturating_duration_since(entry.stored_at) <= self.ttl => {
                Some(CachedValue {
                    value: entry.value.clone(),
                    stored_at: entry.stored_at,
                    age: now.saturating_duration_since(entry.stored_at),
                })
            }
            // 过期：按 TTL 语义视为未命中，但保留条目供离线降级读取。
            Some(_) => None,
            None => None,
        }
    }

    /// 读取缓存值，**忽略 TTL**（供离线降级：网络失败时复用最近一次结果）。
    pub fn get_ignore_ttl(&self, key: &str) -> Option<CachedValue<V>> {
        let entries = self.lock();
        let now = self.clock.now();
        entries.get(key).map(|entry| CachedValue {
            value: entry.value.clone(),
            stored_at: entry.stored_at,
            age: now.saturating_duration_since(entry.stored_at),
        })
    }

    /// 写入/覆盖缓存条目（超过容量时先清理过期条目，再丢弃最旧条目）。
    pub fn insert(&self, key: impl Into<String>, value: V) {
        let key = key.into();
        let now = self.clock.now();
        let mut entries = self.lock();
        entries.insert(
            key,
            CacheEntry {
                value,
                stored_at: now,
            },
        );
        if entries.len() > self.capacity {
            let ttl = self.ttl;
            entries.retain(|_, entry| now.saturating_duration_since(entry.stored_at) <= ttl);
            while entries.len() > self.capacity {
                // 丢弃最旧的一条（stored_at 最小）。
                if let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.stored_at)
                    .map(|(key, _)| key.clone())
                {
                    entries.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    /// 删除一个 key，返回是否有条目被删除。
    pub fn remove(&self, key: &str) -> bool {
        self.lock().remove(key).is_some()
    }

    /// 清空缓存。
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// 当前条目数（含已过期但尚未被清理的条目）。
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 缓存是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CacheEntry<V>>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::{MonotonicClock, TestClock};

    #[test]
    fn cache_hit_returns_value_and_age() {
        let clock = TestClock::new();
        let cache: MemoryCache<String> =
            MemoryCache::with_clock(Duration::from_secs(60), clock.clone());

        assert!(cache.get("disc-1").is_none());
        cache.insert("disc-1", "payload".to_owned());
        clock.advance(Duration::from_secs(5));

        let hit = cache.get("disc-1").expect("未过期应命中");
        assert_eq!(hit.value, "payload");
        assert_eq!(hit.age, Duration::from_secs(5));
        assert_eq!(hit.stored_at, clock.now() - Duration::from_secs(5));
    }

    #[test]
    fn cache_expires_after_ttl() {
        let clock = TestClock::new();
        let cache: MemoryCache<u32> =
            MemoryCache::with_clock(Duration::from_secs(60), clock.clone());
        cache.insert("k", 7);

        clock.advance(Duration::from_secs(59));
        assert_eq!(cache.get("k").map(|c| c.value), Some(7));

        clock.advance(Duration::from_secs(2)); // 61s > ttl
        assert!(cache.get("k").is_none());
        // 过期条目保留（供离线降级读取），不会因 get() 命中过期就丢失。
        assert_eq!(cache.len(), 1);
        assert!(cache.get_ignore_ttl("k").is_some());
    }

    #[test]
    fn ignore_ttl_reads_expired_values_for_offline_fallback() {
        let clock = TestClock::new();
        let cache: MemoryCache<String> =
            MemoryCache::with_clock(Duration::from_secs(10), clock.clone());
        cache.insert("k", "old".to_owned());
        clock.advance(Duration::from_secs(100));

        // 降级路径：直接读最近一次成功结果（get() 按 TTL 视为未命中）。
        assert!(cache.get("k").is_none());
        let stale = cache.get_ignore_ttl("k").expect("应能读到过期值");
        assert_eq!(stale.value, "old");
        assert_eq!(stale.age, Duration::from_secs(100));

        // 过期条目在显式 remove/clear 后不可再读。
        assert!(cache.remove("k"));
        assert!(cache.get_ignore_ttl("k").is_none());
    }

    #[test]
    fn cache_insert_overwrites_and_remove_works() {
        let clock = TestClock::new();
        let cache: MemoryCache<&'static str> =
            MemoryCache::with_clock(Duration::from_secs(60), clock.clone());
        cache.insert("k", "v1");
        cache.insert("k", "v2");
        assert_eq!(cache.get("k").unwrap().value, "v2");
        assert_eq!(cache.len(), 1);

        assert!(cache.remove("k"));
        assert!(!cache.remove("k"));
        assert!(cache.is_empty());
        cache.insert("k", "v3");
        cache.clear();
        assert!(!cache.get_ignore_ttl("k").is_some());
    }

    #[test]
    fn cache_drops_oldest_entries_over_capacity() {
        let clock = TestClock::new();
        let cache: MemoryCache<u32> =
            MemoryCache::with_clock(Duration::from_secs(600), clock.clone()).with_capacity(2);
        cache.insert("a", 1);
        clock.advance(Duration::from_secs(1));
        cache.insert("b", 2);
        clock.advance(Duration::from_secs(1));
        cache.insert("c", 3);
        // 容量 2：最旧的 a 被淘汰，b/c 保留。
        assert_eq!(cache.len(), 2);
        assert!(cache.get("a").is_none());
        assert_eq!(cache.get("b").unwrap().value, 2);
        assert_eq!(cache.get("c").unwrap().value, 3);
    }

    #[test]
    fn cache_ttl_accessor_reports_configured_value() {
        let cache: MemoryCache<u8> = MemoryCache::new(Duration::from_secs(42));
        assert_eq!(cache.ttl(), Duration::from_secs(42));
        assert_eq!(cache.capacity, DEFAULT_CACHE_CAPACITY);
    }

    #[test]
    fn stale_cache_note_carries_marker_and_age_for_offline_fallback() {
        let note = stale_cache_note(Duration::from_secs(25 * 3600 + 1800));
        assert!(is_stale_cache_note(&note), "{note}");
        assert!(note.contains("25.5 小时"), "必须写明缓存年龄：{note}");
        assert!(!is_stale_cache_note("普通网络错误"));
        // 与 `get_ignore_ttl` 读到的 age 对接：过期缓存 → 带标记的说明。
        let clock = TestClock::new();
        let cache: MemoryCache<String> =
            MemoryCache::with_clock(Duration::from_secs(60), clock.clone());
        cache.insert("disc", "hit".to_owned());
        clock.advance(Duration::from_secs(7200));
        let stale = cache.get_ignore_ttl("disc").expect("过期条目仍可读");
        assert!(is_stale_cache_note(&stale_cache_note(stale.age)));
    }
}
