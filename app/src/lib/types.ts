/**
 * 前端 IPC 契约类型。
 *
 * 命令分组和调用范例见 `docs/COMMAND-CONTRACT.md`。后端 DTO 使用 serde
 * `camelCase`；命令参数对象键名同样为 Rust 参数的 camelCase（Tauri 2 默认）。
 * 后端字段/事件 payload 变更时必须同步更新契约文档与本文件。
 */

/* ─── 基础 / 应用信息 ─────────────────────────────────────────────────── */

export interface AppInfo {
  name: string;
  version: string;
  platform: string;
}

/* ─── 主机能力注册表（host_capabilities）───────────────────────────────── */

/** 一条命令的可用性（`blushift_core::capability::CommandAvailabilityDto`）。 */
export interface CommandAvailabilityDto {
  /** 能力 id（与命令名一致）。 */
  id: string;
  group: string;
  available: boolean;
  mutating: boolean;
  confirmRequired: boolean;
  /** 不可用原因（中文；可用时为 null）。 */
  unavailableReason: string | null;
}

/** 主机特性开关（按 `host` 计算；WebUI 为 false 的项是桌面专属能力）。 */
export interface HostFeatureFlagsDto {
  playback: boolean;
  titleThumbnails: boolean;
  menuCapture: boolean;
  driveControl: boolean;
  depsInstall: boolean;
  nativeDialog: boolean;
  externalMediaHandoff: boolean;
  chapterTools: boolean;
  mkvSplit: boolean;
  /** 宿主的拆分能力，与本机是否已安装辅助工具无关。旧宿主可省略。 */
  mkvSplitFlac?: boolean;
  mkvSplitSubtitles?: boolean;
  mkvSplitTrueHdPreroll?: boolean;
  metadataScrape: boolean;
}

/**
 * `host_capabilities` 返回（`HostCapabilitiesDto` flatten + `smbBaseUrl`）。
 *
 * WebUI 的 `/api/v1/ipc` 与本机 Tauri 返回同一形状；`host` 用于区分运行环境。
 */
export interface HostCapabilitiesDto {
  host: "desktop_gui" | "webui" | "cli" | "headless_daemon";
  commands: Record<string, CommandAvailabilityDto>;
  features: HostFeatureFlagsDto;
  /** 外部播放器交接 SMB 根地址（空 = 未配置）。 */
  smbBaseUrl: string;
}

/* ─── 外部播放器交接（webui_media_handoff）─────────────────────────────── */

/** 同目录字幕（外部播放器可直接打开的 HTTP Range 流）。 */
export interface MediaSubtitleDto {
  fileName: string;
  /** SMB 路径（未配置 `smbBaseUrl` 时为 null）。 */
  smbPath: string | null;
  streamUrl: string;
}

/** `webui_media_handoff` 返回：票据 + 无损 HTTP Range 流 + `.m3u`。 */
export interface MediaHandoffDto {
  /** 128 位随机票据（32 位小写十六进制；15 分钟有效，单文件绑定）。 */
  ticket: string;
  fileName: string;
  smbPath: string | null;
  streamUrl: string;
  playlistUrl: string;
  isAudio: boolean;
  subtitles: MediaSubtitleDto[];
}

/* ─── 依赖探测（probe_environment）────────────────────────────────────── */

export type ProbeState = "ok" | "missing" | "outdated" | "warn";

export interface ProbeResult {
  /** 稳定组件 id：mpv / mpv_libbluray_j2se / jre8 / makemkv / makemkv_blues_jar /
   *  libmmbd / libredrive_sdf / keydb / webview2 */
  id: string;
  state: ProbeState;
  /** 规范化版本；探测不到/无版本概念为 null。 */
  version: string | null;
  /** 中文诊断详情。 */
  detail: string;
  /** 关联路径（exe/dir/jar/dll）；无则 null。 */
  path: string | null;
}

/* ─── 依赖安装向导（deps_status / deps_install / deps_deploy_libmmbd）──── */

/** manifest 安装状态机（与后端 `ComponentState` 的 serde 小写值一致）。 */
export type ComponentInstallState = "missing" | "downloading" | "verifying" | "installed" | "failed";

/**
 * 组件安装来源（R48）。
 * - `installer`：安装器写入 manifest 的用户态安装；
 * - `bundled`：随离线安装包提供的便携依赖（`<exe>\data\deps`，不写 manifest）；
 * - `none`：未安装。
 */
export type DepsComponentSource = "installer" | "bundled" | "none";

/** 组件获取方式（后端 `Acquisition::as_str()` 稳定值）。 */
export type DepsAcquisition =
  | "online-archive"
  | "from-archive"
  | "copy-from-user"
  | "remote-data"
  | "download"
  | "pending";

/** 一个可安装/可部署组件的状态（`deps_status` 数组项）。 */
export interface DepsComponentDto {
  id: string;
  /** 中文显示名。 */
  label: string;
  /** 固定版本（无版本概念为 null）。 */
  version: string | null;
  state: ComponentInstallState;
  /**
   * 安装来源：安装器 manifest / 随离线包便携 / 未安装。
   *
   * R48 起便携依赖也报 `state: "installed"`（`source: "bundled"`），卡片应显示
   * 「已安装（离线包）」与便携路径，且不再显示「安装」按钮。
   */
  source: DepsComponentSource;
  /** 已安装版本（manifest 记录；`bundled` 来源时为便携依赖目录名；未安装为 null）。 */
  installedVersion: string | null;
  /** 已存在的安装目录（绝对路径）；目录不存在为 null。 */
  installedPath: string | null;
  /** 相对 deps 根的目标目录（正斜杠）。 */
  target: string;
  acquisition: DepsAcquisition;
  /** 能否走「安装/修复」通用流程（在线 zip 且带完整校验信息）。 */
  installable: boolean;
  /** 能否「部署」（当前仅 LibMMBD：从 MakeMKV 目录复制）。 */
  deployable: boolean;
  /** 固定资产期望字节数；未知为 null。 */
  sizeBytes: number | null;
  /** 固定资产期望 SHA256；未知为 null。 */
  sha256: string | null;
  license: string;
  /** 中文许可/分发边界说明。 */
  note: string;
  /** 进度百分比 0..100；未知为 null。 */
  progress: number | null;
  /** 最近一次失败原因（中文）。 */
  error: string | null;
  /** 清单中间态但当前无安装任务 = 上次安装被中断。 */
  interrupted: boolean;
  installedAt: string | null;
  updatedAt: string | null;
  /** 已安装时必需文件是否齐全；未安装为 null（false = 建议「修复」）。 */
  healthy: boolean | null;
  /**
   * R67：字节是否通过固定 SHA256 校验。`false` = 用户受控覆盖的本地文件（**未校验**，
   * 卡片须常驻黄色徽标）；`null` = 未安装/不适用。
   */
  verified: boolean | null;
  /**
   * R67：可信模式。
   * - `pinned`：与 `deps-lock.json` 固定的 (version, size, SHA256) 一致；
   * - `user-override`：用户显式信任本地文件（未校验）；
   * - `bundled`：随离线包提供的便携依赖；
   * - `external-unpinned`：外部不可哈希组件（LibMMBD 跟随 MakeMKV）；
   * - `remote-data`：远程社区数据（KEYDB）。
   */
  trustMode: DepsTrustMode | null;
  /** R67：实际命中的下载地址（多源 fallback 后成功那个；离线导入/未安装为 null）。 */
  downloadUrl: string | null;
  /** R67：最近一次失败的结构化类型（`errorKind`）；成功/未失败为 null。 */
  errorKind: DepsErrorKind | null;
  /** R67：组件的「对应源码」入口（GPL 合规展示；空数组 = 不适用）。 */
  sourceUrls: string[];
  /** R68：当前安装频道（`stable` 默认 / `latest` 实验频道；旧清单为 `stable`）。 */
  channel: DepsUpdateChannel;
  /** R68：是否为 latest 实验频道安装——卡片须常驻黄色「实验」徽标。 */
  experimental: boolean;
  /** R68：实验安装前保留的上一版本（回滚目标版本；非实验安装为 null）。 */
  previousVersion: string | null;
  /** R68：是否可「回滚到 stable」（实验安装 + 上一版本目录完好）。 */
  rollbackAvailable: boolean;
}

/** R68：更新频道（`stable` 默认 / `latest` 实验频道；后端 `InstallChannel` 小写值）。 */
export type DepsUpdateChannel = "stable" | "latest";

/**
 * R68：最新版本 digest 来源。
 * - `github-asset-digest`：GitHub release asset `digest`（`sha256:<hex>`）；
 * - `sha256-asset`：同 release 的 `.sha256` 资产文件；
 * - `adoptium-checksum`：Adoptium API `binary.package.checksum`；
 * - `none`：上游未提供（Xiph 目录）→ latest 安装必须由用户显式确认实际 SHA256。
 */
export type DepsUpdateDigestSource =
  | "github-asset-digest"
  | "sha256-asset"
  | "adoptium-checksum"
  | "none";

/** R68：`deps_check_updates` 的单个组件结果。 */
export interface DepsUpdateItem {
  componentId: string;
  displayName: string;
  /** 固定清单当前版本（deps-lock.json）。 */
  currentVersion: string | null;
  /** 上游最新版本（检查失败为 null）。 */
  latestVersion: string | null;
  latestUrl: string | null;
  /** 官方 digest（小写 64 位 hex；上游未提供为 null）。 */
  latestDigest: string | null;
  digestSource: DepsUpdateDigestSource;
  assetName: string | null;
  assetSize: number | null;
  /** 版本来源（`github:mpv-player/mpv` / `adoptium:api/v3/assets/latest/8` / `xiph:flac-releases`）。 */
  source: string;
  /** 是否支持 latest 实验频道（当前 4 个可更新组件均为 true）。 */
  channelEligible: boolean;
  /** 是否有比固定版本更新的版本。 */
  updateAvailable: boolean;
  /** 中文兼容性提示。 */
  notes: string;
  /** 本组件检查失败的结构化原因（成功为 null）。 */
  error: DepsUpdatesError | null;
}

/**
 * R68：更新检查结构化错误类型。
 * - `network_transient` / `rate_limited` / `link_unavailable` / `html_or_invalid_format` /
 *   `parse_failed`：上游访问/解析失败；
 * - `cache_stale`：全部上游失败但展示了上次成功缓存；
 * - `settings_corrupt`：频道设置损坏已回退 stable。
 */
export type DepsUpdateErrorKind =
  | "network_transient"
  | "rate_limited"
  | "link_unavailable"
  | "html_or_invalid_format"
  | "parse_failed"
  | "cache_stale"
  | "settings_corrupt";

/** R68：更新检查结构化错误（不 reject；依赖页展示可复制诊断条）。 */
export interface DepsUpdatesError {
  kind: DepsUpdateErrorKind | string;
  message: string;
  retryable: boolean;
}

/** R68：`deps_check_updates` 返回（只读检查、不安装；离线/限流不阻塞依赖页）。 */
export interface DepsUpdatesDto {
  /** 检查时间（UTC ISO-8601；来自缓存时为缓存时间）。 */
  checkedAt: string;
  /** 结果是否来自 24h 磁盘缓存。 */
  fromCache: boolean;
  channel: DepsUpdateChannel;
  /** 固定顺序：mpv / jre8 / cyanrip / flac。 */
  items: DepsUpdateItem[];
  error: DepsUpdatesError | null;
  notes: string[];
}

/** R68：冒烟检查严重级别。 */
export type DepsSmokeSeverity = "hard" | "warn";

/** R68：单项兼容性冒烟结果。 */
export interface DepsSmokeCheck {
  /** `required-files` / `pe-x64` / `version-command` / `jar-version-match` / `libflac-dll` / `pe-x64-extras`。 */
  id: string;
  title: string;
  severity: DepsSmokeSeverity;
  ok: boolean;
  detail: string;
}

/** R68：兼容性冒烟报告（latest 安装前执行；硬性失败不会启用新版本）。 */
export interface DepsSmokeReport {
  checks: DepsSmokeCheck[];
  warnings: string[];
  hardFailures: string[];
}

/** R68：`deps_install_latest` 返回（`needsConfirmation` 时先展示实际 SHA256 再确认）。 */
export interface DepsLatestInstallResultDto {
  status: "installed" | "needsConfirmation";
  componentId: string;
  /** 上游最新版本。 */
  version: string;
  /** 固定清单当前版本（对照）。 */
  currentVersion: string | null;
  installedPath: string | null;
  targetRelative: string | null;
  bytes: number | null;
  sha256: string | null;
  verified: boolean | null;
  trustMode: DepsTrustMode;
  channel: DepsUpdateChannel;
  /** 回滚目标版本（安装前 stable 版本；首次安装为 null）。 */
  previousVersion: string | null;
  /** 待确认时的实际下载哈希（必须完整展示）。 */
  actualSha256: string | null;
  usedUrl: string | null;
  assetName: string | null;
  smoke: DepsSmokeReport | null;
  message: string;
}

/** R68：`deps_set_update_channel` 返回。 */
export interface DepsUpdateChannelDto {
  channel: DepsUpdateChannel;
  experimental: boolean;
  message: string;
}

/** R68：`deps_rollback` 返回（回滚到 stable）。 */
export interface DepsRollbackResultDto {
  componentId: string;
  version: string | null;
  installedPath: string;
  targetRelative: string;
  removedVersion: string | null;
  message: string;
}

/** R67：可信模式稳定值（`deps::manifest::TrustMode::as_str`）。 */
export type DepsTrustMode =
  | "pinned"
  | "user-override"
  | "bundled"
  | "external-unpinned"
  | "remote-data"
  | "experimental";

/**
 * R67：失败结构化类型（`deps::downloader::DownloadError::error_kind`）。
 *
 * 依赖页按该类型展示诊断卡片（重试/检查网络/检查新版/更换本地文件），
 * 而不是让用户从中文错误里猜。
 */
export type DepsErrorKind =
  | "network_transient"
  | "link_unavailable"
  | "html_or_invalid_format"
  | "checksum_mismatch"
  | "archive_unsafe"
  | "missing_required_files"
  /** R73：本地磁盘 IO（磁盘满/无权限/路径被占用），与网络瞬断区分开。 */
  | "local_io";

/** `deps_status` 返回。 */
export interface DepsStatusDto {
  schema: number;
  generatedAt: string | null;
  /** 依赖根目录（如 %LOCALAPPDATA%\Blushift\deps）。 */
  depsRoot: string | null;
  /** manifest 文件路径。 */
  manifestPath: string | null;
  /**
   * 便携依赖根 `<exe>\data\deps`（**目录存在时**才有值；R48）。
   *
   * 随离线安装包提供，不属于 manifest；组件来源见 `components[].source`。
   */
  portableDepsRoot: string | null;
  components: DepsComponentDto[];
  /** R68：更新频道设置（`stable` 默认 / `latest` 实验频道）。 */
  updateChannel: DepsUpdateChannel;
  /** R68：读取更新频道设置失败的原因（损坏/schema 不支持时按 stable 展示）。 */
  settingsError: string | null;
}

/** `deps_install` 返回。 */
export interface DepsInstallResultDto {
  componentId: string;
  version: string | null;
  installedPath: string;
  /** 本来已安装且完好（幂等跳过，未写盘）。 */
  alreadyInstalled: boolean;
  bytes: number;
  sha256: string | null;
  /** R67：实际命中的下载地址（多源 fallback 后成功那个；离线导入为 null）。 */
  usedUrl: string | null;
  /** R67：切源次数（失败后被跳过的下载地址数；离线为 0）。 */
  mirrorAttempts: number;
  /** R67：字节是否通过固定 SHA256 校验（false = 用户受控覆盖，未校验）。 */
  verified: boolean;
  /** R67：可信模式（`pinned` / `user-override` / …）。 */
  trustMode: DepsTrustMode;
  /** 中文结果说明。 */
  message: string;
}

/** `deps_deploy_libmmbd` 返回。 */
export interface DepsDeployResultDto {
  componentId: string;
  sourcePath: string;
  targetPath: string;
  alreadyInPlace: boolean;
  copied: boolean;
  bytes: number | null;
  sha256: string | null;
  makemkvVersion: string | null;
  message: string;
}

/* ─── KEYDB 一键更新（R74：`deps_keydb_*`；R106 双写 aacs + .MakeMKV）───────── */

/**
 * R106：单个 KEYDB 写入目标的独立状态（状态 DTO：aacs 标准路径 + `.MakeMKV` 兜底路径）。
 *
 * 只读文件元数据（大小/修改时间/备份），不含文件内容；`status` 是稳定字符串。
 */
export interface KeydbTargetStateDto {
  /** 目标路径（无法确定用户目录等情况下为 null）。 */
  path: string | null;
  /** 目标文件当前是否存在。 */
  exists: boolean;
  /** 文件字节数。 */
  size: number | null;
  /** 文件修改时间（UTC ISO-8601）。 */
  updatedAt: string | null;
  /** 状态稳定值：`ok` / `missing` / `empty` / `error` / `disabled` / `unavailable`。 */
  status: string;
  /** 该目标独立备份路径（存在时）。 */
  backupPath: string | null;
  /** 备份文件字节数。 */
  backupSize: number | null;
  /** 状态说明/错误（可复制；不含文件内容）。 */
  detail: string | null;
}

/**
 * R106：`.MakeMKV` 兜底同步结果（更新/恢复结果 DTO）。
 *
 * 同步失败**不会**让更新 reject：aacs 成功时本次更新仍算成功（`partial=true` +
 * `warnings` 里的 `[KEYDB_MAKEMKV_SYNC_FAILED]` 可复制错误）。
 */
export interface KeydbMakeMkvSyncDto {
  /** 同步开关是否开启（`keydbSyncMakeMkv`，默认 true）。 */
  enabled: boolean;
  /** 稳定状态：`synced` / `skipped` / `failed` / `unavailable`。 */
  status: string;
  /** 目标路径（已解析时；无法确定 `%USERPROFILE%` 为 null）。 */
  path: string | null;
  /** 写入后文件字节数（成功时）。 */
  size: number | null;
  /** 写入后回读 SHA256（本地指纹，不是上游固定哈希）。 */
  sha256: string | null;
  /** `.MakeMKV` 独立备份路径（`KEYDB.cfg.blushift.bak`；本次覆盖且备份成功时）。 */
  backupPath: string | null;
  /** 同步成功时间（UTC ISO-8601）。 */
  updatedAt: string | null;
  /** 失败原因（可复制；`[KEYDB_MAKEMKV_SYNC_FAILED] …` 前缀，不含文件内容）。 */
  error: string | null;
}

/**
 * R74：KEYDB 更新/恢复结果（`deps_keydb_update` / `deps_keydb_restore`）。
 *
 * 社区库日更、上游**无固定哈希**：`source` 恒 `"community"`、`verified` 恒 `false`，
 * KEYDB 卡片必须常驻黄色「未校验社区数据」徽标（不能暗示这是固定哈希校验过的资产）。
 */
export interface KeydbUpdateResultDto {
  /** 写入的标准路径（`%APPDATA%\aacs\KEYDB.cfg`）。 */
  path: string;
  /** 最终文件字节数。 */
  size: number;
  /** 最终文件 SHA256（本地识别用，不是上游固定哈希）。 */
  sha256: string;
  /** 社区库版本戳（HTTP `FVDB_ChangeDate` 优先；离线 zip 可能为 null）。 */
  changeDate: string | null;
  /** 合法条目行 + 全局密钥行数（语义门禁指标）。 */
  keyLines: number;
  /** 本次操作前的备份路径（`.bak`；首次写入为 null）。 */
  backupPath: string | null;
  /** 数据来源（恒 `"community"`）。 */
  source: "community";
  /** 是否通过固定哈希校验（KEYDB 恒 `false`）。 */
  verified: false;
  /** 操作通道：在线下载 / 本地 zip / 从备份恢复。 */
  via: "online" | "offlineZip" | "backup";
  /** 中文结果说明（toast/卡片可直接展示）。 */
  message: string;
  /** R106：`.MakeMKV` 兜底同步结果（aacs 成功后执行；失败只 warning）。 */
  makemkv: KeydbMakeMkvSyncDto;
  /** R106：aacs 成功、`.MakeMKV` 同步失败（partial：明确告知，可按提示重试同步）。 */
  partial: boolean;
  /** R106：非致命 warning 列表（`[KEYDB_MAKEMKV_SYNC_FAILED] …`；aacs 成功仍算成功）。 */
  warnings: string[];
}

/** R74：`deps_keydb_status` 返回（只读；命中文件会计算 SHA256/行数；不联网）。 */
export interface KeydbStatusDto {
  /** 是否存在可被 libaacs 读取的 KEYDB（按探测候选顺序）。 */
  found: boolean;
  /** 命中文件路径。 */
  path: string | null;
  /** 数据来源（恒 `"community"`）。 */
  source: "community";
  /** 来源目录标签（`%APPDATA%\aacs` / `%ProgramData%\aacs` / 私有目录）。 */
  sourceLabel: string | null;
  /** 文件字节数。 */
  size: number | null;
  /** 修改时间（UTC ISO-8601）。 */
  modified: string | null;
  /** 距今天数（时钟回拨为 null）。 */
  ageDays: number | null;
  /** 是否超过 180 天未更新（仅提示，不阻塞就绪度）。 */
  stale: boolean;
  /** 命中文件 SHA256（读取/解析失败为 null）。 */
  sha256: string | null;
  /** 合法条目/密钥行数（读取/解析失败为 null）。 */
  keyLines: number | null;
  /** KEYDB 内记录的社区库版本戳（若有）。 */
  changeDate: string | null;
  /** 扫描告警（文件为空/超过哈希上限/不是合法 KEYDB 等）。 */
  scanError: string | null;
  /** 是否通过固定哈希校验（恒 `false`；UI 黄色「未校验社区数据」徽标）。 */
  verified: false;
  /** 应用管理的标准写入路径（`%APPDATA%\aacs\KEYDB.cfg`）。 */
  managedPath: string | null;
  /** 标准写入路径当前是否存在文件。 */
  managedExists: boolean;
  /** 可恢复备份路径（`KEYDB.cfg.bak` 存在时）。 */
  backupPath: string | null;
  /** 备份文件字节数。 */
  backupSize: number | null;
  /** R106：「同步到 `.MakeMKV`」开关（`keydbSyncMakeMkv`，默认 true）。 */
  makemkvSyncEnabled: boolean;
  /** R106：aacs 目标独立状态（路径/大小/更新时间/状态/备份）。 */
  aacs: KeydbTargetStateDto;
  /** R106：`.MakeMKV` 目标独立状态（开关关闭时 `status === "disabled"`）。 */
  makemkv: KeydbTargetStateDto;
}

/* ─── 非随包依赖官方获取入口（R75：`vendor_links` / `open_vendor_link`）──── */

/**
 * 官方链接种类（与后端 `deps::vendor::VendorLinkKind` 的字段名一致）。
 *
 * - `vendorPage`：官方项目/软件页面；
 * - `downloadPage`：具体版本下载页；
 * - `downloadUrl`：当前版本官方直链（可能随上游升级失效）；
 * - `checksumUrl`：官方 SHA/校验文件链接。
 */
export type VendorLinkKind = "vendorPage" | "downloadPage" | "downloadUrl" | "checksumUrl";

/** 某个组件/外部工具的官方获取入口（`vendor_links` 数组项；URL 全部来自 deps-lock.json）。 */
export interface VendorLinksEntry {
  /** 稳定 id（`probe_environment` 的组件 id / 外部工具 `makemkv` / `webview2`）。 */
  componentId: string;
  /** 展示名称（中文）。 */
  displayName: string;
  /**
   * `true` = 不随包分发的外部工具（MakeMKV / WebView2）；`false` = 由安装器/离线包管理。
   * UI 对外部工具只给官方入口 + 免责声明，**不提供自动下载/静默安装按钮**。
   */
  external: boolean;
  /** 官方项目/软件页面。 */
  vendorPage: string | null;
  /** 具体版本下载页。 */
  downloadPage: string | null;
  /** 当前版本官方直链（可能随上游升级失效）。 */
  downloadUrl: string | null;
  /** 官方 SHA/校验文件链接。 */
  checksumUrl: string | null;
  /** 中文说明（许可/分发边界/版本时效）。 */
  notes: string | null;
}

/** `open_vendor_link` 返回：实际打开的官方 URL（供 UI 复制/提示）。 */
export interface VendorLinkOpenResultDto {
  /** 组件/外部工具稳定 id。 */
  componentId: string;
  /** 展示名称（中文）。 */
  displayName: string;
  /** 链接种类。 */
  kind: VendorLinkKind;
  /** 实际打开的 URL（来自 deps-lock.json 白名单）。 */
  url: string;
  /** 中文结果说明（toast 展示）。 */
  message: string;
}


/** `deps://progress` 事件阶段（`upToDate` 为唯一多词值）。 */
export type DepsProgressPhase =
  | "started"
  | "downloading"
  | "verifying"
  | "extracting"
  | "smoke"
  | "installing"
  | "installed"
  | "failed"
  | "upToDate";

/** `listen("deps://progress")` 的 payload（`phase` 为判别字段）。 */
export interface DepsProgressEvent {
  componentId: string;
  phase: DepsProgressPhase;
  downloaded: number | null;
  total: number | null;
  /** 0..100；未知为 null。 */
  percent: number | null;
  /** 中文提示（可直接展示）。 */
  message: string;
}

/* ─── 光驱枚举（disc_list_drives）─────────────────────────────────────── */

export interface DriveSummary {
  /** Windows 盘符（如 "F"）或 Linux 光驱编号（如 "sr0"）。 */
  drive: string;
  /** 自动备份策略的设备键。旧宿主未提供时按 slot:F / slot:sr0 查找。 */
  policyKey?: string;
  /** 系统设备描述符，与托盘状态无关。旧版或无法查询时省略，单项未知为空串。 */
  identity?: { vendor: string; product: string; revision: string };
  /** Windows 卷信息可读或 Linux 光驱已就绪。音频 CD 即使有盘也可能为 false。 */
  ready: boolean;
  /** 系统确认有盘（含无可读卷的音频 CD）或空托盘。旧后端及状态不明时省略。 */
  mediaPresent?: boolean;
  label: string | null;
}

/* ─── 光盘识别（disc_probe_drive）────────────────────────────────────── */

