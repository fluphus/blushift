//! JRE8 探测（libbluray BD-J 菜单需要 Java 8；**不运行 java**，只读文件/注册表元数据）。
//!
//! 候选来源（任务书顺序）：`JAVA_HOME` → `deps\jre8\*`（用户态/便携）→ 注册表 JavaSoft。
//! 选择策略：**优先主版本 8**（即使 `JAVA_HOME` 指向了 17/21），没有 8 才回退到第一个候选；
//! 这样 UI 能明确提示「需要 Java 8 并给出可用路径」，而不是让 mpv 到运行期才报错。
//!
//! 架构硬约束：
//! - 本项目只支持 Windows x64；mpv 是 64 位进程，`libbluray` 在同进程通过 JNI 加载 `jvm.dll`，
//!   32 位 `jvm.dll` 会以 `ERROR_BAD_EXE_FORMAT` 失败，因此**32 位 JRE 绝不能报 `Ok`**；
//! - 注册表 `WOW6432Node` 是 32 位视图：只作**诊断项**（报 `Warn` 提示需要 x64 JRE8），不进候选优先级；
//! - 每个候选都用只读 PE 头核验 `bin\server\jvm.dll`（x64 要求 `Machine = 0x8664`，见 [`super::pe`]）；
//!   无法核验（缺 `jvm.dll`/非 PE/读取失败）时给 `Warn` 而不是 `Ok`。
//! - **`probe()` 报 `Ok` 的唯一条件**：`jvm.dll` 实际存在**且** PE 头可解析为 x64。`java.exe` 的 PE
//!   只用于识别并排除明确非 x64 的安装，**不能**替代 `jvm.dll` 核验（否则 `jvm.dll` 缺失/损坏的
//!   x64 JRE 会被谎报「已核验 `jvm.dll` 为 x64」，运行期 libbluray JNI 加载必败）。

use std::path::{Path, PathBuf};

use super::env::{self, ProbeEnv};
use super::pe::PeArch;
#[cfg(windows)]
use super::pe;
use super::registry::{self, Hive, RegistryReader};
use super::version;
use super::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "jre8";
/// libbluray/libjvm 需要的 Java 主版本（Temurin 8u512 固定分发）。
pub const REQUIRED_MAJOR: u32 = 8;
/// 期望的 Java 8 更新号（展示用；允许任意 8u*）。
pub const EXPECTED_LABEL: &str = "8u512";
/// Java 可执行文件名（Windows `java.exe`；Linux/Unix `java`）。
#[cfg(windows)]
pub const JAVA_EXE: &str = "java.exe";
#[cfg(not(windows))]
pub const JAVA_EXE: &str = "java";
/// JNI 加载的 JVM 动态库文件名（Windows `jvm.dll`；Linux/Unix `libjvm.so`）。
#[cfg(windows)]
pub const JVM_DLL: &str = "jvm.dll";
#[cfg(not(windows))]
pub const JVM_DLL: &str = "libjvm.so";

/// `jvm.dll` / `libjvm.so` 候选相对路径。
///
/// - Windows x64 JRE8 是 `bin\server\jvm.dll`；JDK8 根目录布局是 `jre\bin\server\jvm.dll`；
///   32 位 JRE8 典型布局是 `bin\client\jvm.dll`（同样解析 PE 后会被判为 x86 并排除）。
/// - Linux 标准布局是 `lib/server/libjvm.so`；JDK8 根目录布局是
///   `jre/lib/amd64/server/libjvm.so`（部分发行版还有 `lib/amd64/server/libjvm.so`）。
#[cfg(windows)]
const JVM_DLL_CANDIDATES: &[&str] = &[
    r"bin\server\jvm.dll",
    r"jre\bin\server\jvm.dll",
    r"bin\client\jvm.dll",
    r"jre\bin\client\jvm.dll",
];
#[cfg(not(windows))]
const JVM_DLL_CANDIDATES: &[&str] = &[
    "lib/server/libjvm.so",
    "jre/lib/amd64/server/libjvm.so",
    "lib/amd64/server/libjvm.so",
    "jre/lib/server/libjvm.so",
];

/// JRE 来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JreSource {
    /// 环境变量 `JAVA_HOME`。
    JavaHome,
    /// 用户态依赖目录 `%LOCALAPPDATA%\Blushift\deps\jre8\*`。
    InstalledDeps,
    /// 便携依赖目录 `<exe>\data\deps\jre8\*`。
    PortableDeps,
    /// 注册表 `JavaSoft`（64 位视图）。
    Registry,
    /// 注册表 `JavaSoft` 的 `WOW6432Node`（32 位视图）：只可能是 32 位 JRE，仅诊断。
    RegistryWow6432,
    /// Linux 系统包目录（`/usr/lib/jvm/*` 或 PATH 中 `java` 解析出的安装根）。
    SystemDir,
}

impl JreSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::JavaHome => "JAVA_HOME",
            Self::InstalledDeps => "应用依赖目录",
            Self::PortableDeps => "便携依赖目录",
            Self::Registry => "注册表 JavaSoft",
            Self::RegistryWow6432 => "注册表 JavaSoft（32 位视图）",
            Self::SystemDir => "系统 Java（/usr/lib/jvm 或 PATH）",
        }
    }
}

/// 已定位的 JRE。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JreLocation {
    /// `bin\java.exe`。
    pub java_exe: PathBuf,
    /// JRE 根目录（mpv 子进程 `JAVA_HOME` 应指向它）。
    pub java_home: PathBuf,
    /// 主版本（解析不出为 `None`）。
    pub major: Option<u32>,
    /// 展示版本（如 `8u512-b09`）。
    pub version: Option<String>,
    /// 更新号（`8u512` → 512；用于多版本排序）。
    pub update: Option<u64>,
    /// 来源。
    pub source: JreSource,
    /// `jvm.dll` / `libjvm.so`（libbluray 实际加载的模块；不存在时 `None`）。
    pub jvm_dll: Option<PathBuf>,
    /// Windows：`jvm.dll` 的 PE 架构（**只来自 `jvm.dll`**；缺失/非 PE/读取失败 → `None`）。
    /// Linux：恒 `None`（ELF 不做 Windows PE 架构核验）。
    ///
    /// [`probe`] 在 Windows 只有 `jvm_dll.is_some() && jvm_arch == Some(PeArch::X64)` 时才报
    /// `Ok`；Linux 以 `libjvm.so` 是否存在作为可加载依据。
    pub jvm_arch: Option<PeArch>,
    /// `java.exe` / `java` 的 PE 架构（仅 Windows 用于排除明确非 x64 的安装）。
    pub exe_arch: Option<PeArch>,
}

impl JreLocation {
    /// JNI 动态库是否已核验可用——[`probe`] 报 `Ok` 的充分条件。
    ///
    /// - Windows：`jvm.dll` 存在且 PE 头为 x64；
    /// - Linux：标准路径存在 `libjvm.so`（ELF；不做 Windows PE 校验）。
    pub fn is_verified_x64(&self) -> bool {
        #[cfg(windows)]
        {
            self.jvm_dll.is_some() && self.jvm_arch == Some(PeArch::X64)
        }
        #[cfg(not(windows))]
        {
            self.jvm_dll.is_some()
        }
    }

    /// 明确探测到的架构（`jvm.dll` 优先，其次 `java.exe`；两者均无法解析 → `None`）。
    fn detected_arch(&self) -> Option<PeArch> {
        self.jvm_arch.or(self.exe_arch)
    }
}

/// JRE 扫描结果：可用候选 + 因架构不兼容被排除的候选（诊断用）。
#[derive(Debug, Clone, Default)]
pub struct JreScan {
    /// 可用候选（x64，或架构无法确认但来源可信、交给 probe 给 `Warn`）。
    pub usable: Vec<JreLocation>,
    /// 被排除的候选（明确非 x64，或 `WOW6432Node` 且无法证明为 x64）。
    pub rejected: Vec<JreLocation>,
}

