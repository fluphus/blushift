//! Canonical Headless V2 settings: defaults, clamps, webhook validation and legacy migration.
//!
//! V2 fields (camelCase; identical on Windows and Linux):
//! - master switch `enabled`, output root `outputDir`, concurrency `maxConcurrent` (1..=4);
//! - `processExistingOnLaunch` (default false = baseline only);
//! - `videoEnabled` / `allowedDiscKinds` / `mode` / `mkvScope` / `minLengthSeconds`;
//! - `decrypt` (default true): adds `--decrypt` before MakeMKV `backup`;
//! - `ejectOnComplete` / `ejectOnFailure` (replaces the legacy three-state `failureEject`);
//! - `cdEnabled` / `cdAudioMode` / `cdWholeImage` / `cdSplitTracks` / `cdAutoMetadata` /
//!   `cdEjectOnComplete`;
//! - `minFreeSpaceGb` (0 = automatic per disc kind) / `webhookUrl`;
//! - Linux-only optional overrides: `pollIntervalMs`, `cdOffset`, `makemkvPath`,
//!   `cyanripPath`, `flacPath`, `logFile`.
//!
//! Legacy migration:
//! - `autoStartOnInsert` → `videoEnabled`; `autoRipCd` → `cdEnabled`;
//! - `failureEject` (`always` / `never` / `successOnly`) → `ejectOnFailure`;
//! - **`dryRun=true` + `enabled=true` → forced `enabled=false` with a
//!   `[HEADLESS_DRYRUN_REMOVED]` warning**. Dry-run is controlled only by the CLI flag.
//!
//! Fault tolerance: unknown fields are ignored and each bad field falls back individually
//! with a warning; one bad field never discards the whole configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::platform::paths::{is_absolute_for, OsFamily, PlatformPaths};

use super::staging::DiscKind;
pub use super::webhook::validate_webhook_url;
use super::{coded, codes};

/// Default configuration file name under the config directory.
pub const CONFIG_FILE_NAME: &str = "headless.json";
/// Legacy settings file name used by the desktop host.
pub const SETTINGS_FILE_NAME: &str = "headless-settings.json";
/// Environment variable overriding the default configuration path.
pub const CONFIG_ENV_OVERRIDE: &str = "BLUSHIFT_HEADLESS_CONFIG";

pub const DEFAULT_POLL_INTERVAL_MS: u64 = 2_000;
pub const MIN_POLL_INTERVAL_MS: u64 = 250;
pub const MAX_POLL_INTERVAL_MS: u64 = 60_000;
pub const DEFAULT_START_DELAY_SECONDS: u32 = 8;
pub const MAX_START_DELAY_SECONDS: u32 = 600;
pub const DEFAULT_MIN_LENGTH_SECONDS: u32 = 120;
pub const MAX_MIN_LENGTH_SECONDS: u32 = 86_400;
pub const DEFAULT_CACHE_MB: u32 = 128;
pub const MIN_CACHE_MB: u32 = 1;
pub const MAX_CACHE_MB: u32 = 4_096;
pub const DEFAULT_MAX_CONCURRENT: u32 = 1;
pub const MIN_MAX_CONCURRENT: u32 = 1;
pub const MAX_MAX_CONCURRENT: u32 = 4;
pub const MIN_CD_OFFSET: i32 = -2_000;
pub const MAX_CD_OFFSET: i32 = 2_000;
pub const MAX_MIN_FREE_SPACE_GB: u32 = 10_000;
/// Insert debounce: the same fingerprint must be observed this many times before "inserted".
pub const INSERT_STABLE_POLLS: u32 = 2;

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// Video rip mode (`backup` whole-disc / `mkv` per-title).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessMode {
    Backup,
    Mkv,
}

impl HeadlessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Mkv => "mkv",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backup" => Some(Self::Backup),
            "mkv" => Some(Self::Mkv),
            _ => None,
        }
    }
}

/// MKV 抓取范围：全部 / 最长正片 / 按共享选片器推荐。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MkvScope {
    /// 全部标题（受 `minLengthSeconds` 过滤）。
    All,
    /// 仅最长正片标题。
    Main,
    /// 按选片器推荐，存在歧义时等待人工选片。
    Smart,
}

impl MkvScope {
    /// 稳定字符串（设置文件 / IPC DTO 共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Main => "main",
            Self::Smart => "smart",
        }
    }

    /// 解析设置/DTO 字符串（trim + 小写）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "main" => Some(Self::Main),
            "smart" => Some(Self::Smart),
            _ => None,
        }
    }
}

/// Per-drive overrides for the insertion workflow.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DrivePolicy {
    #[default]
    Inherit,
    Observe,
    Backup,
    Smart,
    Review,
}

impl DrivePolicy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inherit" => Some(Self::Inherit),
            "observe" => Some(Self::Observe),
            "backup" => Some(Self::Backup),
            "smart" => Some(Self::Smart),
            "review" => Some(Self::Review),
            _ => None,
        }
    }
}

pub fn valid_drive_policy_key(key: &str) -> bool {
    if let Some(hash) = key.strip_prefix("device:") {
        return hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    let Some(id) = key.strip_prefix("slot:") else {
        return false;
    };
    matches!(id.as_bytes(), [b'A'..=b'Z'])
        || id
            .strip_prefix("sr")
            .is_some_and(|s| s.parse::<u8>().is_ok_and(|i| i < 36 && s == i.to_string()))
}

pub fn normalize_drive_policies(
    policies: &mut BTreeMap<String, String>,
) -> Result<(), &'static str> {
    for (key, value) in policies.iter_mut() {
        if !valid_drive_policy_key(key) {
            return Err(
                "drivePolicies 只接受匿名 device: 键或光驱槽位（slot:A 至 slot:Z、slot:sr0 至 slot:sr35）",
            );
        }
        if DrivePolicy::parse(value).is_none() {
            return Err("drivePolicies 只接受 inherit、observe、backup、smart 或 review");
        }
        *value = value.trim().to_ascii_lowercase();
    }
    policies.retain(|_, value| value != "inherit");
    Ok(())
}