/**
 * 光盘类型：
 * - `blankMedia`（R78）：空白/未写入的可写介质（如空白 CD-RW）；不是 Audio CD、不是视频盘。
 */
export type DiscKind =
  | "data"
  | "audioCd"
  | "dvd"
  | "bluRay"
  | "uhdBluRay"
  | "blankMedia"
  | "unknown";

/**
 * 识别来源：`spti`（SPTI 设备命令判型，R136 起经提权 `blushift-drive-helper.exe` 的只读
 * `query_standard` 接线；仅用户显式「识别光盘」且传 `allowSpti=true` 时可能产生，首次可能弹
 * UAC；helper 不可用/UAC 取消/超时/自动路径一律回退 `volumeFallback`）/ `volumeFallback`
 * （R51 免管理员文件系统回退：卷标/容量/文件系统 + BDMV/VIDEO_TS 结构标记）/ `unknown`。
 * 契约值不变（R23 起稳定），仅展示文案与 detail 语义变化。
 */
export type DetectionSource = "spti" | "volumeFallback" | "unknown";

export interface DiscInfoDto {
  /** 与 DriveSummary.drive 使用同一格式。 */
  driveLetter: string;
  kind: DiscKind;
  /** 已核实的 PlayStation 游戏盘仍为 data，旧版本或证据不足时无提示。 */
  playStation?: "ps1" | "ps2" | "ps3" | null;
  /** 卷标；无卷标/无文件系统时为空串 ""（不是 null）。 */
  label: string;
  sizeBytes: number | null;
  detection: DetectionSource;
  /** 中文诊断原因（识别失败/空托盘时必须展示）。 */
  detail: string;
}

/** 设备租约类型。兼容引擎 LeaseKind::as_str 的下划线值和旧版前端的驼峰值。 */
export type DriveLeaseKind = "playback" | "cdRip" | "bdRip" | "cd_rip" | "bd_rip" | "backup" | "probe";

/**
 * 单台光驱的当前设备租约（`disc_lease_snapshot`，R78 多驱并发状态展示）。
 *
 * 纯内存快照（不访问设备）：用于在光盘页/CD 页/BD 抓取页展示
 * 「F: 播放中 + G: 探测中」并对**同盘**操作置灰/提示冲突。
 */
export interface DriveLeaseDto {
  /** 大写盘符字母（不含冒号）。 */
  drive: string;
  kind: DriveLeaseKind;
  /** 中文标签（播放/CD 抓取/蓝光抓取/备份/探测）。 */
  kindLabel: string;
  jobId: string | null;
  /** R125：该盘活动任务的阶段（与状态 DTO 同口径；无法对应到活动任务为 `null`）。 */
  phase: string | null;
  /** R125：该盘活动任务的整体百分比 0..100（探测等无百分比任务为 `null`）。 */
  percent: number | null;
  /** 播放器 pid（抓取/探测为 null）。 */
  pid: number | null;
  /** 任务描述（可能为 null）。 */
  note: string | null;
  /** 已持有时长（秒）。 */
  heldForSeconds: number;
  /** R120：租约是否疑似残留（属主进程已退出 / 盘符已不是光驱；仅诊断，不自动释放）。 */
  stale: boolean;
  /** R120：stale 原因（中文，可展示；非 stale 为 null）。 */
  staleReason: string | null;
}

/* ─── 插/弹盘事件（R56：disc://event）────────────────────────────────────── */
/** 插/弹盘事件类型（后端 `DiscChangeKind` 的 serde 小写值）。 */
export type DiscChangeKind = "inserted" | "ejected" | "updated";

/**
 * `listen("disc://event")` 的 payload（后端 `disc/watcher.rs::DiscChangeEvent`）。
 *
 * - `inserted`：插入/换盘（`discKind`/`label` 在识别到时出现，否则省略）；
 * - `ejected`：弹出/移除（只带盘符，无 `discKind`/`label`）；
 * - `updated`：同一张盘识别结果更新（插入后文件系统稳定/未知类型重试成功）。
 */
export interface DiscChangeEvent {
  kind: DiscChangeKind;
  /** 大写盘符字母，不含冒号（如 "F"）。 */
  drive: string;
  /** 光盘类型（识别失败/弹出事件省略）。 */
  discKind?: DiscKind;
  /** 卷标（无卷标/无文件系统省略）。 */
  label?: string;
  /** 事件时间（UTC ISO-8601）。 */
  at: string;
}

/* ─── SCSI 只读探测（scsi_probe_drive）───────────────────────────────── */

export interface ScsiInquiryDto {
  /** INQUIRY[0] 低 5 位：0x05 = 光驱。 */
  peripheral: number;
  vendor: string;
  model: string;
  revision: string;
  displayName: string;
  vendorSpecific: string | null;
  isOptical: boolean;
}

export interface ScsiPureReadDto {
  enabled: boolean;
  enabledRaw: number;
  /** 0x01FE=Perfect / 0x4008=Master / 0x2000=Off。 */
  modeValue: number;
  modeName: string;
  initialized: boolean;
}

export interface ScsiQuietProfileDto {
  value: number;
  name: string;
}

export interface ScsiCapabilitiesDto {
  serial: string;
  platform: string;
  kernelId: string;
  firmwareId: string;
  version: string;
  isPioneerPlatform: boolean;
}

export interface ScsiDriveDto {
  /** 大写字母，如 "F"。 */
  drive: string;
  devicePath: string;
  isPioneer: boolean;
  serial: string | null;
  inquiry: ScsiInquiryDto;
  /** 非 Pioneer 时为 null（正常结果，不是错误）。 */
  pureRead: ScsiPureReadDto | null;
  quietProfile: ScsiQuietProfileDto | null;
  capabilities: ScsiCapabilitiesDto | null;
  summary: string;
}

/* ─── 驱动模式（R45：drive_helper_status / drive_mode_probe / drive_mode_apply）── */

/** 驱动模式助手错误（`code` 稳定，`message` 可直接展示）。 */
export interface DriveHelperErrorDto {
  /** 稳定错误码，如 `UAC_CANCELLED` / `READBACK_MISMATCH` / `NOT_PIONEER_DRIVE`。 */
  code: string;
  message: string;
  /** 诊断详情（Sense/Win32 等）；无则 null。 */
  detail: string | null;
}

/** helper 状态判别值（`running` 之外统一为 `notRunning`）。 */
export type DriveHelperState = "running" | "notRunning";

/** `drive_helper_status` 返回：提权 helper 会话状态快照（不访问设备）。 */
export interface DriveHelperStatusDto {
  running: boolean;
  state: DriveHelperState;
  /** 命名管道名（含当前用户 SID；仅展示/排障）。 */
  pipeName: string;
  /** helper exe 路径；null = 未部署/未构建。 */
  helperExe: string | null;
  helperPid: number | null;
  /** helper 是否具备 NV 写入许可（来自握手 ack）。 */
  allowNvWrite: boolean;
  /** 连接级协议版本（当前 1）。 */
  protocolVersion: number;
  message: string;
  /** 本次状态查询/启动错误（如 UAC 取消）；null = 正常。 */
  lastError: DriveHelperErrorDto | null;
}

/** F4 设置页的 PureRead 字段。 */
export interface DriveModePureReadViewDto {
  enabled: boolean;
  enabledRaw: number;
  /** 0x01FE=Perfect / 0x4008=Master / 0x2000=Off。 */
  modeValue: number;
  modeName: string;
  initialized: boolean;
}

/** F4 设置页的 Quiet/Performance 字段。 */
export interface DriveModeQuietProfileViewDto {
  value: number;
  name: string;
}

/**
 * R129：PureRead 能力判定（由 F4 字段纯派生；探测/应用 DTO 都携带）。
 *
 * 不支持时（如 BDR-UD04：`modeValue=0xFFFF`、`enabledRaw=0xFF`）UI 必须禁用
 * Master/Perfect 选择与 NV 确认/应用，只保留 Off + transient Quiet/Performance。
 */
export interface DriveModePureReadCapabilityDto {
  supported: boolean;
  /** 稳定原因码：`SUPPORTED` / `PURE_READ_UNSUPPORTED`。 */
  reasonCode: string;
  /** 中文原因（可直接展示）。 */
  reason: string;
  /** 模式字段是否已初始化。 */
  initialized: boolean;
  /** 模式字段是否为已知值。 */
  modeKnown: boolean;
  /** F4[4] 原始使能字节。 */
  enabledRaw: number;
  /** F4[5..7] 模式原始值。 */
  modeValue: number;
}

/** 光驱 F4 设置页（驱动模式的核心状态；rawHex 是恢复点备份）。 */
export interface DriveModeSettingsViewDto {
  speedLimitFlag: number;
  /** F4 原始 256 字节十六进制（大写无分隔）。 */
  rawHex: string;
  pureRead: DriveModePureReadViewDto;
  quietProfile: DriveModeQuietProfileViewDto;
}

/** `drive_mode_probe` 返回（只读 F4）。 */
export interface DriveModeProbeDto {
  /** 归一化大写盘符（单个字母）。 */
  drive: string;
  helperPid: number;
  allowNvWrite: boolean;
  /** R129：PureRead 支持状态与原因（UI 据此禁用 NV 控件）。 */
  capability: DriveModePureReadCapabilityDto;
  settings: DriveModeSettingsViewDto;
}

/** 驱动模式场景（与后端白名单一致；区分大小写）。 */
export type DriveScenario = "playback" | "rip";

/** `drive_mode_apply` 中的一次写入步骤。 */
export interface DriveModeWriteDto {
  /** `set_quiet` / `set_pure_read`。 */
  op: string;
  /** 本次是否真的发出写命令（false = readback-first 命中、零写入）。 */
  wrote: boolean;
  /** 是否写 NV（PureRead 恒 true；Quiet transient 为 false）。 */
  nv: boolean;
  readbackVerified: boolean;
  before: DriveModeSettingsViewDto;
  after: DriveModeSettingsViewDto;
}

/** `drive_mode_apply` 返回：场景应用结果（软失败不 reject）。 */
export interface DriveModeApplyDto {
  /** 所有请求的变更是否都已读回验证通过。 */
  ok: boolean;
  drive: string;
  scenario: DriveScenario;
  /** 本场景是否涉及 NV 写入（= 生效计划的 PureRead 是否启用）。 */
  nvWrite: boolean;
  /** R129：本次读到的 PureRead 能力（不支持时 PureRead 步骤零写命令）。 */
  pureReadCapability: DriveModePureReadCapabilityDto;
  /** 生效的场景计划（档位/PureRead/NV/确认/来源；R115）。 */
  plan: DriveModePlanDto;
  quiet: DriveModeWriteDto;
  /** PureRead 步骤结果；null = 本场景不修改 PureRead 或该步骤失败。 */
  pureRead: DriveModeWriteDto | null;
  /** PureRead 软失败原因（如固件静默忽略的 READBACK_MISMATCH）。 */
  pureReadError: DriveHelperErrorDto | null;
  warnings: string[];
  message: string;
}

/* ─── 驱动模式设置（R115：播放档 / 抓取档 / PureRead 可配置）──────────── */

/** 档位 wire 值（Quiet/Performance 都是 transient，不写 NV）。 */
export type DriveSpeedProfile = "quiet" | "performance";
/** 播放档（播放场景用；默认 quiet）。 */
export type DrivePlaybackSpeed = DriveSpeedProfile;
/** 抓取档（抓取场景用；默认 performance）。 */
export type DriveRipSpeed = DriveSpeedProfile;
/** 抓取场景 PureRead：`off` = 不写 NV/无需确认；`master`/`perfect` = NV 写入 + 确认。 */
export type DriveRipPureRead = "off" | "master" | "perfect";
/** 生效设置来源：内置默认策略 / 用户保存的设置。 */
export type DriveModeSettingsSource = "default" | "user";

/** 场景生效计划（`drive_mode_settings_get.plans.*` / `drive_mode_apply.plan`）。 */
export interface DriveModePlanDto {
  scenario: DriveScenario;
  /** 目标档：quiet / performance。 */
  speedProfile: DriveSpeedProfile;
  /** 是否 NV 持久化档位（恒 false：两个场景的档位都是 transient）。 */
  quietPersist: boolean;
  /** 目标 PureRead：perfect / master；null = 本场景不修改（播放场景恒 null）。 */
  pureRead: "perfect" | "master" | null;
  /** 是否需要 helper 的 NV 写入许可（= PureRead 是否启用）。 */
  nvWrite: boolean;
  /** 是否需要用户显式确认（= PureRead 是否启用；off 时无需确认）。 */
  requiresConfirm: boolean;
  /** 生效设置来源。 */
  effectiveSource: DriveModeSettingsSource;
}

/** 两个场景的生效计划（`drive_mode_settings_get` 返回，UI 与 apply 同源）。 */
export interface DriveModePlansDto {
  playback: DriveModePlanDto;
  rip: DriveModePlanDto;
}

/** `drive_mode_settings_get/set` 返回：生效设置 + 计划 + 来源 + 持久化路径。 */
export interface DriveModeSettingsDto {
  /** 播放档（transient；默认 quiet）。 */
  playbackSpeed: DrivePlaybackSpeed;
  /** 抓取档（transient；默认 performance）。 */
  ripSpeed: DriveRipSpeed;
  /** 抓取场景 PureRead（默认 perfect）。 */
  ripPureRead: DriveRipPureRead;
  /** 生效来源。 */
  effectiveSource: DriveModeSettingsSource;
  /** 是否完全等于默认策略（不含 updatedAt）。 */
  isDefault: boolean;
  /** 设置文件路径（根目录不可用为空串）。 */
  settingsPath: string;
  /** 最近保存时间（UTC ISO-8601）；默认策略为 null。 */
  updatedAt: string | null;
  /** 读取/回退警告（损坏文件回退默认值等）；成功为 null。 */
  warning: string | null;
  /** 两场景的当前生效计划。 */
  plans: DriveModePlansDto;
}

/** `drive_mode_settings_set` 入参（null/缺省 = 保持原值）。 */
export interface DriveModeSettingsUpdateDto {
  playbackSpeed?: DrivePlaybackSpeed | null;
  ripSpeed?: DriveRipSpeed | null;
  ripPureRead?: DriveRipPureRead | null;
  /** 恢复默认策略（删除设置文件）；为 true 时不能再指定其它字段。 */
  reset?: boolean;
}


/* ─── 播放器（player_*）──────────────────────────────────────────────── */
export interface PlayerStatus {
  running: boolean;
  connected: boolean;
  pid: number | null;
  version: string | null;
  exitCode: number | null;
  /** 最近日志尾部（最多 20 行，"[out]"/"[err]" 前缀）。 */
  logTail: string[];
  /**
   * R56：当前会话占用的光驱盘符（大写字母，如 "F"）。
   *
   * 本地文件/无盘 URL 播放为 null。前端据此判断「弹盘时是否正在播放该盘」，并展示
   * 设备租约占用情况（同盘播放/抓取/探测互斥，见契约 §13）。
   */
  mediaDrive: string | null;
  /** R82：实际使用的 mpv.exe 路径（自定义/随包解析结果；停止后保留最近一次）。 */
  mpvExe: string | null;
  /** R82：mpv 来源：`bundled`（随包/依赖探测）或 `custom`（用户自定义）。 */
  mpvSource: "bundled" | "custom" | string | null;
  /**
   * R82：自定义 mpv 兼容性冒烟是否通过。
   *
   * `null` = 随包 mpv（不适用）；`true` = 自定义 mpv 冒烟通过；`false` = 自定义 mpv
   * 冒烟失败/设置无效，已回退随包（原因见 `mpvFallbackWarning`）。
   */
  mpvVerified: boolean | null;
  /** R82：实际生效的自定义配置目录（null = 未使用；不存在时回退默认）。 */
  mpvConfigDir: string | null;
  /** R82：自定义 mpv 失败回退随包、或设置读取失败时的警告（null = 无）。 */
  mpvFallbackWarning: string | null;
}

/* ─── R82：mpv 自定义能力（自定义 mpv 路径 / 配置目录 / 附加参数）──────────── */

/** 自定义 mpv 设置（`mpv_custom_settings_get/set`；持久化到 %LOCALAPPDATA%\Blushift\mpv-settings.json）。 */
export interface MpvCustomSettings {
  /** 是否启用自定义 mpv（**默认 false** = 随包 mpv；启用后启动前自动冒烟，失败回退随包）。 */
  useCustomMpv: boolean;
  /** `mpv.exe` 绝对路径（空串 = 未指定；启用自定义时必填）。 */
  mpvPath: string;
  /** 自定义配置目录绝对路径（空串 = 不使用；存在时启动加 `--config=yes --config-dir=<dir>`）。 */
  mpvConfigDir: string;
  /** 自定义附加参数（**仅自定义 mpv 生效**；每项 `--选项[=值]`，危险选项会被拒绝）。 */
  mpvExtraArgs: string[];
}

/** 后端当前静态启动计划（不执行 mpv、不跑冒烟）。 */
export interface MpvEffectivePlanDto {
  /** `bundled` / `custom` / `unavailable`（依赖未安装）。 */
  source: "bundled" | "custom" | "unavailable" | string;
  /** 计划使用的 mpv.exe 绝对路径（unavailable 为 null）。 */
  exePath: string | null;
  /** 版本（随包取依赖目录版本；自定义 mpv 需冒烟后由 playerStatus.version 给出）。 */
  version: string | null;
  /** 实际生效的自定义配置目录（不存在时回退 null）。 */
  configDir: string | null;
  /** 配置目录警告（不存在/语法非法）。 */
  configWarning: string | null;
  /** 随包 mpv 路径（回退兜底；未安装为 null）。 */
  bundledExePath: string | null;
  /** 随包 mpv 版本目录名（未安装为 null）。 */
  bundledVersion: string | null;
  /** 中文说明（UI 直接展示）。 */
  note: string;
}

/** `mpv_custom_settings_get/set` 返回。 */
export interface MpvCustomSettingsResultDto {
  settings: MpvCustomSettings;
  /** 持久化文件路径（无法定位 %LOCALAPPDATA%\Blushift 时为空串）。 */
  settingsPath: string;
  /** 读取警告（损坏文件回退默认值等；成功为 null）。 */
  warning: string | null;
  effective: MpvEffectivePlanDto;
}

/** 冒烟检查严重级别：`hard` = 硬性失败（不启用自定义 mpv）；`warn` = 警告。 */
export type MpvSmokeSeverity = "hard" | "warn";

/** 单项兼容性冒烟检查（与 latest 频道冒烟同结构）。 */
export interface MpvSmokeCheckDto {
  id: string;
  title: string;
  severity: MpvSmokeSeverity;
  ok: boolean;
  detail: string;
}

/** `mpv_custom_smoke_test` 返回：冒烟报告 + 配置目录解析结果（不写盘、不启动播放器）。 */
export interface MpvCustomSmokeResultDto {
  exePath: string;
  /** 是否通过（无硬性失败）；通过才会在 player_start 时启用该自定义 mpv。 */
  passed: boolean;
  version: string | null;
  summary: string;
  report: {
    checks: MpvSmokeCheckDto[];
    /** 警告文本（`severity=warn` 且未通过）。 */
    warnings: string[];
    /** 硬性失败文本（任一都意味着不启用自定义 mpv）。 */
    hardFailures: string[];
  };
  /** 配置目录实际生效路径（null = 不使用/回退默认）。 */
  configDir: string | null;
  configWarning: string | null;
  /** 读取已保存设置时的警告（使用表单内设置测试时为 null）。 */
  settingsWarning: string | null;
  /** 失败时的可操作建议。 */
  suggestions: string[];
}


/** `player_start` 的 env 白名单键（大小写不敏感，仅注入 mpv 子进程）。 */
export type PlayerEnvKey =
  | "JAVA_HOME"
  | "LIBBLURAY_CP"
  | "LIBAACS_PATH"
  | "LIBBDPLUS_PATH"
  | "AACS_NO_CACHE";

export type PlayerEnv = Partial<Record<PlayerEnvKey, string>>;

/* ─── 本地媒体播放规划（R48：player_plan_local_media）───────────────────── */

/** 本地媒体形态：DVD ISO / BDMV 目录 / 普通视频文件。 */
export type LocalMediaKind = "iso" | "bdmv" | "file";

/** `player_plan_local_media` 返回：可直接交给 `player_start` 的播放参数。 */
export interface LocalMediaPlanDto {
  /** 媒体形态（判别字段）。 */
  kind: LocalMediaKind;
  /** 规范化后的绝对路径（ISO 为文件路径；BDMV 为盘根目录）。 */
  path: string;
  /** 交给 `player_start` 的 url：`dvd://` / `bd://menu` / 本地文件路径。 */
  url: string;
  /** 交给 `player_start` 的 extraArgs：`--dvd-device=…` / `--bluray-device=…` 等；普通文件为 []。 */
  extraArgs: string[];
  /** 是否需要注入 `JAVA_HOME`（BDMV 的 BD-J 菜单需要 JRE8）。 */
  needsJavaHome: boolean;
  /** 中文形态说明（成功提示用）。 */
  label: string;
}

/** `player_discnav` 的合法 action（mpv 0.42；坐标版仅 mouse-* 使用）。 */
export type DiscNavAction =
  | "up"
  | "down"
  | "left"
  | "right"
  | "select"
  | "menu"
  | "title-menu"
  | "popup"
  | "audio-menu"
  | "sub-menu"
  | "angle-menu"
  | "up-menu"
  | "prev"
  | "red"
  | "green"
  | "yellow"
  | "blue"
  | "mouse-move"
  | "mouse-click";

/** `listen("player://event")` 的 payload（`kind` 为判别字段）。 */
export type PlayerEvent =
  | { kind: "startFile"; playlistEntryId: number | null; pid: number }
  | { kind: "fileLoaded"; playlistEntryId: number | null; pid: number }
  | {
      kind: "endFile";
      reason: string;
      playlistEntryId: number | null;
      fileError: string | null;
      pid: number;
      /**
       * R87 W-StopEndFile：本地补记标记（**非 mpv 原生事件**）。
       *
       * 用户主动停止时后端先停事件转发线程再 quit，mpv 的 `end-file` 来不及转发，事件日志只有
       * `exit`。前端在 `player_stop` 成功后补记一条 `endFile(reason=stop)`，此字段仅用于日志
       * 展示区分「本地补记」与「mpv 原生事件」；后端推送的事件不会带该字段。
       */
      local?: boolean;
    }
  | { kind: "discMenuActive"; active: boolean | null; pid: number }
  | { kind: "exit"; code: number | null; pid: number }
  | { kind: "shutdown"; pid: number }
  | { kind: "disconnected"; pid: number };

/* ═══════════════════════════════════════════════════════════════════════════
 * R55：CD 抓轨（cd_* 命令 + `cd://event`）
 *
 * 契约见 `docs/COMMAND-CONTRACT.md`。要点：
 * - 后端命令全部 async（阻塞工作放 blocking 线程池），失败 reject 为 `[CODE] 中文说明`；
 * - 抓轨是「启动即返回 jobId」的长任务：进度只走 `cd://event`，终态结果用 `cd_job_status.last`；
 * - 单任务互斥 + 按盘符设备锁（同盘同时间只允许一个任务）；
 * - 所有数据来自后端真实探测/读盘/在线校验，前端**不伪造** TOC/CRC/AR/CTDB。
 * ═══════════════════════════════════════════════════════════════════════════ */

/** CD 轨道类型（后端 `TrackKind` 的稳定字符串）。 */
export type CdTrackKind = "audio" | "data";

/** TOC 单轨（`cd_probe_toc` 返回 / `cd_lookup_metadata` 回传）。 */
export interface CdTrackDto {
  number: number;
  kind: CdTrackKind;
  /** INDEX 01 绝对 LBA。 */
  startLba: number;
  /** INDEX 00 pregap 帧数。 */
  pregapFrames: number;
  /** 轨道帧数（到下一轨 / 音频区 lead-out）。 */
  lengthFrames: number;
}

/** TOC（前端原样回传给 `cd_lookup_metadata`；后端会重建并校验不变量）。 */
export interface CdTocDto {
  leadoutLba: number;
  audioTrackCount: number;
  dataTrackCount: number;
  totalFrames: number;
  tracks: CdTrackDto[];
}

/** 光驱身份（`StorageDeviceProperty`）。 */
export interface CdDriveIdentityDto {
  vendor: string;
  product: string;
  revision: string;
  serialNumber: string | null;
  busType: string | null;
  /** 规范化型号（vendor + product）。 */
  model: string;
}

/** 读偏移建议（官方 DriveOffsets 匹配；`available=false` 表示未收录，抓轨会标注未验证）。 */
export interface CdOffsetSuggestionDto {
  available: boolean;
  offset: number | null;
  submissions: number | null;
  /**
   * 提交一致百分比（R93 官方 HTML 表解析）：仅当偏移表附带 HTML 快照时非 null；
   * 69 字节二进制表本身无该字段（null = 该表无百分比数据，不伪造）。
   */
  percent: number | null;
  matchedName: string | null;
  exact: boolean | null;
  /** 偏移表来源（R93：bundled/userTable/imported/autoSynced/manual；无表为 null）。 */
  tableSource: string | null;
  /** 偏移表记录数。 */
  tableRecords: number | null;
  /** 偏移表快照日期。 */
  tableDate: string | null;
  /** 该建议是否经官方表验证（未验证时 AR/CTDB 结论不可靠）。 */
  verified: boolean;
  /** 中文说明（未匹配时解释回退行为）。 */
  note: string;
}

/* ─── R94：CD 读偏移校准向导（实验性）──────────────────────────────────── */

/** DriveOffsets 候选建议（手动校准 A 档；同厂商/同型号优先）。 */
export interface CdOffsetCandidateDto {
  /** 候选读偏移（sample-pair；EAC/cyanrip `-s` 同口径）。 */
  offset: number;
  /** 官方表提交次数。 */
  submissions: number;
  /** 官方表名称（核对型号用）。 */
  name: string;
  /** 提交一致百分比：R93 官方 HTML 表可用时非 null；纯 bin 表无该字段 → null。 */
  percent: number | null;
  /** 是否与探测到的 vendor 相同。 */
  sameVendor: boolean;
}

