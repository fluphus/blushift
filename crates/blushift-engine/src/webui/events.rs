//! WebUI 实时事件桥（服务端部分）：订阅统一内核 `EventBus` → 有界环形队列 → HTTP 轮询。
//!
//! # 背景
//!
//! WebUI 直接复用应用自己的 React 前端，但浏览器里没有 Tauri 的事件推送通道：
//! 桌面端 `listen("bdrip://event")` 等能实时收到进度，浏览器端只会静默无事件。
//! 本模块把后端**本来就会发给桌面窗口**的事件再收一份到有界队列，由
//! `GET /api/v1/events?after=<seq>`（Bearer 鉴权，见 [`super::http`]）供浏览器桥
//! （[`super::bridge`]）轮询，从而让抓取/备份/CD/插盘/播放/依赖/平台导出等进度与
//! 终态在 WebUI 里同样实时刷新。
//!
//! # 数据模型
//!
//! 每条记录：`{ seq, event, payload, timestamp }`
//!
//! - `seq`：进程内单调递增（从 1 开始）；客户端用 `after=<seq>` 只取更新的记录；
//! - `event`：内核事件名（**只接受 [`EVENT_WHITELIST`] 内的事件**，其它一律丢弃）；
//! - `payload`：事件载荷原样（与桌面窗口看到的一致；不含 WebUI token/设置）；
//! - `timestamp`：入队时的 UTC ISO-8601（诊断用，前端不依赖）。
//!
//! # 有界
//!
//! 队列上限 [`MAX_QUEUED_EVENTS`] 条、[`MAX_QUEUED_BYTES`] 字节（取先触发者），超出后
//! 丢弃最旧记录；响应里的 `gap=true` 表示游标之后的部分事件已被丢弃，客户端可继续分发
//! 保留的事件并补查任务状态快照。
//! 单次最多返回 [`MAX_POLL_EVENTS`] 条，`more=true` 表示还有积压。
//!
//! # 生命周期
//!
//! [`EventBridge::subscribe`] 在 WebUI 服务启动时注册 `EventBus` 订阅，[`EventBridge`]
//! 随 [`super::http::ServerHandle`] 停止/重启/退出而 Drop；`EventSubscription` 的 Drop
//! 自动退订，不会在 WebUI 关闭后继续占用监听或积累事件。

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use serde::Serialize;
use serde_json::Value;

use crate::deps::manifest::system_time_to_iso8601;
use crate::runtime::{EventBus, EventSubscription};

/// 允许进入 WebUI 事件队列的 Tauri 事件名。
///
/// 与 App 前端实际 `listen()` 的清单一一对应（`app/src/lib/ipc.ts` 的事件常量）：
/// BD/DVD 抓取、整盘备份、CD 抓轨、读偏移校准、标题探测、标题缩略图、插/弹盘、
/// 播放器、依赖安装、PS3 平台导出。新增事件时必须同时更新本白名单（单测会交叉校验）。
pub(crate) const EVENT_WHITELIST: &[&str] = &[
    "bdrip://event",
    "makemkvbackup://event",
    "cd://event",
    "cdcal://event",
    "discprobe://event",
    "thumb://event",
    "disc://event",
    "player://event",
    "deps://progress",
    "platforms://progress",
    "mkvsplit://progress",
];

/// 队列最多保留的事件条数（环形淘汰；256 条覆盖约数分钟的进度事件）。
pub(crate) const MAX_QUEUED_EVENTS: usize = 256;

/// 队列 payload 总字节预算（缩略图 `dataUrl` 等大载荷也受控；超出淘汰最旧记录）。
///
/// 4 MiB ≈ 数百条普通进度事件，或十余张缩略图帧；单条超过预算时该条自身会被淘汰，
/// 但 `seq` 仍递增，客户端会通过 `gap` 直接跳到最新游标。
pub(crate) const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;

/// 单次轮询最多返回的事件条数（避免大响应拖慢页面/弱网）。
pub(crate) const MAX_POLL_EVENTS: usize = 100;

/// 事件名是否允许进入 WebUI 队列（白名单之外一律拒绝）。
pub(crate) fn is_whitelisted(event: &str) -> bool {
    EVENT_WHITELIST.contains(&event)
}