/// CD quality preset (`perfect` multi-pass / `master` single-pass).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdAudioMode {
    Perfect,
    Master,
}

impl CdAudioMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Perfect => "perfect",
            Self::Master => "master",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "perfect" => Some(Self::Perfect),
            "master" => Some(Self::Master),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Perfect => "完美（多遍校验）",
            Self::Master => "母带（单遍读取）",
        }
    }

    /// Derive cyanrip verification parameters:
    /// - `perfect`: `-P 3 -r 20 -Z 3`;
    /// - `master`: `-P 3 -r 10`, **no `-Z`** (single pass for drives that cannot re-read).
    pub fn verify_params(self) -> CdVerifyParams {
        match self {
            Self::Perfect => CdVerifyParams {
                paranoia: 3,
                max_retries: 20,
                repeat_rips: 3,
            },
            Self::Master => CdVerifyParams {
                paranoia: 3,
                max_retries: 10,
                repeat_rips: 0,
            },
        }
    }
}

/// cyanrip verification parameters derived from [`CdAudioMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdVerifyParams {
    /// `-P` paranoia level (0..=3).
    pub paranoia: u8,
    /// `-r` maximum consecutive no-progress verification rounds.
    pub max_retries: u32,
    /// `-Z` whole-track repeated reads; `0` = omit `-Z` (master single pass).
    pub repeat_rips: u8,
}

/// Valid `allowedDiscKinds` token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiscKindToken {
    Dvd,
    Bd,
    Uhd,
}

impl DiscKindToken {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dvd => "dvd",
            Self::Bd => "bd",
            Self::Uhd => "uhd",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dvd" => Some(Self::Dvd),
            "bd" | "bluray" | "blu-ray" => Some(Self::Bd),
            "uhd" => Some(Self::Uhd),
            _ => None,
        }
    }

    /// Whether this token allows a detected disc kind (`uhd` and `bd` both map to Blu-ray
    /// because the optical probe cannot reliably distinguish UHD on Linux).
    pub fn allows(self, kind: DiscKind) -> bool {
        match self {
            Self::Dvd => kind == DiscKind::Dvd,
            Self::Bd => matches!(kind, DiscKind::BluRay),
            Self::Uhd => matches!(kind, DiscKind::BluRay | DiscKind::Uhd),
        }
    }
}

// ---------------------------------------------------------------------------
// Raw settings (deserialization target)
// ---------------------------------------------------------------------------

/// Canonical Headless V2 settings (camelCase; unknown fields ignored, missing fields default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HeadlessSettings {
    /// Master switch; when false the daemon prints a reason and exits 0.
    pub enabled: bool,
    /// Output root (absolute path; empty = unset: real jobs are refused).
    pub output_dir: String,
    /// Maximum concurrent rip/backup drives (default 1, clamped 1..=4).
    pub max_concurrent: u32,
    /// Delay after insertion before starting (default 8, clamped 0..=600).
    pub start_delay_seconds: u32,
    /// Process discs already present at startup (default false = baseline only).
    pub process_existing_on_launch: bool,
    /// Video auto-start switch (default true; `None` = unset for legacy migration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_enabled: Option<bool>,
    /// Legacy name `autoStartOnInsert` (deserialization compatibility only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_start_on_insert: Option<bool>,
    /// Accepted video disc kinds (default `["bd","uhd","dvd"]`).
    pub allowed_disc_kinds: Vec<String>,
    /// `backup` / `mkv` (default `backup`).
    pub mode: String,
    /// Whether MakeMKV backup decrypts (default true; `--decrypt` before the verb).
    pub decrypt: bool,
    /// `mkvScope`: `all` (default) / `main` / `smart`.
    pub mkv_scope: String,
    /// Optional overrides by anonymous device key or operating-system slot.
    pub drive_policies: BTreeMap<String, String>,
    /// Minimum MKV title length in seconds (default 120, clamped 0..=86400).
    pub min_length_seconds: u32,
    /// MakeMKV `--cache` MB (default 128, clamped 1..=4096).
    pub cache_mb: u32,
    /// Eject after success (default true).
    pub eject_on_complete: bool,
    /// Eject after failure/cancel (default false; `None` = unset for migration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eject_on_failure: Option<bool>,
    /// Legacy three-state `failureEject` (deserialization compatibility only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_eject: Option<String>,
    /// Audio CD auto-rip switch (default false; `None` = unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cd_enabled: Option<bool>,
    /// Legacy name `autoRipCd` (deserialization compatibility only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_rip_cd: Option<bool>,
    /// CD quality preset (`perfect` / `master`; default `perfect`).
    pub cd_audio_mode: String,
    /// Emit a whole-image FLAC (default true).
    pub cd_whole_image: bool,
    /// Emit per-track FLAC (default false).
    pub cd_split_tracks: bool,
    /// Query MusicBrainz DiscID before ripping (default true; non-blocking, degrade on error).
    pub cd_auto_metadata: bool,
    /// Eject after a successful CD rip (default true).
    pub cd_eject_on_complete: bool,
    /// Minimum free disk GiB (0 = automatic per disc kind; clamped 0..=10000).
    pub min_free_space_gb: u32,
    /// Optional webhook URL (`http://` / `https://`; empty = disabled).
    pub webhook_url: String,
    /// Removed safety switch (ignored; the CLI `--dry-run` is the only control).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// Poll interval in milliseconds (default 2000, clamped 250..=60000).
    pub poll_interval_ms: u64,
    /// cyanrip `-s` read offset (default 0, clamped -2000..=2000).
    pub cd_offset: i32,
    /// Explicit MakeMKV executable path (empty = auto-discover `makemkvcon`).
    pub makemkv_path: String,
    /// Explicit cyanrip executable path (empty = auto-discover).
    pub cyanrip_path: String,
    /// Explicit flac executable path (empty = auto-discover).
    pub flac_path: String,
    /// Log file path (empty = XDG log directory + `blushift-headless.log`).
    pub log_file: String,
    /// Close the main window to the tray (desktop host preference; default false).
    pub close_to_tray: bool,
    /// Start on login (desktop host preference; default false).
    pub start_on_login: bool,
}

