# PS3 单盘备份、解密与导出

插盘后在左侧选中光驱。Blushift 也会在启动时识别空闲光驱中的光盘。未自动识别时，打开「光驱选项 → 光盘类型」，选择「PlayStation → PS3」。已有镜像可直接在「本地文件 → PlayStation 镜像」中打开。

## 选择备份方式

选好备份方式和保存位置后即可开始。「检查设置」只做预演。PS3 不需要开启「允许外部工具」。

- **备份原盘**会保留原始数据，无需密钥。
- **解密备份**默认用内置库离线匹配。首次解密前，在「PlayStation → 设置」关闭「仅允许原盘备份」并保存。
- **导出游戏文件**适用于已解密的镜像或目录。加密盘和加密 ISO 需勾选「导出前解密」。

展开「密钥」可优先查找设置中保存的本地目录，或允许本次联网补查。指定单个 dkey 文件会跳过自动匹配。

## 已有 ISO 或游戏文件夹

在「本地文件 → PlayStation 镜像」中，选择原始 ISO 和已有的保存文件夹。dkey 留空时只查内置库。点击「仅解密」会生成 `<原文件名>.dec.iso`。点击「解密并导出」还会把游戏文件写入旁边的 `exported` 子目录，目录不存在时自动创建。

已有解密后的 ISO 或游戏文件夹时，选择空文件夹或填写新路径，点击「仅导出」。如果上一步解密成功但导出失败，也可直接用保留的 ISO 重试。已有文件不会被覆盖。

## 命令行备份与密钥匹配

| `action` | 源与产物 |
|---|---|
| `raw` | 仅物理光驱。按 2048 字节逻辑扇区读取，生成未做解密处理的 `raw.iso`，报告字节数和 SHA-256。不是带物理纠错码的底层镜像。 |
| `decrypt` | 物理盘先备份；已有 ISO 不额外复制一份。验证解密后的目录、SFO、盘号和启动文件头后提交 `decrypted.iso`。 |
| `export` | 从可读目录、明文 ISO 或完成上述步骤的镜像导出到 `game/PS3_GAME`，含导出清单。支持 UDF 和 ISO9660，按原样保留游戏中的可执行文件。 |

`outputDir` 必须是不存在的本机绝对路径，不能位于源目录内。串联任务会保留先前完成的镜像，预留相应空间。后续阶段失败时可用已完成的 ISO 作 `sourcePath`，另选新输出目录，不必重新读盘。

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
  "allowDecrypt": true
}
```

- 已插盘可省略 `waitForDiscSeconds`。等待仅在无盘或设备未就绪时重试，遇到非 PS3 盘或 `expectedTitleId` 不符会停止。`drive` 与 `sourcePath` 二选一。改用已有 ISO 时移除 `drive` 和等待字段。只做原盘备份改为 `raw` 并移除解密、密钥字段。
- `decrypt` 默认离线匹配。`export` 默认按明文处理，设置 `decryptBeforeExport: true` 可先解密再导出。为兼容已有请求，指定密钥文件、目录或开启联网匹配的 `export` 也会先解密。游戏目录只能按明文导出。
- 指定 `dkeyPath` 时只使用该文件。须填本机绝对路径，与 `dkeyDir`、`useRedump: true` 互斥。不要把密钥内容放入 JSON。
- 自动匹配先查可选的 `dkeyDir`，再查[内置库](../crates/blushift-engine/data/PS3-DISC-KEYS.md)。目录必须是绝对路径，只查该层的普通 `.key`、`.dkey` 和最近修改的 `Sony*Disc*Keys*.zip`。目录不可读或压缩包损坏时会报错。
- `useRedump` 默认关闭。仅在明确启用且离线未命中时通过明文 HTTP 请求 Redump 整库，不发送盘号、镜像或游戏文件，不跟随重定向，不保存下载内容。无法认证 HTTP 响应来源。ZIP 上限 8 MiB，候选上限 20,000。
- 匹配时验证加密区中的 `EBOOT.BIN`、`LIC.DAT` 或 `PARAM.SFO` 文件头，命中后仍验证解密结果。`keySource` 报告 `file`（指定文件）、`local`（本地目录）、`bundled`（内置库）或 `redump`（本次下载），不返回密钥值。`PS3_KEY_PROBE` 表示无法取得可验证的加密头，`PS3_KEY_NOT_FOUND` 表示没有候选通过。两者都不能单独证明坏盘。

## 预演和执行

- 桌面端默认 `rawOnly`，解密前需关闭并保存该设置。CLI 不借用桌面设置。实际执行的请求必须包含 `confirmOwnedDisc:true`，涉及盘级解密还须 `allowDecrypt:true`。桌面端在用户点击相应操作按钮时提交这些字段。本流程不向 WebUI 开放。
- `schema --json` 中的 `input_schemas.ps3_run_request` 列出完整字段。`--request -` 从标准输入读取，最多 1 MiB，未知字段会被拒绝。预演检查现有本地文件源，但不探测光驱、不读密钥、不联网、不创建输出。`stages` 是计划，不代表读盘或解密已经成功。
- `--progress` 将进度以 JSONL 写到 stderr，`--json` 在 stdout 返回一份结果。Ctrl+C 请求取消。盘头与元数据冲突、短读、结构验证失败等情况不能当作成功。详见[支持范围](PS3-SUPPORT.md)。
