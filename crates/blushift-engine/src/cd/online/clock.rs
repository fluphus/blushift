//! 可注入的单调时钟与请求节流器。
//!
//! 在线层需要两类「时间」行为，都必须能在**单测里零等待**验证：
//!
//! 1. **节流（rate limit）**：MusicBrainz 要求按 IP 平均 ≤1 req/s，官方建议
//!    间隔 ≥1.1 s 串行；本模块用 [`RateLimiter`] 在请求前阻塞到合法时刻。
//! 2. **缓存 TTL**：查询结果按 key 缓存，过期时间由 [`MonotonicClock`] 决定。
//!
//! 生产实现 [`SystemClock`] 直接转发 `std::time::Instant::now()` /
//! `std::thread::sleep()`；单测实现 [`TestClock`] 在内存里推进虚拟时间，
//! 记录每次 sleep 的时长——因此「限流测试」不需要真的睡 1.1 秒。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 可注入的单调时钟。
///
/// 只依赖 `Instant`（单调、不受系统时间调整影响），因此缓存 TTL 与节流
/// 都不会被用户改系统时间影响。
pub trait MonotonicClock: Send + Sync {
    /// 当前单调时刻。
    fn now(&self) -> Instant;
    /// 睡眠指定时长（虚拟时钟实现为推进时间，不真睡）。
    fn sleep(&self, duration: Duration);
}

/// 共享时钟句柄。
pub type SharedClock = Arc<dyn MonotonicClock>;

/// 生产时钟：真实 `Instant::now()` + `thread::sleep()`。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl MonotonicClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// 串行请求节流器：保证两次请求的**发起时刻**间隔 ≥ `interval`。
///
/// 用法（协议客户端内部）：
///
/// ```text
/// limiter.acquire();          // 必要时睡眠
/// transport.get(...)          // 发起请求
/// ```
///
/// 时间记录在「请求发起时刻」而不是「请求完成时刻」：同步客户端天然串行，
/// 上一个请求耗时已经计入间隔，所以按发起时刻计算等价于（或严格于）
/// 「两次请求开始间隔 ≥ interval」，正是 MusicBrainz 的 1 req/s 语义。
///
/// 线程安全：内部互斥锁保证多线程同时调用时也串行（一个线程在睡眠时
/// 持有锁，其他线程等待，从而不会有两个请求同时发出去）。
pub struct RateLimiter {
    interval: Duration,
    clock: SharedClock,
    last_started: Mutex<Option<Instant>>,
}

impl RateLimiter {
    /// 用系统时钟构造（生产默认）。
    pub fn new(interval: Duration) -> Self {
        Self::with_clock(interval, Arc::new(SystemClock))
    }

    /// 用自定义时钟构造（测试注入）。
    pub fn with_clock(interval: Duration, clock: SharedClock) -> Self {
        Self {
            interval,
            clock,
            last_started: Mutex::new(None),
        }
    }

    /// 最小请求间隔。
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// 阻塞到允许发起下一次请求，返回本次实际睡眠时长（首次/已满足间隔
    /// 时返回 `Duration::ZERO`）。
    pub fn acquire(&self) -> Duration {
        let mut last = self
            .last_started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut slept = Duration::ZERO;
        if let Some(previous) = *last {
            let elapsed = self.clock.now().saturating_duration_since(previous);
            if elapsed < self.interval {
                let wait = self.interval - elapsed;
                self.clock.sleep(wait);
                slept = wait;
            }
        }
        *last = Some(self.clock.now());
        slept
    }
}

/// 单测用虚拟时钟：`sleep` 只推进虚拟时间并记录时长，**不真正睡眠**。
///
/// 共享同一个 `Arc<TestClock>` 的客户端/缓存/节流器看到同一时间线。
#[cfg(test)]
pub(crate) struct TestClock {
    base: Instant,
    state: Mutex<TestClockState>,
}

#[cfg(test)]
#[derive(Default)]
struct TestClockState {
    elapsed: Duration,
    sleeps: Vec<Duration>,
}

