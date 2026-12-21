//! 选片请求只在当前进程内有效。等待时不持有租约、活动槽、暂存目录或后台线程。

use std::sync::Arc;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;

use super::config::HeadlessSettings;
use super::controller::RunPlan;
use super::mkv;
use super::{
    HeadlessDaemonState, HeadlessInner, QueuedRun, RunKind, drive_key,
    mark_cancelled_summary_locked, push_event_locked, refresh_summary_locked,
};
use crate::commands::{format_drive_display, format_drive_id};
use crate::makemkv::DiscTitlesDto;

const REVIEW_VALIDITY: Duration = Duration::from_secs(24 * 60 * 60);

/// 等待人工选片。仅返回选片所需数据，不把原始设备名称或工具诊断带入常规状态轮询。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessReviewDto {
    pub review_id: String,
    pub drive: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_job_id: Option<String>,
    pub titles: DiscTitlesDto,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ReviewReason {
    Ambiguous,
    Similar,
    Manual,
    Duplicate(String),
}

impl ReviewReason {
    fn code(&self) -> &'static str {
        match self {
            Self::Ambiguous => "ambiguous",
            Self::Similar => "similar",
            Self::Manual => "manual",
            Self::Duplicate(_) => "duplicate",
        }
    }

    pub(super) fn description(&self) -> &'static str {
        match self {
            Self::Ambiguous => "智能选片无法确认完整且符合时长要求的标题组合",
            Self::Similar => "多个长标题时长接近",
            Self::Manual => "光驱策略要求逐盘确认",
            Self::Duplicate(_) => "相同光盘的这组标题已有成功保存的产物",
        }
    }
}

pub(super) fn stale_review() -> String {
    "[HEADLESS_REVIEW_STALE] 选片请求已失效，光盘或设备可能已更换，请刷新状态后重新探测".into()
}

#[derive(Debug, Clone)]
pub(super) struct WaitingReview {
    description: &'static str,
    pub dto: Arc<HeadlessReviewDto>,
    pub plan: RunPlan,
    pub expires_at: Instant,
}

impl WaitingReview {
    pub(super) fn new(
        plan: RunPlan,
        reason: ReviewReason,
        mut titles: DiscTitlesDto,
    ) -> Result<Self, String> {
        if plan.binding.device_key.is_none() || titles.guide.layout_key.trim().is_empty() {
            return Err(stale_review());
        }
        let mut random = [0u8; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| "[HEADLESS_REVIEW_UNAVAILABLE] 无法生成一次性选片编号".to_string())?;
        let drive = format_drive_id(plan.drive);
        titles.drive = Some(drive.clone());
        titles.source = titles
            .disc_index
            .map(|index| format!("disc:{index}"))
            .unwrap_or_default();
        titles.disc.drive_name = None;
        titles.disc.disc_id = None;
        titles.parser.last_unknown = None;
        titles.hk.message = None;
        titles.messages.clear();
        titles.diagnostics.clear();
        titles.fake_diagnostics.clear();
        for title in &mut titles.titles {
            title.fake_reports.clear();
        }
        let description = reason.description();
        let dto = HeadlessReviewDto {
            review_id: format!("{:032x}", u128::from_be_bytes(random)),
            drive,
            reason: reason.code().into(),
            duplicate_job_id: match reason {
                ReviewReason::Duplicate(job) => Some(job),
                _ => None,
            },
            titles,
        };
        Ok(Self {
            description,
            plan,
            dto: Arc::new(dto),
            expires_at: Instant::now() + REVIEW_VALIDITY,
        })
    }

    pub(super) fn selection(&self, ids: Vec<u32>) -> Result<mkv::Selection, String> {
        mkv::validate_ids(&self.dto.titles, &ids)?;
        Ok(mkv::Selection {
            ids,
            all: false,
            layout_key: self.dto.titles.guide.layout_key.clone(),
            expires_at: Some(self.expires_at),
        })
    }
}

pub(super) fn expire_locked(inner: &mut HeadlessInner) {
    let now = Instant::now();
    let before = inner.reviews.len();
    inner.reviews.retain(|_, review| now < review.expires_at);
    if before != inner.reviews.len() {
        let message = "待选片请求已过期，请重新探测光盘";
        mark_cancelled_summary_locked(inner, message);
        push_event_locked(inner, "info", "skipped", message.into(), None, None);
    }
}