/** 已保存的校准/手动确认记录（UI 状态徽标）。 */
export interface CdCalibrationRecordDto {
  drive: string;
  /** R114：匹配键 vendor|product[|FW:..][|SN:..]（无身份时 drive:F）。 */
  driveKey: string;
  offset: number;
  /** `accurate_rip_calibration` / `eac_reference_disc_calibration` / `manual_confirmation`。 */
  origin: string;
  verified: boolean;
  /** R114：EAC 参考盘 tentative（未交叉验证；不自动采用）。 */
  tentative: boolean;
  /** 参考盘名称（AR/EAC 校准时有）。 */
  referenceDisc: string | null;
  arConfidence: number | null;
  /** R113：EAC 参考盘命中的 CDDB DiscID。 */
  referenceDiscId: number | null;
  /** R113：EAC 参考盘 32 B 指纹命中处数。 */
  fingerprintMatch: number | null;
  /** R114：光驱序列号（可用时）。 */
  serialNumber: string | null;
  tracksConfirmed: number;
  tracksTotal: number;
  calibratedAt: string;
  /** 一行中文摘要（含“未验证”语义）。 */
  summary: string;
}

/** R114：按优先级解析后的“当前生效偏移”快照（启动/probe 自动展示）。 */
export interface CdCalibrationEffectiveDto {
  offset: number;
  source: string;
  sourceLabel: string;
  verified: boolean;
  adopted: boolean;
  needsConfirmation: boolean;
  fallbackReason: string | null;
  savedAt: string | null;
  summary: string;
}

/** 校准设置状态（`cd_calibration_status` / `cd_probe_toc.calibration`）。 */
export interface CdCalibrationStatusDto {
  record: CdCalibrationRecordDto | null;
  /** R114：该光驱全部匹配记录（AR/EAC/手动并存，含 tentative）。 */
  records: CdCalibrationRecordDto[];
  /** R114：按优先级解析的生效偏移（官方表/已验证缓存；不联网/不读盘）。 */
  effective: CdCalibrationEffectiveDto | null;
  storePath: string;
  /** 设置读取失败说明（损坏文件不会被静默清空；此时按自动匹配处理）。 */
  warning: string | null;
  /** R114：主文件损坏时是否已从 `.bak` 备份恢复读取。 */
  recoveredFromBackup: boolean;
}

/** 校准选项（全部可省略；后端校验范围）。 */
export interface CdCalibrationOptionsDto {
  /** 搜索半径（sample-pair，1..=2939；默认 2000）。 */
  range?: number;
  /** 轨数（1..=2；默认 2）。 */
  maxTracks?: number;
  /** 总时限（毫秒，5000..=60000；默认 60000）。 */
  timeoutMs?: number;
  /** 是否做整轨 AR 复核（默认 true）。 */
  verifyFullTrack?: boolean;
}

/** 启动校准返回。 */
export interface CdCalibrationStartedDto {
  jobId: string;
  drive: string;
  startedAt: string;
}

/** 校准阶段（`cdcal://event.phase`；终态：done/error/cancelled）。 */
export type CdCalibrationPhase =
  | "preparing"
  | "ar_lookup"
  | "reading"
  | "analyzing"
  | "verifying"
  | "done"
  | "error"
  | "cancelled";

/** `listen("cdcal://event")` payload。 */
export interface CdCalibrationEventDto {
  jobId: string;
  phase: CdCalibrationPhase;
  percent: number;
  message: string;
  track: number | null;
  at: string;
}

/** 候选偏移命中明细。 */
export interface CdCalibrationHitDto {
  trackNumber: number;
  audioOrdinal: number;
  recordIndex: number;
  recordConfidence: number;
}

/** 候选偏移建议（**不自动应用**）。 */
export interface CdCalibrationSuggestionDto {
  offset: number;
  /** 校准方法：`accurate_rip` / `eac_reference`（R113）。 */
  method: string;
  confidence: number;
  tracksConfirmed: number;
  tracksTotal: number;
  /** 是否通过整轨 v1/v2 AR 复核（“AR 命中”；EAC 方法为 false）。 */
  arFullTrackVerified: boolean;
  /** R113：EAC 参考盘 32 B 指纹命中处数（AR 方法为 null）。 */
  fingerprintMatches: number | null;
  summary: string;
  hits: CdCalibrationHitDto[];
  warnings: string[];
}

/** 无命中原因（必须展示，禁止静默）。 */
export interface CdCalibrationNoMatchDto {
  label: string;
  message: string;
}

/** 一次校准的完整结果（不自动写入设置；用户确认后调用 apply）。 */
export interface CdCalibrationResultDto {
  jobId: string;
  drive: string;
  /** R113：校准方法（`accurate_rip` / `eac_reference`）。 */
  method: string;
  /** 参考盘名称（EAC 方法时为表内标题）。 */
  referenceDisc: string | null;
  /** R113：EAC 参考盘命中的 CDDB DiscID（AR 方法为 null）。 */
  referenceDiscId: number | null;
  /** R113：EAC 参考盘 32 B 指纹命中处数（AR 方法为 null）。 */
  fingerprintMatch: number | null;
  /** R113：EAC 参考盘指纹命中的窗口 pair 下标（AR 方法为 null）。 */
  fingerprintPair: number | null;
  /** R113：EAC 参考盘重复读稳定校验是否通过（AR 方法为 null）。 */
  eacStabilityVerified: boolean | null;
  /** R113：EAC 参考盘结果是否 tentative（未验证；AR 方法为 null）。 */
  eacTentative: boolean | null;
  arId1: number | null;
  arId2: number | null;
  dbRecords: number;
  dbMaxConfidence: number;
  tracksUsed: number[];
  searchedRange: number;
  /** `unique` / `multiple` / `no_match` / `cancelled` / `timed_out` / `error`。 */
  status: string;
  candidates: CdCalibrationSuggestionDto[];
  noMatchReason: CdCalibrationNoMatchDto | null;
  error: CdJobErrorDto | null;
  warnings: string[];
  elapsedMs: number;
  summary: string;
  completedAt: string;
}

/** R114：自动校准证据（表/缓存/AR/EAC 可溯源字段）。 */
export interface CdAutoCalibrationEvidenceDto {
  tableMatchedName: string | null;
  tableSubmissions: number | null;
  tableRecords: number | null;
  tableSource: string | null;
  tableDate: string | null;
  savedOrigin: string | null;
  savedAt: string | null;
  savedReferenceDisc: string | null;
  savedDriveKey: string | null;
  arDiscId1: number | null;
  arDiscId2: number | null;
  arConfidence: number | null;
  arDbRecords: number | null;
  eacReferenceDiscId: number | null;
  eacReferenceTitle: string | null;
  eacFingerprintMatch: number | null;
  eacTentative: boolean | null;
  eacStabilityVerified: boolean | null;
  notes: string[];
}

/** R114：自动校准结果（`cd_auto_calibrate` 完成后经 `cd_calibration_result.lastAuto` 返回）。 */
export interface CdAutoCalibrationDto {
  jobId: string;
  drive: string;
  /** `resolved_offline` / `calibrated` / `tentative` / `fallback` / `cancelled` / `error`。 */
  status: string;
  offset: number | null;
  /** `user_override` / `drive_offsets_table` / `saved_calibration` / `accurate_rip` /
   * `eac_reference` / `manual_suggestion` / `default_zero`。 */
  source: string;
  sourceLabel: string;
  verified: boolean;
  adopted: boolean;
  needsConfirmation: boolean;
  fallbackReason: string | null;
  savedAt: string | null;
  saved: boolean;
  evidence: CdAutoCalibrationEvidenceDto;
  suggestions: CdCalibrationSuggestionDto[];
  tableCandidates: CdOffsetCandidateDto[];
  warnings: string[];
  error: CdJobErrorDto | null;
  nextAction: string | null;
  storePath: string;
  summary: string;
  completedAt: string;
}

/** 活动校准任务快照。 */
export interface CdActiveCalibrationDto {
  jobId: string;
  drive: string;
  phase: string;
  percent: number;
  message: string;
  startedAt: string;
}

/** `cd_calibration_result` 返回。 */
export interface CdCalibrationJobStatusDto {
  active: CdActiveCalibrationDto | null;
  last: CdCalibrationResultDto | null;
  /** R114：最近一次自动校准结果（`cd_auto_calibrate`）。 */
  lastAuto: CdAutoCalibrationDto | null;
}

/** 应用校准时回传的光驱身份（按型号匹配；可省略）。 */
export interface CdCalibrationIdentityDto {
  vendor: string;
  product: string;
  revision: string;
}

/** 抓轨结果里的读偏移校准信息（AR/CTDB 结论可信度提示）。 */
export interface CdOffsetCalibrationResultDto {
  offset: number;
  /** `accurate_rip_calibration` / `eac_reference_disc_calibration` / `manual_confirmation`。 */
  origin: string;
  verified: boolean;
  referenceDisc: string | null;
  arConfidence: number | null;
  /** R113：EAC 参考盘命中的 CDDB DiscID。 */
  referenceDiscId: number | null;
  /** R113：EAC 参考盘 32 B 指纹命中处数。 */
  fingerprintMatch: number | null;
  tracksConfirmed: number;
  tracksTotal: number;
  /** 一行结论（如「偏移已校准（参考盘 X，AR 命中）」）。 */
  summary: string;
}

/** 光盘标识（CDDB / MusicBrainz / AccurateRip）。 */
export interface CdDiscIdsDto {
  arId1: number | null;
  arId2: number | null;
  cddbId: number | null;
  mbDiscid: string | null;
  audioTracks: number | null;
  accurateRipUrl: string | null;
}

/** CD-TEXT 单轨。 */
export interface CdTextTrackDto {
  number: number;
  title: string | null;
  performer: string | null;
  isrc: string | null;
}

/** CD-TEXT（离线元数据兜底）。 */
export interface CdTextDto {
  title: string | null;
  performer: string | null;
  upcEan: string | null;
  tracks: CdTextTrackDto[];
}

/** 探测阶段非致命诊断。 */
export interface CdProbeDiagnosticDto {
  stage: string;
  message: string;
}

/** `cd_probe_toc` 返回（只读探测；不读音频数据）。 */
export interface CdProbeDto {
  /** 大写盘符字母（不含冒号）。 */
  drive: string;
  toc: CdTocDto;
  identity: CdDriveIdentityDto | null;
  offset: CdOffsetSuggestionDto;
  /** R94：DriveOffsets 同厂商/同型号候选（手动校准建议）。 */
  offsetCandidates: CdOffsetCandidateDto[];
  /** R94：该光驱已保存的校准/手动确认状态。 */
  calibration: CdCalibrationStatusDto;
  /** HTOA 候选帧数（真实判定需抓轨 PCM）。 */
  htoaCandidateFrames: number | null;
  multiSession: boolean;
  cdText: CdTextDto | null;
  discIds: CdDiscIdsDto;
  diagnostics: CdProbeDiagnosticDto[];
}

/** 光驱列表项（`cd_list_drives`；只枚举盘符/卷标）。 */
export interface CdDriveDto {
  drive: string;
  label: string | null;
}

/** 单个外部工具状态。 */
export interface CdToolDto {
  available: boolean;
  path: string | null;
  /** 固定版本（依赖清单常量）。 */
  version: string | null;
  /** `env` / `deps` / `portable` / `none`。 */
  source: string;
}

/** 官方偏移表状态。 */
export interface CdOffsetsToolDto {
  available: boolean;
  path: string | null;
  entries: number | null;
  /** 表来源（R93：bundled/userTable/imported/autoSynced/manual；无表为 null）。 */
  origin: string | null;
  /** 快照日期（sidecar；未知为 null）。 */
  snapshotDate: string | null;
  /** 是否存在可回滚的 `.bak`。 */
  backupAvailable: boolean;
  note: string;
}

/** `cd_tool_status` 返回。 */
export interface CdToolStatusDto {
  cyanrip: CdToolDto;
  flac: CdToolDto;
  offsets: CdOffsetsToolDto;
  ready: boolean;
  missing: string[];
}

/** MusicBrainz release 候选（已排序；第一项最优）。 */
export interface CdMbReleaseDto {
  mbid: string;
  title: string;
  artist: string | null;
  status: string | null;
  date: string | null;
  country: string | null;
  barcode: string | null;
  trackCount: number | null;
  catalogNumber: string | null;
  score: number;
  official: boolean;
  trackCountMatches: boolean;
  hasDate: boolean;
  reasons: string[];
}

/** MusicBrainz 查询结果。 */
export interface CdMbLookupDto {
  status: "found" | "notFound" | "offline" | "error" | "notChecked";
  discid: string | null;
  message: string | null;
  releases: CdMbReleaseDto[];
  bestReleaseMbid: string | null;
}

/** 封面结果（缓存路径可用于抓轨，dataUrl 可直接 `<img src>`）。 */
export interface CdCoverDto {
  status: "fetched" | "noCover" | "offline" | "error" | "notRequested";
  /** MusicBrainz 来源时的 release MBID；其它来源为 null。 */
  releaseMbid: string | null;
  /** R89：封面来源（`musicbrainz` / `discogs` / `itunes` / `appleMusic` / `spotify` / `netease`）。 */
  source: CdMetadataSourceDto | null;
  url: string | null;
  cachePath: string | null;
  dataUrl: string | null;
  mime: string | null;
  bytes: number | null;
  message: string | null;
}

/** AccurateRip 标识（元数据查询阶段展示）。 */
export interface CdArLookupDto {
  id1: number | null;
  id2: number | null;
  cddb: number | null;
  audioTracks: number | null;
  databaseUrl: string | null;
}

/** 统一元数据来源（R89–R92；与后端 serde camelCase 一致）。 */
export type CdMetadataSourceDto =
  | "musicBrainz"
  | "discogs"
  | "itunes"
  | "appleMusic"
  | "spotify"
  | "netease";

/** 多源候选（统一 DTO；`source` 决定来源徽标）。 */
export interface CdMetadataCandidateDto {
  source: CdMetadataSourceDto;
  /** 来源稳定 id（MBID / Discogs release id / iTunes collectionId|trackId / 平台 URL）。 */
  id: string;
  /** 候选类型：`release` / `track`。 */
  kind: "release" | "track";
  title: string;
  artist: string | null;
  date: string | null;
  country: string | null;
  trackCount: number | null;
  score: number;
  scoreReasons: string[];
  releaseStatus: string | null;
  format: string | null;
  label: string | null;
  /** 厂牌目录号（不写 CUE CATALOG）。 */
  catalogNumber: string | null;
  /** 条形码/UPC/EAN。 */
  barcode: string | null;
  /** 封面预览 URL（未下载）。 */
  artworkUrl: string | null;
  /** 来源页面 URL（平台 URL 源）。 */
  sourceUrl: string | null;
  /** 实验性/未验证来源。 */
  experimental: boolean;
}

/** 统一曲目（用户确认后才写入用户文件）。 */
export interface CdMetadataTrackDto {
  number: number;
  title: string | null;
  artist: string | null;
  durationMs: number | null;
  isrc: string | null;
}

/** 选中的候选 + 曲目列表（详情失败时曲目为空，不伪造）。 */
export interface CdMetadataReleaseDto {
  candidate: CdMetadataCandidateDto;
  tracks: CdMetadataTrackDto[];
  warnings: string[];
}

/** 单个来源的查询状态。 */
export interface CdMetadataSourceStatusDto {
  source: CdMetadataSourceDto;
  status: "found" | "notFound" | "disabled" | "offline" | "error" | "notChecked";
  message: string | null;
}

/** `cd_lookup_metadata` 返回。 */
export interface CdMetadataDto {
  toc: CdTocDto;
  discIds: CdDiscIdsDto;
  accurateRip: CdArLookupDto;
  musicbrainz: CdMbLookupDto;
  cover: CdCoverDto | null;
  ctdbToc: string | null;
  fetchedAt: string;
  /** R89：合并后的多源候选（已排序；第一项默认选中）。 */
  candidates: CdMetadataCandidateDto[];
  /** R89：默认/用户选中的候选 + 曲目列表。 */
  selected: CdMetadataReleaseDto | null;
  /** R89：各来源查询状态。 */
  sources: CdMetadataSourceStatusDto[];
  /** R89：非致命告警（可复制）。 */
  warnings: string[];
}

/** 多源搜索实体（R91：iTunes album/song）。 */
export type CdMetadataSearchEntity = "album" | "song";

/** `cd_search_metadata` 返回：按名称搜索的候选（不含 TOC）。 */
export interface CdMetadataSearchDto {
  /** 规范化后的查询串（空/非法为 null，未发起请求）。 */
  query: string | null;
  /** 搜索实体：`album` / `song`。 */
  entity: CdMetadataSearchEntity;
  candidates: CdMetadataCandidateDto[];
  sources: CdMetadataSourceStatusDto[];
  warnings: string[];
  fetchedAt: string;
}

/** CD 元数据源设置（`cd_metadata_settings_get`；不回传 Discogs token 明文）。 */
export interface CdMetadataSettingsDto {
  autoLookupMetadata: boolean;
  autoLookupBeforeRip: boolean;
  /** 抓轨前自动查询超时（毫秒；后端有界 15s）。 */
  autoLookupBeforeRipTimeoutMs: number;
  discogsEnabled: boolean;
  /** Discogs token 是否已配置（明文永不回传）。 */
  discogsTokenConfigured: boolean;
  itunesEnabled: boolean;
  /** 小写两位国家码（us/jp/gb…）。 */
  itunesStorefront: string;
  itunesCoverCandidates: boolean;
  experimentalPlatformSources: boolean;
  /** 来源优先级（第一项优先）。 */
  sourcePriority: string[];
  settingsPath: string;
  warning: string | null;
}

/** `cd_metadata_settings_set` 参数（null/省略 = 保持原值）。 */
export interface CdMetadataSettingsUpdateDto {
  autoLookupMetadata?: boolean | null;
  autoLookupBeforeRip?: boolean | null;
  discogsEnabled?: boolean | null;
  /** 新 token（空字符串 = 清除；省略 = 保持不变）。 */
  discogsToken?: string | null;
  clearDiscogsToken?: boolean;
  itunesEnabled?: boolean | null;
  itunesStorefront?: string | null;
  itunesCoverCandidates?: boolean | null;
  experimentalPlatformSources?: boolean | null;
  /** 开启实验性平台源必须同时为 true。 */
  confirmExperimentalRisk?: boolean;
  sourcePriority?: string[] | null;
}

/** 抓轨逐轨元数据（前端可编辑；缺省回退 CD-TEXT）。 */
export interface CdRipTrackMetadataDto {
  number: number;
  title?: string | null;
  artist?: string | null;
  isrc?: string | null;
}

/* ─── R107：可选歌词（LRCLIB，默认关闭；仅个人使用）─────────────────────── */

/** 歌词写入模式：纯文本 / 同步歌词 / 两者。 */
export type CdLyricsMode = "plain" | "synced" | "both";

/** CD 歌词设置（`cd_lyrics_settings_get`；含法律提示，不回传歌词内容）。 */
export interface CdLyricsSettingsDto {
  /** 是否启用可选歌词源（默认 false）。 */
  enabled: boolean;
  mode: CdLyricsMode;
  /** 分轨 FLAC 是否写 `LYRICS`（默认 true）。 */
  embedPlain: boolean;
  /** 是否写 `<track>.lrc` sidecar（默认 true）。 */
  writeLrc: boolean;
  /** 是否写 `UNSYNCEDLYRICS` 兼容标签（默认 false）。 */
  embedUnsyncedCompat: boolean;
  /** 是否写 `SYNCEDLYRICS` 标签（默认 false）。 */
  embedSyncedTag: boolean;
  /** 法律提示（仅个人使用；不内置/不转存/不再分发歌词库）。 */
  legalNotice: string;
  /** 设置文件绝对路径。 */
  settingsPath: string;
  warning: string | null;
}

/** `cd_lyrics_settings_set` 参数（null/省略 = 保持原值）。 */
export interface CdLyricsSettingsUpdateDto {
  enabled?: boolean | null;
  mode?: CdLyricsMode | string | null;
  embedPlain?: boolean | null;
  writeLrc?: boolean | null;
  embedUnsyncedCompat?: boolean | null;
  embedSyncedTag?: boolean | null;
  /** 法律提示确认（首次启用必须 true；后端强校验）。 */
  confirmLegal?: boolean;
}

/** 歌词查询单轨参数（按 TOC/元数据填写；artist 缺省回退专辑艺术家）。 */
export interface CdLyricsLookupTrackDto {
  number: number;
  title?: string | null;
  artist?: string | null;
  /** 时长（毫秒；来自 TOC）。 */
  durationMs?: number | null;
}

/** `cd_lyrics_lookup` 参数。 */
export interface CdLyricsLookupRequestDto {
  album?: string | null;
  albumArtist?: string | null;
  tracks: CdLyricsLookupTrackDto[];
}

/** 一个歌词候选（含正文：仅用于本次选择/抓轨请求，不写日志）。 */
export interface CdLyricsCandidateDto {
  source: string;
  lrclibId: number | null;
  trackName: string | null;
  artistName: string | null;
  albumName: string | null;
  durationSecs: number | null;
  instrumental: boolean;
  hasPlain: boolean;
  hasSynced: boolean;
  plainLyrics: string | null;
  syncedLyrics: string | null;
  score: number;
  reasons: string[];
  matchKind: string;
  summary: string;
}

/** 单轨歌词查询结果。 */
export interface CdLyricsTrackDto {
  number: number;
  status: "found" | "instrumental" | "notFound" | "offline" | "error" | "skipped" | "disabled";
  statusLabel: string;
  message: string | null;
  candidates: CdLyricsCandidateDto[];
}

/** `cd_lyrics_lookup` 返回。 */
export interface CdLyricsLookupDto {
  enabled: boolean;
  mode: CdLyricsMode | string;
  legalNotice: string;
  tracks: CdLyricsTrackDto[];
  warnings: string[];
}

/** `cd_lyrics_import` 返回：本地 `.lrc`/`.txt` 解析结果。 */
export interface CdLyricsImportDto {
  path: string;
  format: "lrc" | "txt" | string;
  plainLyrics: string | null;
  syncedLyrics: string | null;
  sizeBytes: number;
  warnings: string[];
}

/** R107：抓轨单轨歌词选择。 */
export interface CdRipTrackLyricsDto {
  number: number;
  /** 来源稳定 id：`lrclib` / `manual`。 */
  source: string;
  lrclibId?: number | null;
  plainLyrics?: string | null;
  syncedLyrics?: string | null;
  /** 手动导入文件绝对路径（优先于正文；抓轨时重新读取）。 */
  importPath?: string | null;
}

/** R107：抓轨请求歌词选择（省略 = 不写歌词）。 */
export interface CdRipLyricsDto {
  tracks: CdRipTrackLyricsDto[];
}

/** R100：抓轨元数据来源（实际选中的候选；写 EAC log `Metadata source:` 行/结果徽标）。 */
export interface CdMetadataSourceLogDto {
  /** 来源 id（`musicBrainz` / `discogs` / `itunes` / `appleMusic` / `spotify` / `netease`）。 */
  source: CdMetadataSourceDto;
  /** 来源内稳定 id（MBID / Discogs release id / iTunes collectionId / 平台稳定 id）。 */
  id: string;
  /** 展示标签（`MusicBrainz` / `Discogs` / `iTunes` / …）。 */
  label: string;
  /** 来源页面 URL（平台 URL 源；其它来源为 null）。 */
  url: string | null;
}

/** 抓轨元数据（来自 MB release 选择或手工输入）。 */
export interface CdRipMetadataDto {
  album?: string | null;
  albumArtist?: string | null;
  date?: string | null;
  catalog?: string | null;
  musicbrainzAlbumId?: string | null;
  /** R100：实际选中的元数据来源（省略 = 无来源，不写 `Metadata source:` 行）。 */
  metadataSource?: CdMetadataSourceLogDto | null;
  tracks?: CdRipTrackMetadataDto[];
}

/** `cd_rip_start` 参数。 */
export interface CdRipRequestDto {
  /** 盘符（`E` / `e` / `E:`；后端统一大写）。 */
  drive: string;
  /** 输出根目录（绝对路径；后端创建 staging 与专辑子目录）。 */
  outputDir: string;
  wholeImage: boolean;
  splitTracks: boolean;
  keepHtoa: boolean;
  /** FLAC 压缩级别 0..=8。 */
  flacLevel: number;
  /** 分轨并发数（省略 = 2；后端钳制）。 */
  parallelJobs?: number | null;
  /** 读偏移覆盖（null = 官方表自动匹配）。 */
  offsetOverride?: number | null;
  accurateRip: boolean;
  /** R95：paranoid 级别 0..=3（省略 = 3；cyanrip `-P`）。 */
  paranoiaLevel?: number | null;
  /**
   * R95/R96：paranoia 的「连续无进展验证轮次」上限 5..=50（省略 = 10；cyanrip `-r`）。
   *
   * 注意：这不是 SCSI 单命令重试次数；实际检查粒度是 5 的倍数。
   */
  maxRetries?: number | null;
  /**
   * R96/R225：整轨重复校验次数 `0` 或 `2..=5`（省略 = 2；cyanrip `-Z`）。
   *
   * cyanrip 会重复抓取该轨，直到连续 N 次 EAC CRC 一致才接受（坏盘时间约 ×N）。
   * `0` = 禁用 `-Z`、单遍读取（正常校验字段；适合无法多遍重复读的 USB 光驱）；
   * `1` 非法。
   */
  repeatRips?: number | null;
  /** R95：首轮失败后的整盘重抓轮数 0..=2（省略 = 2；0 = 关闭自动重抓）。 */
  maxRetryRounds?: number | null;
  ctdb: boolean;
  /**
   * R99/R104：实验性 CTDB 云端纠错（省略/`null` = 后端不执行）。
   * UI R104 起默认开启；首次风险确认持久化到 localStorage 后自动带
   * `enabled + confirmed`。只有 `enabled && confirmed` 时后端才会尝试。
   */
  ctdbRepair?: CdCtdbRepairRequestDto | null;
  /** 封面绝对路径（来自 `cd_lookup_metadata.cover.cachePath`）。 */
  coverPath?: string | null;
  metadata?: CdRipMetadataDto | null;
  /** R107：歌词选择（省略 = 不写歌词；设置关闭时后端忽略并 warning）。 */
  lyrics?: CdRipLyricsDto | null;
  /**
   * R128：抓轨/verify/repair 完成后是否生成 `SHA256SUMS.txt`（省略 = true）。
   * verify 不通过（AR/CTDB mismatch 且未成功修复复核）时即使开启也不会生成「成功清单」。
   */
  generateSha256Manifest?: boolean | null;
}

