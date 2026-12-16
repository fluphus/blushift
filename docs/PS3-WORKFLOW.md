# PS3 单盘备份、解密与导出

从桌面应用左侧的光驱或统一 CLI 的 `ps3` 命令开始。插盘时，应用检测到 `PS3_GAME/` 或 `PS3_DISC.SFB` 标记会自动打开 PS3 备份页。启动时会自动识别已经有盘且空闲的光驱。

识别失败时，在光驱页手动选择「PlayStation → PS3」。若当前显示其他盘型，在顶栏「光驱选项 → 光盘类型」中切换。已有镜像可以在「本地文件 → PlayStation 镜像」中识别、解密或导出，无需连接光驱。

一次只处理指定光驱的第一张盘或一个现有文件源，不会弹盘、收盘或启动游戏。没有常驻 PS3 自动抓取服务。视频自动化会排除已识别的 PS3 目录标记，未挂载的盘不保证能识别。

## 选择备份方式

确认左侧选中的光驱，选择备份方式，点击「选择文件夹」指定保存位置。「检查设置」可以预演，不写入文件。核对来源和保存位置，点击「开始备份」「解密并备份」或「开始导出」即确认并执行本次操作。联网获取 Redump 整库需单独勾选，仅对本次操作生效。能否从光驱读取取决于设备兼容性和本机权限。

三种 PS3 操作均使用内置功能，可以保持「允许外部工具」关闭。该开关用于 PS1 / PS2 光驱备份时运行 redumper。备份原盘或导出已解密的文件无需密钥。需要解密时，先在「PlayStation → 设置」关闭「仅允许原盘备份」并保存，然后选择密钥来源。

| `action` | 源与产物 |
|---|---|
| `raw` | 仅物理光驱。按 2048 字节逻辑扇区读取，生成未做解密处理的 `raw.iso`，报告字节数和 SHA-256。不是带物理纠错码的底层镜像。 |
| `decrypt` | 物理盘先备份；已有 ISO 不额外复制一份。验证解密后的目录、SFO、盘号和启动文件头后提交 `decrypted.iso`。 |
| `export` | 从可读目录、明文 ISO 或完成上述步骤的镜像导出到 `game/PS3_GAME`，含导出清单。支持 UDF 和 ISO9660，按原样保留游戏中的可执行文件。 |

`outputDir` 必须是不存在的本机绝对路径，不能位于源目录内。串联任务会保留先前完成的镜像，预留相应空间。后续阶段失败时可用已完成的 ISO 作 `sourcePath`，另选新输出目录，不必重新读盘。

## 单盘与自动找钥匙

Windows 使用 `blushift-cli`，Linux 替换为 `blushift-linux-headless`，光驱示例为 `/dev/sr0`。先用 `drives --json` 确认设备。`probe` 真正访问指定来源，物理盘只返回盘头身份和容量，不要求先挂载或先取得密钥。

```text
blushift-cli ps3 probe --drive G --json
blushift-cli ps3 probe --source D:/Backup/raw.iso --json
blushift-cli ps3 run --request request.json --dry-run --json
blushift-cli ps3 run --request request.json --progress --json
```

例如，授权本次等待指定光驱最多 300 秒并做解密备份：

```json
{
  "action": "decrypt",
  "drive": "G",
  "waitForDiscSeconds": 300,
  "outputDir": "D:/Backup/ps3-001",
  "confirmOwnedDisc": true,
  "allowDecrypt": true,
  "useRedump": true
}
```

- 已插盘可省略 `waitForDiscSeconds`。等待仅在无盘或设备未就绪时重试，遇到非 PS3 盘或 `expectedTitleId` 不符会停止。`drive` 与 `sourcePath` 二选一。改用已有 ISO 时移除 `drive` 和等待字段。只做原盘备份改为 `raw` 并移除解密、密钥字段。
- **指定文件**：`dkeyPath` 是本机绝对路径，与 `dkeyDir`、`useRedump:true` 互斥。不要把密钥字节塞进 JSON。
- **离线自动匹配**：指定 `dkeyDir` 绝对路径。先读该层普通 `.key` / `.dkey` 文件，再试最近修改的 `Sony*Disc*Keys*.zip`。不会递归，不把文件名当作匹配依据。
- **联网回退**：CLI 和普通表单的 `useRedump` 默认 `false`。开启后在没有本地匹配时以明文 HTTP 请求 Redump 的 PS3 整库，不发送盘号、镜像或游戏文件，不跟随重定向，不缓存整库。网络可见下载请求，无法认证响应来源；需要可信来源时只用本地文件。目录不可读或压缩包损坏可能直接报错，不会保证联网兜底。ZIP 上限 8 MiB，候选上限 20,000。
- 匹配使用实际加密区中可定位的 `EBOOT.BIN`、`LIC.DAT` 或 `PARAM.SFO` 文件头，命中后仍要验证解密结果。`keySource` 标明 `file`、`local` 或 `redump`，不返回密钥值。`PS3_KEY_PROBE` 表示无法取得可验证的加密头，`PS3_KEY_NOT_FOUND` 表示没有候选通过；都不能单独证明坏盘。已可读的镜像或目录可直接 `export`，省略解密和密钥字段。目录源不能执行盘级解密。

## 预演和执行

- 桌面端默认 `rawOnly`，解密前需关闭并保存该设置。CLI 不借用桌面设置。实际执行的请求必须包含 `confirmOwnedDisc:true`，涉及盘级解密还须 `allowDecrypt:true`。桌面端在用户点击相应操作按钮时提交这些字段。本流程不向 WebUI 开放。
- `schema --json` 中的 `input_schemas.ps3_run_request` 列出完整字段。`--request -` 从标准输入读取，最多 1 MiB，未知字段会被拒绝。预演检查现有本地文件源，但不探测光驱、不读密钥、不联网、不创建输出。`stages` 是计划，不代表读盘或解密已经成功。
- `--progress` 将进度以 JSONL 写到 stderr，`--json` 在 stdout 返回一份结果。Ctrl+C 请求取消。盘头与元数据冲突、短读、结构验证失败等情况不能当作成功。详见[支持范围](PS3-SUPPORT.md)。