#[cfg(test)]
impl TestClock {
    /// 创建虚拟时钟（返回 `Arc` 便于注入多个组件）。
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            state: Mutex::new(TestClockState::default()),
        })
    }

    /// 手动推进虚拟时间（测试缓存过期等）。
    pub(crate) fn advance(&self, duration: Duration) {
        self.lock().elapsed += duration;
    }

    /// 记录下来的每次 `sleep` 时长（按顺序）。
    pub(crate) fn sleeps(&self) -> Vec<Duration> {
        self.lock().sleeps.clone()
    }

    /// 累计睡眠时长。
    pub(crate) fn total_slept(&self) -> Duration {
        self.lock().sleeps.iter().copied().sum()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TestClockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
impl MonotonicClock for TestClock {
    fn now(&self) -> Instant {
        self.base + self.lock().elapsed
    }

    fn sleep(&self, duration: Duration) {
        let mut state = self.lock();
        state.elapsed += duration;
        state.sleeps.push(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_does_not_sleep_on_first_call() {
        let clock = TestClock::new();
        let limiter = RateLimiter::with_clock(Duration::from_millis(1100), clock.clone());
        assert_eq!(limiter.acquire(), Duration::ZERO);
        assert!(clock.sleeps().is_empty());
    }

    #[test]
    fn rate_limiter_sleeps_until_interval_elapsed() {
        let clock = TestClock::new();
        let limiter = RateLimiter::with_clock(Duration::from_millis(1100), clock.clone());

        limiter.acquire();
        // 虚拟时间不前进 → 第二次必须睡满 1100ms。
        assert_eq!(limiter.acquire(), Duration::from_millis(1100));
        assert_eq!(clock.sleeps(), vec![Duration::from_millis(1100)]);

        // 第三次：虚拟时间仍停在第二次“请求发起时刻”（之后没有推进），
        // 所以仍需再睡 1100ms 才能保证两次请求发起间隔 ≥1.1s。
        assert_eq!(limiter.acquire(), Duration::from_millis(1100));
        assert_eq!(clock.sleeps().len(), 2);

        // 若真实请求本身耗时 50ms，则第三次只需补 1050ms。
        clock.advance(Duration::from_millis(50));
        assert_eq!(limiter.acquire(), Duration::from_millis(1050));
    }

    #[test]
    fn rate_limiter_only_sleeps_remaining_time() {
        let clock = TestClock::new();
        let limiter = RateLimiter::with_clock(Duration::from_millis(1100), clock.clone());

        limiter.acquire();
        clock.advance(Duration::from_millis(300));
        assert_eq!(limiter.acquire(), Duration::from_millis(800));
        assert_eq!(clock.sleeps(), vec![Duration::from_millis(800)]);
    }

    #[test]
    fn rate_limiter_respects_elapsed_time_between_requests() {
        let clock = TestClock::new();
        let limiter = RateLimiter::with_clock(Duration::from_millis(1100), clock.clone());

        limiter.acquire();
        clock.advance(Duration::from_millis(2000));
        // 已经超过 1.1s：不睡。
        assert_eq!(limiter.acquire(), Duration::ZERO);
        assert!(clock.sleeps().is_empty());
    }

    #[test]
    fn test_clock_advances_and_records_sleeps() {
        let clock = TestClock::new();
        let start = clock.now();
        clock.sleep(Duration::from_millis(250));
        assert_eq!(
            clock.now().saturating_duration_since(start),
            Duration::from_millis(250)
        );
        clock.advance(Duration::from_millis(100));
        assert_eq!(clock.total_slept(), Duration::from_millis(250));
        assert_eq!(clock.sleeps(), vec![Duration::from_millis(250)]);
        assert_eq!(
            clock.now().saturating_duration_since(start),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn system_clock_does_not_sleep_for_zero() {
        // 零时长 sleep 不应真的调用 thread::sleep（此处只验证不 panic/不耗时）。
        SystemClock.sleep(Duration::ZERO);
        let now = SystemClock.now();
        assert!(now.elapsed() < Duration::from_secs(1));
    }
}