/// 队列中的一条事件（`seq/event/payload/timestamp` 即 HTTP 响应 DTO）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventRecord {
    /// 单调递增序号（从 1 开始；队列重启后从 1 重新计数，客户端需处理回退）。
    pub seq: u64,
    /// Tauri 事件名（白名单内）。
    pub event: String,
    /// 事件载荷（与原 Tauri 事件相同，前端按事件名自行校验）。
    pub payload: Value,
    /// 入队时间（UTC ISO-8601，诊断用）。
    pub timestamp: String,
}

/// `GET /api/v1/events` 的 `data` 部分。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventBatch {
    /// 队列实例标识。服务重启后即使 seq 已追上旧游标，也能识别重置。
    pub stream_id: String,
    /// `seq > after` 的记录（最多 [`MAX_POLL_EVENTS`] 条；`after` 省略时为空）。
    pub events: Vec<EventRecord>,
    /// 队列当前最新序号（0 = 启动后还没有任何事件）。
    pub latest_seq: u64,
    /// 队列当前最旧保留序号（0 = 队列为空）。
    pub oldest_seq: u64,
    /// 是否还有更多积压（本次达到 [`MAX_POLL_EVENTS`] 上限）。
    pub more: bool,
    /// 游标之后是否有事件已被淘汰（客户端需重新校准任务状态）。
    pub gap: bool,
}

/// 队列内部记录（额外保存序列化字节数，淘汰时精确扣减预算）。
#[derive(Debug)]
struct QueuedEvent {
    record: EventRecord,
    size: usize,
}

/// 环形队列状态（受 [`EventQueue::state`] 互斥保护）。
#[derive(Debug, Default)]
struct QueueState {
    events: VecDeque<QueuedEvent>,
    /// 已分配的最大序号（不因淘汰回退）。
    next_seq: u64,
    /// 当前保留记录的 payload 字节数合计。
    bytes: usize,
}

/// 有界环形事件队列（进程内单实例，由 WebUI 服务持有）。
///
/// 线程安全：Tauri 事件回调线程与 HTTP 处理线程并发访问，内部 `Mutex` 串行化；
/// 临界区只做入队/拷贝，不做 I/O。`Debug` 只打印计数（不打印 payload，避免把含
/// 服务器本机路径的事件内容带进日志）。
pub(crate) struct EventQueue {
    stream_id: String,
    state: Mutex<QueueState>,
}

impl fmt::Debug for EventQueue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock_state();
        formatter
            .debug_struct("EventQueue")
            .field("retained", &state.events.len())
            .field("latest_seq", &state.next_seq)
            .field("bytes", &state.bytes)
            .finish()
    }
}

