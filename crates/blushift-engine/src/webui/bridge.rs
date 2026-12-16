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
    makemkv_rip_start: "开始光盘 MKV 抓取（在服务器上启动 MakeMKV 进程）",
    makemkv_rip_cancel: "取消当前 MKV 抓取",
    makemkv_backup_start: "开始整盘 BDMV 备份（在服务器上启动 MakeMKV 进程）",
    makemkv_backup_cancel: "取消当前整盘备份",
    disc_probe_cancel: "取消标题探测",
    disc_eject_tray: "弹出服务器光驱托盘",
    disc_close_tray: "收回服务器光驱托盘",
    cd_rip_start: "开始 CD 音频抓轨（在服务器上启动抓轨进程）",
    cd_rip_cancel: "取消 CD 抓轨",
    headless_run_now: "立即执行一次 Headless 自动抓取",
    headless_cancel: "取消 Headless 当前任务",
    headless_settings_set: "保存 Headless 设置（写入服务器端配置）",
    archive_update: "保存档案元数据（写入服务器上的档案库）",
    archive_set_cover: "设置档案封面（把封面复制到服务器档案库）",
    archive_refresh_cover: "刷新档案封面（扫描服务器产物目录并写入档案库）",
    chapter_apply: "把章节名写入服务器上的 MKV 文件（mkvpropedit 原地修改）",
    chapter_mkv_split: "按章节时间轴无损拆集（在服务器上启动 mkvmerge，写入输出目录）",
    chapter_mkv_split_cancel: "取消当前 MKV 无损拆集",
    bgm_write_sidecar: "把 Bangumi 元数据写成 NFO/JSON/封面（写入输出目录）",
    tmdb_apply: "把 TMDB 元数据写成 Kodi NFO/海报（写入输出目录）"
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
    } catch (err) {
      /* 隐私模式禁用 sessionStorage 时仅本次页面会话可用 */
    }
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

  function ensureGate() {
    if (gate !== null) return gate;
    var style = document.createElement("style");
    style.setAttribute("data-blushift-webui", "gate");
    style.textContent =
      ".bs-webui-gate{position:fixed;inset:0;z-index:2147483000;display:flex;align-items:center;" +
      "justify-content:center;padding:24px;background:#0a0b0e;color:#e9edf6;" +
      "font-family:'Segoe UI',system-ui,-apple-system,'Microsoft YaHei',sans-serif}" +
      ".bs-webui-gate-card{width:100%;max-width:560px;padding:26px;border:1px solid #242b3a;" +
      "border-radius:14px;background:#10141d;box-shadow:0 18px 60px rgba(0,0,0,.5)}" +
      ".bs-webui-gate h1{margin:0 0 10px;font-size:20px}" +
      ".bs-webui-gate p{margin:0 0 14px;color:#8a94a8;font-size:13px;line-height:1.6}" +
      ".bs-webui-gate label{display:block;margin:16px 0 6px;color:#8a94a8;font-size:12.5px}" +
      ".bs-webui-gate input{width:100%;box-sizing:border-box;padding:10px 12px;border:1px solid #242b3a;" +
      "border-radius:9px;background:#0b0e15;color:#e9edf6;font-family:ui-monospace,Consolas,monospace;" +
      "font-size:13.5px;outline:none}" +
      ".bs-webui-gate input:focus{border-color:#ff4d7d}" +
      ".bs-webui-gate button{margin-top:16px;width:100%;padding:10px 14px;border:1px solid #ff4d7d;" +
      "border-radius:9px;background:#ff4d7d;color:#fff;font-size:14px;font-weight:600;cursor:pointer}" +
      ".bs-webui-gate-error{margin-top:12px;padding:10px 12px;border:1px solid rgba(255,93,108,.4);" +
      "border-radius:9px;background:rgba(255,93,108,.08);color:#ffb3bb;font-size:12.5px;" +
      "white-space:pre-wrap;word-break:break-word}";
    (document.head || document.documentElement).appendChild(style);

    var wrap = document.createElement("div");
    wrap.className = "bs-webui-gate";
    wrap.id = "blushift-webui-gate";
    var card = document.createElement("section");
    card.className = "bs-webui-gate-card";
    var title = document.createElement("h1");
    title.textContent = "Blushift · 输入访问 token";
    var hint = document.createElement("p");
    hint.textContent =
      "这是运行 Blushift 的服务器（NAS）上的 Web 面板，界面与应用内完全一致。访问 token 可在 Blushift " +
      "「高级 → WebUI」设置卡中复制；token 只保存在当前标签页的 sessionStorage，关闭标签页即清除，" +
      "不会写入 URL/History/localStorage。";
    var form = document.createElement("form");
    form.setAttribute("autocomplete", "off");
    var label = document.createElement("label");
    label.setAttribute("for", "blushift-webui-token");
    label.textContent = "访问 token（32 位十六进制）";
    var input = document.createElement("input");
    input.id = "blushift-webui-token";
    input.type = "password";
    input.spellcheck = false;
    input.placeholder = "例如 3f2a9c…（32 位十六进制）";
    var button = document.createElement("button");
    button.type = "submit";
    button.textContent = "连接";
    var error = document.createElement("p");
    error.className = "bs-webui-gate-error";
    error.setAttribute("role", "alert");
    error.hidden = true;
    form.appendChild(label);
    form.appendChild(input);
    form.appendChild(button);
    form.appendChild(error);
    card.appendChild(title);
    card.appendChild(hint);
    card.appendChild(form);
    wrap.appendChild(card);
    document.documentElement.appendChild(wrap);
    gateError = error;
    gate = wrap;

    form.addEventListener("submit", function (event) {
      event.preventDefault();
      var value = input.value.trim();
      if (!TOKEN_PATTERN.test(value)) {
        error.textContent = "token 应为 32 位十六进制字符（0-9 / a-f），请从 Blushift 设置卡复制。";
        error.hidden = false;
        return;
      }
      writeToken(value.toLowerCase());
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

  function hideGate() {
    if (gate !== null) {
      if (gate.parentNode) gate.parentNode.removeChild(gate);
      gate = null;
      gateError = null;
    }
  }

  function request(cmd, args) {
    var token = readToken();
    if (!token) {
      showGate("");
      return pending();
    }
    var label = CONFIRM_ACTIONS[cmd];
    if (label && !window.confirm("确认" + label + "？\n\n该操作会立即在服务器（NAS 主机）上执行。")) {
      return Promise.reject(makeError("WEBUI_CONFIRM_DECLINED", "已取消：" + label));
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
        writeToken("");
        showGate("访问 token 不正确或已失效（可能已在 Blushift 中重新生成），请重新复制后再连接。");
        throw makeError("WEBUI_UNAUTHORIZED", "访问 token 不正确或已失效");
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
        throw makeIpcError(payload, "WEBUI_IPC_FAILED", "命令执行失败");
      });
    });
  }

  // 浏览器没有原生文件选择器能返回“服务器本机路径”：用文本输入替代（取消返回 null）。
  // 仅档案封面等明确允许本机路径的既有命令会用到；服务器端仍会校验绝对路径/文件类型。
  function serverPathPrompt(folder) {
    var kind = folder ? "目录" : "文件";
    var value = window.prompt(
      "当前是 Web 面板：请输入服务器（NAS 主机）上的" + kind + "绝对路径（留空取消）。",
      ""
    );
    if (value === null) return Promise.resolve(null);
    var trimmed = value.trim();
    if (!trimmed) return Promise.resolve(null);
    if (!/^[A-Za-z]:[\\/]/.test(trimmed) && trimmed.charAt(0) !== "/") {
      return Promise.reject(makeError(
        "WEBUI_INVALID_PATH",
        "请输入服务器本机绝对路径，例如 D:\\Rips\\cover.jpg 或 /mnt/rips/cover.jpg。"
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
      eventPollDisabled = true;
      writeToken("");
      showGate("访问 token 不正确或已失效（可能已在 Blushift 中重新生成），请重新复制后再连接。");
      throw makeError("WEBUI_UNAUTHORIZED", "访问 token 不正确或已失效");
    }
    if (!response.ok) {
      throw makeError("HTTP_" + response.status, "事件同步失败：HTTP " + response.status);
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
        throw makeError("WEBUI_STATUS_INVALID", "任务状态响应格式非法");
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
        throw makeError("WEBUI_EVENTS_UNSUPPORTED", "当前服务端没有事件轮询接口");
      }
      return readEventResponse(response);
    }).then(function (payload) {
      if (!payload || payload.ok !== true || !payload.data ||
          !Array.isArray(payload.data.events) || typeof payload.data.latestSeq !== "number") {
        throw makeError("WEBUI_EVENTS_INVALID", "事件轮询响应格式非法");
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
      case "theme": return Promise.resolve("dark");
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
        "当前是 Web 面板：该桌面功能不可用（" + cmd + "）。请在运行 Blushift 的服务器上使用应用窗口操作。"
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
  } else {
    hideGate();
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