/// 收集所有可用候选（按来源顺序；同一目录只保留一次）。
pub fn locate_all(registry: &dyn RegistryReader, env: &ProbeEnv) -> Vec<JreLocation> {
    scan(registry, env).usable
}

/// 扫描全部候选并区分「可用 / 被排除」（探测报告需要 32 位 JRE 诊断信息）。
pub fn scan(registry: &dyn RegistryReader, env: &ProbeEnv) -> JreScan {
    let mut scan = JreScan::default();

    // 1) JAVA_HOME
    if let Some(java_home) = env.java_home.as_ref() {
        if let Some(candidate) = make_candidate(java_home.clone(), JreSource::JavaHome, None) {
            push_candidate(&mut scan, candidate);
        }
    }

    // 2) deps\jre8\*（用户态 + 便携；按版本/更新号降序，8u512 优先于 8u412）
    let mut jre8_roots = Vec::new();
    if let Some(deps) = env.deps_root() {
        jre8_roots.push((deps.join("jre8"), JreSource::InstalledDeps));
    }
    jre8_roots.push((
        env.portable_deps_root().join("jre8"),
        JreSource::PortableDeps,
    ));
    for (root, source) in jre8_roots {
        for (java_home, hint) in java_homes_under(&root) {
            if let Some(candidate) = make_candidate(java_home, source, hint.as_deref()) {
                push_candidate(&mut scan, candidate);
            }
        }
    }

    // 2b) Linux：PATH 中 `java` 的真实安装根 + `/usr/lib/jvm/*` 系统包目录。
    #[cfg(not(windows))]
    {
        // `/usr/bin/java` 通常是 alternatives 符号链接：解析后才是稳定安装根。
        if let Some(java) = env::find_in_path(&env.path_dirs, JAVA_EXE) {
            if let Ok(real_java) = java.canonicalize() {
                if let Some(home) = real_java.parent().and_then(Path::parent) {
                    if let Some(candidate) =
                        make_candidate(home.to_path_buf(), JreSource::SystemDir, None)
                    {
                        push_candidate(&mut scan, candidate);
                    }
                }
            }
        }
        // 系统包（Debian/Ubuntu/Fedora/Arch）统一安装在 `/usr/lib/jvm/<name>`。
        for (java_home, hint) in java_homes_under(Path::new("/usr/lib/jvm")) {
            if let Some(candidate) =
                make_candidate(java_home, JreSource::SystemDir, hint.as_deref())
            {
                push_candidate(&mut scan, candidate);
            }
        }
    }

    // 3) 注册表 JavaSoft：64 位视图进候选；WOW6432Node（32 位视图）只作诊断。
    for (java_home, hint, source) in registry_java_homes(registry) {
        let Some(candidate) = make_candidate(java_home, source, hint.as_deref()) else {
            continue;
        };
        push_candidate(&mut scan, candidate);
    }
    scan
}

/// 按「优先 Java 8」策略选定 JRE。
pub fn locate(registry: &dyn RegistryReader, env: &ProbeEnv) -> Option<JreLocation> {
    pick_preferred(&locate_all(registry, env))
}

/// 从候选里按「优先 Java 8」挑一个（顺序即优先级）。
///
/// 三档（审查 Major：损坏的 `JAVA_HOME` 不得遮蔽可用的 x64 JRE8）：
/// 1. Java 8 且 `jvm.dll` 已核验 x64（可报 `Ok`）；
/// 2. 其它 Java 8（`jvm.dll` 缺失/无法核验/非 x64，只能报 `Warn`，但仍比更高版本更值得诊断）；
/// 3. 首个候选（通常是更高版本 Java → `Outdated`）。
fn pick_preferred(candidates: &[JreLocation]) -> Option<JreLocation> {
    candidates
        .iter()
        .find(|candidate| candidate.major == Some(REQUIRED_MAJOR) && candidate.is_verified_x64())
        .or_else(|| {
            candidates
                .iter()
                .find(|candidate| candidate.major == Some(REQUIRED_MAJOR))
        })
        .or_else(|| candidates.first())
        .cloned()
}

/// 推入候选：按 Windows 路径（大小写/斜杠不敏感）去重，并按 PE 架构分流。
fn push_candidate(scan: &mut JreScan, candidate: JreLocation) {
    let already_known = scan
        .usable
        .iter()
        .chain(scan.rejected.iter())
        .any(|existing| same_path(&existing.java_home, &candidate.java_home));
    if already_known {
        return;
    }
    // 分流规则（审查 Blocking ①）：
    // - `jvm.dll` 明确 x64 → 可用（probe 可报 Ok）；
    // - `jvm.dll` 明确非 x64 → 排除（32 位 JRE 绝不会被报 Ok）；
    // - `jvm.dll` 无法核验时，`java.exe` 明确非 x64 → 排除（连 java 都不是 x64）；
    //   `java.exe` 为 x64 或无法解析 → 保留为可用候选，由 probe 给出「无法确认 jvm.dll」的 Warn；
    // - `WOW6432Node` 的登记只可能是 32 位 JRE，除非 `jvm.dll` 已核验 x64，否则按非 x64 处理。
    let usable = match candidate.jvm_arch {
        Some(PeArch::X64) => true,
        Some(_) => false,
        None => {
            candidate.source != JreSource::RegistryWow6432
                && !matches!(candidate.exe_arch, Some(arch) if !arch.is_x64())
        }
    };
    if usable {
        scan.usable.push(candidate);
    } else {
        scan.rejected.push(candidate);
    }
}

/// 构造候选（检查 `bin\java.exe`、定位 `jvm.dll` 并只读核验 PE 架构）。
fn make_candidate(
    java_home: PathBuf,
    source: JreSource,
    hint: Option<&str>,
) -> Option<JreLocation> {
    let java_exe = java_home.join("bin").join(JAVA_EXE);
    if !java_exe.is_file() {
        return None;
    }
    let jvm_dll = JVM_DLL_CANDIDATES
        .iter()
        .map(|relative| java_home.join(relative))
        .find(|path| path.is_file());
    // 架构核验（仅 Windows）：`jvm.dll` 的 PE 架构是唯一能支撑「已核验 x64」的证据；
    // `java.exe` 的 PE 只在 `jvm.dll` 缺失时用于排除明确非 x64 的安装。
    // Linux 的 `libjvm.so` 是 ELF，没有 PE 架构概念，整段跳过。
    #[cfg(windows)]
    let jvm_arch = jvm_dll.as_deref().and_then(pe::arch_of);
    #[cfg(not(windows))]
    let jvm_arch: Option<PeArch> = None;
    #[cfg(windows)]
    let exe_arch = pe::arch_of(&java_exe);
    #[cfg(not(windows))]
    let exe_arch: Option<PeArch> = None;
    let mut location = JreLocation {
        java_exe,
        java_home: java_home.clone(),
        major: None,
        version: None,
        update: None,
        source,
        jvm_dll,
        jvm_arch,
        exe_arch,
    };
    // 版本提示：优先 explicitly 传入的目录名/注册表键，其次 `java_home` 目录名；
    // 两者都可解析时取信息更完整（更新号更大）的一个（审查 Minor：嵌套 `...\8u512\jre`
    // 的内层目录名 `jre` 不可解析，必须能回退外层 `8u512`）。
    let label = choose_version_label(hint, &java_home);
    apply_version_hint(&mut location, label.as_deref());
    Some(location)
}