impl Default for HeadlessSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            output_dir: String::new(),
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            start_delay_seconds: DEFAULT_START_DELAY_SECONDS,
            process_existing_on_launch: false,
            video_enabled: None,
            auto_start_on_insert: None,
            allowed_disc_kinds: vec!["bd".to_string(), "uhd".to_string(), "dvd".to_string()],
            mode: HeadlessMode::Backup.as_str().to_string(),
            decrypt: true,
            mkv_scope: MkvScope::All.as_str().to_string(),
            drive_policies: BTreeMap::new(),
            min_length_seconds: DEFAULT_MIN_LENGTH_SECONDS,
            cache_mb: DEFAULT_CACHE_MB,
            eject_on_complete: true,
            eject_on_failure: None,
            failure_eject: None,
            cd_enabled: None,
            auto_rip_cd: None,
            cd_audio_mode: CdAudioMode::Perfect.as_str().to_string(),
            cd_whole_image: true,
            cd_split_tracks: false,
            cd_auto_metadata: true,
            cd_eject_on_complete: true,
            min_free_space_gb: 0,
            webhook_url: String::new(),
            dry_run: None,
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            cd_offset: 0,
            makemkv_path: String::new(),
            cyanrip_path: String::new(),
            flac_path: String::new(),
            log_file: String::new(),
            close_to_tray: false,
            start_on_login: false,
        }
    }
}

impl HeadlessSettings {
    /// Normalize into [`NormalizedSettings`] (per-field fallbacks + clamps + migration).
    pub fn normalize(self) -> NormalizedSettings {
        NormalizedSettings::normalize(self)
    }

    /// Parsed mode (fallback `backup` for un-normalized values).
    pub fn mode(&self) -> HeadlessMode {
        HeadlessMode::parse(&self.mode).unwrap_or(HeadlessMode::Backup)
    }

    /// Parsed MKV scope (fallback `all` for un-normalized values).
    pub fn mkv_scope(&self) -> MkvScope {
        MkvScope::parse(&self.mkv_scope).unwrap_or(MkvScope::All)
    }

    /// Parsed CD quality preset (fallback `perfect` for un-normalized values).
    pub fn cd_audio_mode(&self) -> CdAudioMode {
        CdAudioMode::parse(&self.cd_audio_mode).unwrap_or(CdAudioMode::Perfect)
    }

    /// Output directory when it is an absolute path.
    pub fn output_path(&self) -> Option<PathBuf> {
        let trimmed = self.output_dir.trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        is_absolute_for(OsFamily::current(), &path).then_some(path)
    }

    /// Effective concurrency (clamped to 1..=4).
    pub fn effective_max_concurrent(&self) -> u32 {
        self.max_concurrent
            .clamp(MIN_MAX_CONCURRENT, MAX_MAX_CONCURRENT)
    }

    /// Parse a JSON document (tolerant of unknown fields).
    pub fn from_json(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|error| format!("配置 JSON 解析失败：{error}"))
    }

    /// Serialize to pretty JSON (stable camelCase contract).
    pub fn to_json_pretty(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|error| format!("配置 JSON 序列化失败：{error}"))
    }
}

/// Compatibility alias for the Linux daemon naming.
pub type DaemonConfig = HeadlessSettings;

/// Whether a raw settings document allows a detected video disc kind.
pub fn disc_kind_allowed(settings: &HeadlessSettings, kind: DiscKind) -> bool {
    settings
        .allowed_disc_kinds
        .iter()
        .any(|token| DiscKindToken::parse(token).is_some_and(|parsed| parsed.allows(kind)))
}

/// Normalized settings used by the daemon (raw values are kept for JSON reports).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedSettings {
    pub raw: HeadlessSettings,
    pub enabled: bool,
    pub mode: HeadlessMode,
    pub mkv_scope: MkvScope,
    pub cd_audio_mode: CdAudioMode,
    pub cd_verify: CdVerifyParams,
    pub allowed_disc_kinds: Vec<DiscKindToken>,
    pub video_enabled: bool,
    pub cd_enabled: bool,
    pub output_dir: Option<PathBuf>,
    pub start_delay_ms: u64,
    pub poll_interval_ms: u64,
    pub min_length_seconds: u32,
    pub cache_mb: u32,
    pub max_concurrent: u32,
    pub min_free_space_gb: u32,
    pub cd_offset: i32,
    pub eject_on_failure: bool,
    pub webhook_url: Option<String>,
    /// The only dry-run control: set by the CLI `--dry-run` flag (config cannot enable it).
    pub dry_run: bool,
    pub warnings: Vec<String>,
}

impl NormalizedSettings {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    /// CLI `--dry-run` override (the configuration cannot turn real execution on/off).
    pub fn set_dry_run(&mut self, dry_run: bool) {
        self.dry_run = dry_run;
    }

    pub fn video_enabled(&self) -> bool {
        self.video_enabled
    }

    pub fn cd_enabled(&self) -> bool {
        self.cd_enabled
    }

    pub fn decrypt(&self) -> bool {
        self.raw.decrypt
    }

    pub fn process_existing_on_launch(&self) -> bool {
        self.raw.process_existing_on_launch
    }

    pub fn cd_auto_metadata(&self) -> bool {
        self.raw.cd_auto_metadata
    }

    pub fn eject_on_complete(&self) -> bool {
        self.raw.eject_on_complete
    }

