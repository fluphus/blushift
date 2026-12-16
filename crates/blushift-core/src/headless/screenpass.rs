//! ScreenPass-style fake-playlist (obfuscation) detection.
//!
//! Some discs expose many near-identical "main feature" playlists; auto-ripping all of them
//! would fill the disk. When at least 20 titles are ≥45 minutes and at least 20 of those are
//! within ±120 s of each other, the daemon skips automatic MKV extraction and asks for an
//! explicit selection.

/// Number of long "main feature" titles required before obfuscation detection runs.
pub const SCREENPASS_MIN_LONG_TITLES: usize = 20;
/// Minimum "main feature" duration (45 minutes).
pub const SCREENPASS_MIN_DURATION_SECONDS: u64 = 45 * 60;
/// Near-identical duration tolerance (±120 s).
pub const SCREENPASS_TOLERANCE_SECONDS: u64 = 120;

/// Detection result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenPassDetection {
    /// Number of near-identical long titles in the cluster.
    pub clustered_titles: usize,
    /// Approximate main-feature duration (observed cluster centre, seconds).
    pub approx_duration_seconds: u64,
    /// Actionable message starting with `[HEADLESS_SCREENPASS_DETECTED]`.
    pub message: String,
}

/// Detect ScreenPass-style obfuscation from title durations (seconds).
///
/// Returns `None` when there are fewer than 20 long titles or no cluster of 20 long titles
/// within the tolerance.
pub fn detect_screenpass(durations_seconds: &[u64]) -> Option<ScreenPassDetection> {
    let mut long: Vec<u64> = durations_seconds
        .iter()
        .copied()
        .filter(|duration| *duration >= SCREENPASS_MIN_DURATION_SECONDS)
        .collect();
    if long.len() < SCREENPASS_MIN_LONG_TITLES {
        return None;
    }
    long.sort_unstable();

    // Search every observed centre with a moving window. Closeness is a reason
    // to ask for a choice, never proof that any individual title is fake.
    let median = long[long.len() / 2];
    let (mut left, mut right) = (0, 0);
    let (mut clustered, mut approx) = (0, median);
    for &center in &long {
        while center - long[left] > SCREENPASS_TOLERANCE_SECONDS {
            left += 1;
        }
        while right < long.len()
            && long[right] <= center.saturating_add(SCREENPASS_TOLERANCE_SECONDS)
        {
            right += 1;
        }
        let count = right - left;
        if count > clustered
            || (count == clustered && center.abs_diff(median) < approx.abs_diff(median))
        {
            clustered = count;
            approx = center;
        }
    }
    if clustered < SCREENPASS_MIN_LONG_TITLES {
        return None;
    }

    let minutes = approx.saturating_add(30) / 60;
    Some(ScreenPassDetection {
        clustered_titles: clustered,
        approx_duration_seconds: approx,
        message: format!(
            "[HEADLESS_SCREENPASS_DETECTED] 疑似假播放列表混淆盘（检测到 {clustered} 条相近时长正片，\
             约 {minutes} 分钟），已跳过以防写爆磁盘，请通过 WebUI 人工选轨"
        ),
    })
}

/// Backwards-compatible alias (the daemon historically called it "obfuscation detection").
pub fn detect_screenpass_obfuscation(durations_seconds: &[u64]) -> Option<ScreenPassDetection> {
    detect_screenpass(durations_seconds)
}

/// Whether the error/message carries the ScreenPass code.
pub fn is_screenpass_message(message: &str) -> bool {
    message.starts_with("[HEADLESS_SCREENPASS_DETECTED]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_near_identical_long_titles_are_detected() {
        let detection = detect_screenpass(&vec![3_000u64; 20]).expect("detection");
        assert_eq!(detection.clustered_titles, 20);
        assert_eq!(detection.approx_duration_seconds, 3_000);
        assert!(detection
            .message
            .starts_with("[HEADLESS_SCREENPASS_DETECTED]"));
        assert!(detection.message.contains("20 条"));
        assert!(is_screenpass_message(&detection.message));
    }

    #[test]
    fn nineteen_titles_do_not_trigger() {
        assert_eq!(detect_screenpass(&vec![3_000u64; 19]), None);
    }

    #[test]
    fn spread_durations_do_not_trigger() {
        let spread: Vec<u64> = (0..25).map(|index| 3_000 + index * 400).collect();
        assert_eq!(detect_screenpass(&spread), None);
    }

    #[test]
    fn short_titles_are_ignored() {
        let short = vec![60u64; 25];
        assert_eq!(detect_screenpass(&short), None);
        let mut mixed = vec![60u64; 25];
        mixed.extend(vec![3_000u64; 20]);
        assert!(detect_screenpass(&mixed).is_some());
    }

    #[test]
    fn a_cluster_inside_a_wider_spread_is_detected() {
        let mut durations = vec![2_000u64; 5];
        durations.extend(vec![3_000u64; 21]);
        durations.extend(vec![5_000u64; 5]);
        let detection = detect_screenpass(&durations).expect("cluster detected");
        assert!(detection.clustered_titles >= 20);
        assert_eq!(detection.approx_duration_seconds, 3_000);
    }

    #[test]
    fn densest_cluster_wins_even_when_the_median_already_passes() {
        let mut durations = vec![3_000; 20];
        durations.extend([5_000; 22]);
        durations.extend([8_000; 30]);
        let detection = detect_screenpass(&durations).unwrap();
        assert_eq!(
            (
                detection.clustered_titles,
                detection.approx_duration_seconds
            ),
            (30, 8_000)
        );
        assert_eq!(
            detect_screenpass(&[u64::MAX; 20]).unwrap().clustered_titles,
            20
        );
    }

    #[test]
    fn tolerance_boundary_is_inclusive() {
        let center = 3_000;
        let mut durations = vec![center; 20];
        durations.push(center + SCREENPASS_TOLERANCE_SECONDS);
        durations.push(center - SCREENPASS_TOLERANCE_SECONDS);
        let detection = detect_screenpass(&durations).expect("boundary");
        assert!(detection.clustered_titles >= 20);
    }
}
