# 用菜单截图和盘表整理 MKV 章节

> 时间来自 MKV 内嵌章节或所选播放列表（`.mpls`）。盘表、菜单和手工输入提供名称。切换阅读顺序、改字或拖动名称都不会改变章首时间。

## 1. 为演唱会、动画和电影整理章节

在保存结果中找到目标 MKV，选「章节 / 曲目命名」或「无损拆分」。退盘后可从「抓取记录」打开已保存的文件，也可以手动选择已有 MKV。两个工具共用一次文件选择。

优先核对 MKV 自带的章点。只读扫描支持单版次、线性排列且有有效时长的章节。没有章节的 MKV 可以直接按时间拆分。要为它命名章节，或遇到多版次、引用外部片段等情况，可改用对应光盘、ISO、备份目录或独立的播放列表。若存在多个播放列表，请按时长和章数手动核对。

准确匹配的 [TheDiscDB 离线盘表](DISC-GUIDE.md) 可以补齐空白章名。章数不一致时会提示，已有章名、OCR 结果、手改或主动清空的行会保留。退盘后要继续做 OCR，请先保留菜单截图。

- **演唱会**可以先校对曲目，再选择写入原 MKV，或在「无损拆分 → 按章节 → 每章一个文件」中点「用校对名称」。无需先改原文件。导入按同一文件、播放列表和章首时间匹配，跳过排除行、默认名和已手动修改或清空的标题。更改校对稿后可以再次导入。
- **两集连播的动画**可以只看时间轴，核对片头、片尾和下集开始处再分集。例如第 6 章开始第 2 集，只要在第 5 章后加一个切点。若两集已分别保存，可直接给两个文件匹配集号。逐章输出和按集输出可分别试排，导出前核对文件名及区间。
- **电影或 OVA**可以保留完整文件，只命名章节。是否识别菜单、是否拆分由用户选择。

**手动切点**只调整输出区间。桌面端和 WebUI 都可以从已有章节或片段方案开始微调。没有章节的 MKV 会直接打开空白时间轴。点击空白处添加切点，拖动标记改变位置。按方向键或按住 Shift 拖动可以按所选步长微调，也可以直接输入秒数或 `HH:MM:SS`，最多保留 9 位小数。输入后按 Enter 应用，按 Esc 放弃本次调整。「撤销」退回上一步，「恢复原切点」恢复进入手动模式时的方案。原 MKV、章节校对稿和播放列表保持不变。

视频保留原始编码，切点会对齐到下一个关键帧。章节时间精度高于视频时间戳时，若两者相差不到半个时间刻度（最多 0.5 毫秒），会使用同一刻度上的关键帧。比如计划在 1:15 拆开，下一关键帧在 1:20，前一个文件可能长达 1:20。写入整部视频的章首仍为 1:15。导出列表同时列出计划区间和文件头记录的实际时长，读不到文件时长时标为预计。切点附近有重要对白或曲目时请回放核对。

按原 MKV 章点连续拆分时，同一章有时会因时间取整在相邻文件里多出一小截。对于单版次、无嵌套的普通章节，Blushift 会核对两边的章节编号和取整误差，只清理能确认的重复标记。手动改到其他时间的切点不会触发这项清理。

**TrueHD 起音。** 官方章点可以正好落在视频关键帧上，同时落在两个音频同步点之间。连续播放时解码器已有前面的数据，单独打开一首歌时可能要等到下个同步点才出声。

- 桌面、WebUI 和 CLI 都默认开启「保留 TrueHD 起音」。切点需要预读时，程序从前一个主同步点补入原始音频，逐包标记为仅供解码预读。原轨中的 Atmos 数据会保留。没有 TrueHD 音轨或起点已同步时，无需补入音频。
- 其他轨道和章节一起平移，画面内容与切分位置不变。多条 TrueHD 音轨共用一个时间轴。结果中显示的毫秒数是为预读留出的空间。
- mpv 可以直接打开 MKV。VLC 3 请打开输出目录中的 `Blushift - VLC.m3u8`，可以从列表中任选一段。移动目录时把 MKV 和列表一起移动。已有同名列表会保留，新列表会自动加序号。WebUI 可单独下载每段的 `.m3u`，服务器从 MKV 识别起播点，链接有效期为 15 分钟。
- VLC 直接打开 MKV 或使用忽略预读标记的播放器，可能听到上一段的短暂尾音。原始码流中仍有这些预读包。打算逐段提取后直接拼回原音轨时，请取消勾选，或使用 `--no-truehd-preroll`。关闭后不会补入额外的音频包，单独打开时可能缺少开头的声音。
- 此选项只处理每个输出文件的开头，不处理同一文件内跳过片段后的拼接处。需要补音时会额外封装一次。遇到缺失同步点、无法唯一确认的音频包或校验失败会停止导出。播放器及功放的 Atmos 直通表现仍需在实际设备上确认。