    pub fn eject_on_failure(&self) -> bool {
        self.eject_on_failure
    }

    pub fn cd_eject_on_complete(&self) -> bool {
        self.raw.cd_eject_on_complete
    }

    pub fn webhook_url(&self) -> Option<&str> {
        self.webhook_url.as_deref()
    }

    /// Whether a detected disc kind is allowed by `allowedDiscKinds`.
    pub fn allows_video_kind(&self, kind: DiscKind) -> bool {
        self.allowed_disc_kinds
            .iter()
            .any(|token| token.allows(kind))
    }

    /// Explicit external tool path (trimmed empty = auto-discovery).
    pub fn explicit_tool_path(raw: &str) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }

    /// Normalize (pure function): invalid enums/out-of-range numbers fall back individually
    /// with warnings; never panics.
    pub fn normalize(mut raw: HeadlessSettings) -> Self {
        let mut warnings = Vec::new();

        let mode = match HeadlessMode::parse(&raw.mode) {
            Some(mode) => mode,
            None => {
                warnings.push(coded(
                    codes::HEADLESS_CONFIG_INVALID,
                    format!(
                        "mode=`{}` 非法（只支持 backup|mkv），已回退 backup",
                        raw.mode
                    ),
                ));
                HeadlessMode::Backup
            }
        };

        if let Err(message) = normalize_drive_policies(&mut raw.drive_policies) {
            // Never discard an invalid "observe" rule and start an unattended job.
            raw.drive_policies.clear();
            raw.enabled = false;
            warnings.push(coded(codes::HEADLESS_CONFIG_INVALID, message));
        }
        let mkv_scope = match MkvScope::parse(&raw.mkv_scope) {
            Some(scope) => scope,
            None => {
                warnings.push(coded(
                    codes::HEADLESS_CONFIG_INVALID,
                    format!(
                        "mkvScope=`{}` 非法（只支持 all|main|smart），已回退 all",
                        raw.mkv_scope
                    ),
                ));
                MkvScope::All
            }
        };

        let cd_audio_mode = match CdAudioMode::parse(&raw.cd_audio_mode) {
            Some(mode) => mode,
            None => {
                warnings.push(coded(
                    codes::HEADLESS_CONFIG_INVALID,
                    format!(
                        "cdAudioMode=`{}` 非法（只支持 perfect|master），已回退 perfect",
                        raw.cd_audio_mode
                    ),
                ));
                CdAudioMode::Perfect
            }
        };

        let mut allowed_disc_kinds = Vec::new();
        for token in &raw.allowed_disc_kinds {
            match DiscKindToken::parse(token) {
                Some(parsed) => {
                    if !allowed_disc_kinds.contains(&parsed) {
                        allowed_disc_kinds.push(parsed);
                    }
                }
                None => warnings.push(coded(
                    codes::HEADLESS_CONFIG_INVALID,
                    format!("allowedDiscKinds 含未知令牌 `{token}`（只支持 bd|uhd|dvd），已忽略"),
                )),
            }
        }
        if allowed_disc_kinds.is_empty() {
            warnings.push(coded(
                codes::HEADLESS_CONFIG_INVALID,
                "allowedDiscKinds 为空/全部非法，已回退默认 [bd,uhd,dvd]",
            ));
            allowed_disc_kinds = vec![DiscKindToken::Bd, DiscKindToken::Uhd, DiscKindToken::Dvd];
        }

        let video_enabled = match (raw.video_enabled, raw.auto_start_on_insert) {
            (Some(explicit), _) => explicit,
            (None, Some(legacy)) => {
                warnings.push(coded(
                    codes::HEADLESS_CONFIG_DEPRECATED,
                    "autoStartOnInsert 已迁移为 videoEnabled（请改用 videoEnabled）",
                ));
                legacy
            }
            (None, None) => true,
        };
        let cd_enabled = match (raw.cd_enabled, raw.auto_rip_cd) {
            (Some(explicit), _) => explicit,
            (None, Some(legacy)) => {
                warnings.push(coded(
                    codes::HEADLESS_CONFIG_DEPRECATED,
                    "autoRipCd 已迁移为 cdEnabled（请改用 cdEnabled）",
                ));
                legacy
            }
            (None, None) => false,
        };

        let output_dir = normalize_output_dir(&raw.output_dir, &mut warnings);

        let start_delay_seconds = clamp_u32(
            "startDelaySeconds",
            raw.start_delay_seconds,
            0,
            MAX_START_DELAY_SECONDS,
            &mut warnings,
        );
        let poll_interval_ms = clamp_u64(
            "pollIntervalMs",
            raw.poll_interval_ms,
            MIN_POLL_INTERVAL_MS,
            MAX_POLL_INTERVAL_MS,
            &mut warnings,
        );
        let min_length_seconds = clamp_u32(
            "minLengthSeconds",
            raw.min_length_seconds,
            0,
            MAX_MIN_LENGTH_SECONDS,
            &mut warnings,
        );
        let cache_mb = clamp_u32(
            "cacheMb",
            raw.cache_mb,
            MIN_CACHE_MB,
            MAX_CACHE_MB,
            &mut warnings,
        );
        let max_concurrent = clamp_u32(
            "maxConcurrent",
            raw.max_concurrent,
            MIN_MAX_CONCURRENT,
            MAX_MAX_CONCURRENT,
            &mut warnings,
        );
        let min_free_space_gb = clamp_u32(
            "minFreeSpaceGb",
            raw.min_free_space_gb,
            0,
            MAX_MIN_FREE_SPACE_GB,
            &mut warnings,
        );
        let cd_offset = if raw.cd_offset < MIN_CD_OFFSET || raw.cd_offset > MAX_CD_OFFSET {
            let clamped = raw.cd_offset.clamp(MIN_CD_OFFSET, MAX_CD_OFFSET);
            warnings.push(coded(
                codes::HEADLESS_CONFIG_INVALID,
                format!(
                    "cdOffset={} 超出 -2000..=2000，已钳制为 {clamped}",
                    raw.cd_offset
                ),
            ));
            clamped
        } else {
            raw.cd_offset
        };

        // Legacy three-state failureEject → new boolean ejectOnFailure (explicit wins).
        let eject_on_failure = match (raw.eject_on_failure, raw.failure_eject.as_deref()) {
            (Some(explicit), _) => explicit,
            (None, Some(legacy)) => match legacy.trim().to_ascii_lowercase().as_str() {
                "always" => {
                    warnings.push(coded(
                        codes::HEADLESS_CONFIG_DEPRECATED,
                        "failureEject=always 已迁移为 ejectOnFailure=true（请改用 ejectOnFailure）",
                    ));
                    true
                }
                "never" | "successonly" => {
                    warnings.push(coded(
                        codes::HEADLESS_CONFIG_DEPRECATED,
                        format!(
                            "failureEject={legacy} 已迁移为 ejectOnFailure=false（请改用 ejectOnFailure）"
                        ),
                    ));
                    false
                }
                _ => {
                    warnings.push(coded(
                        codes::HEADLESS_CONFIG_INVALID,
                        format!(
                            "failureEject=`{legacy}` 非法（旧字段只支持 never|always|successOnly），已按 ejectOnFailure=false 处理"
                        ),
                    ));
                    false
                }
            },
            (None, None) => false,
        };

        // `dryRun` removal: a config that asked for dry-run plus enabled is forced off so an
        // unattended daemon cannot unexpectedly rip for real.
        if let Some(legacy) = raw.dry_run {
            if legacy && raw.enabled {
                raw.enabled = false;
                warnings.push(coded(
                    codes::HEADLESS_DRYRUN_REMOVED,
                    "配置项 dryRun=true 已移除：为保证无人值守安全，已强制 enabled=false；\
                     dry-run 只由 CLI `--dry-run` 控制，确需真实执行请移除 dryRun 并显式设置 enabled=true",
                ));
            } else {
                warnings.push(coded(
                    codes::HEADLESS_DRYRUN_REMOVED,
                    format!(
                        "配置项 dryRun={legacy} 已移除并被忽略：dry-run 只由 CLI `--dry-run` 控制"
                    ),
                ));
            }
        }

        let webhook_url = match validate_webhook_url(&raw.webhook_url) {
            Ok(url) => url,
            Err(message) => {
                warnings.push(coded(codes::HEADLESS_CONFIG_INVALID, message));
                None
            }
        };

        let cd_verify = cd_audio_mode.verify_params();

        Self {
            enabled: raw.enabled,
            raw,
            mode,
            mkv_scope,
            cd_audio_mode,
            cd_verify,
            allowed_disc_kinds,
            video_enabled,
            cd_enabled,
            output_dir,
            start_delay_ms: u64::from(start_delay_seconds) * 1_000,
            poll_interval_ms,
            min_length_seconds,
            cache_mb,
            max_concurrent,
            min_free_space_gb,
            cd_offset,
            eject_on_failure,
            webhook_url,
            dry_run: false,
            warnings,
        }
    }
}

