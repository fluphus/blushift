//! 逐光驱策略只改变视频的处理方式，不能打开全局关闭的抓取开关。
//! 配置和日志均不接受原始序列号、路径或设备名称。

#[cfg(test)]
use std::collections::BTreeMap;

use super::RunKind;
use super::config::{HeadlessSettings, MkvScope};
use crate::commands::{drive_policy_key, format_drive_id};

#[cfg(test)]
use blushift_core::headless::config::valid_drive_policy_key as valid_key;
pub(super) use blushift_core::headless::config::{
    DrivePolicy, normalize_drive_policies as normalize_policies,
};

pub(super) trait PolicyActions {
    fn for_task(self, run: RunKind) -> Self;
    fn video_run(self, settings: &HeadlessSettings) -> RunKind;
    fn scope(self, settings: &HeadlessSettings) -> MkvScope;
}

impl PolicyActions for DrivePolicy {
    fn for_task(self, run: RunKind) -> Self {
        if run == RunKind::Cd && self != Self::Observe {
            Self::Inherit
        } else {
            self
        }
    }

    fn video_run(self, settings: &HeadlessSettings) -> RunKind {
        match self {
            Self::Backup => RunKind::Backup,
            Self::Smart | Self::Review => RunKind::Mkv,
            Self::Inherit | Self::Observe => RunKind::from_headless(settings.mode()),
        }
    }

    fn scope(self, settings: &HeadlessSettings) -> MkvScope {
        match self {
            Self::Smart => MkvScope::Smart,
            _ => settings.mkv_scope(),
        }
    }
}

fn has_device_rules(settings: &HeadlessSettings) -> bool {
    // 规范化后仅有 device: 和 slot:，BTreeMap 中设备键一定排在槽位键之前。
    settings
        .drive_policies
        .keys()
        .next()
        .is_some_and(|key| key.starts_with("device:"))
}

pub(super) fn policy_for(
    settings: &HeadlessSettings,
    drive: char,
    device_key: Option<&str>,
) -> DrivePolicy {
    let get = |key: &str| {
        settings
            .drive_policies
            .get(key)
            .and_then(|value| DrivePolicy::parse(value))
            .filter(|policy| *policy != DrivePolicy::Inherit)
    };
    device_key
        .and_then(get)
        .or_else(|| get(&format!("slot:{}", format_drive_id(drive))))
        .unwrap_or_default()
}

/// 没有设备规则时，包括只使用 slot: 的 NAS，不为调度查询任何驱动器身份。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DriveBinding {
    pub policy: DrivePolicy,
    pub device_key: Option<String>,
}

impl DriveBinding {
    pub(super) fn resolve(settings: &HeadlessSettings, drive: char) -> Self {
        Self::resolve_with(settings, drive, drive_policy_key)
    }

    fn resolve_with(
        settings: &HeadlessSettings,
        drive: char,
        lookup: impl FnOnce(char) -> String,
    ) -> Self {
        let device_key = has_device_rules(settings).then(|| lookup(drive));
        Self {
            policy: policy_for(settings, drive, device_key.as_deref()),
            device_key,
        }
    }

    /// 选片时总是绑定设备。队列、复核和启动均不能把旧计划交给新设备。
    pub(super) fn matches(&self, settings: &HeadlessSettings, drive: char, run: RunKind) -> bool {
        let key = (self.device_key.is_some() || has_device_rules(settings))
            .then(|| drive_policy_key(drive));
        self.matches_key(settings, drive, run, key.as_deref())
    }

    pub(super) fn matches_key(
        &self,
        settings: &HeadlessSettings,
        drive: char,
        run: RunKind,
        key: Option<&str>,
    ) -> bool {
        (self.device_key.is_none() || self.device_key.as_deref() == key)
            && self.policy.for_task(run) == policy_for(settings, drive, key).for_task(run)
    }
}