impl EventQueue {
    /// 空队列（`seq` 从 1 开始增长）。
    pub(crate) fn new() -> Self {
        Self {
            stream_id: super::new_token(),
            state: Mutex::new(QueueState::default()),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 入队一条白名单事件；返回分配的 `seq`（非白名单 / 序列化失败返回 `None`）。
    pub(crate) fn push(&self, event: &str, payload: Value) -> Option<u64> {
        if !is_whitelisted(event) {
            return None;
        }
        // payload 的 JSON 形态即 HTTP 响应体积；解析失败（理论上不会）按 0 计。
        let payload_bytes = serde_json::to_string(&payload)
            .map(|text| text.len())
            .unwrap_or(0);
        let mut state = self.lock_state();
        state.next_seq = state.next_seq.saturating_add(1);
        let seq = state.next_seq;
        let size = event.len().saturating_add(payload_bytes);
        state.bytes = state.bytes.saturating_add(size);
        state.events.push_back(QueuedEvent {
            record: EventRecord {
                seq,
                event: event.to_string(),
                payload,
                timestamp: system_time_to_iso8601(SystemTime::now()),
            },
            size,
        });
        while state.events.len() > MAX_QUEUED_EVENTS || state.bytes > MAX_QUEUED_BYTES {
            let Some(dropped) = state.events.pop_front() else {
                break;
            };
            state.bytes = state.bytes.saturating_sub(dropped.size);
        }
        Some(seq)
    }

    /// 处理已序列化的 JSON payload 字符串：坏 JSON 丢弃，其余入队。
    ///
    /// 供仍以字符串形式携带 payload 的宿主适配器使用；单独公开便于单测覆盖解析失败分支。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn push_payload_str(&self, event: &str, payload: &str) -> Option<u64> {
        let value = serde_json::from_str::<Value>(payload).ok()?;
        self.push(event, value)
    }

    /// 生成轮询批次。
    ///
    /// - `after = None`：只返回 `latestSeq`（“从现在开始订阅”，不回放历史进度）；
    /// - `after = Some(seq)`：返回 `seq > after` 的记录，最多 [`MAX_POLL_EVENTS`] 条；
    /// - `gap`：游标之后已有记录被淘汰（`after + 1 < oldestSeq`）；游标超前
    ///   `latestSeq`（WebUI 服务重启后序号重来）返回空结果且
    ///   `gap=false`；客户端还能通过 `streamId` 变化识别队列重置。
    pub(crate) fn snapshot(&self, after: Option<u64>) -> EventBatch {
        let state = self.lock_state();
        let latest_seq = state.next_seq;
        let oldest_seq = state.events.front().map_or(0, |queued| queued.record.seq);
        let Some(after) = after else {
            return EventBatch {
                stream_id: self.stream_id.clone(),
                events: Vec::new(),
                latest_seq,
                oldest_seq,
                more: false,
                gap: false,
            };
        };
        // `after+1` 之后的第一条应完整保留；否则说明有记录已被淘汰。
        let expected_next = after.saturating_add(1);
        let gap = match state.events.front() {
            // 队列非空：`after+1` 之后的第一条必须还保留着，否则中间有淘汰。
            Some(front) => expected_next < front.record.seq,
            // 队列为空：`latest_seq` 之前的事件都不可用（例如全部因超预算被淘汰）。
            None => expected_next <= latest_seq,
        };
        let mut events: Vec<EventRecord> = Vec::with_capacity(MAX_POLL_EVENTS.min(16));
        let mut more = false;
        for queued in &state.events {
            if queued.record.seq <= after {
                continue;
            }
            if events.len() >= MAX_POLL_EVENTS {
                more = true;
                break;
            }
            events.push(queued.record.clone());
        }
        EventBatch {
            stream_id: self.stream_id.clone(),
            events,
            latest_seq,
            oldest_seq,
            more,
            gap,
        }
    }

    /// 当前最新序号（0 = 还没有事件）。
    #[cfg(test)]
    pub(crate) fn latest_seq(&self) -> u64 {
        self.lock_state().next_seq
    }
}

/// 内核事件订阅桥：把 `EventBus` 上的白名单事件写入队列；Drop 时自动退订。
///
/// `EventBus`/`EventSubscription` 只在 WebUI 服务运行期间持有；服务停止/重启/退出时随
/// [`super::http::ServerHandle`] Drop，避免 WebUI 关闭后仍在后台积累事件。
pub(crate) struct EventBridge {
    /// RAII 订阅句柄：Drop 时从 `EventBus` 注销回调。
    _subscription: EventSubscription,
}

impl EventBridge {
    /// 订阅 `bus` 上的全部内核事件（队列自身会过滤非白名单事件）。
    pub(crate) fn subscribe(bus: Arc<EventBus>, queue: Arc<EventQueue>) -> Self {
        let subscription = bus.subscribe(move |name, payload| {
            // `EventQueue::push` 内部按白名单过滤，非白名单直接忽略。
            queue.push(name, payload.clone());
        });
        Self {
            _subscription: subscription,
        }
    }
}

impl fmt::Debug for EventBridge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventBridge")
            .field("subscription", &self._subscription)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(job: &str, percent: f64) -> Value {
        serde_json::json!({ "jobId": job, "phase": "ripping", "percent": percent })
    }

