# Blushift

[English](README.md) · [简体中文](README.zh-CN.md) · **日本語**

Blushift は Blu-ray、Ultra HD Blu-ray、DVD を再生し、映像を MKV に保存できるアプリです。音楽 CD の FLAC への取り込みにも対応しています。Windows と Linux のデスクトップで使えるほか、Linux サーバーにつないだドライブをブラウザーから操作できます。作業の自動化にはコマンドラインも使えます。

[Windows 版・Linux 版 Blushift をダウンロード](https://github.com/fluphus/blushift/releases/latest)

## ディスクを入れたら

左側の一覧でドライブを選びます。アプリの起動時とディスクの挿入時に、ディスクの種類を自動で判別します。トレイが空でも型番やファームウェアを確認できます。複数のドライブで同時に取り込むときは、左下に各ジョブの速度と進捗が表示されます。

| ディスクの内容 | 操作 |
| --- | --- |
| 映画や単独の OVA | 本編を保存して「作品全体」を選びます。映画は TMDB、アニメは Bangumi で検索できます。 |
| 2 話分が 1 本にまとまったアニメ | 動画を保存して「無劣化分割」を開き、話の切れ目を確認します。第 5 話と第 6 話なら開始話数を 5 に設定し、分割後に両方のファイルの照合結果を確認してから書き込みます。 |
| ライブ映像 | 映像は 1 本のまま、「チャプター / 曲目名付け」でセットリストを貼り付けるか、メニュー画像から曲名を読み取ります。曲名を並べ替えてもチャプターの開始時刻は変わりません。 |
| 音楽 CD | 初回はドライブの読み取りオフセットを測定するか、既知の値を入力します。アルバム全体を 1 つの FLAC と CUE シートに保存することも、曲ごとに分けることもできます。 |
| PlayStation のゲーム | デスクトップまたは CLI で [PS1 / PS2](docs/PS-DISC-WORKFLOW.md) や [PS3](docs/PS3-WORKFLOW.md) のディスクをバックアップできます。PS3 の復号時は、既定で内蔵データベースからオフラインでキーを照合します。 |

「実行環境」で各ツールの状態を確認できます。分割やチャプターの書き込みに使う MKVToolNix は、必要なときにインストールするか、既存のフォルダーを指定します。映像の取り込みには別途 [MakeMKV](https://www.makemkv.com/) が必要です。特に UHD はドライブ、ファームウェア、ディスクの組み合わせによって読み取れないことがあります。

表示言語は OS またはブラウザーの設定に従い、対応する言語がない場合は英語になります。「設定 → 表示言語」で変更できます。

## ソースから起動する

最新の安定版 Rust、Node.js 22.18 以降の 22.x、npm を用意します。デスクトップ版には各 OS 向けの [Tauri 2 のビルド環境](https://v2.tauri.app/start/prerequisites/) も必要です。以下のコマンドはそれぞれリポジトリのルートから実行してください。

**デスクトップ版の開発モード**

```sh
cd app
npm ci
npm run tauri dev
```

**Linux ヘッドレス版**はデスクトップ環境やキーリングを必要としません。先にフロントエンドをビルドすると、Rust のコンパイル時に WebUI が実行ファイルに組み込まれます。

```sh
(cd app && npm ci && npm run build)
cargo build --locked --release --manifest-path linux-headless/Cargo.toml
./linux-headless/target/release/blushift-linux-headless serve --bind local --no-daemon
```

起動時に表示されたアドレスを開きます。初期値は `http://127.0.0.1:17890/` です。表示された場所にある `webui-settings.json` の `token` でログインしてください。別の端末から接続する場合は [SSH ポート転送](docs/LINUX-HEADLESS.md) が使えます。上の例では WebUI のみが起動し、自動取り込みは行いません。

## メニューの文字認識とプライバシー

標準ではローカル OCR を使います。「OCR 設定 → AI 画像認識」でサービスを選び、モデル一覧を取得して API キーを保存できます。AI による認識を実行したときだけ、現在のメニュー画像とチャプター数が選択したサービスに送信されます。利用料がかかる場合があります。

デスクトップ版は OS の資格情報ストアを使います。WebUI はキーを暗号化してサーバーに保存し、ブラウザーには参照用の情報だけを残します。再起動後も同じブラウザーで同じアドレスを開けば引き続き使えます。[OCR の設定と WebUI の制限](docs/CHAPTER-OCR.md#webui)

## ドキュメント

[CLI リファレンス](linux-headless/README.md) · [Linux のビルド](docs/LINUX-BUILD.md) · [Windows のパッケージ作成](docs/PACKAGING.md) · [依存ツール](docs/DEPENDENCIES.md) · [インターフェース](docs/COMMAND-CONTRACT.md)

アクセスと複製の権利を持つメディアに限ってご利用ください。Blushift のライセンスは [GPL-3.0-or-later](LICENSE) です。第三者のライセンスとソースコードの入手方法は [NOTICE](NOTICE) をご覧ください。
