# PS1 / PS2 单盘工作流（实验性）

在桌面应用左侧选择光驱，放入光盘。应用会在已挂载的光盘上检查 `SYSTEM.CNF` 和启动文件头，识别成功后自动打开「PS1 / PS2」备份页。启动时会自动识别已经有盘且空闲的光驱。

识别失败时，在光驱页手动选择「PlayStation → PS1 / PS2」。若当前显示其他盘型，在顶栏「光驱选项 → 光盘类型」中切换。已有镜像请用「本地文件 → PlayStation 镜像」，无需连接光驱。「自动备份」只处理影碟和音乐 CD。

桌面和统一 CLI 使用同一套镜像识别与光驱备份逻辑。仅处理有权使用的介质。Windows x64 和 Linux x64 无需填写工具路径，确认后可按需安装，已有合格副本直接复用。程序不下载游戏或 BIOS，不启动游戏，不自动弹仓。一次只处理指定的一张盘，独立于视频抓取守护进程，不向 WebUI 开放。

## 识别已有镜像

```text
blushift-cli ps probe --source /srv/rips/disc.cue --json
```

不需要外部工具。传入本机绝对路径：ISO、单轨 BIN 或 CUE。多轨 CD 请选择 CUE，不能从单个 BIN 猜出其他音轨。支持首轨为数据、后续为音频的常规布局，CUE 只能引用同目录的 BINARY `.bin`。支持 2048 字节逻辑数据及 2352 字节 Mode 1 / Mode 2 Form 1 引导扇区。

识别会检查 ISO9660 目录、`SYSTEM.CNF` 的 `BOOT` / `BOOT2` 和 PS-X EXE / MIPS ELF32 文件头。仅在缺少 CNF 时尝试根目录 `PSX.EXE`。`platform` 标明世代，`bootPath`、`trackCount`、`firstDataFrame` 说明启动文件和布局。规范文件名 `SLUS_123.45` 产生 `titleId: "SLUS-12345"`，不能推导时返回空值。识别不证明每个扇区正确或游戏可运行。

## 预演和执行

首次使用时，点击「打开设置」，开启「允许外部工具」并保存。返回光盘备份，点击「选择文件夹」，然后点「检查备份设置」。核对工具来源、SHA-256 和保存位置。点「开始备份」即批准本次操作。缺少托管工具时按钮显示「下载 redumper 并备份」，指定自备版本时显示「运行所选工具并备份」。修改参数后请重新检查。

Linux 可将以下示例中的程序名换成 `blushift-linux-headless`。`schema --json` 中的 `input_schemas.ps_run_request` 是机器接口。请求为不超过 1 MiB 的 UTF-8 JSON 对象，`--request -` 从标准输入读取。例：等待指定光驱插入一张盘，仅备份这张盘：

```json
{
  "action": "raw",
  "drive": "/dev/sr0",
  "waitForDiscSeconds": 600,
  "outputDir": "/srv/rips/new-disc"
}
```

```text
blushift-cli ps run --request plan.json --dry-run --json
blushift-cli ps run --request approved.json --progress --json
```

1. `outputDir` 必须尚不存在，父目录已存在。所有工具、镜像和输出路径均为本机绝对路径。Windows 光驱如 `F:`，工具使用 `.exe`；Linux 需要未挂载的 `/dev/srN`、唯一的 `/dev/sgN` 映射及相应访问权限。未指定等待时间时立即调用工具；指定时范围是 1–86400 秒。
2. `ps run` 仅接收 `action: "raw"` 和指定光驱。`expectedPlatform`（`ps1` / `ps2`）和 `expectedTitleId`（如 `SLUS-12345`）可选，在抓取后、正式发布前核对；不能阻止读取放错的盘。已有镜像只用于 `ps probe`。
3. 预演只检查参数和本机工具，不联网、不读光驱、不建目录、不运行工具。核对返回的 `redumper` 的 `managed`、`ready`、`path` 和 `sha256`。自备时指定 `redumperPath`，路径无效不会改用托管版。
4. 桌面端在检查结果下方点击对应的操作按钮即可。CLI 在原请求中加 `confirmOwnedDisc:true`，将独立核准的程序 SHA-256 填入 `approvedRedumperSha256`，保存为 `approved.json`。只有同意下载缺失的托管版时才加 `allowDownloads:true`。不要把预演报告当作请求回传。

每个外部步骤开始前复核工具摘要，单步上限两小时；工具以当前用户权限运行，并不在沙盒内。`--progress` 将阶段事件写到 stderr，`--json` 在 stdout 返回一份结果。Ctrl+C 请求取消。退出码 2 为参数或批准问题，3 为输入或光驱问题，4 为工具不可用，5 为执行失败或取消，6 为输出或产物校验失败。

## 预装和离线导入

```text
blushift-cli ps install-redumper --dry-run --json
blushift-cli ps install-redumper --offline <官方ZIP绝对路径> --json
```

省略 `--offline` 和 `--dry-run` 即请求在线安装。离线导入使用当前平台的锁定 ZIP，不回退到联网。安装成功不等于批准执行。

## 输出格式与故障排查

- [redumper](https://github.com/superg/redumper/tree/cef1dbbdeb8c3a2953fc3884f6e66e1c939a9dd5)：在新建的 `capture.partial` 中依次调用 `redumper dump --drive=<设备> --image-name=disc` 和 `redumper split --image-name=disc`。不强制分轨。校验后发布为 `capture`，`backupFiles` 给出 CUE 与引用的全部 BIN，或单个 ISO 的长度和 SHA-256。其他上游侧车随目录保留，不计入该清单。CD 保留 2352 字节轨道及音轨；PS2 DVD 采用 2048 字节逻辑 ISO，不是物理母盘副本。摘要可供后续比对，不代表与独立数据库核验一致。
- 常规 PS1 / PS2 游戏数据可直接读取，不需要 PS3 的盘级密钥流程。没有单独的 `decrypt` 动作，不处理专有加密、引导认证或其他特殊保护；不兼容的光驱、盘面和非标准布局可能失败。
- 失败或取消后检查 `dump.log`、`split.log` 和 `capture.partial`。重试时使用新的输出目录。