/** `cd_rip_start` 返回：任务已启动。 */
export interface CdRipStartedDto {
  jobId: string;
  drive: string;
  startedAt: string;
}

/** `cd://event` 阶段（终态：done/error/cancelled；HTOA 为 `htoa`，R60 修正历史拼写 `hota`）。 */
export type CdPhase =
  | "probing"
  | "reading"
  | "htoa"
  | "encoding"
  | "verifying"
  | "writing"
  | "done"
  | "error"
  | "cancelled";

/** `listen("cd://event")` 的 payload。 */
export interface CdProgressEventDto {
  jobId: string;
  /** R125：任务所属盘符（事件按 `jobId`+`drive` 路由；多盘并行不串台）。 */
  drive: string;
  phase: CdPhase;
  /** 整体百分比 0..100。 */
  percent: number;
  track: number | null;
  /** R133：已读音频帧（`reading` 阶段；跨轨累计；老后端缺省为 null）。 */
  framesRead?: number | null;
  /** R133：计划音频总帧（`reading` 阶段；速度统计用；老后端缺省为 null）。 */
  framesTotal?: number | null;
  message: string;
  /** R95：当前读盘尝试序号（1 起；非读盘阶段为 null）。 */
  attempt: number | null;
  /** R95：计划读盘尝试总数（1 = 仅首轮）。 */
  maxAttempts: number | null;
  /** R95：读盘重抓轮次（0 = 首轮；1.. = 第 N 轮自动重抓）。 */
  round: number | null;
  /** R95：错误分类（`readError` / `deviceBusy` / …；成功/进行中为 null）。 */
  errorKind: string | null;
  /** R95：该错误是否可自动重试。 */
  retryable: boolean;
  /** R134：读盘停滞秒数（null = 正常读盘进度）。 */
  stallSeconds: number | null;
  /** R134：停滞恢复策略（`overreadDisabled`；null = 未发生恢复）。 */
  fallback: string | null;
  /** UTC ISO-8601。 */
  at: string;
}

/** 活动任务快照（`cd_job_status.active`）。 */
export interface CdActiveJobDto {
  jobId: string;
  drive: string;
  phase: Exclude<CdPhase, "done" | "error" | "cancelled">;
  percent: number;
  track: number | null;
  /** R133：已读音频帧（`reading` 阶段；跨轨累计；老后端缺省为 null）。 */
  framesRead?: number | null;
  /** R133：计划音频总帧（`reading` 阶段；速度统计用；老后端缺省为 null）。 */
  framesTotal?: number | null;
  message: string;
  /** R95：读盘尝试序号。 */
  attempt: number | null;
  /** R95：计划读盘尝试总数。 */
  maxAttempts: number | null;
  /** R95：读盘重抓轮次（0 = 首轮）。 */
  round: number | null;
  /** R95：错误分类。 */
  errorKind: string | null;
  /** R95：该错误是否可自动重试。 */
  retryable: boolean;
  /** R134：读盘停滞秒数（null = 正常读盘进度）。 */
  stallSeconds: number | null;
  /** R134：停滞恢复策略（`overreadDisabled`；null = 未发生恢复）。 */
  fallback: string | null;
  startedAt: string;
}

/**
 * R134：读盘停滞诊断（成功恢复/失败共用）。
 * 成功时 `recovered=true` + `fallback=overreadDisabled` + warning 说明末轨尾部可能静音；
 * 失败时 `recovered=false`，错误码为 `CD_READ_STALL`。
 */
export interface CdReadStallDto {
  /** 无进度增长的连续秒数（总超时触发时为已运行秒数）。 */
  stallSeconds: number;
  /** 停滞时最后报告的轨道号（null = 尚未收到进度）。 */
  trackNumber: number | null;
  /** 最后已读帧数。 */
  framesRead: number;
  /** 该轨总帧数。 */
  framesTotal: number;
  /** 是否由「单次读盘总时长上限」触发。 */
  totalTimeout: boolean;
  /** kill 后是否已确认进程退出并回收。 */
  killConfirmed: boolean;
  /** 是否已通过回退参数重试成功（false = 停滞导致失败）。 */
  recovered: boolean;
  /** 成功恢复时采用的备选参数（`overreadDisabled`；失败为 null）。 */
  fallback: string | null;
  /** 本次读盘共启动了几个 cyanrip 进程（成功恢复时 ≥2）。 */
  attempts: number;
  /** 可直接展示/复制的说明（含「末轨尾部可能静音」取舍）。 */
  warning: string;
}

/** R95：单次读盘尝试记录（结果/错误详情展示逐轮错误）。 */
export interface CdReadAttemptDto {
  /** 尝试序号（1 起）。 */
  attempt: number;
  /** 重抓轮次（0 = 首轮；1.. = 自动重抓第 N 轮）。 */
  round: number;
  /** 失败分类（成功为 null）。 */
  errorKind: string | null;
  /** 该错误是否可自动重试。 */
  retryable: boolean;
  /** 本轮未修正错误数（0 = 未报告/无错误）。 */
  errors: number;
  /** 本轮结果摘要。 */
  message: string;
}

/** 单个产物文件。 */
export interface CdOutputFileDto {
  kind: "image" | "track" | "cue" | "cover" | "log" | "json" | "lyrics";
  path: string;
  fileName: string;
  trackNumber: number | null;
  sizeBytes: number;
  sha256: string | null;
}

/** HTOA 判定摘要。 */
export interface CdHtoaDto {
  status: "real" | "silentPregap" | "unverified" | "notCandidate";
  frames: number | null;
  exported: boolean;
}

/** 单轨结果（CRC 为 8 位大写十六进制字符串）。 */
export interface CdTrackResultDto {
  number: number;
  title: string | null;
  fileName: string | null;
  eacCrc: string | null;
  arV1: string | null;
  arV2: string | null;
  errors: number;
  copyOk: boolean;
}

/** 后端 `VerificationOutcome::as_str()` 的归一化结论。 */
export type CdVerificationOutcome =
  | "verified"
  | "partial"
  | "not_in_database"
  | "network_failure"
  | "rate_limited"
  | "checksum_mismatch"
  | "unverified_offline"
  | "cancelled"
  | "server_error"
  | "redirect_rejected"
  | "not_checked";

/** R88：UI 徽标颜色（与 Rust `VerificationOutcome::badge()` 同值）。 */
export type CdOutcomeBadge = "green" | "yellow" | "red" | "gray";

/** AccurateRip 结果。 */
export interface CdArResultDto {
  status:
    | "verified"
    | "partial"
    | "notVerified"
    | "notListed"
    | "offline"
    | "error"
    | "notChecked";
  summary: string;
  maxConfidence: number;
  totalTracks: number;
  verifiedTracks: number;
  recordCount: number;
  message: string | null;
  outcome: CdVerificationOutcome;
  /** 偏移未验证时，后端将 checksum_mismatch 降为黄色。 */
  outcomeBadge: CdOutcomeBadge;
  /** 稳定错误码（`CD_ONLINE_*`；verified 为 null）。 */
  code?: string | null;
  /** 可复制诊断（stage/host/attempts/lastErrorKind；无失败为 null）。 */
  diagnostics?: string | null;
}

/** CTDB 结果。 */
export interface CdCtdbResultDto {
  status:
    | "verified"
    | "verified_offset"
    | "verified_with_warnings"
    | "mismatch"
    | "unknown"
    | "unavailable";
  summary: string;
  confidence: number | null;
  outcome: Exclude<CdVerificationOutcome, "partial"> | "verified_offset" | "verified_with_warnings";
  /** 绿色表示整盘偏移 0 命中，逐轨比对情况由 trackCrcsAvailable 给出。 */
  outcomeBadge: CdOutcomeBadge;
  /** 稳定错误码（`CD_ONLINE_*`；verified 为 null）。 */
  code?: string | null;
  /** 可复制诊断（stage/host/attempts/lastErrorKind；无失败为 null）。 */
  diagnostics?: string | null;
  /** 整盘在偏移 0 命中，且已比对的逐轨 CRC 无差异。 */
  verifiedExact?: boolean;
  /** P1-1：校验层级：exact / offset_matched / offset_and_track_mismatch / track_mismatch / mismatch / unknown / unavailable。 */
  verificationLevel?: string;
  /**
   * F4（P1-1）：跨压片/非零匹配偏移（stereo sample-pair）。
   * 仅在跨压片匹配时提供（后端永不输出 0）。
   */
  matchedOffset?: number | null;
  /** 是否比对了逐轨 CRC（false 时省略后两个字段）。 */
  trackCrcsAvailable: boolean;
  /** F4（P2-5）+ P2-3：参与逐轨 CRC 比对的轨数；null = 数据库未提供 trackcrcs。 */
  trackCrcsChecked?: number | null;
  /** F4（P2-5）+ P2-3：逐轨 CRC 不匹配数；null = 数据库未提供 trackcrcs。 */
  trackCrcMismatches?: number | null;
}

/** R99/R104：实验性 CTDB 云端纠错请求（后端仅显式请求才执行；UI 默认开启 + 风险确认）。 */
export interface CdCtdbRepairRequestDto {
  enabled: boolean;
  confirmed: boolean;
  allowLowConfidence?: boolean;
}

/** R99：一次 parity 尝试明细。 */
export interface CdCtdbRepairAttemptDto {
  entryId: number | null;
  confidence: number;
  npar: number;
  downloadedBytes: number | null;
  result: string;
  message: string;
}

/** R99：patched 产物（原文件未改动；删除即回滚）。 */
export interface CdCtdbRepairFileDto {
  path: string;
  sizeBytes: number;
  sha256: string | null;
}

/** R99：修后 AR 复核。 */
export interface CdCtdbRepairArRecheckDto {
  beforeSummary: string | null;
  afterSummary: string;
  afterOutcome: CdVerificationOutcome;
  afterVerifiedTracks: number;
  afterTotalTracks: number;
}

/** R99：实验性 CTDB 云端纠错结果（`null` = 未启用；失败也有明确状态/错误码）。 */
export interface CdCtdbRepairResultDto {
  /** `disabled` / `notConfirmed` / `notApplicable` / `notInDatabase` / `noParity` /
   * `lowConfidence` / `applied` / `failed` / `cancelled`。 */
  status: string;
  code: string | null;
  message: string;
  entryId: number | null;
  confidence: number | null;
  npar: number | null;
  strideSymbols: number | null;
  parityUrl: string | null;
  offset: number;
  /**
   * 本次修复命中的跨压片偏移（stereo sample pairs）。
   * 与 `offset`（光驱读偏移）不同；省略 = 未使用/未匹配，`0` = 明确按 offset 0 修复。
   */
  matchedOffset?: number | null;
  correctedSymbols: number;
  streamsWithErrors: number;
  affectedSectors: number[];
  sectorRanges: [number, number][];
  ctdbIdBefore: string | null;
  ctdbIdAfter: string | null;
  trackCrcsMatched: number | null;
  trackCrcsChecked: number | null;
  arRecheck: CdCtdbRepairArRecheckDto | null;
  patchedFiles: CdCtdbRepairFileDto[];
  attempts: CdCtdbRepairAttemptDto[];
  /**
   * R104：是否真的以 patched PCM 重新编码了最终产物。
   * `status=applied` 但最终重编码失败回退时仍为 `false`（UI 不得显示「已应用」）。
   */
  usedForEncoding: boolean;
  elapsedMs: number;
}

/** 抓轨成功结果（`cd_job_status.last.result`）。 */
export interface CdRipResultDto {
  jobId: string;
  drive: string;
  driveModel: string | null;
  toc: CdTocDto;
  albumTitle: string | null;
  albumArtist: string | null;
  /** R100：实际选中的元数据来源（无来源为 null；结果页显示来源徽标）。 */
  metadataSource: CdMetadataSourceLogDto | null;
  readOffset: number;
  /** `table` / `user` / `calibration` / `default`。 */
  offsetSource: string;
  offsetSubmissions: number | null;
  offsetMatchedName: string | null;
  /** 偏移是否经官方表/校准验证（R93；false 时 AR/CTDB mismatch 不得判“校验不通过”）。 */
  offsetVerified: boolean;
  /** 偏移表来源（R93：bundled/userTable/imported/autoSynced/manual；非表命中为 null）。 */
  offsetTableSource: string | null;
  /** 偏移表记录数。 */
  offsetTableRecords: number | null;
  /** 偏移表快照日期。 */
  offsetTableDate: string | null;
  /** R94：校准/手动确认信息（无校准记录为 null）。 */
  offsetCalibration: CdOffsetCalibrationResultDto | null;
  htoa: CdHtoaDto;
  outputDir: string;
  outputs: CdOutputFileDto[];
  tracks: CdTrackResultDto[];
  /** R95：读盘尝试记录（1 条 = 首轮一次通过；多条 = 触发自动重抓并最终成功）。 */
  readAttempts: CdReadAttemptDto[];
  /** R134：读盘停滞恢复证据（null = 正常一次通过；非 null 必须显示警告）。 */
  readStall: CdReadStallDto | null;
  accurateRip: CdArResultDto | null;
  ctdb: CdCtdbResultDto | null;
  /** R99/R104：实验性 CTDB 云端纠错结果（未启用为 `null`；成功时 patched WAV 为证据）。 */
  ctdbRepair: CdCtdbRepairResultDto | null;
  /**
   * R104：最终 FLAC/CUE/log 是否以 **CTDB 修复后 PCM** 编码。
   * `false` = 使用原始读盘 PCM（repair 失败/复核失败/最终重编码失败均回退并报告）。
   */
  repairApplied: boolean;
  /** R104：最终产物 PCM 来源：`originalReadPcm` / `ctdbRepairedPcm`。 */
  encodingSource: string;
  logTextPath: string | null;
  logJsonPath: string | null;
  logSummary: string[];
  warnings: string[];
  /** R128：生成的 `SHA256SUMS.txt` 绝对路径（未生成/关闭/verify 未通过为 null）。 */
  manifestPath: string | null;
  /** R128：清单文件条数（0 = 未生成）。 */
  manifestFiles: number;
  /** R128：清单覆盖字节数（0 = 未生成）。 */
  manifestBytes: number;
  /** R128：未生成清单的明确原因（`[disabled]`/`[verifyNotPassed]`/…；已生成为 null）。 */
  manifestSkippedReason: string | null;
  /** R128：哈希/写清单失败原因（只 warning；产物不受影响）。 */
  manifestError: string | null;
  elapsedMs: number;
}

/** 抓轨失败信息（`code` 稳定，`message` 可直接展示）。 */
export interface CdJobErrorDto {
  code: string;
  message: string;
  /** R95：失败是否可重试（坏道读错误为 true；参数/工具/取消等为 false）。 */
  retryable: boolean;
  /** R95：已尝试的读盘次数（非读盘失败为 null）。 */
  attempts: number | null;
  /** R95：失败分类（`readError` / `deviceBusy` / `cancelled` / …；无分类为 null）。 */
  errorKind: string | null;
  /** R134：读盘停滞诊断（`CD_READ_STALL` 等停滞失败时携带；其它为 null）。 */
  stall: CdReadStallDto | null;
}

/** 最近一次结束的任务（`cd_job_status.last`）。 */
export interface CdLastJobDto {
  jobId: string;
  drive: string;
  startedAt: string;
  finishedAt: string;
  ok: boolean;
  error: CdJobErrorDto | null;
  result: CdRipResultDto | null;
}

/** `cd_job_status` 返回（R125：所有活动任务 + 各盘最近结果）。 */
export interface CdJobStatusDto {
  /** 所有活动任务（按盘排序；空数组 = 空闲；不同光驱可并行）。 */
  active: CdActiveJobDto[];
  /** 各盘最近结束任务（按盘排序）。 */
  last: CdLastJobDto[];
}

/* ═══════════════════════════════════════════════════════════════════════════
 * R58：BD/DVD 抓取（MakeMKV：`disc_list_titles` / `makemkv_rip_*` + `bdrip://event`）
 *
 * 契约见 `docs/COMMAND-CONTRACT.md`。要点：
 * - 标题列表与抓取都走真实 makemkvcon（命令层；单测用 fake runner，不访问光驱）；
 * - 物理光驱由后端用 `info disc:9999` 的 DRV 行做盘符↔index 映射，前端只传盘符；
 * - 抓取是「启动即返回 jobId」的长任务：进度只走 `bdrip://event`，终态结果用
 *   `makemkv_rip_status.last`；
 * - HK（在线解密密钥）下载卡死：`hk.stalled` / 事件 `hkStalled` → 页面横幅展示
 *   排查指引与**手动** hosts workaround（应用不会自行修改 hosts/网络设置）。
 * ═══════════════════════════════════════════════════════════════════════════ */

/** MakeMKV 判定的媒体类型（沿用后端 `MediaKind` 的 snake_case 字面值）。 */
export type BdMediaKind = "cd" | "dvd" | "blu_ray" | "unknown";

/** 假轨道判定变体（后端 `FakeKind::label()` 的稳定值）。 */
export type BdFakeKind = "declared_length_mismatch" | "fake_cells" | "other";

/** 一条假轨道判定记录（MakeMKV 原始消息 + 结构化字段）。 */
export interface BdFakeDiagnosticDto {
  titleId: number | null;
  kind: BdFakeKind | string;
  /** MakeMKV 原始消息（可能已本地化）。 */
  message: string;
  declaredLength: string | null;
  realLength: string | null;
  fakeCellsPercent: number | null;
}

/** 标题表一行（`disc_list_titles.titles[]`）。 */
export interface BdTitleDto {
  id: number;
  name: string | null;
  durationSeconds: number | null;
  durationRaw: string | null;
  /** 展示用时长（原始串优先，否则由秒格式化，都没有为「未知」）。 */
  durationLabel: string;
  sizeBytes: number | null;
  /** MakeMKV 的大小文本（如 `71.8 GB`）。 */
  sizeString: string | null;
  chapters: number | null;
  /** 源 playlist 编号（`00001.mpls` → 1）。 */
  sourceMpls: number | null;
  sourceMplsRaw: string | null;
  segmentMap: string | null;
  outputName: string | null;
  /** MakeMKV 判定为假标题（playlist 混淆/假 cell）。 */
  suspectedFake: boolean;
  /** 假轨道原因（中文短句）。 */
  fakeReasons: string[];
  /** 原始诊断记录（可展开）。 */
  fakeReports: BdFakeDiagnosticDto[];
  videoStreams: number;
  audioStreams: number;
  subtitleStreams: number;
  videoResolution: string | null;
  videoCodec: string | null;
}

/** 光盘级信息（CINFO/DRV/TCOUNT 汇总）。 */
export interface BdDiscHeaderDto {
  name: string | null;
  discType: string | null;
  mediaKind: BdMediaKind;
  discId: string | null;
  languageCode: string | null;
  languageName: string | null;
  titlesCount: number | null;
  /** 匹配到的 MakeMKV 驱动器名。 */
  driveName: string | null;
  hasTitles: boolean;
}

/** HK（在线解密密钥）下载状态 + 产品提示。 */
export interface BdHkDownloadDto {
  attempted: boolean;
  failed: boolean;
  /** 3338 后长时间无进展（≥ 30–45s 阈值）。 */
  stalled: boolean;
  stallSeen: boolean;
  downloading: boolean;
  silentSeconds: number | null;
  /** MakeMKV 原始消息（可能本地化）。 */
  message: string | null;
  /** 产品提示/workaround 指引（应用不会自行改 hosts/网络）。 */
  guidance: string | null;
  /** 手动 hosts fail-fast 片段（供复制，绝不会自动应用）。 */
  workaroundHosts: string | null;
}

/** 失败/警告级 MakeMKV 消息（诊断展示）。 */
export interface BdMakemkvMessageDto {
  code: number;
  severity: "info" | "warning" | "error" | "fatal" | string;
  label: string | null;
  text: string;
}

export interface BdParserStatsDto {
  parsedLines: number;
  unknownLines: number;
  lastUnknown: string | null;
}

/** Local disc catalog information, keyed by the probed MakeMKV title ID. */
export interface DiscGuideMatch {
  titleId: number;
  kind: string;
  name: string;
  season: number | null;
  episode: number | null;
  endEpisode: number | null;
  chapterNames: string[];
}

export interface DiscGuide {
  layoutKey: string;
  recommendedIds: number[];
  needsReview: boolean;
  strategy: "features" | "episode" | "movie" | "compilation" | "review";
  groups: { compilation: number; parts: number[] }[];
  labels: { language: string; name: string; number: number | null; total: number | null }[];
  edition: { name: string; release: string; disc: string; format: string } | null;
  matches: DiscGuideMatch[];
  ambiguousEdition: boolean;
}

export interface CaptureOutput {
  path: string;
  sizeBytes: number | null;
  modifiedMs: number | null;
  titleId: number | null;
  mpls: number | null;
  metadata: DiscGuideMatch | null;
}

export interface CaptureRecord {
  version: number;
  jobId: string;
  finishedAt: string;
  drive: string | null;
  mode: "mkv" | "cd" | "backup";
  outcome: string;
  origin: string;
  name: string;
  destination: string | null;
  files: CaptureOutput[];
  layoutKey: string | null;
  titleIds: number[];
  edition: DiscGuide["edition"];
  errorCode: string | null;
  decrypted: boolean | null;
}

export type CaptureQuery =
  | { kind: "job"; jobId: string }
  | { kind: "mkv"; layoutKey: string; titleIds: number[] }
  | { kind: "cd"; toc: CdTocDto };

export interface CheckedCapture {
  record: CaptureRecord;
  available: boolean[];
}

export interface DiscTitlesDto {
  guide?: DiscGuide;
  /** 物理光驱盘符（大写字母，不含冒号）；ISO/目录源为 null。 */
  drive: string | null;
  /** MakeMKV disc index（ISO/目录源为 null）。 */
  discIndex: number | null;
  /** 实际 robot source（`disc:0` / `iso:…` / `file:…`）。 */
  source: string;
  /** 是否命中后端缓存（60s TTL）。 */
  cached: boolean;
  elapsedMs: number;
  disc: BdDiscHeaderDto;
  titles: BdTitleDto[];
  fakeDiagnostics: BdFakeDiagnosticDto[];
  /** 大量时长相近的长标题。仅提示手选，不判定单个标题为假。 */
  similarLongTitles?: number;
  hk: BdHkDownloadDto;
  messages: BdMakemkvMessageDto[];
  diagnostics: string[];
  parser: BdParserStatsDto;
  /** R117：探测期间是否至少一次 kill 未能确认 makemkvcon 退出（`[MAKEMKV_KILL_UNCONFIRMED]`）。 */
  killUnconfirmed?: boolean;
  /** R117：实际 `info` 尝试次数（1 = 首轮成功/失败，未重试）。 */
  probeAttempts?: number;
  /** R117：自动静默重试轮数（= probeAttempts - 1）。 */
  probeRetryRounds?: number;
  /** R118：是否 salvage 成功（输出完整但退出阻塞，已 kill 并回收标题）。 */
  salvaged?: boolean;
}

/**
 * R79：MakeMKV 媒体来源种类（info / mkv / backup 统一）。
 *
 * - `disc`：物理光驱（path = 盘符 `F`/`F:` 或 disc index `"0"`–`"9999"`）；
 * - `iso`：ISO 镜像绝对路径；
 * - `file`：已 dump 的 BDMV/VIDEO_TS 目录绝对路径；
 * - `dev`：OS 设备名（`F:` / `\\.\F:` / `/dev/sr0`）。
 */
export type BdSourceKind = "disc" | "iso" | "file" | "dev";

/**
 * R79：请求级全局开关覆盖（与 §19.2 全局设置同名字段；`null`/省略 = 用全局设置）。
 *
 * `directio/noscan/debug/upnp/bindIp/bindPort` 在 info/mkv/backup 三个请求里通用。
 */
export interface BdSourceSwitchOverrides {
  directio?: boolean | null;
  noscan?: boolean | null;
  /** `""` = 只启用 `--debug`；其它 = `--debug=<path>`。 */
  debug?: string | null;
  upnp?: boolean | null;
  bindIp?: string | null;
  bindPort?: number | null;
}

/** `disc_list_titles` 请求（全部可省略；省略 = 自动选择唯一有盘光驱）。 */
export interface DiscListTitlesRequest extends BdSourceSwitchOverrides {
  drive?: string;
  isoPath?: string;
  filePath?: string;
  /** R79：显式来源种类（与 `drive`/`isoPath`/`filePath` 互斥，不能混用）。 */
  sourceKind?: BdSourceKind;
  /** R79：`sourceKind` 对应的来源值（语义见 `BdSourceKind`）。 */
  path?: string;
  /** `--minlength`（秒，默认 0 = 列出全部标题）。 */
  minlength?: number;
  /** `--cache`（MB，默认 128）。 */
  cacheMb?: number;
  /** info 整体超时（毫秒，默认 90000；钳制 30000–180000）。 */
  timeoutMs?: number;
  /** HK 停滞阈值（秒，默认 35；钳制 30–45）。 */
  hkStallSeconds?: number;
  /** HK 硬失败超时（秒，默认 120；0 = 只标记不失败；钳制 ≥60）。 */
  hkAbortSeconds?: number;
  /** R117：首条输出后的通用静默检测阈值（秒，默认 25；钳制 10–45）。 */
  stallDetectSeconds?: number;
  /** R117：启动阶段（首条输出前）静默检测阈值（秒，默认 20；钳制 5–30）。 */
  startupStallSeconds?: number;
  /** R117：自动静默重试次数（0 = 关闭；默认 1；上限 2）。 */
  autoRetryStalls?: number;
  /** R117：`info` 阶段总时长硬上限（毫秒，默认 150000；钳制 60000–300000；含重试）。 */
  probeTotalBudgetMs?: number;
  /** R118：salvage 短静默窗口（毫秒，默认 2500；0 = 关闭 salvage）。 */
  salvageAfterMs?: number;
  /** 忽略缓存（换盘/手动刷新）。 */
  forceRefresh?: boolean;
}

/**
 * `discprobe://event` 阶段（R61）。
 *
 * 进度：`starting` / `driveScan` / `probing` / `hk`；R117：`stallDetected`（通用静默判定，
 * 即将自动重试）/ `retrying`（同槽位自动重试中）；终态：`done` / `error` / `cancelled`。
 */
export type DiscProbePhase =
  | "starting"
  | "driveScan"
  | "probing"
  | "hk"
  | "stallDetected"
  | "retrying"
  | "done"
  | "error"
  | "cancelled";