/// 在 `hint` 与 `java_home` 目录名中选一个版本提示。
///
/// 权威性顺序（审查 Major：目录名 `jre64`/`x64`/`win64` 里的位数会误导版本判定）：
/// - `hint`（注册表 `CurrentVersion`/版本子键、外层版本目录名）可解析时以 `hint` 为准；
/// - 只有 `java_home` 目录名解析出**相同主版本**且更新号**严格更大**时才改用目录名
///   （补全 `1.8` → `1.8.0_512` 这类更具体的信息；绝不改写主版本）；
/// - `hint` 缺失/不可解析时才回退目录名；两者都不可解析时返回 `None`（不保留不可解析原文，
///   避免任何伪造版本）。
fn choose_version_label(hint: Option<&str>, java_home: &Path) -> Option<String> {
    let parsed_hint = hint.and_then(|text| version::parse_java_version(text));
    let dir_name = path_file_name(java_home);
    let parsed_dir = dir_name.as_deref().and_then(version::parse_java_version);

    match (hint, parsed_hint, dir_name, parsed_dir) {
        (Some(hint_text), Some(hint_parsed), Some(dir_text), Some(dir_parsed)) => {
            let hint_key = (hint_parsed.major, hint_parsed.update.unwrap_or(0));
            let dir_key = (dir_parsed.major, dir_parsed.update.unwrap_or(0));
            // 只有「同一主版本 + 更新号严格更大」才采用目录名，避免同键反选/位数目录名改写主版本。
            if dir_key.0 == hint_key.0 && dir_key.1 > hint_key.1 {
                Some(dir_text)
            } else {
                Some(hint_text.to_string())
            }
        }
        // `hint` 可解析 → 以 `hint` 为准（目录名不可解析或信息更少）。
        (Some(hint_text), Some(_), _, _) => Some(hint_text.to_string()),
        // `hint` 缺失/不可解析 → 回退可解析的目录名。
        (_, None, Some(dir_text), Some(_)) => Some(dir_text),
        // 两者都解析不出（或目录名为空）：不保留不可解析原文，避免伪造版本。
        _ => None,
    }
}

/// 探测 JRE（不运行 java）。
pub fn probe(registry: &dyn RegistryReader, env: &ProbeEnv) -> ProbeResult {
    let scan = scan(registry, env);
    let Some(location) = pick_preferred(&scan.usable) else {
        // 只有被排除的候选（本机装的是 32 位 JRE / 32 位视图登记）：必须 Warn，不能 Missing/Ok。
        return match scan.rejected.first() {
            Some(rejected) => ProbeResult::new(
                ID,
                ProbeState::Warn,
                format!(
                    "检测到不可用的 JRE：{}（{}）；64 位 mpv 无法加载非 x64 的 jvm.dll\
                     （32 位会报 ERROR_BAD_EXE_FORMAT）；请安装 x64 JRE8（建议 {EXPECTED_LABEL}，\
                     含 bin\\server\\jvm.dll）",
                    rejected.java_home.display(),
                    rejected_arch_label(rejected)
                ),
            )
            .with_path(rejected.java_home.clone()),
            None => ProbeResult::new(
                ID,
                ProbeState::Missing,
                {
                    #[cfg(windows)]
                    {
                        "未找到 JRE8（已查：JAVA_HOME、\
                         %LOCALAPPDATA%\\Blushift\\deps\\jre8\\*、<exe>\\data\\deps\\jre8\\*、\
                         注册表 HKLM/HKCU JavaSoft）。BD-J 菜单（含 UHD BD-J）需要 x64 Java 8"
                    }
                    #[cfg(not(windows))]
                    {
                        "未找到 JRE8（已查：JAVA_HOME、应用依赖目录、<exe>/data/deps/jre8/*、\
                         PATH 中的 java、/usr/lib/jvm/*）。BD-J 菜单需要 Java 8；\
                         请安装发行版 OpenJDK 8（需含 lib/server/libjvm.so）\
                         或设置 JAVA_HOME 指向 JRE8"
                    }
                },
            ),
        };
    };

    let mut notes = vec![format!("来源：{}", location.source.label())];
    let (state, version_note) = match location.major {
        Some(major) if major == REQUIRED_MAJOR => {
            // Blocking ①：Ok 的唯一依据是 `jvm.dll` 实际存在且 PE 为 x64；
            // 不能因为 `java.exe` 是 x64 就谎报「已核验」，否则缺失/损坏 `jvm.dll` 的 JRE 会
            // 通过探测但运行期 libbluray JNI 加载必然失败。
            if location.is_verified_x64() {
                (
                    ProbeState::Ok,
                    location
                        .version
                        .clone()
                        .unwrap_or_else(|| "Java 8".to_string()),
                )
            } else {
                (
                    ProbeState::Warn,
                    format!(
                        "检测到 Java 8（{}），但{}；64 位 mpv 通过 JNI 加载 `jvm.dll`，\
                         无法核验 x64 的 JRE8 会导致 BD-J 菜单加载失败，请安装/修复 x64 JRE8（{EXPECTED_LABEL}）",
                        location.version.as_deref().unwrap_or("版本未知"),
                        arch_unknown_reason(&location)
                    ),
                )
            }
        }
        Some(major) => (
            ProbeState::Outdated,
            format!(
                "检测到 Java {major}（{}），BD-J 需要 Java {REQUIRED_MAJOR}（建议 {EXPECTED_LABEL}）",
                location.version.as_deref().unwrap_or("版本未知")
            ),
        ),
        None => (
            ProbeState::Warn,
            format!(
                "无法从路径推断 Java 版本（{}）；需要 Java {REQUIRED_MAJOR}",
                location
                    .version
                    .clone()
                    .unwrap_or_else(|| "未知".to_string())
            ),
        ),
    };
    if location.is_verified_x64() {
        if let Some(jvm_dll) = location.jvm_dll.as_deref() {
            #[cfg(windows)]
            notes.push(format!("已核验 {} 为 x64", jvm_dll.display()));
            #[cfg(not(windows))]
            notes.push(format!(
                "已找到 {}（libbluray 可直接通过 JNI 加载）",
                jvm_dll.display()
            ));
        }
    }
    if location.source != JreSource::JavaHome {
        notes.push("启动 mpv 时需把 JAVA_HOME 指向该目录（命令层注入，不改系统环境）".to_string());
    }
    for rejected in &scan.rejected {
        notes.push(format!(
            "已排除 JRE（{}）：{}",
            rejected_arch_label(rejected),
            rejected.java_home.display()
        ));
    }

    let mut detail = version_note;
    for note in notes {
        detail.push_str("；");
        detail.push_str(&note);
    }

    let mut result = ProbeResult::new(ID, state, detail).with_path(location.java_home);
    // 契约：版本未知时保持 `None`，绝不伪造 `"unknown"`（前端会显示成 `vunknown`）。
    if let Some(version) = location.version {
        result = result.with_version(version);
    }
    result
}

/// 被排除候选的架构说明。
///
/// 审查 Minor：`WOW6432Node` 登记 + `jvm.dll` 缺失但 `java.exe` 是 x64 时，`detected_arch()`
/// 会返回 x64；若照搬 `arch.label()`，会拼出自相矛盾的「检测到 x64 的 JRE……无法加载非 x64 的
/// jvm.dll」/「已排除非 x64 JRE（x64）」。x64 或无法确认一律按「32 位注册表视图」说明。
fn rejected_arch_label(location: &JreLocation) -> &'static str {
    match location.detected_arch() {
        Some(arch) if !arch.is_x64() => arch.label(),
        _ => "32 位注册表视图，无法确认 jvm.dll 为 x64",
    }
}

/// 「无法确认 `jvm.dll` 为 x64」的具体原因（Warn 明细用）。
fn arch_unknown_reason(location: &JreLocation) -> String {
    match location.jvm_dll.as_deref() {
        Some(jvm_dll) => match location.jvm_arch {
            Some(arch) => format!(
                "{} 为 {}（非 x64 的 JRE 无法被 64 位 mpv 加载）",
                jvm_dll.display(),
                arch.label()
            ),
            None => format!(
                "无法把 {} 的 PE 头解析为 x64（文件可能为空/损坏或被截断）",
                jvm_dll.display()
            ),
        },
        None => {
            #[cfg(windows)]
            let hint = "缺少 bin\\server\\jvm.dll（或 bin\\client\\jvm.dll）——java.exe 存在不代表 JNI 可加载";
            #[cfg(not(windows))]
            let hint =
                "缺少 lib/server/libjvm.so（或 jre/lib/amd64/server/libjvm.so）——java 存在不代表 JNI 可加载";
            hint.to_string()
        }
    }
}