普通音轨直接复制。对内嵌 FLAC，Blushift 用 `mkvextract` 提取音轨，再用 `flac` 按实际画面切点无损重编码，保留采样率、位深、声道和起始延迟。纯音频 FLAC 按指定时间切分。遇到中途跳时、变速或采样校验失败，会停止导出。输出目录要为临时文件预留空间。

读取内嵌章节时，如果能确认文件含 FLAC，拆分面板会提前列出缺少的工具。旧版托管安装可点「修复」补齐 `mkvextract`。自备工具请把它与 `mkvmerge` 放在同一目录。WebUI 使用服务器上安装的工具。

跨集的 SRT、ASS、SSA、WebVTT 和蓝光 PGS 字幕会按每段的显示时间裁剪，在下一集画面开始时继续显示。PGS 同时保留容器中的显示时长和片段内的清屏指令。跳过片段再合并时，会去掉对应时间，同一条文字字幕在拼接处保持连续。封装后会逐条核对调整过的字幕。其他格式沿用原有拆分方式，导出后请核对跨集位置。

正片和特别篇同盘时，按季分别匹配。盘表没有标注集号的 OVA 需要手选集号。拆分成功会创建独立的抓取记录，重新打开后，桌面端、允许写入的 WebUI 和 [CLI](../linux-headless/README.md#episode-lookup-and-corrections) 都能给拆出的文件新增分集 NFO。已有 NFO 和原视频不会被这项操作覆盖。

在终端运行 `history --json` 查找任务编号。用 `chapter review --job ID --file-index 0 --json` 校对第一个文件，已有章名会保留。可以省略菜单截图，也可用 `--image` 补充。加上 `--split-dir DIR` 后检查 `split.plan`。文件序号从 0 开始，章号从 1 开始。比如 `--cut 3` 表示从第 3 章另起一段。计划不会直接写入文件，先交给 `split --plan plan.json --dry-run` 核对。

**按时间拆分**时，直接调用 `split`。这里的 `--cut 3` 表示第 3 秒。首尾两段自动补齐，可指定 1 至 199 个递增的切点。下面的示例先查看时间轴，再预览拆成三个文件的计划。

```sh
blushift-cli chapter scan --source live.mkv --for-split --json
blushift-cli split --mkv live.mkv --output-dir songs --cut 00:05:19.166666666 --cut 620.375 --dry-run --json
```

确认后去掉 `--dry-run` 执行。时间模式生成 `part-001.mkv` 等文件，拒绝覆盖已有文件。在无头 Linux 上将命令名换成 `blushift-linux-headless`。

旧版 JSON 计划未填写 `trueHdPreroll` 时也会开启起音保护。要关闭，请在计划中设置 `"trueHdPreroll": false`，或在命令中加 `--no-truehd-preroll`。`--truehd-preroll` 则可临时覆盖计划中的关闭设置。两种参数都可用于时间模式和 `split --plan`，每次只能指定其中一种。

用 `episodes match` 将盘表集号或拆分顺序与集表对应。缺集、重号和文件变化都会列入 `unmatched`。核对草稿、手动修正集号后，用 `history write-nfos --job ID --entries entries.json --dry-run` 检查目标路径。

### 1.1 校对与写入

1. 选择「仅读时间 / 手动」可直接编辑或逐行粘贴。需要 OCR 时播放原盘，进入章节或曲目页，点「截取当前菜单」。点击缩略图可放大，点「独立窗口」可边看边改。重新截图时独立窗口同步换图，手动关闭后不会自行弹出。
2. 在桌面独立窗口可打开「置顶」，双击或用 Ctrl 加滚轮对准文字缩放，放大后可拖动。`0` 适应窗口，`1` 查看原图，`+` 和 `-` 缩放，Esc 关闭。WebUI 使用浏览器弹窗展示同一张已验证的截图，拦截弹窗时仍能在页内放大。
3. 点「识别章节名」。Windows 内置识别可在预览旁选择日语、英语、简体或繁体中文。增强 OCR 使用同一个多语种模型。Linux 默认构建支持增强 OCR，缺少模型时在 OCR 设置内按需下载，无需安装 Windows 语言包。
4. 如果识别出明确的选集页标题或多个不同集号，编辑器会暂停填入。可以换到章节页重新截取，选择「只用时间点」或「保留当前草稿」，也可以「逐条选用」原文。此判断是提示，不能覆盖所有菜单版式。特别是第 5 话和第 6 话可能是两个文件，不能直接当成当前视频的第 5 章和第 6 章。
5. 直接改文字，或先选中一章再点击 OCR 原文。拖动编号、点击编号输入目标位置后按 Enter，或用 Alt 加上下方向键移动名称。移动只影响生效行，跳过排除行，所有时间点保持原位。可恢复单行原候选，也可在表格内用 Ctrl+Z、Ctrl+Shift+Z 撤销或重做。重新识别保留已手改的名称，历史不会跨识别页或目标文件。
6. 核对后点「写入 MKV」才会原地更新章节。切换来源、标题或目标文件会清空旧草稿，并忽略迟到的扫描或识别结果。同一工具组内，拆分期间仍可校对，但不能同时写入或换文件。已提交的写入不会因切换来源而撤销。Blushift 会更新写入前仍匹配的抓取记录。原先生成的 SHA256SUMS.txt 对应写入前的视频，修改章名后文件摘要会变化。

### 1.2 如何确定填入顺序

有可用编号时，`01` 填第 1 章、`18` 填第 18 章，不按左右位置交替填。漏号不会让后面的标题整体前移。若 Windows 将左侧编号和右侧正文分开，只在位置相邻、可唯一配对时补空。Paddle 可在位置能唯一确定时补配漏号。仍不确定的章位在单图识别中保留 `Chapter N` 占位，多页合并时不把占位当作标题。此时 `readingOrder=numbered`，指定 `--order` 不会覆盖编号，结果会提示原因。

无可用编号时，先按字框位置分格，再选择阅读顺序。假设上排为 A、B，下排为 C、D：

| `--order` | 遍历方式 | 第 1 至 4 章 |
|---|---|---|
| `row-ltr`（默认） | 从上到下，每行从左到右 | A B C D |
| `row-rtl` | 从上到下，每行从右到左 | B A D C |
| `column-ltr` | 从左列到右列，每列从上到下 | A C B D |
| `column-rtl` | 从右列到左列，每列从上到下 | B D A C |

这不是自动判定语言方向，也不会倒写标题文字。同名且位置不同的标题保留，缺少可靠坐标的项留在原位。单图识别的 `layout.cells` 保存无编号候选，`layout.orders` 给出每种顺序的零基索引，先排序再按指定章数截断。无有效候选时 `readingOrder=none`。

桌面多页无编号菜单可调整「本页起始章」。没有足够连续空位时先不填，需显式选择起始章；切换顺序时保留手改标题。菜单混有按钮、重复编号、编号在标题右侧或各页重新从 1 编号时，请对照原图逐章核对，不能仅凭排列推断。

### 1.3 用命令行合并多页菜单

准备原始截图。已有内嵌章节时，可以直接使用 MKV。以下命令仅扫描和生成核对稿。

```sh
blushift-cli chapter scan --source concert.mkv --json
blushift-cli chapter review --source concert.mkv --image menu.png --engine manual --json
```

使用盘上的播放列表时，`chapter review` 同样会从来源读取章数。每页传一次 `--image`，最多 32 张。下面是两种菜单排列的示例。

```sh
blushift-cli chapter review --source disc.iso --mpls 00001 --image p1.png --image p2.png --json
blushift-cli chapter review --source disc.iso --mpls 00001 --image p1.png --image p2.png --page-start 7 --order column-rtl --json
```

- **全片连续编号**：用第一条。第二页的 `07` 直接对应第 7 章。缺号不前移，重叠页不会互相覆盖。
- **每页从 1 重新编号**：用第二条。`--page-start 7` 只作用于前一张 `--image`，该页 `01` 对应第 7 章、`03` 对应第 9 章。不要给已经从 `07` 开始的连续编号页再加一次偏移。
- **无编号**：`--order` 选择本次各无编号页的阅读顺序。首图默认从第 1 章开始；后续无编号页须指定 `--page-start`，否则候选留在 `pages[].unassigned`。不根据上一页命中数推测下一页起点。页内漏读仍可能使该页后续名称错位，请核对原图。
- **候选超出章数**：每页最多识别 500 个章位。映射后超出时间轴范围的候选保留在该页的 `unassigned`，不会挤占缺号或增加时间点。查看 `pages[].warnings` 核对该页，顶层 `warnings` 列出时间轴相关提示。

`--json` 返回一份报告，不输出图片字节，也不生成文件。`pages[].page` 是输入顺序（从 1 开始），`imagePath` 是运行主机上的绝对路径。`draft[]` 按所选时间轴排列。同章同名保留所有来源，状态为 `candidate`；同章异名为 `conflict`，缺名为 `missing`，后二者 `name` 为 `null`。候选的 `page` 和 `x/y/width/height` 指向对应原图及识别框。需要人工校对时可以按路径查看原图。远程运行时要先取得服务器上的对应文件。

不需要 OCR 时，`--engine manual` 只核对图片、返回原图路径和时间，不接受 `--language` 或 `--order`。`auto` 遇到引擎不可用或执行失败时会在对应页告警，显式引擎则返回错误。只查单张图片、不需要时间时用 `chapter ocr --image p1.png --count 35 --order column-rtl --json`，`--count` 取自实际时间轴。

**整份报告不能直接写入。** 核对 `playlistId`、未定位项及各章名称后，保留原 `startNs`，另组 `{"chapters":[{"name":"序章","startNs":0},{"name":"再会","startNs":15000000000}]}`（仅作格式示例）。可经 `--chapters -` 从 stdin 传入，也可使用文件。先预演并核对目标，确认后才移除 `--dry-run`：

```sh
blushift-cli chapter apply --mkv /media/movie.mkv --chapters chapters.json --dry-run --json
blushift-cli chapter apply --mkv /media/movie.mkv --chapters chapters.json --json
```

### 1.4 用视觉模型识别一页菜单

默认「自动」只使用本地 OCR。在桌面端或[受保护的 WebUI](#webui) 需要在线识别时，打开「章节 / 曲目命名 → OCR 设置」，把引擎切到「AI 视觉模型」。不要求先安装本地 OCR 模型。

1. 选择服务和接口协议。DeepSeek 预设使用 `deepseek-flash`。自建服务选「自定义服务」，填 API 地址。使用 HTTPS，只有本机回环地址可用 HTTP。
2. 输入 API 密钥。想在下次打开时直接使用，点「保存密钥」。只想试一次就跳过保存。本机免认证服务可留空。点「获取模型」只查询模型列表，不发送截图。支持图片的模型排在前面，已知不支持图片的置灰。也可以手动输入模型 ID。
3. 截取菜单并核对预览。点「③ AI 识别本页」才会发送这一页，服务方可能计费。服务会收到英文识别指令、章节总数和重编码的图片。画面中的字幕和播放器叠加文字也会可见。源路径、光盘文件、时间轴和校对稿都留在本机。
4. 核对表格。带章号的标题按原号填入，漏号保留空位。无编号时按模型给出的顺序排列，可改本页起始章。识别到选集页会暂停填表。可整页撤销，也可逐条纠错。只有点「写入 MKV」才会修改文件。

桌面端记住上次选择的引擎、服务、协议、地址和模型。重新打开时不会自动联网。切回本地 OCR 后，下次仍使用本地引擎，原有的模型配置会保留。

- 「保存密钥」使用当前用户的 Windows 凭据管理器（仅限本机）或 Linux Secret Service（如 GNOME Keyring）。密钥按协议和服务地址分别保存，包括网关路径。换模型可以沿用同一密钥，换地址或协议要单独设置。
- 输入新密钥可以临时覆盖已保存的密钥。点「替换密钥」才会更新系统凭据库。清空输入框即可继续使用原密钥。「移除密钥」只删除当前连接的密钥，保留模型选择。更换连接、切回本地或关闭编辑器会清空未保存的输入。
- 凭据库不可用时，可以解锁或临时输入。Blushift 不会把密钥写入偏好文件或浏览器存储。请勿在服务地址或模型 ID 中填写密钥。
- CLI 仅使用命令中明确指定的凭据来源，不读取桌面端保存的密钥。请求失败不自动重发，也不切换到其他服务。无人值守抓取不会调用 AI。

#### WebUI

无头 Linux 不需要桌面密钥库。通过本机地址或 SSH 端口转发打开 WebUI，登录后进入「章节 / 曲目命名 → OCR 设置 → AI 视觉模型」。第一次点「保存密钥」后，同一浏览器在同一地址重新登录即可使用。启动、刷新页面和恢复设置都不会查询模型或发送图片。

1. 在 NAS 上运行 `blushift-linux-headless serve`。本机访问默认地址为 `http://127.0.0.1:17890/`。从其他电脑访问时，可在该电脑运行 `ssh -N -L 17890:127.0.0.1:17890 user@nas`，再打开同一地址。把 `user@nas` 换成自己的 SSH 登录目标。
2. 选择 DeepSeek、OpenAI 或 Anthropic。自定义网关需在服务进程环境变量 `BLUSHIFT_WEBUI_AI_BASE_URLS` 里列出允许的 API 根地址，英文逗号分隔。例如 `BLUSHIFT_WEBUI_AI_BASE_URLS=http://127.0.0.1:11434/v1,https://gateway.example.com/v1 blushift-linux-headless serve`。仅回环服务可用 HTTP。这里的回环地址指服务器本机。
3. 填写或选择模型。密钥可临时使用，也可以点「保存密钥」。要替换时输入新密钥并点「替换密钥」。要删除时清空输入框并点「移除密钥」。浏览器只记住设置和随机引用，服务器在 `webui-settings.json` 同级的 `webui-model-keys/` 中保存密文。请保护浏览器配置和 WebUI 令牌。更换浏览器、访问地址或令牌、清除站点数据后需重新设置。清除浏览器数据前建议先点「移除密钥」以一并删除服务器密文。
4. WebUI 没有本机播放器。把 PNG、JPEG 或 WebP 菜单图放到服务器的 `cache/chapter-menu/`，填写该文件在服务器上的绝对路径，点「使用该截图」。确认预览再点「AI 识别本页」。如果文件在预览后变了，需要重新预览。

也可使用同机 HTTPS 反向代理。上游连接须走回环地址，保留原始 Host 和 Origin。对外域名需要匹配的 Host，启用 `--bind lan` 时请用防火墙限制直连端口。远程直连 HTTP、跨主机代理和 `--dry-run` 不提供模型操作。WebUI、桌面和 CLI 的凭据互不通用。

| 协议参数 | 请求格式 | 常用基地址 |
| --- | --- | --- |
| `chat` | OpenAI Chat Completions | `https://api.openai.com/v1` 或 `https://api.deepseek.com` |
| `responses` | OpenAI Responses | 同上 |
| `anthropic` | Anthropic Messages | `https://api.anthropic.com` 或 `https://api.deepseek.com/anthropic` |

命令行可从已设置的环境变量读取密钥。下面两条命令只向指定服务查询或识别，不写文件。第二条命令中的 `--count` 应为时间轴总章数。

```sh
blushift-cli chapter ai-models --protocol chat --base-url https://api.deepseek.com --api-key-env DEEPSEEK_API_KEY --json
blushift-cli chapter ai-ocr --protocol chat --base-url https://api.deepseek.com --model deepseek-flash --image menu.png --count 4 --api-key-env DEEPSEEK_API_KEY --json
```

也可以用 `--api-key-stdin` 从管道读取一行密钥。两个选项互斥，不接受明文密钥参数。不传密钥选项就不发送认证头。列表的 `models[].imageInput` 为 `true`、`false` 或 `null`（服务未声明）。

识别命令返回 `kind` 和 `entries`。例如下面这页只有第 1、2、4 章。保留第 3 章的位置，不能把 Finale 前移。遇到 `kind: "episodes"` 时逐条核对，不按集号匹配章号。

```json
{
  "kind": "chapters",
  "entries": [
    { "number": 1, "title": "Blue Hour" },
    { "number": 2, "title": "夜明けの空" },
    { "number": 4, "title": "Finale" }
  ]
}
```

这里仅列出结果字段。完整 CLI 输出还包括 `ok`、`schema_version` 和 `command`。无编号时 `number` 为 `null`，无法辨认的标题可为 `null`。写入仍需从 `chapter scan` 取得原始章首时间。

## 2. 后端数据流

```
MKV 或 BDMV/PLAYLIST/xxxxx.mpls ── chapter_scan ──> chapters[].startNs
mpv 当前菜单画面 ── chapter_capture_menu ──> PNG
菜单截图 ── chapter_ocr ──> candidates[].name（本地名称建议）
单页预览 ── chapter_ai_ocr ──> entries[].number / title（可选模型建议）
chapters[].startNs + 编辑后的 name ── chapter_apply ──> MKV Chapters
```

- **MPLS**：PlayListMark = `1 reserved + 1 mark_type + 2 playitem_ref + 4 timestamp@45kHz + 2 entry_ES_PID + 4 duration`；只取 `mark_type == 1`；时间按 PlayItem 累计偏移 + (mark − IN) 归一化；越界 mark 丢弃并 warning。
- `ChapterScanDto.timestampSource` 为 `"mpls"` 或 `"mkv"`。后者的 `embeddedNames` 与章节一一对应，缺名为空字符串，`playlistId` 为空。菜单图片不会产生新时间点。
- **显式触发**：优先按成功的抓取记录或唯一匹配的输出文件名绑定标题。独立扫描 ISO/目录时，省略 `--mpls` 可能自动选择时长最长的播放列表；多集盘请明确指定。
- OCR 只预填名称。所有候选均可手动编辑，时间来自当前扫描结果。
- **ISO**：source 可为盘符（`G`/`G:`）、BDMV 目录、`PLAYLIST` 目录、`.mpls` 文件或蓝光 `.iso`；ISO 通过 `atlas-udf` 只读挂载 UDF，读取镜像内 `BDMV/PLAYLIST/<id>.mpls`，不映射盘符、不调用系统挂载。
- **界面语言与识别语言相互独立**。切换界面语言保留已选引擎、识别语言、截图、人工修改和当前章节顺序。导出的标题不经界面词表翻译。
- **引擎回退**。仅在自动模式下 Paddle 失败而 Windows OCR 成功时，`chapter_ocr` 返回可选的 `fallback` 对象。如 `{"from":"paddle","code":"OCR_PADDLE_MODELS_MISSING","warningIndex":0}`。`warningIndex` 是 `warnings` 的零基下标。旧响应无此字段时照常显示原始警告，不能根据警告的语言猜测引擎。
- **OCR**：`auto` 优先 Paddle；Windows 上模型、编译特性或推理不可用时可回落到 `Windows.Media.Ocr`。其它平台保留 Paddle 的诊断。显式选择引擎不切换引擎。`ocr-status` 报告 Paddle 的编译与模型状态，不能据此推断 Windows 语言包已安装。
- **预览**：截图经 `chapter_preview` 读取为 data URL，不依赖 Tauri `assetProtocol`，只允许读取章节截图缓存。
- **写入**：先校验名称、时间、递增和数量；能读取 MKV 时长时，起点超过片尾 0.5 秒以上会在调用工具前拒绝。`mkvpropedit <mkv> --chapters <xml>` 原地修改目标，预演不写入；外部工具执行中失败不保证回滚，重要文件请先备份。

## 3. 依赖

| 依赖 | 用途 | 缺失行为 |
|---|---|---|
| Windows 10/11 OCR 语言包 | 显式选择 Windows 引擎或自动回退 | `[OCR_LANGUAGE_UNAVAILABLE]`，提示安装语言包 |
| **可选增强 PaddleOCR PP-OCRv6 small** | 中日英多语种 OCR。4 个模型文件共 **31,191,354 B**，仅用户点击下载 | `[OCR_PADDLE_MODELS_MISSING]`；卡内「下载增强 OCR」显式触发，不自动联网 |
| MKVToolNix `mkvpropedit` | 写入 MKV 章节 | `[MKVPROPEDIT_NOT_FOUND]`，可在工具内安装托管版本或选择已有目录 |
| mpv | 截取当前菜单画面 | 播放器未运行 `[CHAPTER_PLAYER_NOT_RUNNING]` |

本地 OCR 不联网，不自动安装模型。只有显式使用 AI 才将图片发给指定服务。读取光盘目录需要访问对应介质，不操作托盘。WebUI 识别仅接受服务端章节截图缓存内的图片，不接受任意服务器文件路径。

## 4. 写入前检查

- 对照菜单核对片假名和汉字、跳号、跨页重复的序号及未识别的行。没有把握的标题可以留空再手工填写。
- 动画连播时，先确认分集边界。片头、片尾和预告通常也占一个章节，不能直接当作单独一集。
- 演唱会只想标注曲目时，保留完整视频并写入章节即可。无损拆分受关键帧位置限制，切点可能偏离章节时间。