/** `listen("discprobe://event")` 的 payload（R61：标题探测实时进度/HK/耗时）。 */
export interface DiscProbeEventDto {
  /** 探测 id（后端生成；取消命令用它精确定位）。 */
  probeId: string;
  /** 物理光驱盘符（ISO/目录源/尚未解析为 null）。 */
  drive: string | null;
  phase: DiscProbePhase;
  /** 从探测开始到该事件的毫秒数（前端「已 N 秒」可用本地计时兜底）。 */
  elapsedMs: number;
  /** 中文说明（可直接展示）。 */
  message: string;
  /** HK 状态（`phase="hk"` 时非空；前端横幅依据，含 guidance/workaroundHosts）。 */
  hk: BdHkDownloadDto | null;
  /** UTC ISO-8601。 */
  at: string;
}

/** R124：单个活动标题探测（`disc_probe_status`）。 */
export interface DiscProbeActiveDto {
  /** 探测 id（事件/取消命令关联用）。 */
  probeId: string;
  /** 目标光驱盘符（自动选择尚未解析/ISO/目录源为 null）。 */
  drive: string | null;
  /** 已探测毫秒数。 */
  elapsedMs: number;
  /** 最近事件阶段。 */
  phase: DiscProbePhase;
  /** 最近事件说明（可能为空）。 */
  message: string;
}

/** R124：`disc_probe_status` 返回（活动探测列表；`probes: []` = 当前无探测）。 */
export interface DiscProbeStatusDto {
  probes: DiscProbeActiveDto[];
}

/** `makemkv_rip_start` 请求。 */
export interface BdRipRequestDto extends BdSourceSwitchOverrides {
  expectedLayoutKey?: string;
  /** 物理光驱盘符（三选一）。 */
  drive?: string | null;
  /** ISO 绝对路径（三选一）。 */
  isoPath?: string | null;
  /** BDMV/VIDEO_TS 目录绝对路径（三选一）。 */
  filePath?: string | null;
  /** R79：显式来源种类（与 `drive`/`isoPath`/`filePath` 互斥）。 */
  sourceKind?: BdSourceKind;
  /** R79：`sourceKind` 对应的来源值（语义见 `BdSourceKind`）。 */
  path?: string;
  /** 要抓取的 title id 列表（来自标题列表）。 */
  titleIds?: number[] | null;
  /** 抓取全部（与 titleIds 互斥；单次 `mkv … all`）。 */
  all?: boolean;
  /** 输出目录绝对路径（后端创建）。 */
  outputDir: string;
  /**
   * `--minlength`（秒，默认 0）。R64：rip 的**所有模式**都会输出该选项（与标题列表
   * 同口径），显式标题模式同样生效，避免 MakeMKV 默认 120s 跳过短标题。
   */
  minlength?: number;
  /** `--cache`（MB，默认 1024）。 */
  cacheMb?: number;
  /**
   * 停滞检测阈值（秒，默认 35）。R64 起同时用于 HK 下载停滞与**通用停滞**
   * （进程存活但任意阶段无任何新输出，含进度 100% 后不退出）。
   */
  hkStallSeconds?: number;
  /**
   * 停滞硬失败超时（`hkFailTimeout`，秒，默认 120；0 = 只标记不失败）。
   * 达到后后端**主动 kill**：HK 下载中 → `MAKEMKV_HK_UNAVAILABLE`；
   * 其它阶段 → `MAKEMKV_STALLED`。R65：若 kill 前保存完成消息已覆盖本次请求的全部
   * 标题且文件双校验通过，结果改判「完成」并附 `[MAKEMKV_TERMINATED_AFTER_SAVE]`
   * 警告（产物已完成，残留进程已终止），不再报失败。
   */
  hkAbortSeconds?: number;
  /** 取消/失败时删除本次未完成 `.mkv`（默认 false）。 */
  cleanPartial?: boolean;
  /** `all` 模式标题总数（进度展示用）。 */
  allTitleCount?: number | null;
  /** R95：Partial/Failed 标题自动重试轮数 0..=2（省略 = 1；0 = 关闭自动重试）。 */
  autoRetryFailedTitles?: number | null;
  /** R95：重试轮之间的冷却毫秒（省略 = 5000；钳制 0..=30000）。 */
  retryCooldownMs?: number | null;
  /**
   * R128：抓取全部成功后是否生成 `SHA256SUMS.txt`（省略 = true；大文件可关闭）。
   * 失败/部分完成/取消不会生成成功清单；哈希失败只 warning，不影响已抓取产物。
   */
  generateSha256Manifest?: boolean | null;
}

/** `makemkv_rip_start` 返回。 */
export interface BdRipStartedDto {
  jobId: string;
  drive: string | null;
  source: string;
  outputDir: string;
  startedAt: string;
  titleCount: number;
}

/**
 * `bdrip://event` 阶段（终态：done/partial/error/cancelled）。
 *
 * R65：新增 `partial`（部分标题保存完成）——与 `error` 区分，前端不得把
 * 「进程停滞被终止」的已完成任务显示成「抓取失败」。
 */
export type BdRipPhase =
  | "starting"
  | "ripping"
  | "titleDone"
  | "hk"
  | "warning"
  /** R95：已决定自动重试失败标题（冷却中）。 */
  | "retry"
  /** R95：正在执行第 N 轮自动重试。 */
  | "retrying"
  /** R128：抓取成功后的 SHA-256 清单阶段（非终态；完成后才 done）。 */
  | "hashing"
  | "done"
  | "partial"
  | "error"
  | "cancelled";

/** `listen("bdrip://event")` 的 payload。 */
export interface BdRipEventDto {
  jobId: string;
  /** R125：任务所属盘符（ISO/目录来源为 null；事件按 `jobId`+`drive` 路由）。 */
  drive: string | null;
  phase: BdRipPhase;
  titleId: number | null;
  titleIndex: number | null;
  titleCount: number | null;
  /** 整体百分比 0..100。 */
  percent: number;
  /** 当前标题百分比 0..100。 */
  titlePercent: number | null;
  message: string;
  /** 当前是否 HK 下载停滞（前端 HK 横幅用）。 */
  hkStalled: boolean;
  /** R64：当前是否处于任意停滞（HK 或通用；前端停滞横幅用）。 */
  stalled: boolean;
  /** R64：停滞类别：`"hk"`（3338 后 HK 下载）/ `"generic"`（与 HK 无关的无输出停滞）。 */
  stallKind: "hk" | "generic" | null;
  /** R64：停滞已静默秒数（无停滞为 null）。 */
  stalledSeconds: number | null;
  /** R95：自动重试轮次（0 = 首轮；1.. = 第 N 轮自动重试）。 */
  round: number;
  /** R95：最大自动重试轮数（0 = 关闭自动重试）。 */
  maxRounds: number;
  /** R95：最近一次失败分类（`readError` / `discRemoved` / `drmOrKey` / …；无失败为 null）。 */
  errorKind: string | null;
  /** R95：该失败是否可自动重试。 */
  retryable: boolean;
  /** UTC ISO-8601。 */
  at: string;
}

/** 活动抓取任务快照（`makemkv_rip_status.active`）。 */
export interface BdRipActiveDto {
  jobId: string;
  drive: string | null;
  source: string;
  outputDir: string;
  phase: BdRipPhase;
  percent: number;
  titleId: number | null;
  titleIndex: number | null;
  titleCount: number | null;
  message: string;
  hkStalled: boolean;
  /** R64：是否处于任意停滞（HK 或通用）。 */
  stalled: boolean;
  /** R64：停滞类别（`"hk"` / `"generic"`；无停滞为 null）。 */
  stallKind: "hk" | "generic" | null;
  /** R64：停滞已静默秒数（无停滞为 null）。 */
  stalledSeconds: number | null;
  /**
   * R70：本任务实际生效的停滞主动终止阈值（秒；`null` = `hkAbortSeconds=0`，已关闭
   * HK/通用停滞的主动失败）。页面重挂后据此还原停滞横幅的自动终止文案。
   */
  stallAbortSeconds: number | null;
  /** R95：自动重试轮次（0 = 首轮）。 */
  round: number;
  /** R95：最大自动重试轮数。 */
  maxRounds: number;
  /** R95：最近一次失败分类。 */
  errorKind: string | null;
  /** R95：该失败是否可自动重试。 */
  retryable: boolean;
  startedAt: string;
}

/** 单个抓取产物。 */
export interface BdRipOutputDto {
  path: string;
  fileName: string;
  sizeBytes: number | null;
}

/**
 * R65 抓取终态分类（以 MakeMKV 保存完成消息为主判定）。
 *
 * - `success`：本次请求的全部标题已保存（保存消息 + 文件双校验通过；即使进程随后
 *   停滞被 kill，`warnings` 带 `[MAKEMKV_TERMINATED_AFTER_SAVE]`）；
 * - `partial`：部分标题已保存（已完成产物在 `outputs`，未完成见 `pendingTitles` /
 *   `partialOutputs`；**已保存文件绝不会出现在 `partialOutputs`**）；
 * - `failed`：没有任何经双校验的产物；`cancelled`：用户取消。
 */
export type BdRipResultStatus = "success" | "partial" | "failed" | "cancelled";

/**
 * 抓取结果（`makemkv_rip_status.last.result`）。
 *
 * R63：成功/失败/取消都会填充——失败/取消时 `outputs` 为已完成产物，
 * `partialOutputs`/`removedPartials`/`warnings` 为未完成/已清理清单。
 * R65：新增 `status` / `pendingTitles`；以保存完成消息为主判定，已保存文件
 * 绝不列入 `partialOutputs`。
 */
export interface BdRipResultDto {
  jobId: string;
  drive: string | null;
  source: string;
  outputDir: string;
  /** R65 终态分类（Success/Partial/Failed/Cancelled 的 snake 字符串）。 */
  status: BdRipResultStatus;
  outputs: BdRipOutputDto[];
  removedPartials: string[];
  /** 未完成产物（R65：只含未由保存消息确认的文件；已保存产物绝不在此）。 */
  partialOutputs: string[];
  titlesCompleted: number;
  titlesTotal: number;
  /** R65：未完成的显式标题 id（all 模式为空；剩余数量用 titlesCompleted/titlesTotal）。 */
  pendingTitles: number[];
  /** R95：实际执行的自动重试轮数（0 = 未触发自动重试）。 */
  retryRounds: number;
  /** R95：逐标题尝试记录（尝试次数 + 最终状态 + 精确原因；成功标题也列出）。 */
  titleAttempts: BdTitleAttemptDto[];
  warnings: string[];
  hk: BdHkDownloadDto;
  /** R128：生成的 `SHA256SUMS.txt` 绝对路径（未生成/关闭/失败为 null）。 */
  manifestPath: string | null;
  /** R128：清单文件条数（含同目录聚合条目；0 = 未生成）。 */
  manifestFiles: number;
  /** R128：未生成清单的明确原因（`[disabled]`/`[notSuccess]`/哈希失败等；已生成为 null）。 */
  manifestSkippedReason: string | null;
  /** R128：哈希/写清单失败原因（只 warning，不影响产物；null = 无失败）。 */
  manifestError: string | null;
  elapsedMs: number;
}

/** R95：BD/DVD 单标题「已尝试次数 + 最终状态 + 原因」。 */
export interface BdTitleAttemptDto {
  /** title id（all 模式为 null）。 */
  titleId: number | null;
  /** 已尝试次数（含首次与自动重试轮次）。 */
  attempts: number;
  /** 最终状态：`success` / `failed` / `cancelled`。 */
  status: "success" | "failed" | "cancelled";
  /** 失败分类（成功为 null）。 */
  errorKind: string | null;
  /** 最终失败是否可重试。 */
  retryable: boolean;
  /** 最终原因（成功为 null）。 */
  reason: string | null;
}

/** 抓取失败信息（`code` 稳定；HK 异常附指引，但不自动改网络）。 */
export interface BdRipErrorDto {
  code: string;
  message: string;
  hkStalled: boolean;
  /** 产品提示/workaround 指引。 */
  guidance: string | null;
  /** 手动 hosts fail-fast 片段（供复制）。 */
  workaroundHosts: string | null;
}

/** 最近一次结束的抓取任务（`makemkv_rip_status.last`）。 */
export interface BdRipLastJobDto {
  jobId: string;
  drive: string | null;
  source: string;
  outputDir: string;
  startedAt: string;
  finishedAt: string;
  /** 全部成功（等价于 `result.status === "success"`；部分完成/失败/取消为 false）。 */
  ok: boolean;
  /**
   * 失败/取消/部分完成信息（全部成功为 null）。
   *
   * R65：`code === "MAKEMKV_PARTIAL"` 表示部分标题已保存、其余未完成——这不是
   * 「抓取失败」，前端应以 `result.status === "partial"` 展示「部分完成」。
   */
  error: BdRipErrorDto | null;
  result: BdRipResultDto | null;
}

/** `makemkv_rip_status` 返回（R125：所有活动任务 + 各盘最近结果）。 */
export interface BdRipJobStatusDto {
  /** 所有活动任务（按盘排序；空数组 = 空闲；不同光驱可并行）。 */
  active: BdRipActiveDto[];
  /** 各盘（及 ISO/目录来源）最近结束任务（按盘/来源排序）。 */
  last: BdRipLastJobDto[];
}

/* ════════════════════════════════════════════════════════════════════════
 * 章节编辑：MPLS / MKV 时间戳 + 名称校对 + 写入 MKV
 *
 * 后端契约见 `src-tauri/src/chapter_menu/mod.rs`（字段 camelCase）：
 * - `chapter_scan` 读取 MPLS PlayListMark 或 MKV 内嵌章节；
 * - 名称可以来自 MKV、盘表、菜单识别或手动校对；
 * - `chapter_apply` 只写入扫描得到的 startNs 和确认后的名称。
 * ════════════════════════════════════════════════════════════════════════ */

/** 单个章节时间（`chapter_scan.chapters[]`；ns 相对视频起点）。 */
export interface ChapterMarkDto {
  /** 0 基顺序（与 `chapter_ocr.candidates[].index` 对齐）。 */
  index: number;
  startNs: number;
  durationNs: number;
}

/** MPLS PlayItem（单段/多段诊断用）。 */
export interface ChapterPlayItemDto {
  index: number;
  clipId: string;
  startNs: number;
  inNs: number;
  outNs: number;
  durationNs: number;
  connectionCondition: number;
  isMultiAngle: boolean;
}

/** 自动选择最长播放列表时的候选摘要。 */
export interface ChapterPlaylistCandidateDto {
  playlistId: string;
  fileName: string;
  totalDurationNs: number;
  playitemCount: number;
  chapterCount: number;
}

/** `chapter_scan` 返回的 MPLS 或 MKV 章节时间轴。 */
export interface ChapterScanDto {
  /** 传入源原样回显（盘符 / ISO / BDMV / PLAYLIST / .mpls / 本机 .mkv）。 */
  source: string;
  /** 实际播放列表位置，读取内嵌章节时为 MKV 本身。 */
  playlistPath: string;
  /** 是否来自 ISO 内 UDF。 */
  iso: boolean;
  playlistId: string | null;
  playlistVersion: string;
  autoSelected: boolean;
  playlistsScanned: number;
  playitemCount: number;
  multiSegment: boolean;
  seamlessConnection: boolean;
  totalDurationNs: number;
  playitems: ChapterPlayItemDto[];
  chapters: ChapterMarkDto[];
  /** MKV 内嵌名按 chapters 原始位置逐项对应，未命名的位置保留空字符串。 */
  embeddedNames?: string[];
  /** 内嵌章节扫描时获得的零基轨道 ID。缺省代表未知，空数组代表没有。 */
  flacTrackIds?: number[];
  subtitleTrackIds?: number[];
  /** 仅标识 TrueHD 编码，不能据此判断是否含 Atmos。 */
  trueHdTrackIds?: number[];
  marksTotal: number;
  marksIgnored: number;
  candidates: ChapterPlaylistCandidateDto[];
  warnings: string[];
  /** 时间来源标记为 `"mpls"` 或 `"mkv"`。 */
  timestampSource: string;
}

/** `chapter_capture_menu` 返回（当前 mpv 画面截图）。 */
export interface ChapterCaptureDto {
  /** 截图绝对路径（应用缓存）。 */
  path: string;
  bytes: number;
  /** 实际生效的 mpv screenshot flags（`window` / `video`）。 */
  flags: string;
  playerPid: number | null;
  capturedAtMs: number;
}

/** OCR 识别出的一个词 + 像素包围盒。 */
export interface ChapterOcrWordDto {
  text: string;
  x: number;
  y: number;
  width: number;
  height: number;
}

/** OCR 识别出的一行（含分词坐标）。 */
export interface ChapterOcrLineDto {
  text: string;
  words: ChapterOcrWordDto[];
}

/** `chapter_ocr` 返回的章节名候选。 */
export interface ChapterCandidateDto {
  /** 0 基顺序（与 `ChapterMarkDto.index` 对齐）。 */
  index: number;
  name: string;
  /** `number_label`（数字标签+右侧文本）/ `ocr_line`（纵向回退）/ `fallback`（Chapter N）。 */
  source: string;
  label: number | null;
  lineText: string | null;
  x: number;
  y: number;
  width: number;
  height: number;
  /** 是否为 `Chapter N` 兜底名。 */
  padded: boolean;
}

/**
 * `chapter_ocr` 可选的 OCR 引擎：
 * - `auto`（默认）：Paddle 模型可用则优先 Paddle，否则 Windows OCR；Paddle 运行期失败会
 *   回退 Windows 并写 warning（不静默）；
 * - `windows`：只走 Windows 内置 OCR；
 * - `paddle`：只走 PaddleOCR PP-OCRv6（模型缺失返回 `[OCR_PADDLE_MODELS_MISSING]`，不换引擎）。
 */
export type ChapterOcrEngine = "auto" | "windows" | "paddle";
export type ChapterMenuOrder = "row-ltr" | "row-rtl" | "column-ltr" | "column-rtl";

/** Separate from the offline engine list. Only explicit requests carry a key. */
export type ChapterAiProtocol = "responses" | "chat" | "anthropic";
export interface ChapterAiProvider {
  protocol: ChapterAiProtocol;
  baseUrl: string;
  apiKey: string | null;
}

export interface ChapterAiModel {
  id: string;
  imageInput: boolean | null;
}

export interface ChapterAiPage {
  kind: "chapters" | "episodes";
  entries: { number: number | null; title: string | null }[];
}

/** `chapter_ocr` 返回（`engine`/`engineDetail` = 本次**实际生效**的引擎）。 */
export interface ChapterOcrDto {
  imagePath: string;
  language: string;
  /** Actual recognizer: paddle, windows, or the explicitly requested AI model. */
  engine: string;
  /** 引擎细节（版本/运行时/语言包；可直接展示）。 */
  engineDetail: string;
  /** Automatic recovery after a failed engine attempt. Index refers to warnings below. */
  fallback?: { from: "paddle"; code: string; warningIndex: number };
  width: number;
  height: number;
  lineCount: number;
  count: number;
  lines: ChapterOcrLineDto[];
  candidates: ChapterCandidateDto[];
  readingOrder?: "none" | "numbered" | "sequence" | ChapterMenuOrder;
  menuKind?: ChapterAiPage["kind"];
  layout?: {
    cells: ChapterCandidateDto[];
    orders: Record<ChapterMenuOrder, number[]>;
  } | null;
  warnings: string[];
}

/** PaddleOCR 单个模型文件状态（`chapter_ocr_engine_status`）。 */
export interface PaddleModelFileDto {
  /** 相对名（如 `PP-OCRv6_small_det/inference.onnx`）。 */
  name: string;
  /** 下载 URL（UI 可展示来源；安装命令不使用前端 URL）。 */
  url: string;
  /** 预期字节数。 */
  expectedBytes: number;
  /** 文件是否存在（普通文件）。 */
  present: boolean;
  /** 是否存在且通过大小/魔数/标记校验。 */
  valid: boolean;
}

/**
 * `chapter_ocr_engine_status` 返回（**只读本地，不联网**）。
 *
 * `available=false` 时 `missingFiles`/`invalidFiles` 给出原因；`expectedDownloadBytes`
 * 为 4 个文件之和（约 31 MB），UI 只展示，绝不由前端自行下载。
 */
export interface PaddleOcrStatusDto {
  compiledIn?: boolean;
  windowsOcrSupported?: boolean;
  /** 恒为 `"paddle"`。 */
  engine: string;
  /** 4 个模型文件是否全部就绪（auto 引擎会优先使用 Paddle）。 */
  available: boolean;
  /** 模型版本（`PP-OCRv6_small`）。 */
  version: string;
  /** 实际解析/计划的模型根目录。 */
  modelDir: string | null;
  /** 安装命令的落盘根目录。 */
  installDir: string;
  /** 来源：`override` / `user` / `portable`。 */
  source: string;
  /** 缺失（不存在）的文件名列表。 */
  missingFiles: string[];
  /** 存在但校验失败（大小/魔数/YAML 标记）的文件名列表。 */
  invalidFiles: string[];
  /** 预计下载大小（4 个文件之和，字节）。 */
  expectedDownloadBytes: number;
  /** 当前已存在的模型文件字节数（不含缺失/损坏内容）。 */
  installedBytes: number;
  /** 逐文件状态。 */
  files: PaddleModelFileDto[];
  /** 中文说明（为什么不可用/覆盖配置是否生效）。 */
  detail: string;
}

/** 安装成功后单个文件记录。 */
export interface PaddleInstalledFileDto {
  name: string;
  bytes: number;
  /** 小写 hex SHA256（下载器流式计算；审计用）。 */
  sha256: string;
}

/** `chapter_ocr_install_models` 返回（用户显式下载/安装 4 个模型文件）。 */
export interface PaddleOcrInstallDto {
  installed: boolean;
  version: string;
  modelDir: string;
  /** 实际写入的总字节数。 */
  bytes: number;
  elapsedMs: number;
  files: PaddleInstalledFileDto[];
  /** 可直接展示的中文消息。 */
  message: string;
}

/** `chapter_apply` 的章节输入（UI 把 scan 的 startNs 与编辑后的 name 合并传入）。 */
export interface ChapterApplyInputDto {
  name: string;
  startNs: number;
}

/** `chapter_apply` 返回（mkvpropedit 写入结果）。 */
export interface ChapterApplyDto {
  mkvPath: string;
  toolPath: string;
  /** 工具来源（`mkvtoolnix` / `system` / …，后端稳定值）。 */
  toolSource: string;
  chaptersWritten: number;
  xmlBytes: number;
  firstStartNs: number;
  lastStartNs: number;
  stdoutExcerpt: string;
  /** 可直接展示的中文消息。 */
  message: string;
}

/**
 * `chapter_tool_status` 只读检测。写章节看 available，普通拆分看 mkvmergeAvailable。
 * 仅处理内嵌 FLAC 时才需要额外工具。旧后端省略的状态视为未知。
 */
export interface ChapterToolStatusDto {
  /** 用户指定的工具目录，失效时仍保留，以便恢复自动查找。 */
  configuredDirectory?: string | null;
  available: boolean;
  toolPath: string | null;
  toolSource: string | null;
  toolSourceLabel: string | null;
  /** Wave A：mkvmerge 是否可用（无损分割 MKV 用；旧后端省略此字段）。 */
  mkvmergeAvailable?: boolean;
  /** mkvmerge.exe 绝对路径（不可用为 null/省略）。 */
  mkvmergePath?: string | null;
  /** mkvmerge 来源稳定值（`mkvtoolnix` / `system` / …）。 */
  mkvmergeSource?: string | null;
  /** mkvmerge 来源中文标签。 */
  mkvmergeSourceLabel?: string | null;
  /** 只接受与实际使用的 mkvmerge 位于同一目录的 mkvextract。 */
  mkvextractAvailable?: boolean;
  mkvextractPath?: string | null;
  flacAvailable?: boolean;
  flacPath?: string | null;
  downloadUrl: string;
  message: string;
}

/* ─── MPLS 无损分割 MKV（`chapter_mkv_split`；Wave A）──────────────────── */

/**
 * 一段要无损封装到目标 MKV 的时间范围。默认使用扫描边界，允许在已读时长内
 * 手动调整拆分计划。`endNs === null` 表示到文件结尾。
 */
export interface SplitRangeInputDto {
  startNs: number;
  endNs: number | null;
}

/** 一个目标 MKV：输出文件名 + 一到多段无损拷贝范围（合并 PlayItem 时可能多段）。 */
export interface SplitSegmentInputDto {
  fileName: string;
  ranges: SplitRangeInputDto[];
}

/** `chapter_mkv_split` 入参（文件名相对 `outputDir`）。 */
export interface MkvSplitRequestDto {
  sourceMkv: string;
  outputDir: string;
  segments: SplitSegmentInputDto[];
  totalDurationNs?: number | null;
  overwrite?: boolean;
  /** 缺省开启。明确传 false 可按原轨无重叠拆分。 */
  trueHdPreroll?: boolean;
}

/** 单个已导出的 MKV 文件。 */
export interface MkvSplitOutputFileDto {
  /** 0 基输出顺序（与请求 `segments` 顺序一致）。 */
  index: number;
  fileName: string;
  path: string;
  sizeBytes: number;
  startNs: number;
  endNs: number | null;
  /** 源文件切分计划时长，可能与关键帧对齐后的成品不同。 */
  durationNs: number | null;
  /** 导出文件头中的时长。旧后端或没有有效时长时省略。 */
  measuredDurationNs?: number;
  /** 为 TrueHD 起音共同平移各轨道的时长，按封装器的毫秒刻度取整。 */
  trueHdLeadNs?: number;
  /** VLC 专用的起播位置。mpv 直接读取 MKV 内的丢弃标记。 */
  vlcStartNs?: number;
}

/** `chapter_mkv_split` 结果。轨道计数指实际重建的轨道，并非输出文件数。 */
export interface MkvSplitResultDto {
  jobId: string;
  sourceMkv: string;
  outputDir: string;
  toolPath: string;
  toolSource: string;
  /** 实际传给 mkvmerge 的 `--split parts:` 规格（诊断可复制）。 */
  partsSpec: string;
  outputs: MkvSplitOutputFileDto[];
  /** 仅有实际预读时生成，不参与剧集编号和资料匹配。 */
  vlcPlaylistPath?: string;
  flacTrackCount?: number;
  subtitleTrackCount?: number;
  /** 分割过程中的非致命警告（mkvmerge 退出码 1 等）。 */
  warnings: string[];
  elapsedMs: number;
  message: string;
}