/// 用目录名/注册表值补充版本信息（解析失败保持 `None`）。
fn apply_version_hint(location: &mut JreLocation, hint: Option<&str>) {
    if let Some(hint) = hint {
        if let Some(parsed) = version::parse_java_version(hint) {
            location.major = Some(parsed.major);
            location.version = Some(parsed.label);
            location.update = parsed.update;
        }
    }
}

/// 文件名（UTF-8 可表示时）。
fn path_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// Windows 路径相等比较（大小写不敏感，`/` 与 `\` 等价，折叠重复分隔符并忽略 `\\?\` 前缀）。
#[cfg(windows)]
fn same_path(left: &Path, right: &Path) -> bool {
    fn normalize(path: &Path) -> String {
        // Git Bash/MSYS2 的 `JAVA_HOME=C:/...` 与注册表 `C:\...` 必须视为同一目录，
        // 否则同一个 JRE 会以不同来源重复出现（审查 Minor）。
        let text = path.to_string_lossy().replace('/', r"\");
        // `\\?\C:\...`（canonicalize / 长路径前缀）与 `C:\...` 是同一目录（审查 Nit）。
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        // 折叠重复分隔符（`C:\\Java\\jre8`），再忽略末尾分隔符与大小写。
        let mut normalized = String::with_capacity(text.len());
        for ch in text.chars() {
            if ch == '\\' && normalized.ends_with('\\') {
                continue;
            }
            normalized.push(ch);
        }
        normalized.trim_end_matches('\\').to_ascii_lowercase()
    }
    normalize(left) == normalize(right)
}

/// Unix 路径相等比较：大小写敏感，仅忽略末尾 `/`（不把 `\` 当分隔符）。
#[cfg(not(windows))]
fn same_path(left: &Path, right: &Path) -> bool {
    fn normalize(path: &Path) -> String {
        path.to_string_lossy().trim_end_matches('/').to_string()
    }
    normalize(left) == normalize(right)
}

/// 找 `<root>\<ver>\bin\java.exe` 与 `<root>\<ver>\<jdk-dir>\bin\java.exe` 两种布局。
///
/// 返回 `(JavaHome, 版本提示)` 并按版本/更新号**降序**：`env::subdirectories` 是目录名升序，
/// 会让 `8u412` 排在 `8u512` 之前——JRE 升级后仍误选旧目录。
///
/// 嵌套布局的版本提示：内层目录名常是 `jre`（不含版本号），此时回退外层版本目录名
/// （`deps\jre8\8u512\jre` → `8u512`），否则 `major` 会恒为 `None` 而误报 `Warn`（审查 Minor）。
fn java_homes_under(root: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut homes: Vec<(PathBuf, Option<String>)> = Vec::new();
    for first in env::subdirectories(root) {
        let first_hint = path_file_name(&first);
        if first.join("bin").join(JAVA_EXE).is_file() {
            homes.push((first.clone(), first_hint.clone()));
        }
        for second in env::subdirectories(&first) {
            if second.join("bin").join(JAVA_EXE).is_file() {
                let second_hint = path_file_name(&second);
                let hint = best_version_hint(second_hint, first_hint.clone());
                homes.push((second, hint));
            }
        }
    }
    homes.sort_by(|left, right| {
        java_sort_key(left.1.as_deref())
            .cmp(&java_sort_key(right.1.as_deref()))
            .reverse()
            .then_with(|| left.0.cmp(&right.0))
    });
    homes
}

/// 嵌套目录的版本提示：内层可解析就用内层，否则回退外层版本目录名。
///
/// 审查 Major：外层已明确是 Java [`REQUIRED_MAJOR`]（如 `deps\jre8\8u512`）时，只有内层同样
/// 解析出 `major == REQUIRED_MAJOR` 才采用内层；否则保留外层——`...\8u512\jre-x64` 这类
/// 内层位数目录名/更高版本目录名不得把外层 Java 8 覆盖成别的 major（旧实现在此得到 `Java 64`）。
fn best_version_hint(inner: Option<String>, outer: Option<String>) -> Option<String> {
    let inner_parsed = inner.as_deref().and_then(version::parse_java_version);
    let outer_parsed = outer.as_deref().and_then(version::parse_java_version);
    match (inner_parsed, outer_parsed) {
        (Some(inner_parsed), Some(outer_parsed))
            if outer_parsed.major == REQUIRED_MAJOR && inner_parsed.major != REQUIRED_MAJOR =>
        {
            outer
        }
        (Some(_), _) => inner,
        (None, Some(_)) => outer,
        // 两者都解析不出：保留内层原文（与旧行为一致，`apply_version_hint` 会忽略不可解析文本）。
        (None, None) => inner,
    }
}

/// Java 版本排序键 `(主版本, 更新号)`；无法解析 → `(0, 0)` 排最后。
fn java_sort_key(hint: Option<&str>) -> (u32, u64) {
    hint.and_then(version::parse_java_version)
        .map(|parsed| (parsed.major, parsed.update.unwrap_or(0)))
        .unwrap_or((0, 0))
}

/// 注册表视图优先级（数值大者优先）：64 位视图 `Registry` 必须排在 `WOW6432Node` 之前。
///
/// 否则同一目录在 64 位视图登记 `1.8`、在 WOW6432Node 登记更具体的 `1.8.0_512` 时，
/// 版本排序会让 32 位视图条目赢得去重，丢失 64 位条目的损坏 `jvm.dll` 诊断（审查 Minor）。
fn registry_view_priority(source: JreSource) -> u8 {
    match source {
        JreSource::RegistryWow6432 => 0,
        _ => 1,
    }
}

/// 从注册表 JavaSoft 收集 `JavaHome`（64 位视图进候选，32 位视图仅诊断）。
///
/// 排序（两轮审查）：注册表枚举顺序不可依赖——
/// 1. **视图优先**（审查 Minor）：`JreSource::Registry`（64 位视图）排在
///    `JreSource::RegistryWow6432`（32 位视图）之前。同一目录在两个视图登记时，去重必须保留
///    64 位条目：WOW6432Node 条目在 `jvm.dll` 缺失/损坏时会被当「32 位视图」直接排除，
///    若它顶替了 64 位条目，损坏的 x64 JRE 就拿不到应有的「无法核验」诊断；
/// 2. 同一视图内按 `(主版本, 更新号)` **降序**：`CurrentVersion = "1.8"` 登记与更具体的版本
///    子键 `1.8.0_512` 指向同一目录时，保留信息更完整的提示；并存多个 Java 8 时稳定选更新号大的。
fn registry_java_homes(registry: &dyn RegistryReader) -> Vec<(PathBuf, Option<String>, JreSource)> {
    let bases = [
        (
            Hive::LocalMachine,
            registry::paths::JAVASOFT_JRE,
            JreSource::Registry,
        ),
        (
            Hive::LocalMachine,
            registry::paths::JAVASOFT_JDK,
            JreSource::Registry,
        ),
        (
            Hive::CurrentUser,
            registry::paths::JAVASOFT_JRE,
            JreSource::Registry,
        ),
        (
            Hive::CurrentUser,
            registry::paths::JAVASOFT_JDK,
            JreSource::Registry,
        ),
        (
            Hive::LocalMachine,
            registry::paths::JAVASOFT_JRE_WOW6432,
            JreSource::RegistryWow6432,
        ),
        (
            Hive::LocalMachine,
            registry::paths::JAVASOFT_JDK_WOW6432,
            JreSource::RegistryWow6432,
        ),
        (
            Hive::CurrentUser,
            registry::paths::JAVASOFT_JRE_WOW6432,
            JreSource::RegistryWow6432,
        ),
        (
            Hive::CurrentUser,
            registry::paths::JAVASOFT_JDK_WOW6432,
            JreSource::RegistryWow6432,
        ),
    ];

    // 1) 收集原始条目（含 CurrentVersion 与全部版本子键；同一路径可能出现多次）。
    let mut raw: Vec<(PathBuf, Option<String>, JreSource)> = Vec::new();
    let mut push_raw = |home: String, hint: Option<String>, source: JreSource| {
        let trimmed = home.trim();
        if trimmed.is_empty() {
            return;
        }
        raw.push((PathBuf::from(trimmed), hint, source));
    };
    for (hive, base, source) in bases {
        // a) CurrentVersion → <base>\<CurrentVersion>\JavaHome
        if let Some(current) = registry.read_string(hive, base, "CurrentVersion") {
            let version_key = format!(r"{base}\{current}");
            if let Some(home) = registry.read_string(hive, &version_key, "JavaHome") {
                push_raw(home, Some(current), source);
            }
        }
        // b) 枚举版本子键（1.8 / 1.8.0_512 / 17 …）：机器上可能装多版本、CurrentVersion 不指向 8。
        for version_key in registry.subkey_names(hive, base) {
            let subkey = format!(r"{base}\{version_key}");
            if let Some(home) = registry.read_string(hive, &subkey, "JavaHome") {
                push_raw(home, Some(version_key), source);
            }
        }
    }

    // 2) 先按视图优先级（64 位视图优先），再按 (主版本, 更新号) 降序（稳定排序：同键保留来源顺序）。
    raw.sort_by(|left, right| {
        registry_view_priority(right.2)
            .cmp(&registry_view_priority(left.2))
            .then_with(|| java_sort_key(right.1.as_deref()).cmp(&java_sort_key(left.1.as_deref())))
    });

    // 3) 按 Windows 路径去重（大小写/斜杠不敏感）：先出现的（信息更完整）提示胜出。
    let mut homes: Vec<(PathBuf, Option<String>, JreSource)> = Vec::new();
    for (path, hint, source) in raw {
        if homes
            .iter()
            .any(|(existing, _, _)| same_path(existing, &path))
        {
            continue;
        }
        homes.push((path, hint, source));
    }
    homes
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::registry::MockRegistry;
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};

    fn env_with_root(root: &TempDir) -> ProbeEnv {
        ProbeEnv::for_test(root.path())
    }

    /// 构造一个 JRE 目录：`bin\java.exe` 占位 + 可选 `bin\server\jvm.dll`（带 PE Machine）。
    fn write_jre(root: &TempDir, java_home: &str, jvm_machine: Option<u16>) {
        let jvm = jvm_machine.map(fake_pe);
        write_jre_binaries(root, java_home, None, jvm.as_deref());
    }

    /// 更细粒度的夹具：可指定 `java.exe` 的 PE 架构与 `jvm.dll` 的原始字节（空/损坏场景）。
    fn write_jre_binaries(
        root: &TempDir,
        java_home: &str,
        exe_machine: Option<u16>,
        jvm_bytes: Option<&[u8]>,
    ) {
        let java_exe = match exe_machine {
            Some(machine) => fake_pe(machine),
            None => b"stub-java".to_vec(),
        };
        root.write(&format!("{java_home}/bin/java.exe"), &java_exe);
        if let Some(bytes) = jvm_bytes {
            root.write(&format!("{java_home}/bin/server/jvm.dll"), bytes);
        }
    }

    #[test]
    fn java_home_candidate_wins() {
        let root = TempDir::new("jre-java-home");
        let env = ProbeEnv {
            java_home: Some(root.path().join("jdk8u512-b09-jre")),
            ..env_with_root(&root)
        };
        root.write("jdk8u512-b09-jre/bin/java.exe", b"stub");

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.source, JreSource::JavaHome);
        assert_eq!(location.major, Some(8));
        assert_eq!(location.version.as_deref(), Some("8u512-b09"));
    }

    #[test]
    fn prefers_java8_over_newer_java_home() {
        let root = TempDir::new("jre-prefer-8");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk-17.0.2"));
        root.write("jdk-17.0.2/bin/java.exe", b"stub");
        write_jre(&root, "local/Blushift/deps/jre8/8u512", Some(MACHINE_X64));

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.major, Some(8));
        assert_eq!(location.source, JreSource::InstalledDeps);
        assert_eq!(location.version.as_deref(), Some("8u512"));
        assert_eq!(location.jvm_arch, Some(PeArch::X64));
    }

    #[test]
    fn nested_jre_layout_is_supported() {
        let root = TempDir::new("jre-nested");
        let env = env_with_root(&root);
        // DEPENDENCIES.md 的实际布局：deps\jre8\8u512\jdk8u512-b09-jre\bin\java.exe
        write_jre(
            &root,
            "local/Blushift/deps/jre8/8u512/jdk8u512-b09-jre",
            Some(MACHINE_X64),
        );

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(
            location.java_home,
            root.path()
                .join("local/Blushift/deps/jre8/8u512/jdk8u512-b09-jre")
        );
        assert_eq!(location.major, Some(8));
        assert_eq!(location.version.as_deref(), Some("8u512-b09"));
        assert_eq!(location.source, JreSource::InstalledDeps);
    }

    #[test]
    fn registry_javahome_is_used_as_fallback() {
        let root = TempDir::new("jre-registry");
        let env = env_with_root(&root);
        let java_home = root.path().join("Java/jre1.8.0_512");
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));

        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::JAVASOFT_JRE,
                "CurrentVersion",
                "1.8",
            )
            .with_string(
                Hive::LocalMachine,
                &format!("{}\\1.8", registry::paths::JAVASOFT_JRE),
                "JavaHome",
                java_home.to_str().unwrap(),
            );

        let location = locate(&registry, &env).unwrap();
        assert_eq!(location.source, JreSource::Registry);
        assert_eq!(location.major, Some(8));
        assert_eq!(location.java_home, java_home);
    }

    #[test]
    fn registry_subkey_scan_finds_java8_when_current_version_is_newer() {
        let root = TempDir::new("jre-registry-scan");
        let env = env_with_root(&root);
        let java8 = root.path().join("Java/jre1.8.0_512");
        let java17 = root.path().join("Java/jre17");
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));
        write_jre(&root, "Java/jre17", Some(MACHINE_X64));

        let base = registry::paths::JAVASOFT_JRE;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "17")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\17"),
                "JavaHome",
                java17.to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8"),
                "JavaHome",
                java8.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "17")
            .with_subkey(Hive::LocalMachine, base, "1.8");

        let candidates = locate_all(&registry, &env);
        assert_eq!(candidates.len(), 2);
        let chosen = locate(&registry, &env).unwrap();
        assert_eq!(chosen.major, Some(8));
        assert_eq!(chosen.java_home, java8);
        assert!(chosen.version.as_deref().unwrap().contains("1.8"));
    }

    #[test]
    fn registry_java_home_is_deduplicated_against_java_home_env() {
        let root = TempDir::new("jre-dedupe");
        let java_home = root.path().join("Java/jre1.8.0_512");
        let mut env = env_with_root(&root);
        env.java_home = Some(java_home.clone());
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));

        // 注册表登记同一目录，但用了大写 + 正斜杠 + 末尾分隔符（Git Bash/MSYS2 风格）。
        let registry_style = format!(
            "{}/",
            java_home
                .to_string_lossy()
                .replace('\\', "/")
                .to_uppercase()
        );
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::JAVASOFT_JRE,
                "CurrentVersion",
                "1.8",
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{}\1.8", registry::paths::JAVASOFT_JRE),
                "JavaHome",
                &registry_style,
            );

        // 同一目录只保留一次（大小写 / `/` 与 `\` / 末尾分隔符差异也算同一目录）。
        let candidates = locate_all(&registry, &env);
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].source, JreSource::JavaHome);
    }

    #[test]
    fn registry_style_forward_slash_java_home_matches_registry_entry() {
        // JAVA_HOME 用正斜杠、注册表用反斜杠：定位/去重必须视作同一目录（否则会重复探测）。
        let root = TempDir::new("jre-slash-dedupe");
        let java_home = root.path().join("Java/jre1.8.0_512");
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));
        let mut env = env_with_root(&root);
        let slash_style = std::path::PathBuf::from(java_home.to_string_lossy().replace('\\', "/"));
        env.java_home = Some(slash_style);

        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                registry::paths::JAVASOFT_JRE,
                "CurrentVersion",
                "1.8",
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{}\1.8", registry::paths::JAVASOFT_JRE),
                "JavaHome",
                java_home.to_str().unwrap(),
            );

        let candidates = locate_all(&registry, &env);
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].source, JreSource::JavaHome);
        assert_eq!(candidates[0].version.as_deref(), Some("1.8.0_512"));
    }

    #[test]
    fn deps_multiple_updates_pick_highest_update_number() {
        let root = TempDir::new("jre-multi-update");
        let env = env_with_root(&root);
        // 目录名升序时 `8u412` 在前；修复后必须选更新号更大的 `8u512`。
        write_jre(&root, "local/Blushift/deps/jre8/8u412", Some(MACHINE_X64));
        write_jre(&root, "local/Blushift/deps/jre8/8u512", Some(MACHINE_X64));

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.version.as_deref(), Some("8u512"));
        assert_eq!(location.update, Some(512));
        assert!(
            location.java_home.ends_with(r"8u512"),
            "{:?}",
            location.java_home
        );
        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Ok);
    }

    #[test]
    fn wow6432_32bit_jre_is_never_reported_ok() {
        let root = TempDir::new("jre-wow6432");
        let env = env_with_root(&root);
        // 32 位 JRE8 登记在 WOW6432Node；jvm.dll 明确为 x86。
        let java_home = root.path().join("Java/jre1.8.0_412");
        write_jre(&root, "Java/jre1.8.0_412", Some(MACHINE_X86));
        let base = registry::paths::JAVASOFT_JRE_WOW6432;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8"),
                "JavaHome",
                java_home.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "1.8");

        // 32 位视图不进可用候选。
        assert!(locate_all(&registry, &env).is_empty());
        assert!(locate(&registry, &env).is_none());
        let result = probe(&registry, &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert_ne!(result.state, ProbeState::Ok);
        assert!(result.detail.contains("32 位"), "{}", result.detail);
        assert_eq!(result.path, Some(java_home));
        assert_eq!(result.version, None);
    }

    #[test]
    fn wow6432_32bit_jre_does_not_outrank_x64_jre() {
        let root = TempDir::new("jre-wow6432-vs-x64");
        let env = env_with_root(&root);
        let x86_home = root.path().join("Java32/jre1.8.0_412");
        let x64_home = root.path().join("Java/jre1.8.0_512");
        write_jre(&root, "Java32/jre1.8.0_412", Some(MACHINE_X86));
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));

        let base64 = registry::paths::JAVASOFT_JRE;
        let base32 = registry::paths::JAVASOFT_JRE_WOW6432;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base32, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base32}\1.8"),
                "JavaHome",
                x86_home.to_str().unwrap(),
            )
            .with_string(Hive::LocalMachine, base64, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base64}\1.8"),
                "JavaHome",
                x64_home.to_str().unwrap(),
            );

        let location = locate(&registry, &env).unwrap();
        assert_eq!(location.java_home, x64_home);
        assert_eq!(location.jvm_arch, Some(PeArch::X64));
        assert!(location.is_verified_x64());
        let result = probe(&registry, &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert!(result.detail.contains("已核验"), "{}", result.detail);
    }

    #[test]
    fn deps_x86_jre_is_excluded_in_favour_of_x64() {
        let root = TempDir::new("jre-x86-deps");
        let env = env_with_root(&root);
        write_jre(&root, "local/Blushift/deps/jre8/8u412", Some(MACHINE_X86));
        write_jre(&root, "local/Blushift/deps/jre8/8u512", Some(MACHINE_X64));

        let scan = scan(&MockRegistry::new(), &env);
        assert_eq!(scan.usable.len(), 1);
        assert_eq!(scan.rejected.len(), 1);
        assert_eq!(scan.rejected[0].jvm_arch, Some(PeArch::X86));
        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.version.as_deref(), Some("8u512"));
    }

    #[test]
    fn java8_without_jvm_dll_is_warn_not_ok() {
        let root = TempDir::new("jre-no-jvm");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk8u512-b09-jre"));
        // 回归（Blocking ①）：真实 `bin\java.exe` 是合法 x64 PE，但 `jvm.dll` 缺失。
        // 旧实现用 `java.exe` 的 PE 回退 `arch`，会谎报 Ok +「已核验 jvm.dll 为 x64」。
        write_jre_binaries(
            &root,
            "jdk8u512-b09-jre",
            Some(MACHINE_X64),
            None, // 没有 jvm.dll
        );

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert!(location.jvm_dll.is_none());
        assert_eq!(location.jvm_arch, None, "jvm_arch 只能来自 jvm.dll");
        assert_eq!(location.exe_arch, Some(PeArch::X64));
        assert!(!location.is_verified_x64());

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("jvm.dll"), "{}", result.detail);
        assert!(
            !result.detail.contains("已核验"),
            "缺失 jvm.dll 不得声称已核验: {}",
            result.detail
        );
        // 版本仍来自目录名（不是伪造 "unknown"）。
        assert_eq!(result.version.as_deref(), Some("8u512-b09"));
    }

    #[test]
    fn java8_with_zero_byte_jvm_dll_is_warn_not_ok() {
        let root = TempDir::new("jre-zero-jvm");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk8u512-b09-jre"));
        write_jre_binaries(&root, "jdk8u512-b09-jre", Some(MACHINE_X64), Some(b""));

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("jvm.dll"), "{}", result.detail);
        assert!(result.detail.contains("PE"), "{}", result.detail);
        assert!(!result.detail.contains("已核验"), "{}", result.detail);
    }

    #[test]
    fn java8_with_corrupt_jvm_dll_is_warn_not_ok() {
        let root = TempDir::new("jre-corrupt-jvm");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk8u512-b09-jre"));
        // 非 PE（损坏/被截断）的 jvm.dll：即使 java.exe 是 x64 也不能报 Ok。
        write_jre_binaries(
            &root,
            "jdk8u512-b09-jre",
            Some(MACHINE_X64),
            Some(b"not-a-pe-file"),
        );

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("jvm.dll"), "{}", result.detail);
        assert!(
            result.detail.contains("PE 头"),
            "损坏文件应说明具体原因: {}",
            result.detail
        );
        assert!(!result.detail.contains("已核验"), "{}", result.detail);
    }

    #[test]
    fn x86_java_exe_without_jvm_dll_is_rejected() {
        let root = TempDir::new("jre-x86-no-jvm");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jre1.8.0_412"));
        // jvm.dll 缺失，但 java.exe 明确是 32 位 → 必须排除（不得当可用候选给 Warn 之外的机会）。
        write_jre_binaries(&root, "jre1.8.0_412", Some(MACHINE_X86), None);

        let scan = scan(&MockRegistry::new(), &env);
        assert!(scan.usable.is_empty(), "{scan:?}");
        assert_eq!(scan.rejected.len(), 1);
        assert_eq!(scan.rejected[0].exe_arch, Some(PeArch::X86));
        assert_eq!(scan.rejected[0].jvm_arch, None);
        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("32 位"), "{}", result.detail);
    }

    #[test]
    fn broken_java_home_does_not_shadow_verified_deps_jre() {
        let root = TempDir::new("jre-broken-java-home");
        let mut env = env_with_root(&root);
        // JAVA_HOME 指向 x64 但缺 jvm.dll 的 Java 8（只能 Warn）。
        env.java_home = Some(root.path().join("broken/jdk8u512-b09-jre"));
        write_jre_binaries(&root, "broken/jdk8u512-b09-jre", Some(MACHINE_X64), None);
        // deps 下是已核验 x64 的 JRE8（可报 Ok）。
        write_jre(&root, "local/Blushift/deps/jre8/8u512", Some(MACHINE_X64));

        // pick_preferred 第一档必须优先「Java 8 且已核验 x64」。
        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.source, JreSource::InstalledDeps);
        assert!(location.is_verified_x64());

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert!(result.detail.contains("已核验"), "{}", result.detail);
    }

    #[test]
    fn registry_versions_are_sorted_by_update_number_desc() {
        let root = TempDir::new("jre-registry-sort");
        let env = env_with_root(&root);
        let home_412 = root.path().join("Java/jre1.8.0_412");
        let home_512 = root.path().join("Java/jre1.8.0_512");
        write_jre(&root, "Java/jre1.8.0_412", Some(MACHINE_X64));
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));

        let base = registry::paths::JAVASOFT_JRE;
        // 注册表枚举顺序故意把 412 放在前面（CurrentVersion 也指向 412）。
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8"),
                "JavaHome",
                home_412.to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8.0_412"),
                "JavaHome",
                home_412.to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8.0_512"),
                "JavaHome",
                home_512.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "1.8.0_412")
            .with_subkey(Hive::LocalMachine, base, "1.8.0_512");

        let candidates = locate_all(&registry, &env);
        let labels: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.version.as_deref().unwrap_or("?"))
            .collect();
        assert_eq!(candidates.len(), 2, "{labels:?}");
        assert!(labels[0].contains("512"), "更新号大的应排第一: {labels:?}");
        let location = locate(&registry, &env).unwrap();
        assert_eq!(location.java_home, home_512);
        assert_eq!(location.update, Some(512));
    }

    #[test]
    fn registry_current_version_hint_does_not_discard_specific_subkey_hint() {
        // CurrentVersion = "1.8" 与子键 1.8.0_512 指向同一目录：去重后应保留更完整的提示。
        // 目录名 `current` 不含版本号（审查 Nit）：否则即使注册表去重丢了子键提示，
        // `choose_version_label` 仍能从目录名补出 `1.8.0_512`，测不到去重本身。
        let root = TempDir::new("jre-registry-specific-hint");
        let env = env_with_root(&root);
        let java_home = root.path().join("Java/current");
        write_jre(&root, "Java/current", Some(MACHINE_X64));

        let base = registry::paths::JAVASOFT_JRE;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8"),
                "JavaHome",
                java_home.to_str().unwrap(),
            )
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8.0_512"),
                "JavaHome",
                java_home.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "1.8")
            .with_subkey(Hive::LocalMachine, base, "1.8.0_512");

        let candidates = locate_all(&registry, &env);
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].update, Some(512), "{candidates:?}");
        assert_eq!(candidates[0].version.as_deref(), Some("1.8.0_512"));
    }

    #[test]
    fn nested_jre_with_unparseable_inner_dir_uses_outer_version_hint() {
        // 布局 `deps\jre8\8u512\jre`：内层目录名 `jre` 不含版本号，必须回退外层 `8u512`。
        let root = TempDir::new("jre-nested-inner-jre");
        let env = env_with_root(&root);
        write_jre(
            &root,
            "local/Blushift/deps/jre8/8u512/jre",
            Some(MACHINE_X64),
        );

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.major, Some(8), "{location:?}");
        assert_eq!(location.version.as_deref(), Some("8u512"));
        assert_eq!(location.update, Some(512));
        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
    }

    #[test]
    fn missing_jre_is_reported_as_missing() {
        let root = TempDir::new("jre-missing");
        let env = env_with_root(&root);
        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.id, ID);
        assert_eq!(result.state, ProbeState::Missing);
        assert_eq!(result.version, None);
    }

    #[test]
    fn non_java8_is_outdated() {
        let root = TempDir::new("jre-outdated");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk-21.0.1"));
        write_jre(&root, "jdk-21.0.1", Some(MACHINE_X64));

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Outdated);
        assert!(result.detail.contains("Java 21"), "{}", result.detail);
        assert_eq!(result.version.as_deref(), Some("21.0.1"));
    }

    #[test]
    fn java8_ok_and_path_points_to_java_home() {
        let root = TempDir::new("jre-ok");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jdk8u512-b09-jre"));
        write_jre(&root, "jdk8u512-b09-jre", Some(MACHINE_X64));

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert_eq!(result.path, Some(root.path().join("jdk8u512-b09-jre")));
        assert!(result.detail.contains("JAVA_HOME"));
        assert!(result.detail.contains("已核验"));
    }

    #[test]
    fn jre_without_version_does_not_fake_unknown_version() {
        let root = TempDir::new("jre-unknown-version");
        let mut env = env_with_root(&root);
        env.java_home = Some(root.path().join("jre"));
        write_jre(&root, "jre", Some(MACHINE_X64));

        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Warn);
        assert!(result.detail.contains("无法从路径推断"));
        // 修复点：不再伪造 "unknown"（Display 会变成 `vunknown`）。
        assert_eq!(result.version, None);
        assert!(!result.to_string().contains("vunknown"), "{result}");
    }

    /// 回归（Major）：`choose_version_label` 以显式 `hint` 为准，位数目录名/同键目录名不得反选。
    #[test]
    fn choose_version_label_prefers_hint_over_bitness_directory_name() {
        // 注册表提示 1.8.0_512 + 目录名 `jre64`（旧解析会得到 Java 64）→ 必须保持 Java 8。
        assert_eq!(
            choose_version_label(Some("1.8.0_512"), Path::new(r"C:\Java\jre64")).as_deref(),
            Some("1.8.0_512")
        );
        // hint 只到 1.8：目录名同主版本且更新号更大 → 允许补全为更具体的目录名。
        assert_eq!(
            choose_version_label(Some("1.8"), Path::new(r"C:\Java\jre1.8.0_512")).as_deref(),
            Some("jre1.8.0_512")
        );
        // 目录名更新号更小或与 hint 同键：保持 hint（旧 `max_by_key` 同键会反选目录名）。
        assert_eq!(
            choose_version_label(Some("1.8.0_512"), Path::new(r"C:\Java\jre1.8.0_412")).as_deref(),
            Some("1.8.0_512")
        );
        assert_eq!(
            choose_version_label(Some("1.8.0_512"), Path::new(r"C:\Java\jre1.8.0_512")).as_deref(),
            Some("1.8.0_512")
        );
        // 目录名主版本不同（17）：hint 权威，绝不改写成 17。
        assert_eq!(
            choose_version_label(Some("1.8.0_512"), Path::new(r"C:\Java\jdk-17.0.2")).as_deref(),
            Some("1.8.0_512")
        );
        // hint 不可解析 → 回退目录名；两者都不可解析 → None（不保留不可解析原文）。
        assert_eq!(
            choose_version_label(Some("current"), Path::new(r"C:\Java\jre1.8.0_512")).as_deref(),
            Some("jre1.8.0_512")
        );
        assert_eq!(
            choose_version_label(Some("current"), Path::new(r"C:\Java\jre")),
            None
        );
    }

    /// 回归（Major）：外层已是 Java 8 时，内层位数目录名不得覆盖外层版本提示。
    #[test]
    fn best_version_hint_keeps_outer_java8_over_bitness_inner_dir() {
        assert_eq!(
            best_version_hint(Some("jre-x64".to_string()), Some("8u512".to_string())).as_deref(),
            Some("8u512")
        );
        // 内层同样是 Java 8 → 采用更具体的内层。
        assert_eq!(
            best_version_hint(Some("8u412".to_string()), Some("8u512".to_string())).as_deref(),
            Some("8u412")
        );
        // 外层不是 Java 8 → 内层可解析就用内层。
        assert_eq!(
            best_version_hint(Some("8u512".to_string()), Some("17".to_string())).as_deref(),
            Some("8u512")
        );
        // 内层不可解析 → 回退外层；两者都不可解析 → 保留内层原文。
        assert_eq!(
            best_version_hint(Some("jre".to_string()), Some("8u512".to_string())).as_deref(),
            Some("8u512")
        );
        assert_eq!(
            best_version_hint(Some("jre".to_string()), Some("current".to_string())).as_deref(),
            Some("jre")
        );
    }

    /// 回归（Major）：注册表 `1.8.0_512` 指向目录名含 `64` 的 x64 JRE 时仍判 Java 8 `Ok`。
    #[test]
    fn registry_hint_not_overridden_by_bitness_directory_name() {
        let root = TempDir::new("jre-registry-bitness-dir");
        let env = env_with_root(&root);
        let java_home = root.path().join("Java/jre64");
        write_jre(&root, "Java/jre64", Some(MACHINE_X64));

        let base = registry::paths::JAVASOFT_JRE;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8.0_512"),
                "JavaHome",
                java_home.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "1.8.0_512");

        let location = locate(&registry, &env).unwrap();
        assert_eq!(location.major, Some(8), "{location:?}");
        assert_eq!(location.version.as_deref(), Some("1.8.0_512"));
        assert_eq!(location.java_home, java_home);
        let result = probe(&registry, &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert!(result.detail.contains("已核验"), "{}", result.detail);
    }

    /// 回归（Major）：嵌套目录 `deps\jre8\8u512\jre-x64` 不得被误判为 Java 64。
    #[test]
    fn nested_bitness_directory_does_not_misjudge_java8() {
        let root = TempDir::new("jre-nested-bitness");
        let env = env_with_root(&root);
        write_jre(
            &root,
            "local/Blushift/deps/jre8/8u512/jre-x64",
            Some(MACHINE_X64),
        );

        let location = locate(&MockRegistry::new(), &env).unwrap();
        assert_eq!(location.major, Some(8), "{location:?}");
        assert_eq!(location.version.as_deref(), Some("8u512"));
        let result = probe(&MockRegistry::new(), &env);
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
    }

    /// 回归（Minor）：同一目录在 64 位视图与 WOW6432Node 登记时，去重保留 64 位视图条目。
    #[test]
    fn registry_64bit_view_wins_dedup_over_wow6432_view_for_same_path() {
        let root = TempDir::new("jre-registry-view-priority");
        let env = env_with_root(&root);
        let java_home = root.path().join("Java/jre1.8.0_512");
        write_jre(&root, "Java/jre1.8.0_512", Some(MACHINE_X64));

        let base64 = registry::paths::JAVASOFT_JRE;
        let base32 = registry::paths::JAVASOFT_JRE_WOW6432;
        let path_text = java_home.to_str().unwrap().to_string();
        let registry = MockRegistry::new()
            // 32 位视图登记更具体的 1.8.0_512（旧排序会让它赢得去重、顶替 64 位条目）。
            .with_string(Hive::LocalMachine, base32, "CurrentVersion", "1.8.0_512")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base32}\1.8.0_512"),
                "JavaHome",
                &path_text,
            )
            .with_string(Hive::LocalMachine, base64, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base64}\1.8"),
                "JavaHome",
                &path_text,
            );

        let candidates = locate_all(&registry, &env);
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(
            candidates[0].source,
            JreSource::Registry,
            "64 位视图必须赢得去重: {candidates:?}"
        );
        // 版本提示仍从目录名补全为更具体的 1.8.0_512（hint 1.8 + 同主版本更大更新号）。
        assert_eq!(candidates[0].update, Some(512), "{candidates:?}");
        assert_eq!(candidates[0].version.as_deref(), Some("1.8.0_512"));
    }

    /// 回归（Minor）：WOW6432Node 缺 `jvm.dll` 且 `java.exe` 是 x64 时，诊断不得自相矛盾。
    #[test]
    fn wow6432_x64_java_exe_without_jvm_dll_reports_view_limitation() {
        let root = TempDir::new("jre-wow6432-x64-exe");
        let env = env_with_root(&root);
        let java_home = root.path().join("Java32/jre1.8.0_512");
        write_jre_binaries(&root, "Java32/jre1.8.0_512", Some(MACHINE_X64), None);

        let base = registry::paths::JAVASOFT_JRE_WOW6432;
        let registry = MockRegistry::new()
            .with_string(Hive::LocalMachine, base, "CurrentVersion", "1.8")
            .with_string(
                Hive::LocalMachine,
                &format!(r"{base}\1.8"),
                "JavaHome",
                java_home.to_str().unwrap(),
            )
            .with_subkey(Hive::LocalMachine, base, "1.8");

        let scan = scan(&registry, &env);
        assert!(scan.usable.is_empty(), "{scan:?}");
        assert_eq!(scan.rejected.len(), 1);

        let result = probe(&registry, &env);
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(
            result
                .detail
                .contains("32 位注册表视图，无法确认 jvm.dll 为 x64"),
            "{}",
            result.detail
        );
        // 旧文案会输出「检测到 x64 的 JRE……非 x64 的 jvm.dll」/「非 x64 JRE（x64）」。
        assert!(
            !result.detail.contains("检测到 x64 的 JRE"),
            "{}",
            result.detail
        );
        assert!(
            !result.detail.contains("非 x64 JRE（x64）"),
            "{}",
            result.detail
        );
    }

    /// 回归（Nit）：`same_path` 折叠重复分隔符、剥 `\\?\` 前缀，但不得把不同路径判等。
    #[test]
    fn same_path_normalizes_separators_verbatim_prefix_and_case() {
        assert!(same_path(
            Path::new(r"C:\Java\jre8"),
            Path::new(r"c:/java/jre8\")
        ));
        assert!(same_path(
            Path::new(r"C:\Java\jre8"),
            Path::new(r"C:\Java\\jre8")
        ));
        assert!(same_path(
            Path::new(r"\\?\C:\Java\jre8"),
            Path::new(r"C:\Java\jre8")
        ));
        assert!(!same_path(
            Path::new(r"C:\Java\jre8"),
            Path::new(r"C:\Java\jre17")
        ));
        assert!(!same_path(
            Path::new(r"C:\Java\jre8"),
            Path::new(r"D:\Java\jre8")
        ));
    }
}

