//! W1：注入到现有 App 页面里的浏览器桥（`GET /__webui/bridge.js`）。
//!
//! 目标：**不复制前端、不重写控制台**。WebUI 直接服务 Tauri 应用构建出的同一套
//! `index.html + assets`，并在 `<head>` 最前面注入本文件：
//!
//! 1. 打一个 `@tauri-apps/api` 兼容垫片：`window.__TAURI_INTERNALS__.invoke` 把现有
//!    React App 的 Tauri `invoke(cmd, args)` 转成同源 HTTP `POST /api/v1/ipc`
//!    （Bearer token + `X-Blushift-Confirm` 传输头），服务端白名单映射到既有命令函数；
//! 2. 事件桥：`plugin:event|listen`/`unlisten` 登记/注销回调后，由本文件轮询
//!    `GET /api/v1/events?after=<seq>`（Bearer token；页面可见 1s / 隐藏 5s，失败指数
//!    退避），把服务端队列里的 Tauri 事件按原 `Event` 形状（`{event, id, payload}`）分发给
//!    回调——抓取/备份/CD/插盘/播放/依赖/平台导出进度与终态因此在浏览器里同样实时。
//!    `plugin:event|emit` 保留本地分发兜底；旧后端没有事件接口时自动停用轮询；
//!    401 清 token 并显示登录遮罩；
//! 3. 桌面窗口命令（`plugin:window|*`）返回无害默认值（窗口按钮由 CSS 隐藏）；
//! 4. 桌面专属能力（原生对话框 / opener / UAC / raw / firmware / 播放器）一律拒绝，
//!    与服务器白名单保持一致；
//! 5. 未登录时显示 token 登录遮罩（token 只存当前标签页的 `sessionStorage`），
//!    登录后 `location.reload()` 让 App 带着 token 重新初始化；
//! 6. **所有** IPC POST（含只读命令）都携带 `X-Blushift-Confirm: true` 传输头（强制非简单
//!    请求，阻断跨站表单/CSRF）；高风险写操作另在请求前用 `window.confirm` 做业务二次确认，
//!    只读命令不弹窗。传输头与能力表的 `confirmRequired` 不是同一层。
//!
//! 约束：本文件是**纯静态字符串**，无外部 URL/字体/图片，不引入第三方请求；所有动态
//! 文案用 `textContent` 写入（登录遮罩不使用 `innerHTML`）。