/// Compatibility alias for the Linux daemon naming.
pub type NormalizedConfig = NormalizedSettings;

fn normalize_output_dir(raw: &str, warnings: &mut Vec<String>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if !is_absolute_for(OsFamily::current(), &path) {
        warnings.push(coded(
            codes::HEADLESS_CONFIG_INVALID,
            format!("outputDir=`{trimmed}` 不是绝对路径，已忽略（真实模式会拒绝任务）"),
        ));
        return None;
    }
    Some(path)
}

fn clamp_u32(field: &str, value: u32, min: u32, max: u32, warnings: &mut Vec<String>) -> u32 {
    if value < min || value > max {
        let clamped = value.clamp(min, max);
        warnings.push(coded(
            codes::HEADLESS_CONFIG_INVALID,
            format!("{field}={value} 超出 {min}..={max}，已钳制为 {clamped}"),
        ));
        clamped
    } else {
        value
    }
}

fn clamp_u64(field: &str, value: u64, min: u64, max: u64, warnings: &mut Vec<String>) -> u64 {
    if value < min || value > max {
        let clamped = value.clamp(min, max);
        warnings.push(coded(
            codes::HEADLESS_CONFIG_INVALID,
            format!("{field}={value} 超出 {min}..={max}，已钳制为 {clamped}"),
        ));
        clamped
    } else {
        value
    }
}

// ---------------------------------------------------------------------------
// Loading / saving
// ---------------------------------------------------------------------------

/// Configuration source (diagnostics / JSON reports).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// No configuration file: all defaults (`enabled=false`).
    Defaults,
    /// Default XDG path.
    DefaultFile(PathBuf),
    /// `BLUSHIFT_HEADLESS_CONFIG` path.
    EnvFile(PathBuf),
    /// Explicit `--config` path.
    ExplicitFile(PathBuf),
}

impl ConfigSource {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Defaults => "defaults",
            Self::DefaultFile(_) => "default_file",
            Self::EnvFile(_) => "env_file",
            Self::ExplicitFile(_) => "explicit_file",
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Defaults => None,
            Self::DefaultFile(path) | Self::EnvFile(path) | Self::ExplicitFile(path) => Some(path),
        }
    }
}

/// Configuration load failure (only possible for **explicit** paths).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadError {
    Io { path: PathBuf, message: String },
    Parse { path: PathBuf, message: String },
}

impl ConfigLoadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => codes::HEADLESS_CONFIG_IO,
            Self::Parse { .. } => codes::HEADLESS_CONFIG_PARSE,
        }
    }
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(formatter, "读取配置失败：{}：{message}", path.display())
            }
            Self::Parse { path, message } => write!(
                formatter,
                "解析配置失败（必须是 JSON 对象）：{}：{message}",
                path.display()
            ),
        }
    }
}

