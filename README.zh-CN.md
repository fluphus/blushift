# Blushift

[English](README.md) · **简体中文** · [日本語](README.ja.md)

Blushift 可以播放蓝光、UHD 蓝光和 DVD，把视频保存为 MKV，也能把音乐 CD 抓成 FLAC。Windows 和 Linux 都有桌面版。如果光驱接在 Linux 服务器上，可以直接用浏览器操作，也可以用命令行批量处理。

[下载 Windows 或 Linux 版 Blushift](https://github.com/fluphus/blushift/releases/latest)

## 放入第一张盘

在左侧选择光驱。Blushift 会在启动和插盘时识别盘片，空仓时也能查看型号、固件和硬件详情。多台光驱同时工作时，左下角会分别显示每个任务的速度和进度。

| 盘片内容 | 操作 |
| --- | --- |
| 电影或独立 OVA | 保存正片，选「整部」。电影用 TMDB 搜索，动画可以用 Bangumi。 |
| 两集连在一条视频里 | 先保存视频，再打开「无损拆分」，核对两集之间的章节切点。如果是第 5、6 集，把起始集填为 5，拆完核对两个文件的匹配结果，再写入资料。 |
| 演唱会 | 保留整场视频，打开「章节 / 曲目命名」，粘贴歌单或从菜单截图识别曲名。拖动名称纠错时，章节时间保持不变。 |
| 音乐 CD | 首次抓轨前先校准光驱读偏移，或手动填入已知值。可以保存整轨 FLAC 和 CUE，也可以按曲目分轨。 |
| PlayStation 游戏 | 在桌面端或命令行备份 [PS1 / PS2](docs/PS-DISC-WORKFLOW.md) 或 [PS3](docs/PS3-WORKFLOW.md) 光盘。PS3 解密默认用内置密钥库离线匹配。 |

在「运行环境」里可以检查工具。拆分或写章节时需要的 MKVToolNix 可以按需安装，也可以指定已有目录。提取影碟视频需要另行安装 [MakeMKV](https://www.makemkv.com/)。能否读取取决于光驱、固件和盘片，UHD 尤其需要注意兼容性。

界面默认跟随系统或浏览器语言，未匹配时使用英语。可在「高级设置 → 界面语言」里切换。

## 选片与退盘后整理

读取视频列表时，Blushift 会在本机比对 [TheDiscDB 离线盘表](docs/DISC-GUIDE.md)，无需上传盘片信息。遇到同一张盘上既有连播版又有单集的情况，先核对推荐的集号和版本，再保存。

退盘后，打开「抓取记录」就能继续整理 MKV。演唱会可以沿用文件里的章名，再用盘表或菜单 OCR 补空。连播动画可以对照实际章点核对拆集建议。写入章名和拆分文件都由你决定。拆分结果会单独记录，正片和特别篇可以分开匹配，桌面端、允许写入的 WebUI 和 [CLI](linux-headless/README.md#episode-lookup-and-corrections) 都能为分集新增 NFO。

多台光驱可以分工。在「自动备份」打开总开关，再到各光驱页选择插盘后的操作。「智能保存 MKV」遇到版本不明或疑似重复时会等你确认，其他光驱可以继续工作。

**Linux x64 NAS** · 在仓库根目录运行 `docker compose up -d --build`。默认只在本机 `127.0.0.1:17890` 提供 WebUI，不会自动接管光驱。登录、挂载输出目录和接入光驱请看 [Docker 部署指南](docs/DOCKER.md)。提取影碟视频需另装 MakeMKV。

**含 FLAC 的 MKV 也能拆集。** 桌面、WebUI 和命令行都会保留原始视频，按实际画面切点无损切分并校验 FLAC。跨集的文字字幕和蓝光 PGS 图形字幕会在下一集接着显示。Windows x64 可在「运行环境」安装所需工具。Linux 请在主机上安装 `flac` 和带 `mkvextract` 的 MKVToolNix，Docker 镜像已包含两者。详见[运行环境](docs/DEPENDENCIES.md)。

**演唱会和手动切点。** 优先沿用光盘或 MKV 的章点。需要微调时，打开「手动切点」，拖动标记、按方向键或直接输入时间。没有章节的 MKV 会打开空白时间轴。[命令行](linux-headless/README.md#manual-cuts-and-truehd)可重复指定 `split --cut`。视频仍按关键帧切分。

**「保留 TrueHD 起音」默认开启。** 切点落在两个同步点之间时，Blushift 会补入一小段原始音频供解码器预读，保留原有的 Atmos 数据。mpv 直接打开 MKV。VLC 请打开同目录的 **.m3u8 播放列表**，或在 WebUI 下载单曲的 **.m3u**。忽略预读标记的播放器可能播出上一首的短暂尾音。要逐包拼回原音轨，请关闭此选项或使用 `--no-truehd-preroll`。

## 从源码运行

准备当前稳定版 Rust、Node.js 22.18 或更新的 22.x 版本以及 npm。桌面版还需要对应平台的 [Tauri 2 构建环境](https://v2.tauri.app/start/prerequisites/)。以下两组命令都从仓库根目录开始。

**桌面开发模式**

```sh
cd app
npm ci
npm run tauri dev
```

**Linux 无头服务**不需要图形桌面或桌面密钥库。先构建前端，Rust 编译时会将 WebUI 嵌入程序。

```sh
(cd app && npm ci && npm run build)
cargo build --locked --release --manifest-path linux-headless/Cargo.toml
./linux-headless/target/release/blushift-linux-headless serve --bind local --no-daemon
```

打开启动时打印的地址，默认是 `http://127.0.0.1:17890/`。按提示找到 `webui-settings.json`，用其中的 `token` 登录。光驱在另一台电脑上时，可以通过 [SSH 转发端口](docs/LINUX-HEADLESS.md)。上面的启动方式只开 WebUI，不会自动抓盘。

## 菜单识别与隐私

默认使用本地 OCR。在「OCR 设置 → AI 视觉模型」里可以选择服务、获取模型列表和保存密钥。只有主动发起 AI 识别时，才会把当前菜单截图和章节数发送给所选服务，可能产生费用。

桌面端使用系统凭据库。WebUI 在服务器上加密保存密钥，浏览器只保存引用。重启后用同一浏览器访问同一地址即可继续使用。[查看 OCR 设置和 WebUI 使用限制](docs/CHAPTER-OCR.md#webui)

## 文档

[命令行参考](linux-headless/README.md) · [Linux 构建](docs/LINUX-BUILD.md) · [Windows 打包](docs/PACKAGING.md) · [运行依赖](docs/DEPENDENCIES.md) · [接口说明](docs/COMMAND-CONTRACT.md)

请只处理有权访问和复制的介质。Blushift 使用 [GPL-3.0-or-later](LICENSE) 许可，第三方条款和源码获取方式见 [NOTICE](NOTICE)。