/// 浏览器桥脚本（单文件、无外部资源；由 `GET /__webui/bridge.js` 返回）。
pub(crate) const BRIDGE_JS: &str = r##"(function () {
  "use strict";

  // 前端据此判断运行在 WebUI（浏览器）而不是桌面 Tauri：桌面专属能力（播放器/固件/
  // 依赖安装/原生对话框）即使被误调用也会被服务端能力注册表拒绝。
  globalThis.__BLUSHIFT_WEBUI__ = true;

  var TOKEN_KEY = "blushift.webui.token";
  var IPC_PATH = "/api/v1/ipc";
  var EVENTS_PATH = "/api/v1/events";
  var STATUS_PATH = "/api/v1/status";
  var TOKEN_PATTERN = /^[0-9a-fA-F]{32}$/;

  // 实时事件轮询（服务端有界事件队列）：页面可见时 1s 一次；页面隐藏时降频到 5s
  // （省电/省 NAS 请求）；请求失败按指数退避重试（上限 15s）；401 或旧后端（404）停用。
  var EVENT_POLL_MS = 1000;
  var EVENT_POLL_HIDDEN_MS = 5000;
  var EVENT_POLL_MAX_RETRY_MS = 15000;

  // 页面写操作二次确认（与能力表 confirmRequired 对齐）；只读命令绝不在此列表。
  // `archive_record` 是抓取终态自动落库（页面自动调用、无需用户操作），因此不弹窗；
  // 模型操作由设置和识别按钮逐次授权，已显示发送目标和费用提示。所有 IPC POST 由 request() 统一携带
  // X-Blushift-Confirm 传输头（CSRF/预检用途）。
  var CONFIRM_ACTIONS = {
    makemkv_rip_start: ["开始将视频保存为 MKV？","Save the selected videos as MKV files?","選択した動画を MKV で保存しますか？"],
    makemkv_rip_cancel: ["取消当前视频保存任务？","Cancel the current MKV job?","MKV の保存を中止しますか？"],
    makemkv_backup_start: ["开始整盘备份？","Back up the entire disc?","ディスク全体をバックアップしますか？"],
    makemkv_backup_cancel: ["取消整盘备份？","Cancel the disc backup?","ディスクのバックアップを中止しますか？"],
    disc_probe_cancel: ["停止读取视频列表？","Stop reading the title list?","タイトル一覧の読み込みを中止しますか？"],
    disc_eject_tray: ["弹出光驱托盘？","Eject the disc tray?","トレイを開きますか？"],
    disc_close_tray: ["收回光驱托盘？","Close the disc tray?","トレイを閉じますか？"],
    cd_rip_start: ["开始抓取 CD 音轨？","Rip the CD tracks?","CD の取り込みを開始しますか？"],
    cd_rip_cancel: ["取消 CD 抓轨？","Cancel the CD rip?","CD の取り込みを中止しますか？"],
    headless_run_now: ["立即按当前设置抓取一次？","Run once with the current settings?","現在の設定で一度だけ取り込みますか？"],
    headless_resolve_review: ["确认选片并加入保存队列？","Queue the selected videos for saving?","選択した動画を保存キューに追加しますか？"],
    capture_history_forget: ["移除这条抓取记录？所有文件都会保留。","Remove this entry from history? All files will be kept.","履歴からこの項目を削除しますか？ファイルはすべて残ります。"],
    capture_history_write_nfos: ["在已保存的视频旁新增分集 NFO 文件？","Create episode NFO files alongside the saved videos?","保存した動画と同じ場所に各話の NFO ファイルを作成しますか？"],
    headless_cancel: ["取消当前自动抓取任务？","Cancel the current automatic rip?","現在の自動取り込みを中止しますか？"],
    headless_settings_set: ["保存自动抓取设置？","Save the automatic ripping settings?","自動取り込みの設定を保存しますか？"],
    archive_update: ["保存档案资料？","Save changes to the archive entry?","アーカイブの変更を保存しますか？"],
    archive_set_cover: ["将封面复制到档案库？","Copy the cover to the archive?","ジャケット画像をアーカイブにコピーしますか？"],
    archive_refresh_cover: ["从输出目录重新读取并保存封面？","Reload and save the cover from the output folder?","出力先のジャケット画像を読み直して保存しますか？"],
    chapter_apply: ["把章节名写入原 MKV 文件？此操作会直接修改文件。","Write chapter names directly to the original MKV file?","元の MKV ファイルにチャプター名を直接書き込みますか？"],
    chapter_mkv_split: ["按所选切点拆分并保存 MKV？如有 FLAC 音轨，将进行无损重编码。","Split and save the MKV at the selected cuts? FLAC tracks will be re-encoded losslessly.","選んだ位置で MKV を分割して保存しますか？FLAC 音声は可逆圧縮で再エンコードします。"],
    chapter_mkv_split_cancel: ["取消 MKV 切分？","Cancel splitting the MKV?","MKV の分割を中止しますか？"],
    bgm_write_sidecar: ["将 Bangumi 资料和封面写入输出目录？","Save Bangumi metadata and artwork to the output folder?","Bangumi の情報と画像を出力先に保存しますか？"],
    tmdb_apply: ["将 TMDB 的 NFO 和海报写入输出目录？","Save TMDB NFO files and posters to the output folder?","TMDB の NFO ファイルとポスターを出力先に保存しますか？"]
  };

  var callbacks = {};
  var nextCallbackId = 1;
  var eventChannels = {};
  var nextEventId = 1;
  // 服务端事件游标：null = 尚未建立（首次轮询只取最新序号，不回放页面打开前的历史）。
  var eventCursor = null;
  var eventStreamId = null;
  var eventPollTimer = null;
  var eventPollBusy = false;
  var eventPollFailures = 0;
  var eventPollDisabled = false;
  var taskSnapshotPending = false;
  var gate = null;
  var gateError = null;

  function readToken() {
    try {
      return sessionStorage.getItem(TOKEN_KEY) || "";
    } catch (err) {
      return "";
    }
  }

  function writeToken(value) {
    try {
      if (value) sessionStorage.setItem(TOKEN_KEY, value);
      else sessionStorage.removeItem(TOKEN_KEY);
      return readToken() === value;
    } catch (err) {
      return false;
    }
  }

  // The shared application sets <html lang> on startup and on every language change.
  function copy(zh, en, ja) {
    var language = (document.documentElement && document.documentElement.lang || "").toLowerCase().split("-")[0];
    return language === "zh" ? zh : language === "ja" ? ja : en;
  }

  function pending() {
    // 未登录时冻结 App 的初始化请求：登录成功后整页 reload，不用处理半初始化状态。
    return new Promise(function () {});
  }

  function makeError(code, message) {
    var error = new Error(message || code || "WEBUI_IPC_FAILED");
    error.code = code || "WEBUI_IPC_FAILED";
    return error;
  }

  function payloadCode(payload) {
    if (!payload || !payload.error) return "";
    return typeof payload.error.code === "string" ? payload.error.code : "";
  }

  function payloadMessage(payload) {
    if (!payload || !payload.error) return "";
    return typeof payload.error.message === "string" ? payload.error.message : "";
  }

  function makeIpcError(payload, fallbackCode, fallbackMessage) {
    var code = payloadCode(payload);
    var message = payloadMessage(payload) || fallbackMessage;
    // 既有调用方和桌面端一样，从错误消息开头读取 [CODE]。
    if (code !== "command_failed" && /^[a-z][a-z0-9_]*$/i.test(code)) {
      var prefix = /^\[([a-z][a-z0-9_]*)\]/i.exec(message);
      var label = code.toUpperCase();
      var validationError = code === "invalid_arguments" || code === "invalid_path";
      message = prefix && (validationError || prefix[1].toUpperCase() === label)
        ? "[" + prefix[1].toUpperCase() + "]" + message.slice(prefix[0].length)
        : "[" + label + "] " + message;
    }
    return makeError(code || fallbackCode, message);
  }

  function expiredTokenMessage() {
    return copy("访问令牌无效或已过期，请重新复制。", "Invalid or expired access token. Copy a fresh token.", "トークンが無効か期限切れです。もう一度コピーしてください。");
  }

  function ensureGate() {
    if (gate !== null) return gate;
    var style = document.createElement("style");
    style.setAttribute("data-blushift-webui", "gate");
    style.textContent =
      ".bs-webui-gate{position:fixed;inset:0;z-index:2147483000;display:flex;overflow:auto;" +
      "padding:clamp(18px,5vw,36px);background:var(--bg,Canvas);color:var(--text,CanvasText);" +
      "font-family:system-ui,'Segoe UI','Microsoft YaHei',sans-serif}" +
      ".bs-webui-gate-body{width:100%;max-width:400px;margin:auto;overflow-wrap:anywhere}" +
      ".bs-webui-gate h1{margin:0 0 12px;color:var(--heading,CanvasText);font-size:24px;font-weight:650}" +
      ".bs-webui-gate p{margin:0;color:var(--text-muted,CanvasText);font-size:14px;line-height:1.6}" +
      ".bs-webui-gate label{display:block;margin:22px 0 7px;font-size:14px;font-weight:550}" +
      ".bs-webui-gate input,.bs-webui-gate button{width:100%;box-sizing:border-box;padding:10px 12px;" +
      "border:1px solid var(--field-edge,GrayText);border-radius:var(--radius,8px);font:inherit}" +
      ".bs-webui-gate input{background:var(--field-fill,Field);color:inherit;font:16px ui-monospace,monospace}" +
      ".bs-webui-gate :is(input:focus,button:focus-visible){outline:2px solid var(--focus-ring,Highlight);outline-offset:2px}" +
      ".bs-webui-gate button{margin:16px 0 10px;border-color:transparent;background:var(--action,#275dcc);" +
      "color:var(--on-action,#fff);font-size:14px;font-weight:600;cursor:pointer}" +
      ".bs-webui-gate button:hover{background:var(--action-hover,#1d50bd)}" +
      ".bs-webui-gate button:disabled{cursor:progress;opacity:.65}" +
      ".bs-webui-gate .bs-webui-gate-error{color:var(--danger,#b63352);margin:10px 0 0}" +
      ".bs-webui-gate .bs-webui-gate-note{font-size:12px;text-align:center}";
    (document.head || document.documentElement).appendChild(style);

    var wrap = document.createElement("div");
    wrap.className = "bs-webui-gate";
    wrap.id = "blushift-webui-gate";
    wrap.setAttribute("role", "dialog");
    wrap.setAttribute("aria-modal", "true");
    wrap.setAttribute("aria-labelledby", "blushift-webui-title");
    var content = document.createElement("section");
    content.className = "bs-webui-gate-body";
    var title = document.createElement("h1");
    title.id = "blushift-webui-title";
    title.textContent = copy("连接 Blushift", "Connect to Blushift", "Blushift に接続");
    var hint = document.createElement("p");
    hint.id = "blushift-webui-hint";
    hint.textContent = copy(
      "打开服务启动时显示的 webui-settings.json，复制 token 字段的值。桌面端也可以从「高级设置 → WebUI」复制。",
      "Copy the token value from webui-settings.json at the path shown on startup. On desktop, open Settings → WebUI to copy it.",
      "起動時に表示された場所の webui-settings.json を開き、token の値をコピーしてください。デスクトップ版では「設定 → WebUI」からもコピーできます。"
    );
    var form = document.createElement("form");
    form.setAttribute("autocomplete", "off");
    var label = document.createElement("label");
    label.setAttribute("for", "blushift-webui-token");
    label.textContent = copy("访问令牌", "Access token", "アクセストークン");
    var input = document.createElement("input");
    input.id = "blushift-webui-token";
    input.type = "password";
    input.spellcheck = false;
    input.autocapitalize = "off";
    input.setAttribute("aria-describedby", "blushift-webui-hint blushift-webui-error");
    input.placeholder = copy("32 位十六进制字符", "32 hexadecimal characters", "16 進数 32 桁");
    var button = document.createElement("button");
    button.type = "submit";
    var connect = copy("连接", "Connect", "接続");
    button.textContent = connect;
    var error = document.createElement("p");
    error.className = "bs-webui-gate-error";
    error.id = "blushift-webui-error";
    error.setAttribute("role", "alert");
    error.hidden = true;
    var note = document.createElement("p");
    note.className = "bs-webui-gate-note";
    note.textContent = copy("令牌仅保存在当前标签页。", "The token stays in this tab only.", "トークンはこのタブにのみ保存されます。");
    form.appendChild(label);
    form.appendChild(input);
    form.appendChild(error);
    form.appendChild(button);
    form.appendChild(note);
    content.appendChild(title);
    content.appendChild(hint);
    content.appendChild(form);
    wrap.appendChild(content);
    var root = document.getElementById("root");
    if (root) root.inert = true;
    (document.body || document.documentElement).appendChild(wrap);
    gateError = error;
    gate = wrap;
    input.focus();

    function fail(message, invalid) {
      error.textContent = message;
      error.hidden = false;
      button.disabled = false;
      button.textContent = connect;
      input.disabled = false;
      input.setAttribute("aria-invalid", invalid ? "true" : "false");
      input.focus();
      if (invalid) input.select();
    }

    form.addEventListener("submit", async function (event) {
      event.preventDefault();
      if (button.disabled) return;
      var value = input.value.trim().toLowerCase();
      if (!TOKEN_PATTERN.test(value)) {
        fail(copy("请输入 32 位十六进制令牌。", "Enter a 32-character hexadecimal token.", "16 進数 32 桁のトークンを入力してください。"), true);
        return;
      }
      error.hidden = true;
      button.disabled = input.disabled = true;
      button.textContent = copy("连接中…", "Connecting…", "接続中…");
      var controller = new AbortController();
      var timeout = setTimeout(function () { controller.abort(); }, 12000);
      try {
        var response = await fetch("/api/v1/health", {
          cache: "no-store", credentials: "omit", redirect: "error", signal: controller.signal,
          headers: { "Authorization": "Bearer " + value }
        });
        if (response.status === 401) {
          fail(expiredTokenMessage(), true);
          return;
        }
        var health = response.ok && await response.json();
        if (!health || health.ok !== true || health.mode !== "webui") throw new Error("WEBUI_UNAVAILABLE");
      } catch (err) {
        fail(copy("无法连接，请检查服务后重试。", "Could not connect. Check the server and try again.", "接続できません。サーバーを確認して再試行してください。"), false);
        return;
      } finally {
        clearTimeout(timeout);
      }
      if (!writeToken(value)) {
        fail(copy("请允许此网站使用会话存储，然后重试。", "Allow session storage for this site and try again.", "このサイトのセッションストレージを有効にして再試行してください。"), false);
        return;
      }
      input.value = "";
      window.location.reload();
    });
    return gate;
  }

  function showGate(message) {
    ensureGate();
    if (message) {
      gateError.textContent = message;
      gateError.hidden = false;
    }
  }

  function unauthorized() {
    eventPollDisabled = true;
    writeToken("");
    var message = expiredTokenMessage();
    showGate(message);
    return makeError("WEBUI_UNAUTHORIZED", message);
  }

  function request(cmd, args) {
    var token = readToken();
    if (!token) {
      showGate("");
      return pending();
    }
    var labels = Object.prototype.hasOwnProperty.call(CONFIRM_ACTIONS, cmd) && CONFIRM_ACTIONS[cmd];
    if (labels) {
      var question = cmd === "headless_resolve_review" && args.titleIds === null
        ? copy("跳过本次抓取？不会保存任何视频。", "Skip this rip without saving any videos?", "動画を保存せずに今回の取り込みをスキップしますか？")
        : copy.apply(null, labels);
      if (cmd === "chapter_mkv_split" && args.request && args.request.trueHdPreroll !== false) {
        question += "\n" + copy("TrueHD 预读保留原始音轨。VLC 请使用播放列表。忽略预读标记的播放器可能播出前段尾音。", "TrueHD pre-roll preserves the original track. Use the playlist in VLC. Players that ignore the markers may play the previous segment’s tail.", "TrueHD の先読みでは元の音声を保持します。VLC ではプレイリストをお使いください。先読み指定に非対応のプレイヤーでは直前の音が少し聞こえる場合があります。");
      }
      if (!window.confirm(copy("在服务器上执行", "On the server", "サーバーでの操作") + "\n\n" + question)) {
        return Promise.reject(makeError("WEBUI_CONFIRM_DECLINED", copy("已取消", "Cancelled", "キャンセルしました")));
      }
    }
    // 传输门禁：所有 IPC POST（含只读命令）都带该头；它不是上面的业务二次确认。
    return fetch(IPC_PATH, {
      method: "POST",
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      headers: {
        "Content-Type": "application/json",
        "Authorization": "Bearer " + token,
        "X-Blushift-Confirm": "true"
      },
      body: JSON.stringify({ cmd: cmd, args: args || {} })
    }).then(function (response) {
      if (response.status === 401) {
        throw unauthorized();
      }
      return response.text().then(function (text) {
        var payload = null;
        try {
          payload = text ? JSON.parse(text) : null;
        } catch (err) {
          payload = null;
        }
        if (!response.ok) {
          throw makeIpcError(payload, "HTTP_" + response.status, "HTTP " + response.status);
        }
        if (payload && payload.ok === true) return payload.data;
        throw makeIpcError(payload, "WEBUI_IPC_FAILED", copy("命令执行失败", "Command failed", "コマンドの実行に失敗しました"));
      });
    });
  }

  // 浏览器没有原生文件选择器能返回“服务器本机路径”：用文本输入替代（取消返回 null）。
  // 仅档案封面等明确允许本机路径的既有命令会用到；服务器端仍会校验绝对路径/文件类型。
  function serverPathPrompt(folder) {
    var prompt = folder
      ? copy("输入服务器上的文件夹绝对路径。", "Enter the absolute folder path on the server.", "サーバー上のフォルダーの絶対パスを入力してください。")
      : copy("输入服务器上的文件绝对路径。", "Enter the absolute file path on the server.", "サーバー上のファイルの絶対パスを入力してください。");
    var value = window.prompt(prompt, "");
    if (value === null) return Promise.resolve(null);
    var trimmed = value.trim();
    if (!trimmed) return Promise.resolve(null);
    if (!/^[A-Za-z]:[\\/]/.test(trimmed) && trimmed.charAt(0) !== "/") {
      return Promise.reject(makeError(
        "WEBUI_INVALID_PATH",
        copy("请填写服务器上的绝对路径。", "Use an absolute path on the server.", "サーバー上の絶対パスを指定してください。")
      ));
    }
    return Promise.resolve(trimmed);
  }

  // ── 事件桥：轮询服务端有界事件队列 + 本地事件兜底 ─────────────────────────
  //
  // 浏览器没有 Tauri 的 push 通道：`plugin:event|listen` 只登记回调，随后由
  // `GET /api/v1/events?after=<seq>` 轮询服务端队列（Bearer token），把记录按 Tauri
  // 原生 Event 形状 `{ event, id, payload }` 分发给登记的回调。`plugin:event|emit`
  // 仍走本地分发（保留原有兜底语义，不依赖服务端）。

  function hasEventChannels() {
    for (var id in eventChannels) {
      if (Object.prototype.hasOwnProperty.call(eventChannels, id)) return true;
    }
    return false;
  }

  /** 把一条事件分发给所有监听该事件名的回调（坏回调异常互不影响）。 */
  function dispatchEventPayload(name, payload) {
    if (!name) return;
    for (var id in eventChannels) {
      if (!Object.prototype.hasOwnProperty.call(eventChannels, id)) continue;
      var channel = eventChannels[id];
      if (channel.event !== name) continue;
      var entry = callbacks[channel.handler];
      if (!entry) continue;
      try {
        entry.fn({ event: name, id: Number(id), payload: payload });
      } catch (err) {
        /* 单个监听器异常不影响其它监听器 */
      }
    }
  }

  function emitLocal(args) {
    var name = args && typeof args.event === "string" ? args.event : "";
    dispatchEventPayload(name, args ? args.payload : undefined);
    return Promise.resolve(null);
  }

  function nextPollDelay() {
    return document.visibilityState === "hidden" ? EVENT_POLL_HIDDEN_MS : EVENT_POLL_MS;
  }

  function scheduleEventPoll(delay) {
    if (eventPollTimer !== null) clearTimeout(eventPollTimer);
    eventPollTimer = setTimeout(pollEvents, delay === undefined ? nextPollDelay() : delay);
  }

  function stopEventPolling() {
    if (eventPollTimer !== null) {
      clearTimeout(eventPollTimer);
      eventPollTimer = null;
    }
  }

  /** 只在“仍有事件监听 + 未停用”时安排下一次轮询；否则停止（不再空转请求）。 */
  function schedulePollIfActive(delay) {
    if (eventPollDisabled || !hasEventChannels()) {
      stopEventPolling();
      return;
    }
    scheduleEventPoll(delay);
  }

  function startEventPolling() {
    if (eventPollDisabled) return;
    if (eventPollTimer !== null || eventPollBusy) return;
    scheduleEventPoll(0);
  }

  function readEventResponse(response) {
    if (response.status === 401) {
      throw unauthorized();
    }
    if (!response.ok) {
      throw makeError("HTTP_" + response.status, copy("事件同步失败", "Event sync failed", "イベントの同期に失敗しました") + " · HTTP " + response.status);
    }
    return response.json();
  }

  function refreshTaskSnapshot(options) {
    var requestedAt = Date.now();
    return fetch(STATUS_PATH, options).then(readEventResponse).then(function (payload) {
      var data = payload && payload.ok === true && payload.data;
      if (!data || !data.makemkvRip || !data.cdJob || !data.backup || !data.discProbe ||
          !Array.isArray(data.makemkvRip.active) || !Array.isArray(data.makemkvRip.last) ||
          !Array.isArray(data.cdJob.active) || !Array.isArray(data.cdJob.last) ||
          typeof data.backup !== "object" || !("active" in data.backup) || !("last" in data.backup) ||
          !Array.isArray(data.discProbe.probes)) {
        throw makeError("WEBUI_STATUS_INVALID", copy("无法读取任务状态", "Could not read task status", "タスクの状態を取得できません"));
      }
      window.dispatchEvent(new CustomEvent("blushift:webui-task-snapshot", {
        detail: { status: data, requestedAt: requestedAt }
      }));
    });
  }

  function pollEvents() {
    eventPollTimer = null;
    if (eventPollDisabled || eventPollBusy || !hasEventChannels()) return;
    var token = readToken();
    if (!token) return; // 未登录：登录遮罩已显示，登录 reload 后重新开始轮询
    eventPollBusy = true;
    var url = EVENTS_PATH;
    if (eventCursor !== null) url += "?after=" + encodeURIComponent(String(eventCursor));
    var options = {
      method: "GET",
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      headers: { "Authorization": "Bearer " + token }
    };
    fetch(url, options).then(function (response) {
      if (response.status === 404) {
        // 旧后端没有事件接口：停用轮询，仅保留本地事件总线（不刷控制台错误）。
        eventPollDisabled = true;
        throw makeError("WEBUI_EVENTS_UNSUPPORTED", copy("服务器不支持事件同步", "Event sync is unavailable on this server", "サーバーがイベント同期に対応していません"));
      }
      return readEventResponse(response);
    }).then(function (payload) {
      if (!payload || payload.ok !== true || !payload.data ||
          !Array.isArray(payload.data.events) || typeof payload.data.latestSeq !== "number") {
        throw makeError("WEBUI_EVENTS_INVALID", copy("无法读取事件数据", "Could not read event data", "イベントを取得できません"));
      }
      var data = payload.data;
      var latest = data.latestSeq;
      var streamId = typeof data.streamId === "string" ? data.streamId : null;
      var reset = eventCursor !== null && (latest < eventCursor || streamId !== eventStreamId);
      eventStreamId = streamId;
      var gap = data.gap === true;
      if (reset || gap || eventPollFailures > 0) taskSnapshotPending = true;
      if (reset && latest > 0) {
        // 新队列里仍保留的插盘、任务终态等事件也要分发。
        eventCursor = 0;
        schedulePollIfActive(0);
        return;
      }
      if (eventCursor === null || reset) {
        // 首次订阅由组件加载快照，游标从最新事件开始。
        eventCursor = latest;
      } else {
        var lastSeq = eventCursor;
        for (var index = 0; index < data.events.length; index++) {
          var record = data.events[index];
          if (!record || typeof record.seq !== "number" || record.seq <= lastSeq) continue;
          lastSeq = record.seq;
          dispatchEventPayload(
            typeof record.event === "string" ? record.event : "",
            record.payload
          );
        }
        if (data.more === true && lastSeq > eventCursor) {
          eventCursor = lastSeq;
          eventPollFailures = 0;
          schedulePollIfActive(0);
          return;
        }
        eventCursor = latest;
      }
      if (taskSnapshotPending && hasEventChannels()) {
        // 同一轮询串行读取一个聚合快照，再交给所有页面。读取期间产生的事件由下次轮询接收。
        return refreshTaskSnapshot(options).then(function () {
          taskSnapshotPending = false;
          eventPollFailures = 0;
          schedulePollIfActive();
        });
      }
      eventPollFailures = 0;
      schedulePollIfActive();
    }).catch(function (error) {
      if (eventPollDisabled || (error && error.code === "WEBUI_UNAUTHORIZED")) return;
      eventPollFailures += 1;
      var delay = EVENT_POLL_MS * Math.pow(2, Math.min(eventPollFailures, 4));
      if (delay > EVENT_POLL_MAX_RETRY_MS) delay = EVENT_POLL_MAX_RETRY_MS;
      schedulePollIfActive(delay);
    }).then(function () {
      eventPollBusy = false;
    });
  }

  function registerEvent(args) {
    var eventId = nextEventId++;
    eventChannels[eventId] = {
      event: args && typeof args.event === "string" ? args.event : "",
      handler: args ? args.handler : null
    };
    startEventPolling();
    return Promise.resolve(eventId);
  }

  function unregisterEvent(args) {
    var eventId = args && typeof args.eventId === "number" ? args.eventId : args && args.eventId;
    if (eventId !== undefined && eventId !== null) delete eventChannels[eventId];
    if (!hasEventChannels()) stopEventPolling();
    return Promise.resolve(null);
  }

  function windowCommand(op) {
    switch (op) {
      case "is_maximized": return Promise.resolve(false);
      case "is_fullscreen": return Promise.resolve(false);
      case "is_focused": return Promise.resolve(true);
      case "is_decorated": return Promise.resolve(false);
      case "is_visible": return Promise.resolve(true);
      case "is_enabled": return Promise.resolve(true);
      case "theme": return Promise.resolve(document.documentElement.dataset.theme === "dark" ? "dark" : "light");
      case "scale_factor": return Promise.resolve(window.devicePixelRatio || 1);
      case "inner_size": return Promise.resolve({ width: window.innerWidth, height: window.innerHeight });
      case "outer_size": return Promise.resolve({ width: window.innerWidth, height: window.innerHeight });
      case "inner_position": return Promise.resolve({ x: 0, y: 0 });
      case "outer_position": return Promise.resolve({ x: 0, y: 0 });
      default: return Promise.resolve(null);
    }
  }

  function invoke(cmd, args) {
    args = args || {};
    if (cmd === "plugin:event|listen") return registerEvent(args);
    if (cmd === "plugin:event|unlisten") return unregisterEvent(args);
    if (cmd === "plugin:event|emit" || cmd === "plugin:event|emit_to") return emitLocal(args);
    if (cmd === "dialog_pick_file") return serverPathPrompt(false);
    if (cmd === "dialog_pick_folder") return serverPathPrompt(true);
    if (cmd.indexOf("plugin:window|") === 0) return windowCommand(cmd.slice("plugin:window|".length));
    if (cmd.indexOf("plugin:webview|") === 0) return Promise.resolve(null);
    if (cmd.indexOf("plugin:") === 0) {
      return Promise.reject(makeError(
        "WEBUI_FEATURE_DISABLED",
        copy("此功能仅在桌面端可用。", "This feature requires the desktop app.", "この機能はデスクトップ版でのみ利用できます。")
      ));
    }
    return request(cmd, args);
  }

  function transformCallback(callback, once) {
    var id = nextCallbackId++;
    callbacks[id] = { fn: callback, once: Boolean(once) };
    return id;
  }

  function unregisterCallback(id) {
    delete callbacks[id];
  }

  if (!window.__TAURI_INTERNALS__) {
    window.__TAURI_INTERNALS__ = {
      metadata: {
        currentWindow: { label: "main" },
        currentWebview: { label: "main" },
        windows: [{ label: "main" }],
        webviews: [{ label: "main" }]
      },
      invoke: invoke,
      transformCallback: transformCallback,
      unregisterCallback: unregisterCallback,
      convertFileSrc: function (path) { return path; }
    };
  }

  if (!window.__TAURI_EVENT_PLUGIN_INTERNALS__) {
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener: function (event, eventId) {
        if (eventId !== undefined && eventId !== null) delete eventChannels[eventId];
        if (!hasEventChannels()) stopEventPolling();
      }
    };
  }

  // 页面隐藏时降频轮询（保留插盘/任务终态感知），重新可见时立即补拉一次。
  document.addEventListener("visibilitychange", function () {
    if (eventPollDisabled || !hasEventChannels()) return;
    if (document.visibilityState === "visible") schedulePollIfActive(0);
    else schedulePollIfActive(EVENT_POLL_HIDDEN_MS);
  });

  // 应用用 Tauri 官方 isTauri() 判定运行时：Web 面板复用同一套 UI/功能，因此标记为
  // Tauri 运行时（窗口按钮等桌面专属控件由注入 CSS 隐藏，桌面专属调用由上面的垫片拒绝）。
  globalThis.isTauri = true;

  var desktopOnlyStyle = document.createElement("style");
  desktopOnlyStyle.setAttribute("data-blushift-webui", "desktop-only");
  desktopOnlyStyle.textContent = ".bs-window-controls{display:none!important}";
  (document.head || document.documentElement).appendChild(desktopOnlyStyle);

  if (!readToken()) {
    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", function () { showGate(""); });
    } else {
      showGate("");
    }
  }
})();
"##;