impl HeadlessDaemonState {
    pub(super) fn has_review(&self, drive: char) -> bool {
        let mut inner = self.lock();
        expire_locked(&mut inner);
        inner.reviews.contains_key(&drive_key(drive))
    }

    /// 原子地从 starting 转到 review。探测期间的取消、换盘和退出都优先。
    pub(super) fn park_review(&self, review: WaitingReview) -> Result<(), String> {
        let drive = drive_key(review.plan.drive);
        let mut inner = self.lock();
        if inner.shutdown
            || inner.once.is_some()
            || inner.reviews.contains_key(&drive)
            || !inner.active.get(&drive).is_some_and(|active| {
                active.generation == review.plan.generation
                    && active.mode == RunKind::Mkv
                    && !active.cancel_requested
                    && active.job_id.is_none()
            })
        {
            return Err(stale_review());
        }
        inner.active.remove(&drive);
        // 手动试运行获得待选片结果也接管该盘，不能让原计划越过选片直接抓取。
        inner.pending.remove(&drive);
        inner.queue.retain(|queued| queued.plan.drive != drive);
        let message = format!(
            "光驱 {}：{}，请人工选片或忽略",
            format_drive_display(drive),
            review.description
        );
        inner.reviews.insert(drive, review);
        push_event_locked(&mut inner, "info", "review", message, Some(drive), None);
        refresh_summary_locked(&mut inner);
        Ok(())
    }

    pub(super) fn find_review(&self, id: &str) -> Result<WaitingReview, String> {
        let mut inner = self.lock();
        expire_locked(&mut inner);
        inner
            .reviews
            .values()
            .find(|item| item.dto.review_id == id)
            .cloned()
            .ok_or_else(stale_review)
    }

    pub(super) fn dismiss_review(&self, id: &str) -> Result<(), String> {
        let mut inner = self.lock();
        expire_locked(&mut inner);
        let drive = inner
            .reviews
            .iter()
            .find_map(|(&drive, item)| (item.dto.review_id == id).then_some(drive))
            .ok_or_else(stale_review)?;
        inner.reviews.remove(&drive);
        let message = format!("已忽略光驱 {} 的本次抓取", format_drive_display(drive));
        mark_cancelled_summary_locked(&mut inner, &message);
        push_event_locked(&mut inner, "info", "skipped", message, Some(drive), None);
        Ok(())
    }

    /// 查询权限时不持锁。提交时再次校验同一条请求，避免并发双击和迟到响应。
    /// 所有提交统一走 FIFO，在后台重新探测光盘。
    pub(super) fn take_review(
        &self,
        expected: &WaitingReview,
        selection: mkv::Selection,
        settings: &HeadlessSettings,
    ) -> Result<(), String> {
        let drive = drive_key(expected.plan.drive);
        let mut inner = self.lock();
        expire_locked(&mut inner);
        if inner.shutdown
            || inner.once.is_some()
            || !inner
                .reviews
                .get(&drive)
                .is_some_and(|current| Arc::ptr_eq(&current.dto, &expected.dto))
        {
            return Err(stale_review());
        }
        if inner.active.contains_key(&drive)
            || inner.pending.contains_key(&drive)
            || inner.queue.iter().any(|queued| queued.plan.drive == drive)
        {
            return Err("[HEADLESS_BUSY] 该光驱已有任务，请稍后再试".into());
        }
        let mut plan = inner.reviews.remove(&drive).ok_or_else(stale_review)?.plan;
        inner.generation = inner.generation.wrapping_add(1);
        plan.generation = inner.generation;
        plan.selection = Some(selection);
        inner.queue.push_back(QueuedRun {
            plan,
            settings: settings.clone(),
        });
        push_event_locked(
            &mut inner,
            "info",
            "queued",
            "已确认选片，按 FIFO 排队等待光盘复核".into(),
            Some(drive),
            None,
        );
        refresh_summary_locked(&mut inner);
        Ok(())
    }
}