/// Linux 专属：`java`（无 `.exe`）+ `lib/server/libjvm.so`（ELF，不做 PE 校验）。
#[cfg(all(test, not(windows)))]
mod linux_tests {
    use super::*;
    use crate::deps::registry::MockRegistry;
    use crate::deps::test_support::TempDir;

    fn write_linux_jre(root: &TempDir, relative_home: &str, with_libjvm: bool) -> PathBuf {
        let home = root.path().join(relative_home);
        root.write(
            &format!("{relative_home}/bin/java"),
            b"\x7fELFjava-stub",
        );
        if with_libjvm {
            root.write(
                &format!("{relative_home}/lib/server/libjvm.so"),
                b"\x7fELFjvm-stub",
            );
        }
        home
    }

    #[test]
    fn linux_java8_with_libjvm_so_is_ok() {
        let root = TempDir::new("jre-linux-ok");
        let home = write_linux_jre(&root, "jre/java-8-openjdk-amd64", true);
        let mut env = ProbeEnv::for_test(root.path());
        env.java_home = Some(home.clone());
        let registry = MockRegistry::new();

        let location = locate(&registry, &env).expect("Linux JAVA_HOME 应被识别");
        assert_eq!(location.java_home, home);
        assert_eq!(location.major, Some(REQUIRED_MAJOR));
        assert_eq!(
            location
                .jvm_dll
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str()),
            Some(JVM_DLL),
            "Linux 必须定位 libjvm.so（不是 jvm.dll）"
        );
        assert!(
            location.jvm_arch.is_none() && location.exe_arch.is_none(),
            "Linux ELF 不应做 Windows PE 架构核验"
        );
        assert!(location.is_verified_x64(), "存在 libjvm.so 即可加载 JNI");
        assert_eq!(probe(&registry, &env).state, ProbeState::Ok);
    }

    #[test]
    fn linux_java8_without_libjvm_so_is_warn_not_ok() {
        let root = TempDir::new("jre-linux-missing-jvm");
        let home = write_linux_jre(&root, "jre/java-8-openjdk-amd64", false);
        // 直接构造候选（不扫描宿主系统 JRE，避免 CI 机器装了 Java 8 时误取系统候选）。
        let location = make_candidate(home, JreSource::JavaHome, None).expect("java 存在即候选");
        assert_eq!(location.major, Some(REQUIRED_MAJOR));
        assert!(location.jvm_dll.is_none());
        assert!(!location.is_verified_x64(), "缺少 libjvm.so 绝不报可用");
        assert!(
            arch_unknown_reason(&location).contains("libjvm.so"),
            "{}",
            arch_unknown_reason(&location)
        );
    }
}