    #[test]
    fn whitelist_covers_every_frontend_listened_event() {
        use crate::commands::{
            BDRIP_EVENT, CD_EVENT, CDCAL_EVENT, DEPS_PROGRESS_EVENT, DISCPROBE_EVENT,
            MAKEMKV_BACKUP_EVENT, THUMBNAIL_EVENT,
        };
        use crate::disc::watcher::DISC_WATCH_EVENT;
        use crate::platforms::PLATFORM_PROGRESS_EVENT;
        use crate::player::PLAYER_EVENT;

        // 与前端 `listen()` 清单一一对应；新增事件必须同步白名单，否则 WebUI 收不到。
        let expected = [
            BDRIP_EVENT,
            MAKEMKV_BACKUP_EVENT,
            CD_EVENT,
            CDCAL_EVENT,
            DISCPROBE_EVENT,
            THUMBNAIL_EVENT,
            DISC_WATCH_EVENT,
            PLAYER_EVENT,
            DEPS_PROGRESS_EVENT,
            PLATFORM_PROGRESS_EVENT,
            crate::chapter_menu::split::MKV_SPLIT_PROGRESS_EVENT,
        ];
        assert_eq!(
            EVENT_WHITELIST.len(),
            expected.len(),
            "白名单数量应与前端监听一致"
        );
        for name in expected {
            assert!(is_whitelisted(name), "白名单缺少前端监听的事件：{name}");
        }
        assert_eq!(EVENT_WHITELIST.len(), 11);
    }

    #[test]
    fn whitelist_rejects_unknown_and_internal_events() {
        let queue = EventQueue::new();
        for forbidden in [
            "blushift:archive-changed",
            "deps://installed",
            "raw://event",
            "discprobe://progress",
            "",
        ] {
            assert!(
                queue.push(forbidden, Value::Null).is_none(),
                "必须拒绝：{forbidden}"
            );
            assert!(!is_whitelisted(forbidden));
        }
        assert_eq!(queue.latest_seq(), 0, "被拒绝的事件不得占用序号");
    }