/** `listen("mkvsplit://progress")` payload。 */
export interface MkvSplitProgressDto {
  jobId: string;
  phase: "preparing" | "analyzing" | "extracting" | "splitting" | "audio" | "subtitles"
    | "remuxing" | "verifying" | "finalizing" | "done" | "cancelled" | "error" | string;
  /** 0..100。 */
  percent: number;
  message: string;
}

/* ════════════════════════════════════════════════════════════════════════
 * R79/R81：MakeMKV 全 CLI 能力（§19：隐藏 list / backup / f / reg / raw /
 * 全局开关 / source 扩展）
 *
 * 前端类型对应后端序列化字段（camelCase）；
 * 所有字段均来自后端，前端不推断/伪造。
 * ════════════════════════════════════════════════════════════════════════ */

/** 全局开关默认值（`makemkv_cli_settings_get/set`；`null` = 不追加该开关）。 */
export interface MakemkvCliSettings {
  /** `--cache=<MB>`（1–4096；null = 用命令产品缺省：info 128 / mkv 1024 / backup 128）。 */
  cacheMb: number | null;
  /** `--minlength=<秒>`（0–86400；null = 不追加）。 */
  minlength: number | null;
  /** `--directio=true|false`。 */
  directio: boolean | null;
  /** `--noscan`（产品缺省 true）。 */
  noscan: boolean | null;
  /** `null` = 不追加；`""` = 只启用 `--debug`；其它 = `--debug=<path>`。 */
  debug: string | null;
  /** `--upnp=true|false`（流媒体服务器，默认关闭）。 */
  upnp: boolean | null;
  /** `--bindip=<addr>`（IPv4/IPv6 字面量）。 */
  bindIp: string | null;
  /** `--bindport=<port>`（1–65535）。 */
  bindPort: number | null;
  /** 备份默认 `--decrypt`。 */
  decrypt: boolean | null;
}

/** `makemkv_cli_settings_get/set` 返回。 */
export interface MakemkvCliSettingsResultDto {
  settings: MakemkvCliSettings;
  /** 持久化文件路径（根目录不可用为空串）。 */
  settingsPath: string;
  /** 读取/保存警告（损坏文件回退默认值等；成功为 null）。 */
  warning: string | null;
}

/** 隐藏 `list`（`makemkv_cli_drives`）的单个驱动器。 */
export interface MakemkvCliDriveDto {
  /** MakeMKV disc index（`disc:<index>`）。 */
  index: number;
  /** `DRV.visible` 原始值（0 空 / 1 托盘开 / 2 有盘 / 3 加载中 / 256 不存在）。 */
  visible: number;
  /** `DRV.enabled` 原始值（实机常见 999）。 */
  enabled: number;
  /** `DRV.flags` 原始值（媒体/加密位掩码）。 */
  flags: number;
  /** 驱动器名（厂商/型号/固件，可能带盘位前缀）。 */
  driveName: string;
  /** 盘名/卷标（空托盘为空串）。 */
  discName: string;
  /** 盘符（可解析时大写字母，如 `F`；无盘符设备为 null）。 */
  driveLetter: string | null;
  /** 第 7 字段原始设备路径（Windows 实测 `F:`）。 */
  devicePath: string | null;
  hasDisc: boolean;
  /** 媒体类型：`cd` / `dvd` / `blu_ray` / `unknown`。 */
  mediaKind: "cd" | "dvd" | "blu_ray" | "unknown" | string;
  /** 盘位状态标签。 */
  visibleLabel: "empty" | "tray_open" | "loaded" | "loading" | "not_attached" | "unknown" | string;
  /** 原始 `DRV:` 行（未改写；诊断/复制反馈用）。 */
  raw: string;
}

/** `makemkv_cli_drives` 返回：`-r list` 的解析结果。 */
export interface MakemkvCliDrivesDto {
  drives: MakemkvCliDriveDto[];
  parsedLines: number;
  unknownLines: number;
  lastUnknown: string | null;
  exitCode: number | null;
  elapsedMs: number;
  robot: boolean;
}

/** `makemkv_firmware_run` 请求（`f` 透传；`confirmRisk` 必须 true）。 */
export interface MakemkvFirmwareRequestDto {
  /** **必须 true**：用户已二次确认固件操作风险。 */
  confirmRisk: boolean;
  /** 盘符（`F`/`F:` → `-d F:`）或原始设备名；`command=list` 时不接受。 */
  drive?: string | null;
  /** `-n/--no-drive`（与 `drive` 互斥）。 */
  noDrive?: boolean | null;
  /** `list` / `info` / `version` / `tips` / 任意 SDF 子命令。 */
  command: string;
  /** 仅 `command=tips`：`--tips=<addr>`；null = `--tips`。 */
  tipsAddr?: string | null;
  /** `-i <PATH>`（可多个）。 */
  inputFiles?: string[] | null;
  /** `-o <PATH>`。 */
  outputDir?: string | null;
  /** `-v`。 */
  verbose?: boolean | null;
  /** `--all-yes`。 */
  allYes?: boolean | null;
  /** 追加位置参数（动作/子命令后原样追加）。 */
  extraArgs?: string[] | null;
  /** 超时（毫秒；默认 60000，钳制 5000–1800000）。 */
  timeoutMs?: number | null;
}

/** `f`/`reg`/`raw` 原样执行结果。 */
export interface MakemkvCliRawResultDto {
  /** 本次运行 id（取消/诊断用）。 */
  jobId: string;
  /** `firmware` / `reg` / `raw`。 */
  kind: MakemkvCliRawKind | string;
  /** 完整 argv（argv[0] = 解析出的 makemkvcon 绝对路径）。 */
  argv: string[];
  /** 单行命令（简单引号，不是 shell 转义）。 */
  commandLine: string;
  /** stdout（按行拼接；合计上限 4 MiB，超限 truncated=true）。 */
  stdout: string;
  stderr: string;
  exitCode: number | null;
  outcome: MakemkvCliRawOutcome | string;
  timedOut: boolean;
  cancelled: boolean;
  elapsedMs: number;
  truncated: boolean;
  killUnconfirmed: boolean;
}

/** 原样命令结束方式（超时/取消不 reject，用 outcome 判别）。 */
export type MakemkvCliRawOutcome = "completed" | "timedOut" | "cancelled";

/** 原样命令类别。 */
export type MakemkvCliRawKind = "firmware" | "reg" | "raw";

/* ─── R130：MakeMKV CLI 驱动器详情（f -l + f -d <drive> --info）──────────── */

/** `f -l` 的单个驱动器（字段缺失为 null，不补造）。 */
export interface MakemkvDriveListEntryDto {
  /** 条目序号（`00:` → 0）。 */
  index: number;
  /** 设备路径（真机 `\Device\CdRom0`）。 */
  devicePath: string;
  /** 盘符（可解析时大写字母，如 `F`）。 */
  driveLetter: string | null;
  /** 原始 ID 行（`PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001`）。 */
  rawId: string;
  /** 厂商（ID 行解析；无法解析为 null）。 */
  vendor: string | null;
  /** 型号（如 `BD-RW BDR-211M`）。 */
  product: string | null;
  /** 固件版本（ID 行解析；如 `1.53`）。 */
  firmware: string | null;
  /** 序列号（ID 行解析；如 `FAKE00000001`）。 */
  serial: string | null;
}

/** `--info` 解析出的单个 SDF 字段（含未知 code）。 */
export interface MakemkvDriveSdfFieldDto {
  /** 段：`driveSpecific` / `identification`。 */
  section: string;
  /** SDF code（如 8001）。 */
  code: number;
  /** 字段名（如 `Drive platform`）。 */
  name: string;
  /** 原样值（可能含空格/Unicode）。 */
  value: string;
}

/** `f -d <drive> --info` 解析结果（全可选：输出未包含 = null，不猜测）。 */
export interface MakemkvDriveSdfInfoDto {
  /** `SDF.bin version: 0x00A6` 的版本串。 */
  sdfBinVersion: string | null;
  driveToolSdfPresent: boolean;
  driveSpecificSdfPresent: boolean;
  identificationSdfPresent: boolean;
  libredriveInfoPresent: boolean;
  /** `[Identification SDF] 8013:Status`：光驱实际 LibreDrive 状态原文。 */
  status: string | null;
  /** `[Drive Specific SDF] 8013:Status`：启用模板状态（不代表实际状态）。 */
  templateStatus: string | null;
  drivePlatform: string | null;
  firmwareName: string | null;
  firmwareType: string | null;
  firmwareVersion: string | null;
  /** `8005:DVD all regions`。 */
  dvdAllRegions: boolean | null;
  /** `8006:BD raw data read`。 */
  bdRawDataRead: boolean | null;
  /** `8007:BD raw metadata read`。 */
  bdRawMetadataRead: boolean | null;
  /** `8009:Unrestricted read speed`。 */
  unrestrictedReadSpeed: boolean | null;
  /** `[Drive Specific SDF] Embedded Status Message:` 模板原文。 */
  statusMessage: string | null;
  /** 状态消息模板参数（真机 `02.1` / `326AC8980CA3`）。 */
  statusMessageArgs: string[];
  /** `[Identification SDF] Drive autodetect string:` 原文。 */
  autodetectString: string | null;
  /** 全部解析出的信息段字段（含未知 code）。 */
  fields: MakemkvDriveSdfFieldDto[];
}

/** CLI 未提供（MakeMKV GUI 内部）的字段（UI 必须逐项如实展示）。 */
export interface MakemkvUnavailableFieldDto {
  /** 稳定 id（`highestAacsVersion` 等）。 */
  id: string;
  /** 标签（可直接展示）。 */
  label: string;
  /** 原因（固定 `CLI 未提供（MakeMKV GUI 内部）`）。 */
  reason: string;
}

/** `makemkv_drive_details` 返回（只读 f -l + f --info）。 */
export interface MakemkvDriveDetailsDto {
  /** 本次运行 id（`mkvcli-driveDetails-*`）。 */
  jobId: string;
  /** 归一化后的选中驱动器（如 `F:`；仅列列表时为 null）。 */
  selectedDrive: string | null;
  /** `f -l` 解析出的驱动器。 */
  drives: MakemkvDriveListEntryDto[];
  /** `--info` 解析结果（未请求驱动器为 null）。 */
  info: MakemkvDriveSdfInfoDto | null;
  /** `f -l` 原始 stdout（可复制反馈）。 */
  listRawText: string;
  listStderr: string;
  listExitCode: number | null;
  /** `f -d <drive> --info` 原始 stdout；未请求驱动器为空串。 */
  rawText: string;
  rawStderr: string;
  infoExitCode: number | null;
  /** `completed` / `timedOut` / `cancelled` / `notRequested`。 */
  infoOutcome: MakemkvCliRawOutcome | "notRequested" | string;
  timedOut: boolean;
  cancelled: boolean;
  elapsedMs: number;
  listElapsedMs: number;
  infoElapsedMs: number | null;
  truncated: boolean;
  killUnconfirmed: boolean;
  /** **CLI 未提供**的 GUI-only 字段（UI 必须逐项如实展示，不得猜测）。 */
  unavailable: MakemkvUnavailableFieldDto[];
}

/** R132：标准 SCSI 只读查询中的 INQUIRY 视图。 */
export interface StandardInquiryViewDto {
  peripheral: number;
  vendor: string;
  product: string;
  revision: string;
  /** INQUIRY[36..] 厂商自定义区（Pioneer 为固件日期 ASCII，不是序列号）。 */
  vendorSpecific: string | null;
  displayName: string;
  isOptical: boolean;
}

/** R132：AACS feature 0x010D（总线加密标识符；**不含** Highest AACS）。 */
export interface StandardAacsFeatureDto {
  /** 描述符 additional length（报告要求 == 4）。 */
  additionalLength: number;
  /** 描述符原始 HEX（`010D080413010101`）。 */
  descriptorHex: string;
  /** `Data[4]`：总线加密标识符（真机 0x13）。 */
  busEncryptionFlags: number | null;
  /** `Data[4] & 0x02`（BEC）。 */
  busEncryptionCapable: boolean | null;
}

/** R132：SCSI 命令的降级/诊断说明（失败项必有一条）。 */
export interface StandardNoteDto {
  code: string;
  message: string;
}

/** R132：SCSI 原始响应 HEX（只读命令；供复制/诊断）。 */
export interface StandardRawDumpsDto {
  inquiryHex: string;
  getConfigurationHex: string;
  discInformationHex: string;
  readCapacityHex: string;
  aacsFeatureHex: string;
}

/** R132：READ DISC STRUCTURE format 0x83（AACS MKB）尝试结果（仅诊断）。 */
export interface StandardMkbFromDriveDto {
  /** `ok` / `unsupported` / `error`。 */
  status: string;
  version: number | null;
  scsiStatus: string | null;
  sense: string | null;
  message: string | null;
}

/** R132：READ(10) LBA 32×16 的 UDF VDS 解析结果。 */
export interface StandardUdfDescriptorDto {
  lba: number;
  blocks: number;
  pvdFound: boolean;
  lvdFound: boolean;
  /** PVD+376 Recording Date/Time（`YYYY-MM-DD HH:MM:SS`，UDF 本地时间）。 */
  recordingTimestamp: string | null;
  recordingTimestampHex: string | null;
  /** LVD+84 完整卷标。 */
  volumeLabel: string | null;
  /** PVD+24 卷标（最多 31 字符，可能被截断）。 */
  pvdVolumeIdentifier: string | null;
}

/** R132：标准 SCSI/MMC 只读查询结果（helper `query_standard`）。 */
export interface StandardScsiInfoDto {
  /** 来源（固定 `SCSI`）。 */
  source: "SCSI";
  drive: string;
  devicePath: string;
  inquiry: StandardInquiryViewDto;
  serial: string | null;
  serialSource: string | null;
  firmwareVersion: string | null;
  firmwareDate: string | null;
  /** `SCSI GET CONFIG feature 0x010C` / `SCSI INQUIRY vendor-specific`。 */
  firmwareDateSource: string | null;
  aacs: StandardAacsFeatureDto | null;
  currentProfile: number | null;
  currentProfileName: string | null;
  discType: string | null;
  discTypeIdentifier: string | null;
  discTypeCode: number | null;
  layerCount: number | null;
  capacityBytes: number | null;
  lastLba: number | null;
  blockLength: number | null;
  /** MakeMKV GUI 同款容量标签（如 `93.21 Gb`）。 */
  guiSizeLabel: string | null;
  udf: StandardUdfDescriptorDto | null;
  mkbFromDrive: StandardMkbFromDriveDto | null;
  raw: StandardRawDumpsDto;
  notes: StandardNoteDto[];
}

/** R132：`AACS/Content000.cer` 前 68 字节解析。 */
export interface StandardContentCertDto {
  source: string;
  path: string;
  headerHex: string;
  /** 光盘总线加密标识符（`Data[1]`，真机 0x80）。 */
  busEncryptionFlags: number;
  category: number;
  categoryLabel: string | null;
}

/** R132：`MKB_RO.inf` 头解析（source 固定 `MKB`）。 */
export interface StandardMkbDto {
  source: string;
  path: string;
  fileSize: number;
  /** MKB version（bytes 8..11 BE；真机 77）。 */
  version: number;
  protectionVersionByte: number;
  /** `AACS2.0`（bytes[5]==0x14）或 null（未校准）。 */
  aacsProtectionVersion: string | null;
  headerHex: string;
  contentCert: StandardContentCertDto | null;
  /** GUI 同款保护串（如 `AACS2.0/C v77`）。 */
  protection: string | null;
}

/** R132：UDF 组（SCSI PVD/LVD 优先 + Windows UDF 卷回退）。 */
export interface StandardUdfDto {
  source: string;
  volumeLabel: string | null;
  volumeLabelSource: string | null;
  recordingTimestamp: string | null;
  timestampSource: string | null;
  recordingTimestampHex: string | null;
  fileSystem: string | null;
  rootCreationTimeUtc: string | null;
  /** UDF 可见卷空间（`GetDiskFreeSpaceExW`；**不是** 93.21 Gb 原始容量）。 */
  volumeTotalBytes: number | null;
  volumeTotalBytesSource: string;
  method: string;
  pvdFound: boolean | null;
  lvdFound: boolean | null;
  readLba: number | null;
  readBlocks: number | null;
}

/** R132：Highest AACS（AACS 引擎/MKB 当前值，**不是**光驱硬件能力）。 */
export interface StandardHighestAacsDto {
  value: number | null;
  source: string;
  note: string;
}

/** R132：仍为 Unknown 的标准字段（逐项原因）。 */
export interface StandardUnknownDto {
  id: string;
  label: string;
  reason: string;
}

/** R132：`drive_standard_info` 返回（标准 SCSI/MKB/UDF；只读）。 */
export interface DriveStandardInfoDto {
  drive: string;
  queriedAt: string;
  scsi: StandardScsiInfoDto | null;
  scsiError: DriveHelperErrorDto | null;
  mkb: StandardMkbDto | null;
  mkbError: string | null;
  udf: StandardUdfDto | null;
  udfError: string | null;
  highestAacs: StandardHighestAacsDto;
  unknown: StandardUnknownDto[];
}

/** R135：SEND DIAGNOSTIC(6) 自检状态稳定 token（UI 按 token 分流）。 */
export type DriveSelfTestStatus =
  | "GOOD"
  | "SELF_TEST_UNSUPPORTED"
  | "SELF_TEST_FAILED"
  | "SELF_TEST_BUSY"
  | "SELF_TEST_TIMEOUT"
  | "SELF_TEST_NOT_READY"
  | "SELF_TEST_UNIT_ATTENTION"
  | "NOT_OPTICAL_DRIVE"
  | "CANCELLED"
  | "ERROR";

/** R135：自检前的 INQUIRY 身份（非光驱时也返回）。 */
export interface DriveSelfTestInquiryDto {
  vendor: string;
  model: string;
  revision: string;
  displayName: string;
  isOptical: boolean;
}

/** R135：自检原始证据（HEX；可复制）。 */
export interface DriveSelfTestRawDto {
  inquiryHex: string;
  /** 发送的 CDB（空格分隔，如 `1D 04 00 00 00 00`）。 */
  sendDiagnosticCdb: string;
  /** CHECK CONDITION 时 SPTI Sense（32B HEX）；无则 null。 */
  sendDiagnosticSenseHex: string | null;
  requestSenseHex: string | null;
}

/** R135：一条自检诊断说明（重试/轮询/降级，不静默）。 */
export interface DriveSelfTestNoteDto {
  code: string;
  message: string;
}

/**
 * R135：`drive_self_test` 返回（SCSI 自检；只读诊断，不写 NV/固件）。
 *
 * - `supported`：`true`=明确支持，`false`=明确不支持（`ILLEGAL REQUEST` 等**正常分支**），
 *   `null`=本次未能判定（忙/超时/未就绪/helper 不可用/取消）——**不得把 null 当不支持**；
 * - `error`：helper/租约层错误（`UAC_CANCELLED` / `HELPER_NOT_RUNNING` / `DRIVE_BUSY` /
 *   `TIMEOUT`…）；null = helper 正常返回（含“不支持自检”）。
 */
export interface DriveSelfTestDto {
  drive: string;
  devicePath: string;
  supported: boolean | null;
  status: DriveSelfTestStatus;
  statusLabel: string;
  senseKey: number | null;
  /** `0x05/0x24/0x00` 形式；无 Sense 为 null。 */
  senseCode: string | null;
  scsiStatus: number | null;
  elapsedMs: number;
  timeoutSeconds: number;
  inquiry: DriveSelfTestInquiryDto | null;
  raw: DriveSelfTestRawDto;
  message: string;
  notes: DriveSelfTestNoteDto[];
  error: DriveHelperErrorDto | null;
}


/** `makemkvbackup://event` 阶段（终态：done/failed/cancelled）。 */
export type MakemkvBackupPhase =
  | "starting"
  | "backup"
  | "hk"
  | "warning"
  | "done"
  | "failed"
  | "cancelled";

/** `listen("makemkvbackup://event")` 的 payload。 */
export interface MakemkvBackupEventDto {
  jobId: string;
  phase: MakemkvBackupPhase;
  /** 0..100（终态成功固定 100）。 */
  percent: number;
  /** backup 的 robot 输出不提供字节总数：恒 null（保留字段）。 */
  bytes: number | null;
  /** 中文说明（可直接展示）。 */
  message: string;
  /** 终态且成功。 */
  done: boolean;
  /** 终态且失败/取消。 */
  failed: boolean;
  /** 终态错误码（无方括号，如 `MAKEMKV_EXIT_FAILED`）。 */
  errorCode: string | null;
  errorMessage: string | null;
  hkStalled: boolean;
  stalled: boolean;
  stallKind: "hk" | "generic" | null;
  stalledSeconds: number | null;
  /** UTC ISO-8601。 */
  at: string;
}

/** `makemkv_backup_start` 请求。 */
export interface MakemkvBackupRequestDto {
  /** R79 来源种类（与 `drive`/`isoPath`/`filePath` 互斥）。 */
  sourceKind?: BdSourceKind;
  /** R79 来源值（disc=盘符或 index；iso/file=绝对路径；dev=设备名）。 */
  path?: string;
  /** 旧字段：物理光驱盘符（继续兼容；新 UI 用 sourceKind/path）。 */
  drive?: string | null;
  /** 旧字段：ISO 绝对路径。 */
  isoPath?: string | null;
  /** 旧字段：BDMV/VIDEO_TS 目录绝对路径。 */
  filePath?: string | null;
  /** 备份目标目录绝对路径（后端创建；已存在则沿用）。 */
  destination: string;
  /** `--decrypt`（null/省略 = 请求默认 > 全局设置 > 产品缺省 false）。 */
  decrypt?: boolean | null;
  /** `--cache`（MB）。 */
  cacheMb?: number | null;
  /** `--directio=true|false`。 */
  directio?: boolean | null;
  /** `--noscan`。 */
  noscan?: boolean | null;
  /** `--debug[=file]`。 */
  debug?: string | null;
  /** `--upnp=true|false`。 */
  upnp?: boolean | null;
  /** `--bindip=<addr>`。 */
  bindIp?: string | null;
  /** `--bindport=<port>`。 */
  bindPort?: number | null;
  /** 停滞阈值（秒，默认 35；钳制 30–45）。 */
  hkStallSeconds?: number | null;
  /** 停滞硬失败超时（秒，默认 120；0 = 只标记不 kill；钳制 ≥60）。 */
  hkAbortSeconds?: number | null;
}

/** `makemkv_backup_start` 返回。 */
export interface MakemkvBackupStartedDto {
  jobId: string;
  /** 物理盘/dev 可解析盘符时大写字母；iso/file/disc index 为 null。 */
  drive: string | null;
  /** 实际 robot source（`disc:0` / `dev:F:` / `iso:…` / `file:…`）。 */
  source: string;
  destination: string;
  decrypt: boolean;
  /** UTC ISO-8601。 */
  startedAt: string;
}

/** 备份目标目录里的一个条目（产物/残留）。 */
export interface MakemkvBackupEntryDto {
  path: string;
  kind: "file" | "dir" | string;
}

/** 备份失败信息（稳定错误码 + 中文说明 + HK 指引）。 */
export interface MakemkvBackupErrorDto {
  /** 稳定错误码（无方括号）。 */
  code: string;
  message: string;
  hkStalled: boolean;
  /** 产品提示/workaround 指引（应用不会自行改 hosts/网络）。 */
  guidance: string | null;
  /** 手动 hosts fail-fast 片段（供复制，绝不自动应用）。 */
  workaroundHosts: string | null;
}

/** 备份结果（成功/失败/取消都填充）。 */
export interface MakemkvBackupResultDto {
  status: "success" | "failed" | "cancelled" | string;
  destination: string;
  /** 运行前目标目录是否已存在。 */
  destinationExistedBefore: boolean;
  /** 本次新建/变化的顶层条目（成功 = 产物）。 */
  createdEntries: MakemkvBackupEntryDto[];
  /** **未自动删除**的未完成/部分产物（失败/取消时 = 变化条目；成功为空）。 */
  retainedPartials: MakemkvBackupEntryDto[];
  warnings: string[];
  hk: BdHkDownloadDto;
  elapsedMs: number;
  exitCode: number | null;
}

/** 最近一次结束的备份任务。 */
export interface MakemkvBackupLastJobDto {
  jobId: string;
  drive: string | null;
  source: string;
  destination: string;
  decrypt: boolean;
  startedAt: string;
  finishedAt: string;
  /** `result.status === "success"`。 */
  ok: boolean;
  error: MakemkvBackupErrorDto | null;
  result: MakemkvBackupResultDto | null;
}

/** 活动备份任务快照（`makemkv_backup_status.active`）。 */
export interface MakemkvBackupActiveDto {
  jobId: string;
  drive: string | null;
  source: string;
  destination: string;
  decrypt: boolean;
  phase: MakemkvBackupPhase | string;
  percent: number;
  message: string;
  hkStalled: boolean;
  stalled: boolean;
  stallKind: string | null;
  stalledSeconds: number | null;
  startedAt: string;
}

/** `makemkv_backup_status` 返回：活动任务 + 最近结束任务。 */
export interface MakemkvBackupJobStatusDto {
  active: MakemkvBackupActiveDto | null;
  last: MakemkvBackupLastJobDto | null;
}

/* ─── R93：KEYDB / DriveOffsets 自动更新 ───────────────────────────────────── */

/** 自动更新模式（R106 默认 `auto`；用户可关闭）。 */
export type AutoUpdateMode = "off" | "notify" | "auto";