#[cfg(test)]
mod tests {
    use super::BRIDGE_JS;

    #[test]
    fn bridge_is_self_contained_and_token_scoped() {
        assert!(
            BRIDGE_JS.len() > 4000,
            "桥脚本应完整（实际 {} 字节）",
            BRIDGE_JS.len()
        );
        // 桌面 API 垫片与 IPC 通道。
        assert!(BRIDGE_JS.contains("__TAURI_INTERNALS__"));
        assert!(BRIDGE_JS.contains("__TAURI_EVENT_PLUGIN_INTERNALS__"));
        assert!(BRIDGE_JS.contains("/api/v1/ipc"));
        assert!(BRIDGE_JS.contains("Authorization"));
        assert!(BRIDGE_JS.contains("Bearer"));
        assert!(BRIDGE_JS.contains("X-Blushift-Confirm"));
        assert!(BRIDGE_JS.contains("sessionStorage"));
        assert!(BRIDGE_JS.contains("TOKEN_KEY"));
        assert!(BRIDGE_JS.contains("globalThis.isTauri = true"));
        assert!(BRIDGE_JS.contains("globalThis.__BLUSHIFT_WEBUI__ = true"));
        // 事件桥：轮询服务端白名单事件队列（Bearer 鉴权），保留本地 emit 兜底。
        assert!(BRIDGE_JS.contains("/api/v1/events"));
        assert!(BRIDGE_JS.contains("?after="));
        assert!(BRIDGE_JS.contains("plugin:event|listen"));
        assert!(BRIDGE_JS.contains("plugin:event|unlisten"));
        assert!(BRIDGE_JS.contains("plugin:event|emit"));
        assert!(BRIDGE_JS.contains("eventCursor"));
        assert!(BRIDGE_JS.contains("latestSeq"));
        assert!(BRIDGE_JS.contains("data.more"));
        assert!(BRIDGE_JS.contains("data.gap"));
        // 可见 1s / 隐藏 5s 降频 + 失败退避；页面隐藏/恢复立即响应。
        assert!(BRIDGE_JS.contains("EVENT_POLL_MS = 1000"));
        assert!(BRIDGE_JS.contains("EVENT_POLL_HIDDEN_MS = 5000"));
        assert!(BRIDGE_JS.contains("EVENT_POLL_MAX_RETRY_MS = 15000"));
        assert!(BRIDGE_JS.contains("visibilitychange"));
        assert!(BRIDGE_JS.contains("visibilityState"));
        // 401 清 token + 登录遮罩；旧后端 404 停用轮询（保留本地兜底）。
        assert!(BRIDGE_JS.contains("WEBUI_UNAUTHORIZED"));
        assert!(BRIDGE_JS.contains("WEBUI_EVENTS_UNSUPPORTED"));
        assert!(BRIDGE_JS.contains("response.status === 401"));
        assert!(BRIDGE_JS.contains("response.status === 404"));
        // 事件 payload 按 Tauri Event 形状分发（event/id/payload），且不重放历史。
        assert!(BRIDGE_JS.contains("dispatchEventPayload"));
        assert!(BRIDGE_JS.contains("{ event: name, id: Number(id), payload: payload }"));
        // 高风险写操作业务二次确认；只读命令不得出现在该列表。
        assert!(BRIDGE_JS.contains("window.confirm"));
        assert!(BRIDGE_JS.contains("makemkv_rip_start"));
        assert!(BRIDGE_JS.contains("makemkv_backup_start"));
        assert!(BRIDGE_JS.contains("headless_run_now"));
        assert!(BRIDGE_JS.contains("chapter_apply"));
        assert!(BRIDGE_JS.contains("chapter_mkv_split"));
        assert!(BRIDGE_JS.contains("bgm_write_sidecar"));
        assert!(BRIDGE_JS.contains("tmdb_apply"));
        // 普通命令（含只读命令与档案写命令）不在桥内做白名单判断：统一转
        // `POST /api/v1/ipc`（自动带 Bearer + X-Blushift-Confirm 传输头），是否允许及
        // 是否属于写/业务确认分类由服务端能力注册表决定——新增命令无需改桥脚本。
        assert!(BRIDGE_JS.contains("return request(cmd, args)"));
        // 原生文件对话框在 Web 面板用“服务器本机绝对路径”文本输入替代（取消返回 null）。
        assert!(BRIDGE_JS.contains("dialog_pick_file"));
        assert!(BRIDGE_JS.contains("window.prompt"));
        // 不动态拼 HTML，避免 XSS。
        assert!(!BRIDGE_JS.contains("innerHTML"));
        assert!(!BRIDGE_JS.contains("insertAdjacentHTML"));
        assert!(!BRIDGE_JS.contains("outerHTML"));
        // 无外部资源/外链。
        for forbidden in [
            "http://", "https://", "<link", "<img", "src=", "@import", "url(",
        ] {
            assert!(
                !BRIDGE_JS.contains(forbidden),
                "桥脚本不得引用外部资源：{forbidden}"
            );
        }
    }