    #[test]
    fn queue_assigns_monotonic_seq_and_filters_after_cursor() {
        let queue = EventQueue::new();
        assert_eq!(queue.push("bdrip://event", payload("job-1", 10.0)), Some(1));
        assert_eq!(
            queue.push("disc://event", serde_json::json!({ "kind": "inserted" })),
            Some(2)
        );
        assert_eq!(
            queue.push(
                "player://event",
                serde_json::json!({ "kind": "fileLoaded" })
            ),
            Some(3)
        );

        // 省略 after：只给最新游标，不回放历史（页面初始化时从“现在”开始订阅）。
        let tail = queue.snapshot(None);
        assert!(tail.events.is_empty());
        assert_eq!(tail.latest_seq, 3);
        assert_eq!(tail.oldest_seq, 1);
        assert!(!tail.more);
        assert!(!tail.gap);

        let all = queue.snapshot(Some(0));
        assert_eq!(
            all.events
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(all.events[0].event, "bdrip://event");
        assert_eq!(all.events[0].payload["jobId"], "job-1");

        let after_one = queue.snapshot(Some(1));
        assert_eq!(
            after_one
                .events
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(!after_one.gap);

        let up_to_date = queue.snapshot(Some(3));
        assert!(up_to_date.events.is_empty(), "游标已到最新时返回空数组");
        assert_eq!(up_to_date.latest_seq, 3);

        let ahead = queue.snapshot(Some(99));
        assert!(ahead.events.is_empty(), "游标超前时不得返回记录");
        assert!(
            !ahead.gap,
            "游标超前的正常空结果不是 gap（由客户端按 latestSeq 判断重启）"
        );
    }

    #[test]
    fn ring_buffer_is_bounded_and_reports_gap() {
        let queue = EventQueue::new();
        for index in 0..(MAX_QUEUED_EVENTS + 5) {
            assert_eq!(
                queue.push(
                    "bdrip://event",
                    payload(&format!("job-{index}"), index as f64)
                ),
                Some(index as u64 + 1)
            );
        }
        let first = queue.snapshot(Some(0));
        assert_eq!(first.latest_seq, (MAX_QUEUED_EVENTS + 5) as u64);
        assert_eq!(first.oldest_seq, 6, "应淘汰最旧的 5 条");
        assert!(first.gap, "游标 0 之后有记录被淘汰，必须报告 gap");
        assert_eq!(first.events.len(), MAX_POLL_EVENTS);
        assert!(first.more, "256 条积压一次只返回 100 条");

        // 从已取到的最后一条继续拉取：不报 gap，最终能追上最新。
        let mut cursor = first.events.last().expect("首批非空").seq;
        let mut total = first.events.len();
        loop {
            let batch = queue.snapshot(Some(cursor));
            assert!(!batch.gap, "从保留区间内继续不应再报 gap");
            total += batch.events.len();
            if let Some(last) = batch.events.last() {
                cursor = last.seq;
            }
            if !batch.more {
                break;
            }
        }
        assert_eq!(total, MAX_QUEUED_EVENTS, "应能取回全部保留记录");
        assert_eq!(cursor, (MAX_QUEUED_EVENTS + 5) as u64);
    }

    #[test]
    fn payload_byte_budget_drops_oldest_but_keeps_seq_monotonic() {
        let queue = EventQueue::new();
        let big = Value::String("x".repeat(3 * 1024 * 1024));
        assert_eq!(queue.push("thumb://event", big.clone()), Some(1));
        assert_eq!(queue.push("thumb://event", big), Some(2));
        let batch = queue.snapshot(Some(0));
        assert_eq!(batch.latest_seq, 2);
        assert_eq!(batch.oldest_seq, 2, "超预算时淘汰最旧记录");
        assert_eq!(batch.events.len(), 1);
        assert!(batch.gap, "被淘汰的历史记录应报告 gap");
    }

    #[test]
    fn tauri_payload_string_parses_json_and_drops_bad_payloads() {
        let queue = EventQueue::new();
        assert_eq!(
            queue.push_payload_str("bdrip://event", r#"{"jobId":"j1","phase":"done"}"#),
            Some(1)
        );
        assert!(
            queue
                .push_payload_str("bdrip://event", "{not json")
                .is_none()
        );
        assert!(
            queue
                .push_payload_str("evil://event", r#"{"x":1}"#)
                .is_none()
        );
        let batch = queue.snapshot(Some(0));
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].payload["phase"], "done");
    }

    #[test]
    fn bridge_forwards_whitelisted_bus_events_and_stops_after_drop() {
        let bus = EventBus::new();
        let queue = Arc::new(EventQueue::new());
        let bridge = EventBridge::subscribe(Arc::clone(&bus), Arc::clone(&queue));

        bus.emit("bdrip://event", &payload("job-1", 10.0));
        // 非白名单事件即使出现在 EventBus 上也不能进入 WebUI 队列。
        bus.emit("evil://event", &serde_json::json!({ "secret": "must-not-leak" }));
        bus.emit("disc://event", &serde_json::json!({ "kind": "inserted" }));

        let batch = queue.snapshot(Some(0));
        assert_eq!(
            batch
                .events
                .iter()
                .map(|record| record.event.as_str())
                .collect::<Vec<_>>(),
            vec!["bdrip://event", "disc://event"]
        );
        assert_eq!(batch.events[0].payload["jobId"], "job-1");
        assert!(!batch.events.iter().any(|record| record
            .payload
            .to_string()
            .contains("must-not-leak")));

        // Drop 后 RAII 退订：事件总线继续工作，但队列不再增长。
        drop(bridge);
        bus.emit("bdrip://event", &payload("job-2", 20.0));
        let after_drop = queue.snapshot(Some(0));
        assert_eq!(after_drop.events.len(), 2, "Drop 后不得再接收事件");
        assert_eq!(after_drop.latest_seq, 2);
    }

    #[test]
    fn records_and_batches_serialize_with_stable_camel_case_fields() {
        let queue = EventQueue::new();
        queue
            .push(
                "makemkvbackup://event",
                serde_json::json!({ "phase": "done", "percent": 100 }),
            )
            .expect("白名单事件应入队");
        let batch = queue.snapshot(Some(0));
        let value = serde_json::to_value(&batch).expect("批次序列化失败");
        let stream_id = value["streamId"].as_str().expect("缺少队列实例标识");
        assert_eq!(stream_id, queue.snapshot(None).stream_id);
        assert_ne!(stream_id, EventQueue::new().snapshot(None).stream_id);
        assert_eq!(value["latestSeq"], 1);
        assert_eq!(value["oldestSeq"], 1);
        assert_eq!(value["more"], false);
        assert_eq!(value["gap"], false);
        let record = &value["events"][0];
        assert_eq!(record["seq"], 1);
        assert_eq!(record["event"], "makemkvbackup://event");
        assert_eq!(record["payload"]["phase"], "done");
        let timestamp = record["timestamp"].as_str().expect("timestamp 应为字符串");
        assert!(
            timestamp.ends_with('Z'),
            "timestamp 应为 UTC ISO-8601：{timestamp}"
        );
        assert!(
            timestamp.contains('T'),
            "timestamp 应为 ISO-8601：{timestamp}"
        );
    }
}