/// 只对已有等待工作的光驱比较生效规则。一次查询共用同一身份，规则变更不能影响其它盘。
pub(super) fn changed_policy(
    before: &HeadlessSettings,
    after: &HeadlessSettings,
    drive: char,
    lookup: impl FnOnce(char) -> String,
) -> Option<(DrivePolicy, DrivePolicy)> {
    if before.drive_policies == after.drive_policies {
        return None;
    }
    // 只改一个 slot 时，即使另有 device 规则，也无需读取其它光驱的身份。
    let slot = format!("slot:{}", format_drive_id(drive));
    if before.drive_policies.get(&slot) == after.drive_policies.get(&slot)
        && before
            .drive_policies
            .iter()
            .take_while(|(k, _)| k.starts_with("device:"))
            .eq(after
                .drive_policies
                .iter()
                .take_while(|(k, _)| k.starts_with("device:")))
    {
        return None;
    }
    let key = (has_device_rules(before) || has_device_rules(after)).then(|| lookup(drive));
    let old = policy_for(before, drive, key.as_deref());
    let new = policy_for(after, drive, key.as_deref());
    (old != new).then_some((old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_rule_precedes_slot_without_unconditional_identity_reads() {
        let mut settings = HeadlessSettings::default();
        let no_io = |_| panic!("没有设备规则时不得访问光驱");
        assert_eq!(
            DriveBinding::resolve_with(&settings, 'F', no_io),
            DriveBinding::default()
        );
        settings
            .drive_policies
            .insert("slot:F".into(), "observe".into());
        let slot = DriveBinding::resolve_with(&settings, 'F', no_io);
        assert_eq!(slot.policy, DrivePolicy::Observe);
        let a = format!("device:{}", "a".repeat(64));
        let b = format!("device:{}", "b".repeat(64));
        settings.drive_policies.insert(a.clone(), "smart".into());
        let binding = DriveBinding::resolve_with(&settings, 'F', |_| a.clone());
        assert_eq!(binding.policy, DrivePolicy::Smart);
        assert_eq!(binding.policy.video_run(&settings), RunKind::Mkv);
        assert_eq!(binding.policy.scope(&settings), MkvScope::Smart);
        assert_eq!(policy_for(&settings, 'F', Some(&b)), DrivePolicy::Observe);
        assert_eq!(policy_for(&settings, 'G', Some(&a)), DrivePolicy::Smart);
        assert!(!binding.matches_key(&settings, 'F', RunKind::Mkv, Some(&b)));
        assert!(!binding.matches_key(&settings, 'F', RunKind::Mkv, None));
        assert!(binding.matches_key(&settings, 'F', RunKind::Mkv, Some(&a)));
    }

    #[test]
    fn policies_accept_only_anonymous_device_and_canonical_platform_slots() {
        for key in ["slot:A", "slot:Z", "slot:sr0", "slot:sr10", "slot:sr35"] {
            assert!(valid_key(key), "{key}");
        }
        assert!(valid_key(&format!("device:{}", "ab01".repeat(16))));
        for key in [
            "",
            "F:",
            "slot:a",
            "slot:sr01",
            "slot:sr36",
            "slot:/dev/sr0",
            "serial:raw",
            "device:abc",
        ] {
            assert!(!valid_key(key), "{key}");
        }
        assert!(!valid_key(&format!("device:{}", "A".repeat(64))));
        assert!(!valid_key(&format!("device:{}", "g".repeat(64))));
        let mut map = BTreeMap::from([
            ("slot:F".into(), " InHerit ".into()),
            ("slot:sr1".into(), " Review ".into()),
        ]);
        normalize_policies(&mut map).unwrap();
        assert_eq!(map, BTreeMap::from([("slot:sr1".into(), "review".into())]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_slot_policies_keep_digits_and_lowercase_slots_distinct_from_drive_letters() {
        let settings = HeadlessSettings {
            drive_policies: BTreeMap::from([
                ("slot:sr0".into(), "observe".into()),
                ("slot:sr10".into(), "review".into()),
                ("slot:sr35".into(), "smart".into()),
                ("slot:A".into(), "backup".into()),
            ]),
            ..Default::default()
        };
        for (drive, expected) in [
            ('0', DrivePolicy::Observe),
            ('a', DrivePolicy::Review),
            ('z', DrivePolicy::Smart),
            ('A', DrivePolicy::Backup),
            ('Z', DrivePolicy::Inherit),
        ] {
            let binding =
                DriveBinding::resolve_with(&settings, drive, |_| panic!("按槽位匹配不读取设备"));
            assert_eq!(binding.policy, expected);
        }
    }

    #[test]
    fn device_override_masks_a_change_to_the_same_slot() {
        let mut before = HeadlessSettings::default();
        let key = format!("device:{}", "9".repeat(64));
        before.drive_policies.insert(key.clone(), "review".into());
        let mut after = before.clone();
        after
            .drive_policies
            .insert("slot:F".into(), "backup".into());
        assert_eq!(
            changed_policy(&before, &after, 'G', |_| panic!("仅更改 F，不能访问 G")),
            None
        );
        assert_eq!(changed_policy(&before, &after, 'F', |_| key), None);
        assert_eq!(
            changed_policy(&before, &after, 'F', |_| "slot:F".into()),
            Some((DrivePolicy::Inherit, DrivePolicy::Backup))
        );
    }
}