/** 单组件自动更新状态（`auto_update` 返回值）。 */
export interface AutoUpdateComponentDto {
  id: string;
  mode: AutoUpdateMode;
  lastCheckedAt: string | null;
  lastSuccessAt: string | null;
  lastError: string | null;
  lastErrorCode: string | null;
  source: string | null;
  version: string | null;
  records: number | null;
  snapshotDate: string | null;
  sha256: string | null;
  backupPath: string | null;
  installedPath: string | null;
  /** 仅提醒模式下发现更新但未安装。 */
  updateAvailable: boolean;
  /** HTTP 304：最近一次检查服务端表示未修改（未重复下载/替换）。 */
  notModified: boolean;
  /** 数据源 URL（bin 直链 / HTML 后备 / 社区库）。 */
  sourceUrl: string | null;
  /** 远程 Last-Modified / 快照标记。 */
  remoteModified: string | null;
  /** 原始 HTML 快照路径（HTML 后备解析时保留）。 */
  htmlSnapshot: string | null;
  message: string | null;
  /** 是否已到检查间隔。 */
  due: boolean;
  /** R106：`.MakeMKV` 兜底同步开关（仅 KEYDB）。 */
  makemkvSyncEnabled: boolean;
  /** R106：最近一次更新的 `.MakeMKV` 同步状态（`synced`/`skipped`/`failed`/`unavailable`）。 */
  makemkvSyncStatus: string | null;
  /** R106：`.MakeMKV` 同步目标路径。 */
  makemkvSyncPath: string | null;
  /** R106：`.MakeMKV` 同步失败原因（可复制；不含文件内容）。 */
  makemkvSyncError: string | null;
}

/** 自动更新设置 + 状态（`auto_update` 的 status 字段）。 */
export interface AutoUpdateStatusDto {
  keydbMode: AutoUpdateMode;
  driveOffsetsMode: AutoUpdateMode;
  intervalSecs: number;
  /** 自定义 DriveOffsets HTTPS 镜像（null = 官方公开表）。 */
  driveOffsetsMirror: string | null;
  /** 实际生效的数据源 URL。 */
  offsetsSourceUrl: string;
  /** 官方默认数据源 URL（UI 提示）。 */
  defaultOffsetsUrl: string;
  /** 可选的间隔（秒）：24h / 7d。 */
  intervalOptions: number[];
  keydb: AutoUpdateComponentDto;
  driveOffsets: AutoUpdateComponentDto;
  storePath: string | null;
  storeError: string | null;
  /** R106：`.MakeMKV` 兜底同步开关（默认 true；KEYDB 卡片可切换）。 */
  keydbSyncMakeMkv: boolean;
  message: string;
}

/** 自动更新某组件本次结果。 */
export interface AutoUpdateComponentResultDto {
  component: string;
  action: "updated" | "available" | "failed" | string;
  message: string;
  errorCode: string | null;
  installed: boolean;
  records: number | null;
  version: string | null;
  path: string | null;
  backupPath: string | null;
  /** R106：`.MakeMKV` 兜底同步状态（仅 KEYDB；aacs 成功仍算 updated）。 */
  makemkvSyncStatus: string | null;
  /** R106：`.MakeMKV` 同步失败原因（可复制 warning）。 */
  makemkvSyncError: string | null;
}

/** 一次到期检查/强制检查的汇总。 */
export interface AutoUpdateRunSummaryDto {
  results: AutoUpdateComponentResultDto[];
  checkedAt: string | null;
  storeError: string | null;
  message: string;
}

/** 一次 DriveOffsets 更新/导入/回滚结果。 */
export interface DriveOffsetsUpdateOutcomeDto {
  path: string | null;
  records: number;
  sha256: string;
  htmlSha256: string | null;
  htmlSnapshot: string | null;
  sourceUrl: string;
  snapshotDate: string | null;
  purgedRows: number;
  skippedRows: number;
  backupPath: string | null;
  previousRecords: number | null;
  installed: boolean;
  dryRun: boolean;
  /** `accurateripPublicTable` / `officialBinImport` / `backupRestore`。 */
  source: string;
  warnings: string[];
  message: string;
}

/** `auto_update` 请求（单命令 + action）。 */
export interface AutoUpdateRequestDto {
  action: "status" | "configure" | "run" | "importOffsets" | "restoreOffsets";
  keydbMode?: AutoUpdateMode | null;
  driveOffsetsMode?: AutoUpdateMode | null;
  intervalSecs?: number | null;
  driveOffsetsMirror?: string | null;
  /** R106：KEYDB 是否兜底同步到 `%USERPROFILE%\.MakeMKV\KEYDB.cfg`（仅 configure；null/省略=保留）。 */
  keydbSyncMakeMkv?: boolean | null;
  /** run：是否忽略间隔立即检查（默认 true）。 */
  force?: boolean | null;
  /**
   * D3：run 的组件作用域（只检查/更新指定组件；null/省略 = 全部组件）。
   *
   * UI 卡片「立即检查/更新」只提交本卡组件，避免一次点击隐式更新另一个组件
   * （KEYDB 体积大、DriveOffsets 有条件 GET）。空数组会被后端拒绝。
   */
  components?: AutoUpdateComponentId[] | null;
  /** importOffsets：官方 DriveOffsets.bin 绝对路径。 */
  path?: string | null;
}

/** 自动更新可管理的组件 id（与后端 `AutoUpdateComponentResultDto.component` 一致）。 */
export type AutoUpdateComponentId = "keydb" | "driveOffsets";

/** `auto_update` 返回。 */
export interface AutoUpdateResponseDto {
  status: AutoUpdateStatusDto;
  /** 当前生效的偏移表状态（来源/记录数/日期/备份）。 */
  offsetsTable: CdOffsetsToolDto;
  run: AutoUpdateRunSummaryDto | null;
  offsetsOutcome: DriveOffsetsUpdateOutcomeDto | null;
  message: string | null;
  storeError: string | null;
}

/* ════════════════════════════════════════════════════════════════════════
 * R108：Bangumi（bgm.tv）单源刮削（BD/DVD 影视 + CD 音乐）
 *
 * 与后端 `metadata/bangumi.rs` 的 camelCase DTO 一一对应；只在用户搜索/应用时联网。
 * 封面预览受 CSP 限制（`img-src` 无远程 https）→ 后端有界下载后返回 `dataUrl`。
 * ════════════════════════════════════════════════════════════════════════ */

/** Bangumi 类型过滤（与后端 `BgmTypeFilter` 一致）。 */
export type BgmTypeFilter = "all" | "anime" | "movie" | "music";

/** 条目封面各尺寸 URL（来自 API `images`）。 */
export interface BgmImagesDto {
  large: string | null;
  common: string | null;
  medium: string | null;
  small: string | null;
  grid: string | null;
}

/** Bangumi 标签。 */
export interface BgmTagDto {
  name: string;
  count: number;
}

/** infobox 扁平键值（如 `导演` / `别名/英文名`）。 */
export interface BgmInfoboxEntryDto {
  key: string;
  value: string;
}

/** 音乐曲目（Bangumi 章节 type=0）。 */
export interface BgmTrackDto {
  disc: number | null;
  number: number;
  title: string;
  titleCn: string | null;
  durationSeconds: number | null;
  episodeId: number | null;
  episodeType: number;
}

/** 封面预览/缓存结果（`dataUrl` 供 CSP 下 `<img>` 展示）。 */
export interface BgmCoverDto {
  /** `fetched` / `noCover` / `failed` / `skipped` / `notRequested`。 */
  status: string;
  dataUrl: string | null;
  cachePath: string | null;
  url: string | null;
  mime: string | null;
  bytes: number | null;
  width: number | null;
  height: number | null;
  message: string | null;
}

/** Bangumi 条目（搜索结果与详情共用；详情含 infobox/曲目/派生字段）。 */
export interface BgmSubjectDto {
  id: number;
  subjectType: number;
  typeLabel: string;
  name: string;
  nameCn: string | null;
  displayName: string;
  date: string | null;
  year: number | null;
  platform: string | null;
  summary: string | null;
  images: BgmImagesDto;
  coverUrl: string | null;
  score: number | null;
  rank: number | null;
  ratingTotal: number | null;
  tags: BgmTagDto[];
  eps: number | null;
  totalEpisodes: number | null;
  nsfw: boolean;
  subjectUrl: string;
  infobox: BgmInfoboxEntryDto[];
  tracks: BgmTrackDto[];
  /** 音乐：infobox「艺术家」；影视：infobox「导演」。 */
  artist: string | null;
  /** 音乐：发行方/录音；影视：制作/出品/动画制作。 */
  label: string | null;
  /** 音乐 infobox「番号」（**不是** CUE CATALOG 的 UPC/EAN）。 */
  catalogNumber: string | null;
  runtimeMinutes: number | null;
  genres: string[];
  directors: string[];
  writers: string[];
  actors: string[];
  studios: string[];
  cover: BgmCoverDto | null;
}

/** `bgm_search` 返回（空结果不是错误）。 */
export interface BgmSearchDto {
  keyword: string;
  typeFilter: string;
  typeFilterLabel: string;
  subjectTypes: number[];
  total: number;
  items: BgmSubjectDto[];
  source: string;
  sourceLabel: string;
  attribution: string;
  fromCache: boolean;
  cacheAgeSeconds: number | null;
  warnings: string[];
  fetchedAt: string;
}

/** `bgm_episodes` 返回（影视条目的各集标题；用于拆集后一键填写分集标题）。 */
export interface BgmEpisodesReportDto {
  subjectId: number;
  episodes: BgmTrackDto[];
  total: number;
  fromCache: boolean;
  warnings: string[];
  source: string;
  attribution: string;
}

/** `bgm_subject` 返回（条目详情 + 音乐曲目表 + 封面预览）。 */
export interface BgmSubjectReportDto {
  subject: BgmSubjectDto;
  source: string;
  sourceLabel: string;
  attribution: string;
  fromCache: boolean;
  cacheAgeSeconds: number | null;
  warnings: string[];
  fetchedAt: string;
}

/** `bgm_write_sidecar` 返回（BD/DVD 写 NFO/JSON/poster；CD 仅缓存封面）。 */
export interface BgmSidecarDto {
  subjectId: number;
  /** `sidecar`（BD/DVD）或 `coverOnly`（CD）。 */
  mode: string;
  outputPath: string | null;
  nfoPath: string | null;
  jsonPath: string | null;
  cover: BgmCoverDto;
  written: string[];
  overwritten: string[];
  warnings: string[];
  attribution: string;
  doneAt: string;
}
/* ════════════════════════════════════════════════════════════════════════
 * R136：TMDB 影视元数据刮削（BD/DVD）
 *
 * 与后端 `video_meta/tmdb.rs` 的 camelCase DTO 一一对应；只在用户搜索/应用时联网。
 * 密钥由后端用 Windows DPAPI 加密保存在本机，设置 DTO 只回传 `apiKeyConfigured`
 * （绝不回传明文）；海报预览受 CSP 限制（`img-src` 无远程 https）→ 后端有界下载后
 * 返回 `dataUrl`。数据来源：TMDB；本项目未获 TMDB 认可或认证。
 * ════════════════════════════════════════════════════════════════════════ */

/** 封面预览/缓存结果（`dataUrl` 供 CSP 下 `<img>` 展示）。 */
export interface TmdbCoverDto {
  /** `fetched` / `noCover` / `failed` / `skipped` / `notRequested`。 */
  status: string;
  dataUrl: string | null;
  cachePath: string | null;
  url: string | null;
  mime: string | null;
  bytes: number | null;
  width: number | null;
  height: number | null;
  message: string | null;
}

/** 搜索结果条目（TMDB `/search/movie`）。 */
export interface TmdbSearchItemDto {
  id: number;
  title: string;
  originalTitle: string;
  releaseDate: string | null;
  year: number | null;
  overview: string | null;
  posterPath: string | null;
  posterUrl: string | null;
  backdropPath: string | null;
  /** 评分（0–10；无评分 `null`）。 */
  score: number | null;
  voteCount: number | null;
  originalLanguage: string | null;
  adult: boolean;
  tmdbUrl: string;
  cover: TmdbCoverDto | null;
}

/** 演员（TMDB `credits.cast`）。 */
export interface TmdbActorDto {
  name: string;
  character: string | null;
  order: number | null;
}

/** 电影详情（TMDB `/movie/{id}` + `credits`）。 */
export interface TmdbMovieDto {
  id: number;
  title: string;
  originalTitle: string;
  releaseDate: string | null;
  year: number | null;
  runtimeMinutes: number | null;
  genres: string[];
  overview: string | null;
  tagline: string | null;
  posterPath: string | null;
  posterUrl: string | null;
  backdropPath: string | null;
  backdropUrl: string | null;
  score: number | null;
  voteCount: number | null;
  originalLanguage: string | null;
  imdbId: string | null;
  adult: boolean;
  status: string | null;
  homepage: string | null;
  studios: string[];
  countries: string[];
  spokenLanguages: string[];
  directors: string[];
  writers: string[];
  actors: TmdbActorDto[];
  tmdbUrl: string;
  cover: TmdbCoverDto | null;
}

/** `tmdb_search` 返回（空结果不是错误）。 */
export interface TmdbSearchDto {
  keyword: string;
  year: number | null;
  /** 生效语言（`zh-CN` 等）。 */
  language: string;
  total: number;
  items: TmdbSearchItemDto[];
  source: string;
  sourceLabel: string;
  attribution: string;
  fromCache: boolean;
  cacheAgeSeconds: number | null;
  warnings: string[];
  fetchedAt: string;
}

/** `tmdb_movie` 返回（详情 + 海报预览）。 */
export interface TmdbMovieReportDto {
  movie: TmdbMovieDto;
  source: string;
  sourceLabel: string;
  attribution: string;
  fromCache: boolean;
  cacheAgeSeconds: number | null;
  warnings: string[];
  fetchedAt: string;
}

/** `tmdb_tv_search` 结果条目（TMDB `/search/tv`）。 */
export interface TmdbTvSearchItemDto {
  id: number;
  name: string;
  originalName: string | null;
  firstAirDate: string | null;
  year: number | null;
  overview: string | null;
  voteAverage: number | null;
  url: string;
}

/** `tmdb_tv_search` 返回（空结果不是错误；仅用户点击搜索时联网）。 */
export interface TmdbTvSearchDto {
  query: string;
  language: string;
  totalResults: number;
  items: TmdbTvSearchItemDto[];
  fromCache: boolean;
  warnings: string[];
  source: string;
  attribution: string;
}

/** TMDB 剧集详情中的季摘要（`/tv/{id}` 的 `seasons`）。 */
export interface TmdbTvSeasonSummaryDto {
  seasonNumber: number;
  name: string;
  episodeCount: number;
  airDate: string | null;
}

/** `tmdb_tv_details` 返回（剧集详情 + 季列表；用于选择季度）。 */
export interface TmdbTvDetailsDto {
  id: number;
  name: string;
  originalName: string | null;
  firstAirDate: string | null;
  seasons: TmdbTvSeasonSummaryDto[];
  url: string;
  fromCache: boolean;
  warnings: string[];
  source: string;
  attribution: string;
}

/** TMDB 单集（`/tv/{id}/season/{n}` 的 `episodes`）。 */
export interface TmdbTvEpisodeDto {
  episodeNumber: number;
  seasonNumber: number;
  name: string;
  airDate: string | null;
  runtimeMinutes: number | null;
  overview: string | null;
}

/** `tmdb_tv_season` 返回（一季各集标题；用于一键填写分集标题）。 */
export interface TmdbTvSeasonDto {
  tvId: number;
  seasonNumber: number;
  name: string;
  episodes: TmdbTvEpisodeDto[];
  fromCache: boolean;
  warnings: string[];
  source: string;
  attribution: string;
}

/** 用户已核对的剧集预览。一行绑定一个实际输出，写入时不再联网。 */
export interface EpisodeNfoEntry {
  path: string;
  showTitle: string;
  season: number;
  episode: number;
  title: string;
  plot?: string | null;
  aired?: string | null;
  runtimeMinutes?: number | null;
}

/** `tmdb_apply` 返回（写入 NFO + 可选 poster；不重新封装 MKV）。 */
export interface TmdbApplyReportDto {
  movieId: number;
  outputPath: string;
  nfoPath: string;
  posterPath: string | null;
  cover: TmdbCoverDto;
  written: string[];
  overwritten: string[];
  warnings: string[];
  attribution: string;
  doneAt: string;
}

/** `tmdb_settings_get` 返回（**不回传密钥明文**）。 */
export interface TmdbSettingsDto {
  apiKeyConfigured: boolean;
  /** 当前语言（`zh-CN` 等）。 */
  language: string;
  settingsPath: string;
  warning: string | null;
  attribution: string;
  termsNote: string;
}

/** `tmdb_settings_set` 参数（省略字段 = 保持原值）。 */
export interface TmdbSettingsUpdateDto {
  /** 新密钥（`""` = 保持不变；清除请用 `clearApiKey`）。 */
  apiKey?: string | null;
  /** 显式清除已保存的密钥。 */
  clearApiKey?: boolean;
  /** 新语言（`zh-CN`/`ja`/`en-US` 等）。 */
  language?: string | null;
}

/* ─── R110：抓取页逐轨画面缩略图（disc_title_thumbnails）─────────────── */

/** 抽帧时间点预设（前端计算绝对秒数；后端只收绝对位置）。 */
export type TitleThumbnailPreset = "first" | "ten" | "p25" | "p50" | "p80";

/** 单个标题的抽帧请求（R110）。 */
export interface TitleThumbnailItemRequest {
  /** 标题 id（`BdTitleDto.id`）。 */
  titleId: number;
  /** 蓝光源 playlist 编号（`BdTitleDto.sourceMpls`；DVD 标题不填）。 */
  sourceMpls?: number | null;
  /** 标题时长（秒；默认 25% 时间点需要；未知时后端回退 10s）。 */
  durationSeconds?: number | null;
  /** 显式抽帧时间点（秒，绝对位置；空数组 = 后端默认 25%）。 */
  positionsSeconds?: number[];
}

/** 一批最多一个 mpv 会话。只查缓存时不会访问媒体或调用播放器。 */
export interface TitleThumbnailsRequest {
  sourceKind: BdSourceKind;
  cacheOnly?: boolean;
  /** 固定磁盘上的非 UHD 来源，最多两个标题，每标题一帧。 */
  background?: boolean;
  /** 返回前即可按此字段排除其它来源的进度事件。 */
  requestId?: string;
  /** `disc` 来源必填（盘符 `F` / `F:`）。 */
  drive?: string | null;
  /** `iso`/`file` 绝对路径；`dev` 设备名。 */
  path?: string | null;
  /** 媒体类型提示（`titles.disc.mediaKind`）。 */
  mediaKind?: "blu_ray" | "dvd" | null;
  /** UHD 提示（前端由 2160p/HEVC 判定）：true 时后端预检 LibMMBD。 */
  uhd?: boolean | null;
  /** 客户端缓存前缀（可选；后端仍按完整字段派生 key）。 */
  cacheKey?: string | null;
  /** 标题/时间点列表。 */
  items: TitleThumbnailItemRequest[];
}

/** 单帧缩略图结果。 */
export interface TitleThumbnailFrameDto {
  titleId: number;
  positionSeconds: number;
  /** `data:` URL（失败/超限为 null）。 */
  dataUrl: string | null;
  mime: string | null;
  /** 本地缓存路径（命中/写入成功时）。 */
  cachePath: string | null;
  /** 是否命中磁盘缓存（未启动 mpv/未截图）。 */
  cached: boolean;
  /** 失败原因（`[THUMBNAIL_*] …`，可复制；null = 成功）。 */
  error: string | null;
}

/** `disc_title_thumbnails` 返回。 */
export interface TitleThumbnailsDto {
  frames: TitleThumbnailFrameDto[];
  /** 是否实际启动了 mpv 会话（全缓存命中为 false）。 */
  sessionStarted: boolean;
  /** 是否被取消提前结束（未处理帧不在 frames 中）。 */
  cancelled: boolean;
  elapsedMs: number;
  /** 来源描述（如「光驱 F:」）。 */
  source: string;
  /** `bd` / `dvd`。 */
  media: string;
  successFrames: number;
  cacheHitFrames: number;
  batchId: string;
}

/** `thumb://event` 进度事件（每完成一帧一条）。 */
export interface TitleThumbnailEventDto {
  requestId?: string | null;
  batchId: string;
  /** 已完成帧序号（1 起）。 */
  index: number;
  /** 本批次总帧数。 */
  total: number;
  frame: TitleThumbnailFrameDto;
}



/* ─── R116：全局运行日志（logs_*）────────────────────────────────────── */

/** 日志等级（后端 `LogLevel`；小写序列化）。 */
export type LogLevel = "error" | "warn" | "info" | "debug";

/** 一条运行日志（后端已脱敏；`context` 可能省略）。 */
export interface LogEntryDto {
  /** 进程内自增 id（跨启动持久化后继续递增；可作为 React key）。 */
  id: number;
  /** UTC ISO-8601 时间戳（`YYYY-MM-DDTHH:MM:SSZ`）。 */
  ts: string;
  level: LogLevel;
  /** 来源模块（`app`/`deps`/`disc`/`player`/`makeMkv` 等）。 */
  target: string;
  /** 主消息（已脱敏）。 */
  message: string;
  /** 可选上下文（已脱敏）。 */
  context?: string;
}

/** `logs_tail` 返回：最新在前的过滤结果 + 持久化状态。 */
export interface LogsTailDto {
  /** 条目（最新在前）。 */
  entries: LogEntryDto[];
  /** 内存环形缓冲总条数（未过滤）。 */
  total: number;
  /** 过滤后匹配总条数（不受 limit 截断）。 */
  matched: number;
  /** 实际生效的 limit（1..=500）。 */
  limit: number;
  /** 内存环形缓冲上限（条）。 */
  capacity: number;
  /** 生效的等级过滤（`error`/`warn`/`info`/`debug`；无过滤为 null）。 */
  level: LogLevel | null;
  /** 生效的关键词（trim 后；无过滤为 null）。 */
  query: string | null;
  /** 日志目录（仅内存模式为 null）。 */
  logDir: string | null;
  /** 是否持久化到磁盘。 */
  persistent: boolean;
  /** 持久化降级/写盘警告（正常为 null）。 */
  warning: string | null;
  /** 本次查询时间（UTC ISO-8601）。 */
  generatedAt: string;
}

/** `logs_export` 返回：实际写入路径/格式/条数。 */
export interface LogsExportDto {
  /** 写入的绝对路径。 */
  path: string;
  /** 格式：`jsonl` / `text`。 */
  format: "jsonl" | "text";
  /** 导出的条目数。 */
  entries: number;
  /** 文件字节数。 */
  bytes: number;
}

/** `logs_clear` 返回：清空的内存条数与删除的文件。 */
export interface LogsClearDto {
  clearedEntries: number;
  deletedFiles: string[];
  /** 非致命警告（如仅内存模式）。 */
  warning: string | null;
}

/** `logs_open_dir` 返回：实际打开的目录。 */
export interface LogsOpenDirDto {
  path: string;
  message: string;
}

/* ════════════════════════════════════════════════════════════════════════
 * A0：档案盒（抓取历史 JSON schema v1）
 *
 * 存储：%LOCALAPPDATA%\Blushift\archive\{index.json,entries/*.json,covers/*}；
 * 一张卡 = 一个光盘身份，captures[] 保存每次抓取（同 jobId 幂等，同 discId/TOC 强键归并）。
 * 后端 DTO 字段为 camelCase；封面只在本地副本上，列表/详情回传 data URL（不加载远程图）。
 * ════════════════════════════════════════════════════════════════════════ */

/** 光盘类型（后端 `archive::store::ArchiveDisc.kind` 的稳定值）。 */
export type ArchiveDiscKind = "bd" | "uhdBluRay" | "dvd" | "cd" | "data" | "unknown";

/** 一次抓取的模式。 */
export type ArchiveCaptureMode = "mkv" | "bdmvBackup" | "cdFlac";

/** 抓取终态（与现有 BdRipResultStatus / MakemkvBackupResultDto.status 对齐）。 */
export type ArchiveCaptureStatus = "success" | "partial" | "failed" | "cancelled";

/** 去重键来源（展示用；不伪造）。 */
export type ArchiveDiscIdSource =
  | "makemkvCinfo32"
  | "tocHash"
  | "mbDiscId"
  | "arDiscId"
  | "fallback"
  | "unavailable"
  | string;

/** 光盘信息快照。 */
export interface ArchiveDiscDto {
  kind: ArchiveDiscKind;
  volumeLabel?: string | null;
  discId?: string | null;
  discIdSource?: string | null;
  sizeBytes?: number | null;
  titleCount?: number | null;
  isUhd?: boolean | null;
  /** 内容平台（`ps3` 等；旧记录缺省 = 未标）。 */
  platform?: string | null;
  /** 平台内标题 ID（如 `BCES-01584`；与 `discId` 区分）。 */
  platformTitleId?: string | null;
  /** 区域提示（仅展示）。 */
  region?: string | null;
  /** 元数据可读性：`readable` / `partial` / `locked` / `unknown`（如实记录）。 */
  metadataStatus?: string | null;
  /** 加密状态：`sectorMap` / `none` / `unknown`（**不存密钥**）。 */
  encryption?: string | null;
  /** 原始 ISO 路径（只读展示；删除档案不动产物）。 */
  rawIsoPath?: string | null;
}

/** 用户可编辑的展示字段。 */
export interface ArchiveDisplayDto {
  title: string;
  spineText: string;
  spineEdited: boolean;
  notes: string;
  tags: string[];
}

/** 封面缓存信息（只存本机相对路径；src 仅 `covers/...`）。 */
export interface ArchiveCoverDto {
  /** `none` / `user`（手动导入）/ `outputDir`（从抓取产物目录自动发现）。 */
  source: string;
  /** 相对 archive 根（如 `covers/arc-...-a1b2c3.jpg`）。 */
  cachedFile?: string | null;
  mime?: string | null;
  bytes?: number | null;
  sha256?: string | null;
  importedAt?: string | null;
  attribution?: string | null;
}

/** BD/DVD 标题快照。 */
export interface ArchiveTitleDto {
  titleId: number;
  name?: string | null;
  durationSeconds?: number | null;
  sizeBytes?: number | null;
  chapters?: number | null;
  sourceMpls?: number | null;
  suspectedFake: boolean;
}

/** CD 曲目快照。 */
export interface ArchiveTrackDto {
  number: number;
  title?: string | null;
  durationSeconds?: number | null;
  arV1?: string | null;
  arV2?: string | null;
  eacCrc?: string | null;
  copyOk: boolean;
}

/** 单个产物。 */
export interface ArchiveOutputDto {
  /** `mkv` / `image` / `track` / `cue` / `cover` / `log` / `json` / `backupEntry` 等。 */
  kind: string;
  path: string;
  fileName: string;
  sizeBytes?: number | null;
  sha256?: string | null;
}