    /// 从 BRIDGE_JS 的 `CONFIRM_ACTIONS` 对象提取命令 id（仅测试）。
    fn bridge_confirm_action_ids() -> Vec<&'static str> {
        let block = BRIDGE_JS
            .split_once("var CONFIRM_ACTIONS = {")
            .expect("桥脚本应定义 CONFIRM_ACTIONS")
            .1
            .split_once("};")
            .expect("CONFIRM_ACTIONS 对象应正常结束")
            .0;
        block
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() {
                    return None;
                }
                let (key, _) = line.split_once(':')?;
                Some(key.trim().trim_matches('"'))
            })
            .collect()
    }

    #[test]
    fn webui_writes_use_dialogs_or_explicit_in_context_actions() {
        // Archive is automatic. AI commands each have a dedicated user action in
        // the settings/editor with destination and cost visible before sending.
        const NO_EXTRA_DIALOG: &[&str] = &[
            "archive_record",
            "chapter_ai_save_key",
            "chapter_ai_forget_key",
            "chapter_ai_models",
            "chapter_ai_ocr",
        ];
        let ids = bridge_confirm_action_ids();
        assert!(!ids.is_empty(), "至少应有高风险写命令的页面确认");
        assert!(ids.contains(&"makemkv_rip_start"));
        assert!(ids.contains(&"chapter_apply"));
        assert!(ids.contains(&"archive_update"));
        assert!(ids.contains(&"archive_set_cover"));
        assert!(ids.contains(&"archive_refresh_cover"));
        assert!(ids.contains(&"chapter_mkv_split_cancel"));
        for &id in &ids {
            assert!(
                blushift_core::capability::is_webui_allowed(id),
                "弹窗命令必须是 WebUI 命令：{id}"
            );
            assert!(
                blushift_core::capability::is_webui_mutating(id),
                "只读命令不得强制弹窗：{id}"
            );
            assert!(
                blushift_core::capability::is_webui_confirm_required(id),
                "弹窗命令应标记业务二次确认：{id}"
            );
        }
        // Any additional write command must declare how it is confirmed.
        for spec in blushift_core::capability::REGISTRY
            .iter()
            .filter(|spec| spec.webui && spec.mutating)
        {
            if NO_EXTRA_DIALOG.contains(&spec.id) {
                assert!(
                    !ids.contains(&spec.id),
                    "不应重复弹窗：{}",
                    spec.id
                );
            } else {
                assert!(
                    ids.contains(&spec.id),
                    "WebUI 写命令缺少页面二次确认：{}",
                    spec.id
                );
            }
        }
        // 只读命令即使 confirmRequired=false，也不得进入弹窗列表；传输头仍由
        // request() 对全部 IPC POST 统一携带。这里遍历能力注册表，避免遗漏新增只读命令。
        for spec in blushift_core::capability::REGISTRY
            .iter()
            .filter(|spec| spec.webui && !spec.mutating)
        {
            assert!(
                !ids.contains(&spec.id),
                "只读命令不得进入页面确认列表：{}",
                spec.id
            );
            assert!(
                !blushift_core::capability::is_webui_confirm_required(spec.id),
                "{} 不应有业务二次确认语义",
                spec.id
            );
        }
        assert!(
            BRIDGE_JS.contains("\"X-Blushift-Confirm\": \"true\""),
            "所有 IPC POST 仍必须携带传输头"
        );
    }
}