/// Loaded configuration (raw + normalized + source).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSettings {
    pub raw: HeadlessSettings,
    pub normalized: NormalizedSettings,
    pub source: ConfigSource,
}

impl LoadedSettings {
    /// Get the effective configuration (normalized).
    pub fn normalized(&self) -> &NormalizedSettings {
        &self.normalized
    }
}

/// Default configuration path for a config directory.
pub fn default_config_path(config_dir: Option<&Path>) -> Option<PathBuf> {
    config_dir.map(|dir| dir.join(CONFIG_FILE_NAME))
}

/// Load settings from an explicit path, the env override, or the default config path.
///
/// Explicit paths fail loudly (missing/invalid file); default paths fall back to defaults with
/// a warning so an unattended daemon never crashes on a broken config.
pub fn load_settings(
    paths: &PlatformPaths,
    explicit: Option<&Path>,
) -> Result<LoadedSettings, ConfigLoadError> {
    let env_path = std::env::var_os(CONFIG_ENV_OVERRIDE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let default_path = default_config_path(paths.config_dir.as_deref());
    let (source, path) = if let Some(path) = explicit {
        (
            ConfigSource::ExplicitFile(path.to_path_buf()),
            Some(path.to_path_buf()),
        )
    } else if let Some(path) = env_path {
        (ConfigSource::EnvFile(path.clone()), Some(path))
    } else if let Some(path) = default_path {
        (ConfigSource::DefaultFile(path.clone()), Some(path))
    } else {
        (ConfigSource::Defaults, None)
    };

    let explicit_source = matches!(source, ConfigSource::ExplicitFile(_));
    let Some(path) = path else {
        return Ok(LoadedSettings {
            raw: HeadlessSettings::default(),
            normalized: HeadlessSettings::default().normalize(),
            source,
        });
    };

    match std::fs::read_to_string(&path) {
        Ok(text) => match HeadlessSettings::from_json(&text) {
            Ok(raw) => Ok(LoadedSettings {
                normalized: raw.clone().normalize(),
                raw,
                source,
            }),
            Err(message) => {
                if explicit_source {
                    Err(ConfigLoadError::Parse { path, message })
                } else {
                    let mut normalized = HeadlessSettings::default().normalize();
                    normalized.warnings.push(coded(
                        codes::HEADLESS_CONFIG_PARSE,
                        format!("{}：{message}；已回退默认配置", path.display()),
                    ));
                    Ok(LoadedSettings {
                        raw: HeadlessSettings::default(),
                        normalized,
                        source: ConfigSource::Defaults,
                    })
                }
            }
        },
        Err(error) => {
            if explicit_source {
                Err(ConfigLoadError::Io {
                    path,
                    message: error.to_string(),
                })
            } else if error.kind() == std::io::ErrorKind::NotFound {
                Ok(LoadedSettings {
                    raw: HeadlessSettings::default(),
                    normalized: HeadlessSettings::default().normalize(),
                    source: ConfigSource::Defaults,
                })
            } else {
                let mut normalized = HeadlessSettings::default().normalize();
                normalized.warnings.push(coded(
                    codes::HEADLESS_CONFIG_IO,
                    format!("{}：{error}；已回退默认配置", path.display()),
                ));
                Ok(LoadedSettings {
                    raw: HeadlessSettings::default(),
                    normalized,
                    source: ConfigSource::Defaults,
                })
            }
        }
    }
}

/// Persist settings (atomic: temp file + rename). Creates the parent directory.
pub fn save_settings(path: &Path, settings: &HeadlessSettings) -> Result<(), String> {
    let json = settings.to_json_pretty()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            coded(
                codes::HEADLESS_CONFIG_IO,
                format!("创建配置目录失败（{}）：{error}", parent.display()),
            )
        })?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, json.as_bytes()).map_err(|error| {
        coded(
            codes::HEADLESS_CONFIG_IO,
            format!("写入临时配置失败（{}）：{error}", temp.display()),
        )
    })?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        coded(
            codes::HEADLESS_CONFIG_IO,
            format!("替换配置文件失败（{}）：{error}", path.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::paths::{EnvMap, PlatformPaths};
    use crate::platform::test_support::temp_root;

    fn warnings_text(settings: &NormalizedSettings) -> String {
        settings.warnings.join("\n")
    }

    #[test]
    fn smart_scope_and_device_policies_survive_config_validation() {
        let mut settings = HeadlessSettings {
            enabled: true,
            mkv_scope: " Smart ".into(),
            drive_policies: BTreeMap::from([
                ("slot:sr2".into(), " Review ".into()),
                ("slot:F".into(), "inherit".into()),
            ]),
            ..Default::default()
        };
        let normalized = settings.clone().normalize();
        assert_eq!(normalized.mkv_scope, MkvScope::Smart);
        assert_eq!(normalized.raw.drive_policies.len(), 1);
        assert_eq!(normalized.raw.drive_policies["slot:sr2"], "review");
        settings
            .drive_policies
            .insert("slot:sr36".into(), "observe".into());
        assert!(!settings.normalize().enabled);
    }

    #[test]
    fn defaults_are_conservative() {
        let defaults = HeadlessSettings::default();
        assert!(!defaults.enabled);
        assert!(defaults.output_dir.is_empty());
        assert_eq!(defaults.max_concurrent, 1);
        assert_eq!(defaults.start_delay_seconds, 8);
        assert!(!defaults.process_existing_on_launch);
        assert_eq!(defaults.mode, "backup");
        assert_eq!(defaults.mkv_scope, "all");
        assert_eq!(defaults.min_length_seconds, 120);
        assert_eq!(defaults.cache_mb, 128);
        assert!(defaults.decrypt);
        assert!(defaults.eject_on_complete);
        assert_eq!(defaults.cd_audio_mode, "perfect");
        assert!(defaults.cd_whole_image);
        assert!(!defaults.cd_split_tracks);
        assert!(defaults.cd_auto_metadata);
        assert_eq!(defaults.poll_interval_ms, 2_000);
        assert_eq!(defaults.cd_offset, 0);

        let normalized = defaults.normalize();
        assert!(!normalized.enabled());
        assert!(normalized.video_enabled());
        assert!(!normalized.cd_enabled());
        assert_eq!(normalized.allowed_disc_kinds.len(), 3);
        assert!(normalized.warnings.is_empty());
        assert_eq!(normalized.start_delay_ms, 8_000);
        assert_eq!(normalized.raw.max_concurrent, 1);
    }

    #[test]
    fn clamps_out_of_range_values_with_warnings() {
        let raw = HeadlessSettings {
            max_concurrent: 99,
            start_delay_seconds: 99_999,
            poll_interval_ms: 1,
            min_length_seconds: u32::MAX,
            cache_mb: 0,
            min_free_space_gb: 99_999,
            cd_offset: 9_999,
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert_eq!(normalized.max_concurrent, MAX_MAX_CONCURRENT);
        assert_eq!(
            normalized.start_delay_ms,
            u64::from(MAX_START_DELAY_SECONDS) * 1_000
        );
        assert_eq!(normalized.poll_interval_ms, MIN_POLL_INTERVAL_MS);
        assert_eq!(normalized.min_length_seconds, MAX_MIN_LENGTH_SECONDS);
        assert_eq!(normalized.cache_mb, MIN_CACHE_MB);
        assert_eq!(normalized.min_free_space_gb, MAX_MIN_FREE_SPACE_GB);
        assert_eq!(normalized.cd_offset, MAX_CD_OFFSET);
        let text = warnings_text(&normalized);
        assert!(text.contains("maxConcurrent=99"));
        assert!(text.contains("cdOffset=9999"));
    }

    #[test]
    fn invalid_enums_and_disc_kinds_fall_back_without_losing_other_fields() {
        let raw = HeadlessSettings {
            mode: "weird".to_string(),
            mkv_scope: "sometimes".to_string(),
            cd_audio_mode: "loud".to_string(),
            allowed_disc_kinds: vec!["laser".to_string(), "bd".to_string()],
            output_dir: "/tmp/out".to_string(),
            ..HeadlessSettings::default()
        };
        // Use a platform-valid absolute directory to check that the rest survives.
        let normalized = raw.normalize();
        assert_eq!(normalized.mode, HeadlessMode::Backup);
        assert_eq!(normalized.mkv_scope, MkvScope::All);
        assert_eq!(normalized.cd_audio_mode, CdAudioMode::Perfect);
        assert_eq!(normalized.allowed_disc_kinds, vec![DiscKindToken::Bd]);
        assert!(warnings_text(&normalized).contains("mode=`weird`"));
        assert!(warnings_text(&normalized).contains("allowedDiscKinds 含未知令牌"));
    }

    #[test]
    fn empty_disc_kinds_fall_back_to_defaults() {
        let raw = HeadlessSettings {
            allowed_disc_kinds: vec!["nope".to_string()],
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert_eq!(
            normalized.allowed_disc_kinds,
            vec![DiscKindToken::Bd, DiscKindToken::Uhd, DiscKindToken::Dvd]
        );
        assert!(warnings_text(&normalized).contains("已回退默认"));
    }

    #[test]
    fn legacy_video_and_cd_switches_migrate() {
        let raw = HeadlessSettings {
            auto_start_on_insert: Some(false),
            auto_rip_cd: Some(true),
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert!(!normalized.video_enabled());
        assert!(normalized.cd_enabled());
        let text = warnings_text(&normalized);
        assert!(text.contains("autoStartOnInsert"));
        assert!(text.contains("autoRipCd"));

        let explicit = HeadlessSettings {
            auto_start_on_insert: Some(false),
            video_enabled: Some(true),
            ..HeadlessSettings::default()
        };
        assert!(explicit.normalize().video_enabled());
    }

    #[test]
    fn legacy_failure_eject_migrates() {
        let always = HeadlessSettings {
            failure_eject: Some("always".to_string()),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert!(always.eject_on_failure());
        assert!(warnings_text(&always).contains("failureEject=always"));

        let never = HeadlessSettings {
            failure_eject: Some("never".to_string()),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert!(!never.eject_on_failure());

        let success_only = HeadlessSettings {
            failure_eject: Some("successOnly".to_string()),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert!(!success_only.eject_on_failure());

        let explicit = HeadlessSettings {
            failure_eject: Some("always".to_string()),
            eject_on_failure: Some(false),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert!(!explicit.eject_on_failure());
    }

    #[test]
    fn dry_run_with_enabled_is_forced_off_with_removal_warning() {
        let raw = HeadlessSettings {
            enabled: true,
            dry_run: Some(true),
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert!(
            !normalized.enabled(),
            "dryRun=true must force enabled=false"
        );
        assert!(normalized.warnings.iter().any(|warning| {
            warning.starts_with("[HEADLESS_DRYRUN_REMOVED]") && warning.contains("enabled=false")
        }));
        assert!(!normalized.dry_run(), "config can never enable dry-run");
        assert!(
            normalized.raw.dry_run == Some(true),
            "raw keeps the legacy value"
        );

        let disabled = HeadlessSettings {
            enabled: false,
            dry_run: Some(true),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert!(!disabled.enabled());
        assert!(warnings_text(&disabled).contains("[HEADLESS_DRYRUN_REMOVED]"));
    }

    #[test]
    fn webhook_validation_is_reported_as_config_warning() {
        let raw = HeadlessSettings {
            webhook_url: "ftp://example.test/hook".to_string(),
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert!(normalized.webhook_url().is_none());
        assert!(warnings_text(&normalized).contains("webhookUrl"));

        let valid = HeadlessSettings {
            webhook_url: " https://example.test/hook ".to_string(),
            ..HeadlessSettings::default()
        }
        .normalize();
        assert_eq!(valid.webhook_url(), Some("https://example.test/hook"));
    }

    #[test]
    fn relative_output_dir_is_ignored_with_warning() {
        let raw = HeadlessSettings {
            output_dir: "relative/output".to_string(),
            ..HeadlessSettings::default()
        };
        let normalized = raw.normalize();
        assert!(normalized.output_dir.is_none());
        assert!(warnings_text(&normalized).contains("不是绝对路径"));
    }

    #[test]
    fn audio_presets_match_cyanrip_expectations() {
        assert_eq!(
            CdAudioMode::Perfect.verify_params(),
            CdVerifyParams {
                paranoia: 3,
                max_retries: 20,
                repeat_rips: 3
            }
        );
        assert_eq!(
            CdAudioMode::Master.verify_params(),
            CdVerifyParams {
                paranoia: 3,
                max_retries: 10,
                repeat_rips: 0
            }
        );
        assert!(!CdAudioMode::Master.label_zh().is_empty());
    }

    #[test]
    fn disc_kind_tokens_allow_expected_kinds() {
        assert!(DiscKindToken::Dvd.allows(DiscKind::Dvd));
        assert!(!DiscKindToken::Dvd.allows(DiscKind::BluRay));
        assert!(DiscKindToken::Bd.allows(DiscKind::BluRay));
        assert!(DiscKindToken::Uhd.allows(DiscKind::BluRay));
        assert!(DiscKindToken::Uhd.allows(DiscKind::Uhd));
        assert!(!DiscKindToken::Bd.allows(DiscKind::Cd));

        let settings = HeadlessSettings {
            allowed_disc_kinds: vec!["bd".to_string()],
            ..HeadlessSettings::default()
        };
        assert!(disc_kind_allowed(&settings, DiscKind::BluRay));
        assert!(!disc_kind_allowed(&settings, DiscKind::Dvd));
        assert_eq!(DaemonConfig::default(), HeadlessSettings::default());
        assert_eq!(settings.mode(), HeadlessMode::Backup);
        assert_eq!(settings.mkv_scope(), MkvScope::All);
        assert_eq!(settings.cd_audio_mode(), CdAudioMode::Perfect);
        assert_eq!(settings.effective_max_concurrent(), 1);
    }

    #[test]
    fn json_round_trip_is_camel_case_and_ignores_unknown_fields() {
        let raw = HeadlessSettings {
            enabled: true,
            output_dir: "/media/library".to_string(),
            mode: "mkv".to_string(),
            dry_run: Some(false),
            ..HeadlessSettings::default()
        };
        let json = raw.to_json_pretty().expect("serialize");
        assert!(json.contains("\"outputDir\""));
        assert!(json.contains("\"processExistingOnLaunch\""));
        assert!(json.contains("\"dryRun\""));
        let parsed = HeadlessSettings::from_json(&json).expect("deserialize");
        assert_eq!(parsed, raw);

        let with_unknown = format!("{json}\n// no comments in JSON; unknown field below");
        let _ = with_unknown;
        let extra = r#"{"enabled": true, "outputDir": "/x", "futureField": 42}"#;
        let parsed = HeadlessSettings::from_json(extra).expect("unknown fields ignored");
        assert!(parsed.enabled);
        assert_eq!(parsed.output_dir, "/x");
    }

    #[test]
    fn load_settings_defaults_when_no_file() {
        let env = EnvMap::from_pairs([("HOME", "/home/alice")]);
        let paths = PlatformPaths::resolve(OsFamily::Linux, &env, Path::new("/opt/blushift"));
        let loaded = load_settings(&paths, None).expect("defaults");
        assert_eq!(loaded.source, ConfigSource::Defaults);
        assert!(!loaded.normalized().enabled());
        assert_eq!(loaded.source.id(), "defaults");
    }

    #[test]
    fn load_settings_explicit_file_and_errors() {
        let root = temp_root("headless-config");
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join("headless.json");
        std::fs::write(
            &path,
            r#"{"enabled": true, "outputDir": "/media/out", "mode": "mkv"}"#,
        )
        .expect("write");
        let env = EnvMap::from_pairs([("HOME", "/home/alice")]);
        let paths = PlatformPaths::resolve(OsFamily::Linux, &env, Path::new("/opt/blushift"));
        let loaded = load_settings(&paths, Some(&path)).expect("explicit");
        assert_eq!(loaded.source, ConfigSource::ExplicitFile(path.clone()));
        assert!(loaded.normalized().enabled());
        assert_eq!(loaded.normalized().mode, HeadlessMode::Mkv);

        let missing = root.join("missing.json");
        let error = load_settings(&paths, Some(&missing)).unwrap_err();
        assert_eq!(error.code(), "HEADLESS_CONFIG_IO");

        std::fs::write(&path, "{not json").expect("bad");
        let error = load_settings(&paths, Some(&path)).unwrap_err();
        assert_eq!(error.code(), "HEADLESS_CONFIG_PARSE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_settings_round_trips_atomically() {
        let root = temp_root("headless-save");
        let path = root.join("nested").join("headless.json");
        let settings = HeadlessSettings {
            enabled: true,
            output_dir: "/media/out".to_string(),
            ..HeadlessSettings::default()
        };
        save_settings(&path, &settings).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        let parsed = HeadlessSettings::from_json(&text).expect("parse");
        assert_eq!(parsed, settings);
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_tool_path_trims_empty() {
        assert_eq!(NormalizedSettings::explicit_tool_path("  "), None);
        assert_eq!(
            NormalizedSettings::explicit_tool_path(" /opt/makemkvcon "),
            Some(PathBuf::from("/opt/makemkvcon"))
        );
    }
}