/** `SHA256SUMS.txt` 清单信息。 */
export interface ArchiveManifestDto {
  path?: string | null;
  files: number;
  skippedReason?: string | null;
  error?: string | null;
}

/** 产物哈希一行（来自现有 manifest / 结果 DTO，不现场重算大文件）。 */
export interface ArchiveArtifactHashDto {
  fileName: string;
  sha256: string;
}

/** 一次抓取。 */
export interface ArchiveCaptureDto {
  id: string;
  jobId: string;
  mode: ArchiveCaptureMode;
  status: ArchiveCaptureStatus;
  startedAt?: string | null;
  finishedAt?: string | null;
  recordedAt: string;
  elapsedMs?: number | null;
  sourceKind?: string | null;
  sourcePath?: string | null;
  drive?: { id: string; model?: string | null } | null;
  outputDir?: string | null;
  titles: ArchiveTitleDto[];
  tracks: ArchiveTrackDto[];
  cuePath?: string | null;
  outputs: ArchiveOutputDto[];
  manifest?: ArchiveManifestDto | null;
  artifactHashes: ArchiveArtifactHashDto[];
  /** `manifest`（来自 SHA256SUMS.txt）/ `outputs`（结果 DTO 自带）/ `unavailable`（无哈希）。 */
  hashStatus: "manifest" | "outputs" | "unavailable" | string;
  warnings: string[];
  error?: string | null;
  titlesCompleted?: number | null;
  titlesTotal?: number | null;
  verification?: string | null;
}

/** 汇总统计。 */
export interface ArchiveStatsDto {
  lastStatus?: ArchiveCaptureStatus | string | null;
  lastMode?: string | null;
  captureCount: number;
  totalBytes: number;
  lastCapturedAt?: string | null;
  lastElapsedMs?: number | null;
}

/** 单张档案卡（`archive_get` 完整 DTO：entry 字段 + coverDataUrl）。 */
export interface ArchiveEntryDto {
  schemaVersion: number;
  id: string;
  createdAt: string;
  updatedAt: string;
  matchKey?: string | null;
  disc: ArchiveDiscDto;
  display: ArchiveDisplayDto;
  cover: ArchiveCoverDto;
  captures: ArchiveCaptureDto[];
  stats: ArchiveStatsDto;
  /** `data:<mime>;base64,…`（无封面为 null）。 */
  coverDataUrl: string | null;
}

/** `archive_list.entries[]`（索引摘要 + 封面 data URL）。 */
export interface ArchiveSummaryDto {
  id: string;
  createdAt: string;
  updatedAt: string;
  kind: ArchiveDiscKind;
  volumeLabel?: string | null;
  title: string;
  spineText: string;
  coverFile?: string | null;
  coverMime?: string | null;
  coverSource?: string | null;
  captureCount: number;
  lastStatus?: ArchiveCaptureStatus | string | null;
  lastMode?: string | null;
  lastCapturedAt?: string | null;
  totalBytes: number;
  lastElapsedMs?: number | null;
  coverDataUrl: string | null;
  /** 内容平台（旧索引缺省 = 未标）。 */
  platform?: string | null;
  platformTitleId?: string | null;
}

/** `archive_list` 返回。 */
export interface ArchiveListDto {
  schemaVersion: number;
  /** archive 根目录（`%LOCALAPPDATA%\Blushift\archive`）。 */
  archiveRoot: string;
  updatedAt: string | null;
  totalEntries: number;
  totalBytes: number;
  entries: ArchiveSummaryDto[];
  /** 索引修复/损坏条目隔离等非致命提示。 */
  warnings: string[];
}

/** `archive_record` 输入（抓取终态 hook 构造；全部可选字段由后端收紧/补默认）。 */
export interface ArchiveRecordInput {
  jobId: string;
  kind: ArchiveDiscKind;
  mode: ArchiveCaptureMode;
  status: ArchiveCaptureStatus;
  title?: string | null;
  volumeLabel?: string | null;
  discId?: string | null;
  discIdSource?: string | null;
  /** 强去重键（BD：`disc:<discId>`；CD：`cd:toc:<fnv32>`）。 */
  matchKey?: string | null;
  isUhd?: boolean | null;
  titleCount?: number | null;
  sizeBytes?: number | null;
  drive?: string | null;
  driveModel?: string | null;
  startedAt?: string | null;
  finishedAt?: string | null;
  elapsedMs?: number | null;
  sourceKind?: string | null;
  sourcePath?: string | null;
  outputDir?: string | null;
  titles?: ArchiveTitleDto[];
  tracks?: ArchiveTrackDto[];
  cuePath?: string | null;
  outputs?: ArchiveOutputDto[];
  manifestPath?: string | null;
  manifestFiles?: number | null;
  manifestSkippedReason?: string | null;
  manifestError?: string | null;
  warnings?: string[];
  error?: string | null;
  titlesCompleted?: number | null;
  titlesTotal?: number | null;
  verification?: string | null;
  /** 本次已生成/用户选择的封面路径（导入失败只警告，不影响记录）。 */
  coverPath?: string | null;
}

/** `archive_record` 返回。 */
export interface ArchiveRecordResultDto {
  entry: ArchiveEntryDto;
  created: boolean;
  addedCapture: boolean;
  duplicate: boolean;
  warnings: string[];
}

/** `archive_refresh_cover` 返回：从产物目录重新发现海报并导入封面。 */
export interface ArchiveCoverRefreshDto {
  entry: ArchiveEntryDto;
  /** 是否写入了新封面（未找到 / 用户封面受保护 / 内容一致为 false）。 */
  updated: boolean;
  /** 发现的海报原始绝对路径（未找到为 null）。 */
  sourcePath: string | null;
  /** 档案内封面副本相对路径（`covers/...`；无封面为 null）。 */
  cachedFile: string | null;
  /** 本次搜索过的产物目录（只读展示/排障）。 */
  searchedDirs: string[];
  /** 非命令级失败：未找到 / 用户封面受保护 / 导入失败（`[ARCHIVE_COVER_*]`）。 */
  error: string | null;
  /** 候选被跳过的原因（坏图/超大/符号链接等）。 */
  warnings: string[];
}

/** `archive_update` 编辑补丁（字段省略 = 保持原值）。 */
export interface ArchiveUpdatePatch {
  title?: string | null;
  spineText?: string | null;
  notes?: string | null;
  tags?: string[] | null;
}

/** `archive_delete` 返回（默认只删记录，不删产物）。 */
export interface ArchiveDeleteResultDto {
  id: string;
  title: string;
  deleted: boolean;
  coverRemoved: boolean;
  outputsPreserved: string[];
  warnings: string[];
}

/* ════════════════════════════════════════════════════════════════════════
 * W0：WebUI（只读 HTTP 面板；local / lan / public 三种绑定范围）
 *
 * 后端：`app/src-tauri/src/webui/`
 * - local   → 只监听 127.0.0.1（默认）；Host 只接受回环名；
 * - lan     → 监听 0.0.0.0，同网段设备可访问；**仍必须 Bearer token**；
 * - public  → 监听 0.0.0.0（实验/需反代）：裸 HTTP 暴露公网不安全，UI 强警告；
 *   LAN/public 都不会开放 CORS 通配、无写操作、无“无 token 模式”。
 * 设置：%LOCALAPPDATA%\Blushift\webui-settings.json（便携版跟 <exe>\data\）。
 * ════════════════════════════════════════════════════════════════════════ */

/** 监听范围（`local` / `lan` / `public`；只读面板始终要求 token）。 */
export type WebUiBindMode = "local" | "lan" | "public";

/** `webui_settings_get` / `webui_settings_set` 返回（含 token 明文，仅供本机设置卡复制）。 */
export interface WebUiSettingsDto {
  enabled: boolean;
  bindMode: WebUiBindMode;
  port: number;
  /** 访问 token（32 位十六进制；不写入 URL/日志/剪贴板历史管理）。 */
  token: string;
  tokenConfigured: boolean;
  /** 设置文件绝对路径（展示用）。 */
  settingsPath: string;
  /** 外部播放器交接 SMB 根地址（空 = 未配置）。 */
  smbBaseUrl: string;
  running: boolean;
  /** 运行中的主访问 URL：local=回环；lan/public=探测到的局域网地址（无则兜底回环）。 */
  url: string | null;
  /** 本机回环 URL（运行中）。 */
  localUrl: string | null;
  /** 局域网 URL 列表（lan/public 且探测到网卡地址时非空）。 */
  lanUrls: string[];
  lastError: string | null;
  warning: string | null;
}

/** `webui_settings_set` 输入（token 不可由前端改写；非法 bindMode/端口由后端拒绝）。 */
export interface WebUiSettingsUpdateDto {
  enabled: boolean;
  bindMode: WebUiBindMode;
  port: number;
  /** `null`/省略 = 保持原值；空字符串 = 清除；非法地址后端拒绝。 */
  smbBaseUrl?: string | null;
}

/** `webui_status` 返回（不含 token 明文）。 */
export interface WebUiStatusDto {
  running: boolean;
  url: string | null;
  localUrl: string | null;
  lanUrls: string[];
  /** 运行中=实际绑定模式；未运行=配置的模式。 */
  bindMode: WebUiBindMode;
  /** 实际/配置的 bind 地址（`127.0.0.1` 或 `0.0.0.0`）。 */
  bindAddress: string;
  port: number;
  tokenConfigured: boolean;
  enabled: boolean;
  lastError: string | null;
  /** 外部播放器交接 SMB 根地址（已校验；空 = 未配置）。 */
  smbBaseUrl: string;
  /** 运行中且 lan/public 时的暴露风险提示（local 为 null）。 */
  exposureWarning: string | null;
}

/** `webui_open_panel` 返回（系统浏览器打开的实际地址）。 */
export interface WebUiOpenResultDto {
  url: string;
  message: string;
}

/* ════════════════════════════════════════════════════════════════════════
 * Unified Headless V2：Headless 自动抓取
 *（插盘 / 启动扫描 → 延迟 → 并发调度 → 备份/MKV/CD 抓轨 → 弹仓/通知）
 *
 * 后端：`app/src-tauri/src/headless_daemon/`（与 Linux Headless V2 字段口径一致）
 * - 视频盘 BD/UHD/DVD 与 Audio CD 分别由 `videoEnabled` / `cdEnabled` 控制；
 * - `maxConcurrent`（1..=4）超出上限的光驱 FIFO 排队，每盘独立延迟倒计时；
 * - V2 无 dry-run：按保存的设置真实执行；`decrypt` 默认 true；
 * - 托盘：`closeToTray`（默认 false，托盘菜单「显示主窗口 / 退出」）；
 *   开机自启：`startOnLogin`（默认 false，Windows HKCU Run / Linux XDG autostart，`--autostart` 隐藏主窗口）；
 * - 设置：%LOCALAPPDATA%\Blushift\headless-settings.json（便携版跟 <exe>\data\）；
 * - 复用既有抓取实现（设备租约/同盘互斥/不覆盖已有文件等边界全部沿用）。
 * ════════════════════════════════════════════════════════════════════════ */

/** 视频自动抓取模式：整盘备份（保留原盘结构）或 MKV（按 mkvScope 抓标题）。 */
export type HeadlessMode = "backup" | "mkv";

/** MKV 抓取范围：全部标题、最长正片或智能选片。 */
export type HeadlessMkvScope = "all" | "main" | "smart";

/** 没有单独设置的光驱继承全局策略。 */
export type HeadlessDrivePolicy = "observe" | "backup" | "smart" | "review";

/** 运行时任务种类：视频备份/MKV 或 Audio CD 抓轨（状态/结果 DTO 的 `mode`）。 */
export type HeadlessRunMode = HeadlessMode | "cd";

/** CD 音质档位（映射到既有 CdRipRequestDto 的校验字段；PureRead NV 写入不由自动任务执行）。 */
export type HeadlessCdAudioMode = "perfect" | "master";

/** `headless_settings_get` / `headless_settings_set` 的设置对象（camelCase）。 */
export interface HeadlessSettings {
  /** 总开关；关闭后不自动处理新插入的光盘。 */
  enabled: boolean;
  /** 设备键优先，兼容按槽位保存的偏好。 */
  drivePolicies?: Record<string, HeadlessDrivePolicy>;
  /** 输出目录绝对路径（空串 = 未设置；启用时前端/后端都会拒绝）。 */
  outputDir: string;
  /** 最大并发光驱数（1..=4，默认 1）；超出上限的光驱 FIFO 排队。 */
  maxConcurrent: number;
  /** 插盘后延迟启动秒数（0..=600，默认 8）。 */
  startDelaySeconds: number;
  /** 应用启动时处理已放入的光盘（默认 false）。 */
  processExistingOnLaunch: boolean;
  /** 视频盘自动开始开关（默认 true）。 */
  videoEnabled: boolean;
  /** 允许自动处理的视频盘类型（`bd` / `uhd` / `dvd`；默认三者全开）。 */
  allowedDiscKinds: string[];
  /** 视频抓取模式。 */
  mode: HeadlessMode;
  /** 整盘备份是否解密（默认 true）。 */
  decrypt: boolean;
  /** MKV 抓取范围（默认 all）。 */
  mkvScope: HeadlessMkvScope;
  /** MKV 模式最短标题时长秒数（0..=86400，默认 120）。 */
  minLengthSeconds: number;
  /** MakeMKV 缓存 MB（1..=4096，默认 128）。 */
  cacheMb: number;
  /** 视频任务成功后自动弹仓（默认 true）。 */
  ejectOnComplete: boolean;
  /** 视频任务失败/取消时也弹仓（默认 false）。 */
  ejectOnFailure: boolean;
  /** Audio CD 自动抓轨（默认 false）。 */
  cdEnabled: boolean;
  /** CD 校验档位（默认 perfect）。 */
  cdAudioMode: HeadlessCdAudioMode;
  /** CD 输出整轨 FLAC + CUE（默认 true）。 */
  cdWholeImage: boolean;
  /** CD 另导出分轨 FLAC（默认 false）。 */
  cdSplitTracks: boolean;
  /** CD 抓轨前自动匹配元数据（默认 true）。 */
  cdAutoMetadata: boolean;
  /** CD 成功后自动弹仓（默认 true）。 */
  cdEjectOnComplete: boolean;
  /** 最小可用磁盘 GB（0 = 按盘型自动阈值；0..=10000）。 */
  minFreeSpaceGb: number;
  /** 可选 Webhook URL（http/https；空串 = 不通知）。 */
  webhookUrl: string;
  /** 关闭主窗口时最小化到托盘（默认 false）。 */
  closeToTray: boolean;
  /** 开机自启（默认 false；Windows HKCU Run / Linux XDG autostart）。 */
  startOnLogin: boolean;
}

/** Headless 最近事件（状态卡「最近事件」；最新在前）。 */
export interface HeadlessEventDto {
  at: string;
  level: "info" | "warn" | "error";
  phase: string;
  message: string;
  drive: string | null;
  jobId: string | null;
}

/** Headless 最近一次运行结果（成功/失败/取消都记录）。 */
export interface HeadlessRunResultDto {
  jobId: string | null;
  drive: string;
  mode: HeadlessRunMode;
  origin: "insert" | "manual" | "startup";
  outcome: "success" | "failed" | "cancelled" | "skipped";
  message: string;
  /** 成功后的最终输出位置（失败/取消为 null）。 */
  destination: string | null;
  ejected: boolean;
  ejectError: string | null;
  finishedAt: string;
}

/** 最近一次插盘记录（供「立即抓取」定位目标光驱）。 */
export interface HeadlessDiscDto {
  drive: string;
  discKind: string;
  discKindLabel: string;
  label: string | null;
  at: string;
}

/** 活动任务摘要（V2 多光驱；`HeadlessStatusDto.activeRuns`）。 */
export interface HeadlessActiveRunDto {
  drive: string;
  mode: HeadlessRunMode;
  jobId: string | null;
  destination: string | null;
  phase: string;
  /** 0..=100。 */
  percent: number;
  message: string;
}

/** FIFO 排队中的光驱（V2 多光驱；`HeadlessStatusDto.queuedDrives`）。 */
export interface HeadlessQueuedDriveDto {
  drive: string;
  mode: HeadlessRunMode;
  /** 盘类型稳定标识（`dvd` / `blu_ray` / `uhd_blu_ray` / `audio_cd`）。 */
  discKind: string;
  label: string | null;
}

/** 延迟等待中的光驱（V2 每盘独立倒计时；`HeadlessStatusDto.pendingDrives`）。 */
export interface HeadlessPendingDriveDto {
  drive: string;
  mode: HeadlessRunMode;
  remainingSeconds: number;
}

/** 一次选片请求只对这次插入的光盘有效。 */
export interface HeadlessReviewDto {
  reviewId: string;
  drive: string;
  reason: "similar" | "manual" | "ambiguous" | "duplicate";
  duplicateJobId?: string;
  titles: DiscTitlesDto;
}

/** `headless_status` / `headless_run_now` / `headless_cancel` / `headless_resolve_review` 返回。 */
export interface HeadlessStatusDto {
  /** Runtime-only. Older hosts do not distinguish this from the stored switch. */
  triggerState?: "disabled" | "ready" | "unavailable";
  settings: HeadlessSettings;
  settingsRevision?: string;
  reviews?: HeadlessReviewDto[];
  settingsPath: string;
  warning: string | null;
  phase: string;
  message: string;
  active: boolean;
  pendingDelaySeconds: number | null;
  drive: string | null;
  mode: HeadlessRunMode | null;
  jobId: string | null;
  destination: string | null;
  lastError: string | null;
  lastResult: HeadlessRunResultDto | null;
  lastInsert: HeadlessDiscDto | null;
  events: HeadlessEventDto[];
  /** V2：所有活动任务（按盘符排序）。 */
  activeRuns: HeadlessActiveRunDto[];
  /** V2：FIFO 排队中的光驱。 */
  queuedDrives: HeadlessQueuedDriveDto[];
  /** V2：每盘延迟倒计时。 */
  pendingDrives: HeadlessPendingDriveDto[];
}

/** 内容平台（与物理介质 `ArchiveDiscKind` 正交）。 */
export type PlatformKind = "ps3" | "ps2" | "ps1" | "saturn" | "xbox" | "unknown";

/** 检测置信度。 */
export type PlatformConfidence = "strong" | "medium" | "weak" | "none";

/** 元数据可读性（读不到就是 locked，不猜测）。 */
export type PlatformMetadataStatus = "readable" | "partial" | "locked" | "unknown";

/** 能力状态（`externalTool`/`experimental` 不等于当前可用）。 */
export type PlatformCapabilityState =
  | "available"
  | "externalTool"
  | "experimental"
  | "unsupported";

export interface PlatformCapabilityDto {
  state: PlatformCapabilityState;
  note: string;
}

export interface PlatformCapabilitiesDto {
  probe: PlatformCapabilityDto;
  metadata: PlatformCapabilityDto;
  rawDump: PlatformCapabilityDto;
  decrypt: PlatformCapabilityDto;
  export: PlatformCapabilityDto;
}

/** 扇区 0 加密区域表的一段（LBA；只描述结构，不含密钥）。 */
export interface SectorRegionDto {
  start: number;
  end: number;
  encrypted: boolean;
}

export interface EncryptionMapDto {
  /** 扇区 0 前 4 字节的未加密区间数量 N。 */
  regionCount: number;
  /** 交替区间（未加密/加密），共 2N-1 段。 */
  regions: SectorRegionDto[];
  encryptedBytes: number;
  totalSectors: number | null;
  trailingSectorsUnparsed: boolean;
}

/** 盘内候选图片引用（只记录路径/大小/PNG 魔数，不复制文件）。 */
export interface PlatformFileRefDto {
  path: string;
  sizeBytes: number;
  validPng: boolean;
  coverEligible: boolean;
}

/** PS3 盘内可读元数据（读不到的字段为 null，不伪造）。 */
export interface Ps3MetadataDto {
  title: string | null;
  titleId: string | null;
  version: string | null;
  appVersion: string | null;
  parentalLevel: number | null;
  icon0: PlatformFileRefDto | null;
  pic0: PlatformFileRefDto | null;
  pic1: PlatformFileRefDto | null;
  discVersion: string | null;
  /** `sfo` / `sfb` / `mountedVolume` / `discHeader`。 */
  source: string;
}

export interface PlatformEvidenceDto {
  kind: string;
  detail: string;
}

export interface PlatformIssueDto {
  code: string;
  message: string;
}

/** `ps3_scan_path` 返回（raw ISO 或目录；只读）。 */
export interface PlatformScanDto {
  path: string;
  inputKind: "isoFile" | "directory";
  platform: PlatformKind;
  confidence: PlatformConfidence;
  /** 物理介质家族（PS3 光盘为 `bluRay`；未识别为 `unknown`）。 */
  mediaFamily: string;
  titleId: string | null;
  region: string | null;
  sizeBytes: number | null;
  sectorSize: number;
  encryption: EncryptionMapDto | null;
  metadata: Ps3MetadataDto | null;
  metadataStatus: PlatformMetadataStatus;
  evidence: PlatformEvidenceDto[];
  warnings: string[];
  error: PlatformIssueDto | null;
}

/** 只检查已保存的 PS3 密钥目录，不枚举文件。 */
export interface PlatformToolStatusDto {
  id: "keyDir";
  label: string;
  kind: "directory";
  configuredPath: string | null;
  exists: boolean;
  kindMatches: boolean;
  status: "notConfigured" | "detected" | "missing" | "invalidKind";
  note: string;
}

export interface PlatformCatalogEntryDto {
  platform: PlatformKind;
  label: string;
  status: string;
  capabilities: PlatformCapabilitiesDto;
  notes: string[];
}

/** `platform_support_config_get/set` 的设置对象（camelCase）。 */
export interface PlatformSupportSettings {
  /** true = 拒绝解密（安全默认）。 */
  rawOnly: boolean;
  /** 可选的密钥目录。保存设置只记录路径，任务勾选此目录后才会读取。 */
  keyDir: string | null;
  ps3OutputRoot: string | null;
  /** 允许 PS1 / PS2 备份使用 redumper。PS3 内置解密独立于该开关。 */
  externalToolsEnabled: boolean;
}

/** `platform_support_config_get/set` 返回。 */
export interface PlatformSupportConfigDto {
  settings: PlatformSupportSettings;
  settingsPath: string;
  warning: string | null;
  tools: PlatformToolStatusDto[];
  platforms: PlatformCatalogEntryDto[];
  legalNotice: string;
}

/** 解密后校验结果（全部 true 才成功）。 */
export interface Ps3DecryptVerificationDto {
  headerOk: boolean;
  udfMounted: boolean;
  paramSfoFound: boolean;
  sfoMagicOk: boolean;
}

/** `ps3_decrypt_iso` 返回（不含密钥/密钥路径）。 */
export interface Ps3DecryptReportDto {
  inputPath: string;
  outputPath: string;
  /** `16 字节原始 .dkey` / `32 位十六进制文本 dkey`。 */
  keyFormat: string;
  titleId: string | null;
  totalSectors: number;
  encryptedSectors: number;
  decryptedBytes: number;
  copiedUnencryptedBytes: number;
  trailingSectorsCopied: number;
  verification: Ps3DecryptVerificationDto;
  warnings: string[];
  elapsedMs: number;
}

/** `ps3_export_game` 返回。 */
export interface Ps3ExportReportDto {
  sourcePath: string;
  outputDir: string;
  sourceKind: "iso" | "directory";
  titleId: string | null;
  files: number;
  totalBytes: number;
  manifestPath: string;
  warnings: string[];
  elapsedMs: number;
}

export interface PsDiscImageDto extends PlatformScanDto {
  platform: "ps1" | "ps2";
  bootPath: string;
  trackCount: number;
  firstDataFrame: number;
}

export interface PsDiscWorkflowRequest {
  action: "raw";
  outputDir: string;
  drive: string;
  waitForDiscSeconds?: number;
  expectedPlatform?: PsDiscImageDto["platform"];
  expectedTitleId?: string;
  redumperPath?: string;
  approvedRedumperSha256?: string;
  allowDownloads?: boolean;
  confirmOwnedDisc?: boolean;
}

interface PsDiscFileDto {
  path: string;
  sha256: string;
  bytes: number;
}

interface PsDiscToolDto {
  name: string;
  path: string;
  managed: boolean;
  ready: boolean;
  sha256: string;
}

export interface PsDiscWorkflowReportDto {
  action: PsDiscWorkflowRequest["action"];
  dryRun: boolean;
  drive: string;
  waitForDiscSeconds: number | null;
  outputDir: string;
  expectedPlatform: PsDiscImageDto["platform"] | null;
  expectedTitleId: string | null;
  redumper: PsDiscToolDto;
  image: PsDiscImageDto | null;
  executesExternal: boolean;
  backupFiles: PsDiscFileDto[];
}

export type Ps3WorkflowAction = "raw" | "decrypt" | "export";

type Ps3DriveSource = { drive: string; waitForDiscSeconds?: number; sourcePath?: never };
type Ps3FileSource = { sourcePath: string; drive?: never; waitForDiscSeconds?: never };

export type Ps3WorkflowRequest = {
  outputDir: string;
  expectedTitleId?: string;
  confirmOwnedDisc?: boolean;
} & (
  | ({ action: "raw" } & Ps3DriveSource)
  | ((Ps3DriveSource | Ps3FileSource) & {
      action: "decrypt" | "export";
      dkeyPath?: string;
      dkeyDir?: string;
      useRedump?: boolean;
      decryptBeforeExport?: boolean;
      allowDecrypt?: boolean;
    })
);

export interface Ps3WorkflowReportDto {
  action: Ps3WorkflowAction;
  dryRun: boolean;
  outputDir: string;
  titleId: string | null;
  appVersion: string | null;
  useRedump: boolean;
  keySource?: "file" | "local" | "bundled" | "redump";
  stages: string[];
  raw?: { sizeBytes: number; sha256: string; titleId: string | null } | null;
  decrypted?: Ps3DecryptReportDto | null;
  exported?: Ps3ExportReportDto | null;
}

/** 平台任务进度事件（后端 `platforms://progress`）。 */
export interface PlatformProgressEventDto {
  taskId: string;
  operation: string;
  phase: string;
  /** 0–1（导出总量未知时为 0，看 processedBytes/message）。 */
  fraction: number;
  processedBytes: number;
  totalBytes: number;
  message: string;
}
