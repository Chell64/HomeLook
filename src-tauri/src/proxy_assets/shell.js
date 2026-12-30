(function() {
  const { maxPng, maxUpload, ...streamSettings } = __STREAM_SETTINGS_JSON__;
  const ctx = { ...__HL_CTX_JSON__, ...streamSettings };
  if (location.origin !== ctx.origin || window.top !== window) return;
  window.__HOMELOOK_PROXY__ = true;
  globalThis.__HOMELOOK_FULLSCREEN__ = Boolean(ctx.initialFullscreen);
  const params = new URLSearchParams(location.search);
  const targetDisplayId = params.get("hl_display");
  const targetSlot = Number(params.get("hl_slot"));
  const isSplitWindow = targetSlot === 1 && Boolean(targetDisplayId);
  const nativeHostUuid = "moonlightweb-native-host";
  const defaultPrivacyMode = !isSplitWindow && Boolean(ctx.defaultPrivacyMode);
  let privacyModeActive = false;
  let cachedDisplays = [];
  let splitOpen = false;
  let openingSplit = false;
  const wantsOthersOff = () => false;
  let splitFailed = false;
  let onSplitFailure;
  // These preferences belong to the controller. The host's stream settings
  // are shared by other controllers and are refreshed on each new session.
  const inputKey = "mw-hl-input";
  const streamKey = "mw-streaming-settings";
  function readStored(key) {
    let raw;
    try { raw = localStorage.getItem(key); } catch (_) { return null; }
    try {
      const saved = JSON.parse(raw);
      if (saved && typeof saved === "object" && !Array.isArray(saved)) return saved;
    } catch (_) {}
    return {};
  }
  function mergeStored(key, patch) {
    const saved = readStored(key);
    if (!saved) return null;
    if (Object.keys(patch).some(k => saved[k] !== patch[k])) {
      try { localStorage.setItem(key, JSON.stringify({ ...saved, ...patch })); }
      catch (_) { return null; }
    }
    return { ...saved, ...patch };
  }
  function controllerInputs(saved) {
    return { swap: saved?.swap === true, mic: saved?.mic === true, gamepad: saved?.gamepad !== false };
  }
  let inputPrefs = controllerInputs(readStored(inputKey));
  const isRemoteMac = ctx.remoteOs === "macos";
  const windowsToMac = isRemoteMac && ctx.controllerOs === "windows";
  globalThis.__HOMELOOK_MAC_DESKTOP__ = windowsToMac;
  const desktopEnhancer = windowsToMac && (globalThis.navigator?.gpu ? "mwsr-q"
    : typeof globalThis.WebGL2RenderingContext === "function" ? "gl-mwsr-q" : null);
  let desktopEnhanceEnabled = Boolean(desktopEnhancer);
  const MAC_MAX_STREAM_FPS = 120;
  const publicRelay = ctx.usingPublicRelay === true;
  const RELAY_MAX_STREAM_FPS = publicRelay ? 30 : 60;
  const RELAY_ADAPTIVE_BITRATE_KBPS = publicRelay ? 3400 : ctx.usingPublicRelay === false ? 8000 : 5000;
  const relayRateLabel = RELAY_ADAPTIVE_BITRATE_KBPS / 1000 + " Mbps";
  // Match the Rust handshake on every launch and VDD change. Fit custom
  // desktops into the same box without upscaling or sending odd dimensions.
  function publicRelaySize(custom, width, height) {
    const [maxW, maxH] = ctx.publicRelaySize;
    if (!custom) return { width: maxW, height: maxH };
    const scale = Math.min(1, maxW / width, maxH / height);
    return {
      width: Math.max(640, Math.round(width * scale) & ~1),
      height: Math.max(480, Math.round(height * scale) & ~1),
    };
  }
  // Match mac_desktop_size in the handshake. The virtual display and encoder
  // must both be large enough; enlarging an already encoded 900p frame loses text.
  function macDesktopSize(width, height, relay, custom, dpi = 0) {
    // macOS renders at twice the logical size. Above 200% zoom enlarge
    // the backing desktop, not the encoded stream, to keep full HD.
    const [minW, minH] = ctx.macDesktopMin.map(n => (n * Math.max(200, dpi) / 200 + 1) & ~1);
    if (relay && !custom) return { width: minW, height: minH };
    const scale = Math.max(relay ? 0 : 1, minW / width, minH / height);
    const even = n => (Math.round(n * scale) + 1) & ~1;
    return { width: Math.min(4096, even(width)), height: Math.min(2560, even(height)) };
  }
  function setLaunchSize(settings, { width, height }, fitBox = true) {
    // launchApp already resolved the device size, so replace its derived fields too.
    Object.assign(settings, {
      stream_resolution: "custom", stream_custom_width: width, stream_custom_height: height,
      stream_height: height, stream_aspect: width + ":" + height, stream_fit_box: fitBox,
      stream_match_display: false, stream_allow_upscale: false,
      stream_fallback_width: 0, stream_fallback_height: 0,
    });
  }
  const CONGESTED_ADAPTIVE_BITRATE_KBPS = 24000;
  const usesInprocessVdd = false;
  function macAbsMouseMinIntervalMs() {
    // Keep desktop absolute Quartz CGEventPost at ~85-100Hz so macOS WindowServer never lags
    // behind CGEventGetLocation and falsely trips MoonlightWeb's game-cursor warp detector.
    return globalThis.__HOMELOOK_PERF_MODE__ === "latency" ? 10 : 12;
  }
  function clampRemoteFps(fps) {
    const n = Number(fps) || 0;
    return isRemoteMac && n > MAC_MAX_STREAM_FPS ? MAC_MAX_STREAM_FPS : n;
  }
  function streamInputs({ mic, gamepad } = inputPrefs) {
    const effectiveMic = isRemoteMac ? false : mic;
    return {
      ...(effectiveMic === undefined ? {} : { mic_chosen: effectiveMic, mic_enabled: effectiveMic, mic: effectiveMic }),
      ...(gamepad === undefined ? {} : { gamepad_enabled: gamepad })
    };
  }
  function syncPerfModeGlobals(raw, forceRelay) {
    const mode = raw?.performance_mode === "latency" || raw?.performance_mode === "quality"
      ? raw.performance_mode : "balanced";
    const fps = clampRemoteFps(Number(raw?.fps) || 60) || 60;
    globalThis.__HOMELOOK_PERF_MODE__ = mode;
    globalThis.__HOMELOOK_LATENCY_MAX_HEIGHT__ = fps >= 144 ? 1080 : 1440;
    const onRelay = typeof forceRelay === "boolean"
      ? forceRelay
      : /relay|turn/i.test(String(ctx.route?.path || ""));
    try {
      if (mode === "latency" && !onRelay) {
        localStorage.removeItem("mw_pacing");
        localStorage.removeItem("mw_pacing_max");
        localStorage.removeItem("mw_jitter_auto");
      } else {
        // MoonlightWeb's FramePacer uses a 3ms deadband (0ms reserve on clean LAN/P2P)
        // while smoothing out Wi-Fi and relay jitter during scrolling/motion.
        localStorage.setItem("mw_pacing", "1");
        localStorage.setItem("mw_pacing_max", mode === "quality" ? "25" : "16");
      }
      // On macOS desktop streams, Chromium pointerrawupdate (up to 1000Hz) floods WindowServer
      // with Quartz CGEventPost calls and trips MoonlightWeb's cursor warp detector every 300ms.
      if (isRemoteMac && raw?.gaming_mode !== true) {
        localStorage.setItem("mw_raw_pointer", "0");
      } else {
        localStorage.removeItem("mw_raw_pointer");
      }
    } catch (_) {}
  }
  syncPerfModeGlobals(ctx.rawStreamSettings);
  try {
    localStorage.setItem("mw_self_stream_warn", "off");
    const desired = { ...ctx.moonlightSettings, ...streamInputs(), quality_preset: ctx.rawStreamSettings?.quality_preset };
    if (isRemoteMac && Number(desired.stream_fps) > MAC_MAX_STREAM_FPS) {
      desired.stream_fps = MAC_MAX_STREAM_FPS;
      desired.stream_fps_max = MAC_MAX_STREAM_FPS;
    }
    if (!isSplitWindow) desired.others_off = wantsOthersOff();
    mergeStored(streamKey, desired);
    if (!isSplitWindow) {
      if (ctx.certSha256) {
        const previous = localStorage.getItem("mw-hl-cert");
        if (previous && previous !== ctx.certSha256) localStorage.removeItem("mw-hl-bind:mw-bind-v1");
        localStorage.setItem("mw-hl-cert", ctx.certSha256);
      }
    }
  } catch (_) {}

  const mediaPort = ctx.mediaPort;
  if (typeof RTCPeerConnection === "function") {
    const proto = RTCPeerConnection.prototype;
    const origAdd = proto.addIceCandidate;
    const injected = new WeakSet();
    const isBogusTunCandidate = text =>
      typeof text === "string"
      && (/(?:^|\s)198\.1[89]\.\d{1,3}\.\d{1,3}(?:\s|$)/.test(text)
        || /(?:^|\s)fdfe:dcba:/i.test(text));
    proto.addIceCandidate = function(cand) {
      const text = cand && typeof cand.candidate === "string" ? cand.candidate : "";
      if (mediaPort > 0 && text.length > 0 && !injected.has(this)) {
        injected.add(this);
        const pc = this;
        const extra = {
          candidate: "candidate:999 1 UDP 16777215 127.0.0.1 " + mediaPort + " typ host",
          sdpMid: cand.sdpMid || "0",
          sdpMLineIndex: cand.sdpMLineIndex != null ? cand.sdpMLineIndex : 0
        };
        setTimeout(function() {
          if (pc.signalingState === "closed"
              || pc.iceConnectionState === "connected"
              || pc.iceConnectionState === "completed") return;
          try {
            Promise.resolve(origAdd.call(pc, extra)).catch(function() {});
          } catch (_) {}
        }, 10);
      }
      // Drop FakeIP (198.18.0.0/15) and Clash/mihomo IPv6 TUN (fdfe:dcba::) host candidates
      // that blackhole LAN ICE probing for 4+ seconds before reaching real LAN addresses.
      if (isBogusTunCandidate(text)) {
        return Promise.resolve();
      }
      return origAdd.apply(this, arguments);
    };
  }

  const { hostName } = ctx;
  const isMac = ctx.controllerOs === "macos";
  let safePin = ctx.safePin;
  let remotePrelogin = !isSplitWindow && Boolean(ctx.prelogin);
  let remoteScreenLocked = !isSplitWindow && (Boolean(ctx.screenLocked) || remotePrelogin);
  try {
    const handoffPin = globalThis.sessionStorage?.getItem?.("hl-handoff-pin");
    if (handoffPin !== null && handoffPin !== undefined) {
      globalThis.sessionStorage.removeItem("hl-handoff-pin");
      remotePrelogin = false;
      remoteScreenLocked = false;
      if (handoffPin) safePin = handoffPin;
    }
  } catch (_) {}
  const launchRates = new WeakMap();
  // A standby view may be created after the route has already changed.
  const viewOptions = new WeakMap();
  window.__HOMELOOK_VIEW_ENHANCER__ = result => viewOptions.get(result)?.enhancer;
  window.__HOMELOOK_VIEW_FPS_CAPPED__ = result => viewOptions.get(result)?.capped === true;
  const micRequestedViews = new WeakSet();
  const micRefusedReasons = new WeakMap();
  const viewAttempts = new WeakMap();
  let reconnect = null;
  let closingSent = false;
  let launchEpoch = 0;
  let prepareLaunch = settings => ({ settings, adaptive: false });
  let launchFailure = null;
  let retryRelayStart = false;
  let useRelayFallback = false;

  function postWindowAction(action, fields = {}, keepalive = false) {
    return fetch("/__homelook__/window", {
      method: "POST",
      keepalive,
      headers: { "Content-Type": "application/json", "X-HomeLook-Window": ctx.windowToken },
      body: JSON.stringify({ ...fields, action, windowLabel: ctx.windowLabel })
    }).then(r => r.json()).catch(() => null);
  }

  async function refreshSplitStatus() {
    const result = await postWindowAction("split_status");
    if (typeof result?.open === "boolean") splitOpen = result.open;
    return splitOpen;
  }

  const vddNamePattern = /mtt1337|vdd\s+by\s+mtt|moonlightweb\s+virtual|homelook\s+virtual|mttvdd/i;

  function displayNameText(model, name) {
    return [name, model?.displayName, model?.name, model?.device?.model, model?.device?.key]
      .filter(Boolean).join(" ");
  }

  function isVirtualDisplay(model, id, name) {
    if (typeof model?.device?.screen === "string" || model?.isHostApp || model?.is_host_app || model?.hostApp) return false;
    const text = displayNameText(model, name);
    return String(id) === "1000"
      || model?.isVirtualDisplay === true
      || model?.isMadeForStream === true
      || model?.device?.display === "virtual"
      || model?.device?.virtual === true
      || model?.device?.key === "moonlightweb-virtual-display"
      || model?.device?.key === "18508-1-1"
      || vddNamePattern.test(text)
      || /idddesk|iddesk|iddsample|iddcx|parsecvda|amyuni|gameviewer|virtual[\s_-]*(desktop|display|monitor|screen|adapter|driver)|虚拟(?:桌面|显示器|屏幕|屏)|串流专属/i.test(text);
  }

  function isAppModelVirtual(model) {
    return isVirtualDisplay(model, model?.id, model?.displayName || model?.name);
  }

  function isModelHostApp(model, virtual = isAppModelVirtual(model)) {
    return Boolean(model?.isHostApp || model?.is_host_app || model?.hostApp
      || typeof model?.device?.screen === "string"
      || (model && !model.device && !virtual));
  }

  function isModelOff(model) {
    const device = model?.device;
    const deviceOff = device?.isOff ?? device?.off ?? device?.disabled
      ?? (device?.active === false || device?.enabled === false || device?.state === "off");
    return Boolean(model?.isOff ?? model?.off ?? model?.is_off ?? model?.disabled
      ?? (model?.active === false || model?.state === "off" || deviceOff));
  }

  function findAppModel(app, id) {
    const key = String(id);
    const matches = model => String(model.id) === key;
    const selectedHost = app?._selectedHost;
    const streamHost = app?._lastStreamHost;
    const hostEntry = app?.hostListView?.appsByHost?.[nativeHostUuid];
    const hostModel = hostEntry?.apps?.find(matches);
    return (hostEntry?.fromCache !== true && hostModel)
      || (selectedHost?.uuid === nativeHostUuid && selectedHost.apps?.find(matches))
      || (streamHost?.uuid === nativeHostUuid && streamHost.apps?.find(matches))
      || hostModel;
  }

  function isMttVirtualDisplay(app, card, model = findAppModel(app, card?.id)) {
    if (!card?.virtual) return false;
    if (isRemoteMac) {
      if (card.id === "1000") return false;
      return model?.device?.key === "18508-1-1"
        || /homelook\s+virtual/i.test(displayNameText(model, card.label));
    }
    if (card.id === "1000") {
      // Some hosts expose only the owned display. Never trust its idle placeholder.
      return Boolean(
        model?.device?.key === "moonlightweb-virtual-display"
        && typeof model?.device?.gpu === "string"
        && model.device.gpu.trim()
      );
    }
    return vddNamePattern.test(displayNameText(model, card.label));
  }

  function selectManagedVdd(app, cards, models, allowOwned = true) {
    // Windows can list both the real MTT monitor and MoonlightWeb's launcher
    // (1000). Launching the latter can run a second creation task and fail HTTP 500.
    let owned;
    for (const card of cards) {
      if (models && !models.has(card.id)) continue;
      if (!isMttVirtualDisplay(app, card, models?.get(card.id))) continue;
      if (card.id !== "1000") return card;
      if (allowOwned) owned = card;
    }
    return owned;
  }

  function launchError(detail) {
    // Only surface known categories and numeric status, never a raw response,
    // which may contain a host name, local paths or connection details.
    const status = Number(detail?.statusCode ?? detail?.httpStatus ?? detail?.status);
    const code = detail?.responseBody?.code ?? detail?.responseBody?.error;
    if (code === "video_capture_failed") {
      return { message: isRemoteMac ? "Mac 无法采集画面，请检查显示器状态和屏幕录制权限"
        : "被控端无法采集画面，请检查显示器是否已唤醒", retry: false };
    }
    if (code === "app_running") return { message: "被控端有其他应用正在串流", retry: false };
    if (status === 401 || status === 403 || code === "key_refused" || code === "launch_proof_required") {
      return { message: "被控端拒绝了连接，请关闭窗口后重新连接", retry: false };
    }
    if (detail?.aborted || detail?.message === "server_timeout" || status === 0) {
      return { message: "串流请求未收到响应，请检查两端网络", retry: true };
    }
    if (Number.isInteger(status) && status >= 400 && status < 600) {
      return { message: "被控端启动串流失败（HTTP " + status + "）", retry: status >= 500 };
    }
    return { message: "串流启动失败，请重试", retry: true };
  }

  function isTransientLaunchFailure(detail) {
    if (!detail) return false;
    if (detail.statusCode === 502 || detail.status === 502 || detail.httpStatus === 502) return true;
    const text = [detail.message, detail.error, typeof detail === "string" ? detail : ""]
      .filter(Boolean).join(" ");
    return /\b502\b|0x80070005|could not start desktop duplication/i.test(text);
  }

  window.__HOMELOOK_CONFIGURE_BACKEND__ = backend => {
    const launch = backend?.launchApp;
    if (typeof launch !== "function") return;
    backend.launchApp = async function(host, id, settings = {}) {
      const epoch = launchEpoch;
      const attemptId = reconnect?.attempt?.id ?? 0;
      const requested = settings.stream_bitrate;
      const prepared = prepareLaunch(settings, id);
      settings = prepared.settings;
      launchFailure = null;
      retryRelayStart = prepared.retryRelayStart;
      const start = async options => {
        if (closingSent || epoch !== launchEpoch) throw new Error("串流启动已取消");
        let result;
        for (let attempt = 0; ; attempt++) {
          try {
            result = await launch.call(this, host, id, options);
            if (attempt > 0 || !isTransientLaunchFailure(result)) break;
          } catch (err) {
            if (attempt > 0 || !isTransientLaunchFailure(err)) {
              if (epoch === launchEpoch && !closingSent) launchFailure = launchError(err);
              throw err;
            }
          }
          await new Promise(resolve => setTimeout(resolve, 600));
          if (closingSent || epoch !== launchEpoch) throw new Error("串流启动已取消");
        }
        if (result && typeof result === "object") {
          viewAttempts.set(result, attemptId);
          if (options.mic_enabled === true) {
            micRequestedViews.add(result);
            if (result.mic === false && result.mic_why) {
              micRefusedReasons.set(result, String(result.mic_why));
            }
          }
          // Keep the stats card's "host limit" comparison tied to the actual
          // request instead of comparing a capped stream to a saved 4K profile.
          viewOptions.set(result, {
            enhancer: prepared.enhancer,
            capped: prepared.capped,
            media: windowsToMac ? {
              stream_height: options.stream_height, stream_aspect: options.stream_aspect,
              stream_fit_box: options.stream_fit_box, stream_match_display: options.stream_match_display,
              stream_allow_upscale: options.stream_allow_upscale, stream_fps: options.stream_fps,
              video_enhancement: options.video_enhancement,
              tearing_enabled: options.tearing_enabled, tearing_default_v2: options.tearing_default_v2,
            } : null,
          });
          if (options.stream_bitrate > 0) {
            launchRates.set(result, { requested, effective: options.stream_bitrate, adaptive: prepared.adaptive });
          }
        }
        return result;
      };
      if (isSplitWindow) {
        if (splitFailed) return { status: "dual_unavailable" };
        const result = await start({
          ...settings, standby: true, session_slot: 1,
          client_uniqueid: backend.clientUniqueIdForSlot(1), others_off: false
        });
        if (result?.status === "dual_unavailable") {
          splitFailed = true;
          void postWindowAction("split_failed");
          onSplitFailure?.();
        }
        return result;
      }
      if (splitOpen && await refreshSplitStatus()) {
        settings = {
          ...settings, standby: true, session_slot: 0,
          client_uniqueid: backend.clientUniqueIdForSlot(0), others_off: false
        };
      } else {
        settings = { ...settings, others_off: wantsOthersOff() };
      }
      return start(settings);
    };
    if (!isSplitWindow) return;

    const quit = backend.quitApp;
    if (typeof quit === "function") {
      backend.quitApp = function(host, settings = {}) {
        if (splitFailed) return Promise.resolve();
        return quit.call(this, host, {
          ...settings, session_slot: 1, client_uniqueid: backend.clientUniqueIdForSlot(1)
        });
      };
    }
    const beaconBodies = backend.quitBeaconBodies;
    if (typeof beaconBodies === "function") {
      backend.quitBeaconBodies = function(...args) {
        if (splitFailed) return [];
        return beaconBodies.apply(this, args).filter(body => body && body.session_slot === 1);
      };
    }
  };

  function initShell() {
    if (document.getElementById("homelook-veil")) return;

    const veil = document.createElement("div");
    veil.id = "homelook-veil";
    veil.innerHTML = `
      <div class="hl-veil-card">
        <div class="hl-spinner" id="hl-veil-spinner"></div>
        <div class="hl-veil-title" id="hl-veil-title">正在连接远程桌面</div>
        <div class="hl-veil-sub" id="hl-veil-sub"></div>
        <form class="hl-unlock-box" id="hl-unlock-box" hidden>
          <input id="hl-unlock-pw" type="password" autocomplete="current-password" placeholder="输入 Mac 登录密码" spellcheck="false">
          <div class="hl-unlock-err" id="hl-unlock-err" hidden></div>
          <div class="hl-veil-actions">
            <button type="submit" class="hl-vbtn hl-vbtn-primary" id="hl-unlock-submit">解锁并进入</button>
            <button type="button" class="hl-vbtn" id="hl-unlock-close">断开</button>
          </div>
        </form>
        <div class="hl-veil-actions" id="hl-veil-actions" style="display:none">
          <button type="button" class="hl-vbtn hl-vbtn-primary" id="hl-btn-retry">重试</button>
          <button type="button" class="hl-vbtn" id="hl-btn-close">关闭</button>
        </div>
      </div>`;
    document.body.appendChild(veil);
    document.getElementById("hl-veil-sub").textContent = hostName + " · 正在建立媒体通道";
    const retryButton = document.getElementById("hl-btn-retry");
    const closeButton = document.getElementById("hl-btn-close");
    const unlockBox = document.getElementById("hl-unlock-box");
    const unlockPw = document.getElementById("hl-unlock-pw");
    const unlockErr = document.getElementById("hl-unlock-err");
    const unlockSubmit = document.getElementById("hl-unlock-submit");
    const unlockClose = document.getElementById("hl-unlock-close");
    let unlockingRemote = false;
    let preloginPolling = false;
    retryButton.onclick = () => location.reload();
    closeButton.onclick = closeRemoteWindow;
    if (unlockClose) unlockClose.onclick = () => disconnect();
    if (unlockBox) {
      unlockBox.onkeydown = unlockBox.onkeyup = event => event?.stopPropagation?.();
      unlockBox.onsubmit = async event => {
        event?.preventDefault?.();
        if (unlockingRemote || preloginPolling || closingSent) return;
        const password = unlockPw?.value || "";
        if (!password) {
          if (unlockErr) {
            unlockErr.textContent = "请输入 Mac 登录密码";
            unlockErr.hidden = false;
          }
          unlockPw?.focus?.();
          return;
        }
        unlockingRemote = true;
        if (unlockErr) unlockErr.hidden = true;
        if (unlockSubmit) {
          unlockSubmit.disabled = true;
          unlockSubmit.textContent = "解锁中…";
        }
        if (unlockPw) unlockPw.disabled = true;
        const res = await postWindowAction("unlock_remote", { password });
        unlockingRemote = false;
        if (closingSent) return;
        if (unlockSubmit) {
          unlockSubmit.disabled = false;
          unlockSubmit.textContent = "解锁并进入";
        }
        if (unlockPw) unlockPw.disabled = false;
        if (res?.ok && res.unlocked) {
          if (unlockPw) unlockPw.value = "";
          if (res.prelogin_handoff || remotePrelogin) {
            waitForPreloginHandoff();
            return;
          }
          remoteScreenLocked = false;
          remotePrelogin = false;
          if (unlockBox) unlockBox.hidden = true;
          bootstrapDeadline = Date.now() + launchTimeout;
          displayListEnteredAt = 0;
          launchAttemptAt = 0;
          fallbackAttemptAt = 0;
          showVeil("已解锁，正在开启桌面画面", hostName, false);
          const app = window.__HOMELOOK_APP__;
          if (everStreamed && app) beginReconnect(app, 2, Date.now());
          else scheduleTick(0);
          return;
        }
        if (unlockErr) {
          unlockErr.textContent = res?.error || (res?.wrong_password ? "密码错误，请重试" : "解锁失败，请重试");
          unlockErr.hidden = false;
        }
        unlockPw?.focus?.();
        unlockPw?.select?.();
      };
    }

    const zone = document.createElement("div");
    zone.id = "homelook-capsule-zone";
    zone.innerHTML = `
      <button type="button" class="hl-capsule-handle" id="hl-cap-handle" title="点击展开工具栏" aria-label="展开工具栏" aria-expanded="false"></button>
      <div id="homelook-capsule">
        <button type="button" class="hl-cap-btn hl-cap-host" id="hl-cap-host" aria-controls="hl-stream-popover" aria-expanded="false" aria-label="串流设置"><svg class="hl-cap-host-ico" viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><path d="M2.5 4.5h11M2.5 8h11M2.5 11.5h11"/><circle cx="5.5" cy="4.5" r="1.4" fill="currentColor"/><circle cx="10.5" cy="8" r="1.4" fill="currentColor"/><circle cx="6.5" cy="11.5" r="1.4" fill="currentColor"/></svg><span class="hl-cap-host-name" id="hl-cap-host-name"></span></button>
        <span class="hl-cap-status" id="hl-cap-status" hidden></span>
        <button type="button" class="hl-cap-btn" id="hl-cap-screen" style="display:none">切屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-split" style="display:none">分屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-vdd" style="display:none">虚拟屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-privacy">隐私屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-keys" aria-controls="hl-keys" aria-expanded="false">快捷按键</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-clip" aria-controls="hl-clip-popover" aria-expanded="false" title="查看并发送本地剪贴板">剪贴板</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-sound">声音</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-stats">统计</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-mini">小窗</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-fs">全屏</button>
        <button type="button" class="hl-cap-btn hl-cap-danger" id="hl-cap-quit">断开</button>
      </div>
      <div id="hl-mini-bar" role="toolbar" aria-label="小窗控制栏">
        <button type="button" class="hl-cap-btn is-active" id="hl-mini-restore">还原</button>
        <button type="button" class="hl-cap-btn" id="hl-mini-opacity" title="切换小窗不透明度">100%</button>
        <button type="button" class="hl-cap-btn" id="hl-mini-sound">声音</button>
        <button type="button" class="hl-cap-btn hl-cap-danger" id="hl-mini-quit">断开</button>
      </div>
      <div id="hl-keys" hidden>
        <div class="hl-keys-sections">
          <div class="hl-key-group">
            <span class="hl-key-group-title">系统</span>
            <div class="hl-key-grid" id="hl-keys-sys">
              <button type="button" class="hl-key-tile" id="hl-cap-cad"><span class="hl-key-tile-label">安全选项</span><span class="hl-key-tile-combo">Ctrl+Alt+Del</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-taskmgr" data-combo="ctrl+shift+esc"><span class="hl-key-tile-label">任务管理器</span><span class="hl-key-tile-combo">Ctrl+Shift+Esc</span></button>
              <button type="button" class="hl-key-tile" id="hl-cap-lock"><span class="hl-key-tile-label">锁屏</span><span class="hl-key-tile-combo" id="hl-cap-lock-combo">Win+L</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-start" data-combo="ctrl+esc"><span class="hl-key-tile-label">开始菜单</span><span class="hl-key-tile-combo">Ctrl+Esc</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-settings" data-combo="meta+i"><span class="hl-key-tile-label">系统设置</span><span class="hl-key-tile-combo">Win+I</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-run" data-combo="meta+r"><span class="hl-key-tile-label">运行</span><span class="hl-key-tile-combo">Win+R</span></button>
            </div>
          </div>
          <div class="hl-key-group">
            <span class="hl-key-group-title">窗口与桌面</span>
            <div class="hl-key-grid" id="hl-keys-win">
              <button type="button" class="hl-key-tile" id="hl-cap-tab"><span class="hl-key-tile-label">切换窗口</span><span class="hl-key-tile-combo" id="hl-cap-tab-combo">Alt+Tab</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-taskview" data-combo="meta+tab"><span class="hl-key-tile-label">多任务</span><span class="hl-key-tile-combo">Win+Tab</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-desktop" data-combo="meta+d"><span class="hl-key-tile-label">显示桌面</span><span class="hl-key-tile-combo">Win+D</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-close" data-combo="alt+f4"><span class="hl-key-tile-label">关闭窗口</span><span class="hl-key-tile-combo">Alt+F4</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-explorer" data-combo="meta+e"><span class="hl-key-tile-label">资源管理器</span><span class="hl-key-tile-combo">Win+E</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-project" data-combo="meta+p"><span class="hl-key-tile-label">投影切换</span><span class="hl-key-tile-combo">Win+P</span></button>
            </div>
          </div>
          <div class="hl-key-group">
            <span class="hl-key-group-title">截屏与效率</span>
            <div class="hl-key-grid" id="hl-keys-util">
              <button type="button" class="hl-key-tile" id="hl-key-snip" data-combo="meta+shift+s"><span class="hl-key-tile-label">区域截图</span><span class="hl-key-tile-combo">Win+Shift+S</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-prtscr" data-combo="printscreen"><span class="hl-key-tile-label">全屏截屏</span><span class="hl-key-tile-combo">PrtSc</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-cliphist" data-combo="meta+v"><span class="hl-key-tile-label">剪贴板历史</span><span class="hl-key-tile-combo">Win+V</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-search" data-combo="meta+s"><span class="hl-key-tile-label">搜索</span><span class="hl-key-tile-combo">Win+S</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-minall" data-combo="meta+m"><span class="hl-key-tile-label">全部最小化</span><span class="hl-key-tile-combo">Win+M</span></button>
              <button type="button" class="hl-key-tile" id="hl-key-restoreall" data-combo="meta+shift+m"><span class="hl-key-tile-label">还原窗口</span><span class="hl-key-tile-combo">Win+Shift+M</span></button>
            </div>
          </div>
          <div class="hl-keys-footer">
            <div class="hl-sp-toggles">
              <label><input id="hl-swap" type="checkbox">Cmd ↔ Ctrl 映射</label>
              <button type="button" class="hl-cap-btn" id="hl-cap-ime" aria-controls="hl-ime-bar" aria-pressed="false">本地输入法栏</button>
              <button type="button" class="hl-cap-btn" id="hl-image-send" title="本机 → 被控端">发送图片</button>
              <button type="button" class="hl-cap-btn" id="hl-image-read">取回图片</button>
            </div>
          </div>
        </div>
      </div>
      <div id="hl-clip-popover" hidden>
        <div class="hl-clip-head">
          <span class="hl-clip-title">剪贴板</span>
          <span class="hl-clip-meta" id="hl-clip-meta"></span>
          <span class="hl-clip-spacer"></span>
          <button type="button" class="hl-cap-btn hl-clip-head-btn" id="hl-clip-clear" hidden>清空</button>
          <button type="button" class="hl-cap-btn hl-clip-head-btn" id="hl-clip-refresh">刷新</button>
        </div>
        <div id="hl-clip-list" role="list"></div>
        <div class="hl-clip-compose">
          <input id="hl-clip-text" type="text" placeholder="输入文本，回车发送到远程" autocomplete="off" spellcheck="false">
          <button type="button" class="hl-cap-btn is-active" id="hl-clip-send">粘贴</button>
        </div>
        <div class="hl-sp-actions hl-clip-actions">
          <button type="button" class="hl-cap-btn" id="hl-clip-img-send" title="本机 → 被控端">发送图片</button>
          <button type="button" class="hl-cap-btn" id="hl-clip-img-read">取回图片</button>
          <span class="hl-clip-spacer"></span>
          <button type="button" class="hl-cap-btn" id="hl-clip-cancel">关闭</button>
        </div>
      </div>
      <div id="hl-stream-popover" hidden>
        <div class="hl-sp-grid">
          <label class="hl-sp-full">策略<select id="hl-sp-perf">
            <option value="latency">性能优先（低延迟）</option>
            <option value="balanced">均衡</option>
            <option value="quality">画质优先</option>
          </select></label>
          <label>画质<select id="hl-sp-quality">
            <option value="smooth">流畅 20M</option><option value="hd">高清 40M</option>
            <option value="original">原画 60M</option><option value="custom">自定义 (CBR)</option>
          </select></label>
          <label id="hl-sp-bitrate-field" hidden>码率 (Mbps)<input id="hl-sp-bitrate" type="number" min="5" max="120" step="1" required></label>
          <label>分辨率<select id="hl-sp-resolution">
            <option value="device">匹配窗口</option><option value="source">匹配源画面</option>
            <option value="1080p">1080P</option><option value="1440p">1440P</option><option value="2160p">2160P</option>
            <option value="custom">自定义</option>
          </select></label>
          <label>帧率<select id="hl-sp-fps">
            <option value="0">自动</option><option value="30">30</option><option value="60">60</option>
            <option value="120">120</option><option value="144">144</option>
            <option value="240">240</option>
          </select></label>
          <label class="hl-sp-full" id="hl-sp-custom-res-field" hidden>自定义分辨率 (px)
            <div class="hl-sp-res-pair">
              <input id="hl-sp-custom-w" type="number" min="640" max="4096" step="2" required>
              <span class="hl-sp-res-sep">×</span>
              <input id="hl-sp-custom-h" type="number" min="480" max="2560" step="2" required>
            </div>
          </label>
          <label>本地缩放<select id="hl-sp-scale">
            <option value="contain">等比适应</option><option value="fill">铺满全屏</option>
            <option value="native">1:1 原尺寸</option><option value="custom">自定义缩放</option>
          </select></label>
          <label id="hl-sp-scale-pct-field" hidden>缩放比例 (%)<input id="hl-sp-scale-pct" type="number" min="50" max="200" step="5" required></label>
          <label id="hl-sp-dpi-field">远程系统缩放<select id="hl-sp-dpi">
            <option value="0">自动</option><option value="100">100%</option><option value="125">125%</option>
            <option value="150">150%</option><option value="175">175%</option><option value="200">200%</option>
            <option value="225">225%</option><option value="250">250%</option><option value="300">300%</option>
          </select></label>
          <label>编码<select id="hl-sp-codec">
            <option value="auto">自动</option><option value="hevc">HEVC</option>
            <option value="av1">AV1</option><option value="h264">H.264</option>
          </select></label>
          <div class="hl-sp-toggles">
            <label><input id="hl-sp-chroma" type="checkbox">4:4:4</label>
            <label><input id="hl-sp-hdr" type="checkbox">HDR</label>
            <label><input id="hl-sp-enhance" type="checkbox">${desktopEnhancer ? "GPU 超分" : "锐化增强"}</label>
            <label><input id="hl-sp-mute" type="checkbox">被控端静音</label>
            <label><input id="hl-sp-mic" type="checkbox"><span id="hl-mic-state">麦克风透传</span></label>
            <label><input id="hl-sp-gamepad" type="checkbox">手柄透传</label>
          </div>
          <label class="hl-sp-mic-dev" id="hl-mic-dev-row">麦克风设备<select id="hl-sp-mic-dev"><option value="">系统默认</option></select></label>
          <div id="hl-hdr-hint" class="hl-hdr-hint" hidden></div>
        </div>
        <div class="hl-sp-actions">
          <button type="button" class="hl-cap-btn" id="hl-sp-cancel">取消</button>
          <button type="button" class="hl-cap-btn is-active" id="hl-sp-apply">应用</button>
        </div>
      </div>
      <div id="hl-perm-banner" role="status" hidden>
        对方 Mac 未开启「辅助功能」权限，鼠标键盘暂不可控 — 请在 Mac 端 HomeLook 点击「开启辅助功能」
        <button type="button" id="hl-perm-close" aria-label="关闭权限提示">×</button>
      </div>
      <div id="hl-toast" role="status" hidden></div>`;
    document.body.appendChild(zone);
    const inputLayer = document.createElement("div");
    inputLayer.id = "hl-input-layer";
    inputLayer.innerHTML = `
      <div id="hl-drop" hidden>松开发送到被控端下载目录</div>
      <div id="hl-ime-bar" hidden>
        <input id="hl-ime" type="text" aria-label="本地输入法" placeholder="本地输入，回车发送" autocomplete="off" spellcheck="false">
        <button type="button" class="hl-cap-btn" id="hl-ime-close" aria-label="关闭输入法栏">×</button>
      </div>`;
    document.body.appendChild(inputLayer);
    const hostButton = document.getElementById("hl-cap-host");
    const hostNameEl = document.getElementById("hl-cap-host-name");
    const streamStatus = document.getElementById("hl-cap-status");
    if (hostNameEl) hostNameEl.textContent = hostName;
    else hostButton.textContent = hostName;
    if (ctx.controllerOs === "macos" || ctx.controllerOs === "windows") {
      document.body.classList.add("hl-os-" + ctx.controllerOs);
    }
    const crt = document.createElement("div");
    crt.id = "hl-crt-fx";
    crt.innerHTML = '<div class="hl-crt-beam"></div>';
    crt.setAttribute("aria-hidden", "true");
    document.body.appendChild(crt);
    crt.onanimationend = event => {
      if (event.target === crt) crt.classList.remove("is-playing");
    };
    function playCrtTransition() {
      crt.classList.remove("is-playing");
      void crt.offsetWidth;
      crt.classList.add("is-playing");
    }

    const privacyButton = document.getElementById("hl-cap-privacy");
    const vddButton = document.getElementById("hl-cap-vdd");
    const preAcquiredVdd = !isSplitWindow && ctx.virtualDisplayActive === true;
    const vddAvailable = preAcquiredVdd || (!isSplitWindow && Boolean(ctx.virtualDisplayReady));
    vddButton.style.display = vddAvailable ? "inline-flex" : "none";
    const splitButton = document.getElementById("hl-cap-split");
    const permBanner = document.getElementById("hl-perm-banner");
    const toast = document.getElementById("hl-toast");
    privacyButton.hidden = isSplitWindow;
    document.getElementById("hl-cap-cad").hidden = ctx.remoteOs === "macos";
    if (ctx.remoteOs === "macos") {
      const macMap = {
        "hl-key-taskmgr": ["强制退出", "⌘⌥Esc", "meta+alt+esc"],
        "hl-cap-lock": ["锁屏", "⌃⌘Q", null],
        "hl-key-start": ["聚焦搜索", "⌘Space", "meta+space"],
        "hl-key-settings": ["系统设置", "⌘,", "meta+comma"],
        "hl-key-run": ["关闭标签", "⌘W", "meta+w"],
        "hl-cap-tab": ["切换应用", "⌘Tab", null],
        "hl-key-taskview": ["调度中心", "⌃↑", "ctrl+arrowup"],
        "hl-key-desktop": ["隐藏窗口", "⌘H", "meta+h"],
        "hl-key-close": ["退出应用", "⌘Q", "meta+q"],
        "hl-key-explorer": ["最小化", "⌘M", "meta+m"],
        "hl-key-project": ["新建窗口", "⌘N", "meta+n"],
        "hl-key-snip": ["区域截屏", "⌘⇧4", "meta+shift+4"],
        "hl-key-prtscr": ["全屏截屏", "⌘⇧3", "meta+shift+3"],
        "hl-key-cliphist": ["截屏工具", "⌘⇧5", "meta+shift+5"],
        "hl-key-search": ["全选", "⌘A", "meta+a"],
        "hl-key-minall": ["复制", "⌘C", "meta+c"],
        "hl-key-restoreall": ["粘贴", "⌘V", "meta+v"],
      };
      for (const [id, [label, comboText, comboSpec]] of Object.entries(macMap)) {
        const el = document.getElementById(id);
        if (!el) continue;
        if (comboSpec) el.setAttribute("data-combo", comboSpec);
        if (el.innerHTML !== undefined) {
          el.innerHTML = `<span class="hl-key-tile-label">${label}</span><span class="hl-key-tile-combo">${comboText}</span>`;
        }
      }
    }
    let permDismissed = false;
    document.getElementById("hl-perm-close").onclick = () => {
      permDismissed = true;
      permBanner.hidden = true;
    };
    let toastTimer;
    let noticeUntil = 0;
    function showToast(text, duration = 2200) {
      if (text === "已应用" && Date.now() < noticeUntil) return;
      toast.textContent = text;
      toast.hidden = false;
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => { toast.hidden = true; }, duration);
    }
    const checkedFormats = new WeakSet();
    const pendingDowngrades = new Set();
    let pendingApply = null;
    window.__HOMELOOK_ON_DOWNGRADE__ = reasons => {
      reasons.forEach(reason => pendingDowngrades.add(reason));
    };
    function showStreamNotice(reasons, failure, success) {
      const notice = reasons?.join("；");
      if (notice || failure) {
        noticeUntil = Date.now() + 4500;
        showToast(failure && notice ? failure + "（" + notice + "）" : failure || notice, 4500);
      } else if (success) showToast(success);
    }
    function launchDowngrades(app, view, reasons) {
      if (checkedFormats.has(view)) return [];
      checkedFormats.add(view);
      const notices = [...new Set([...(reasons || []), ...pendingDowngrades])];
      pendingDowngrades.clear();
      const settings = app._lastStreamingSettings;
      const hdr = view._hdrEnabled ?? app._nativeFormat?.hdr ?? settings?.hdr_enabled;
      const chroma = view._yuv444 ?? settings?.chroma_444_enabled;
      if (draftStreamSettings.hdr && hdr === false && !notices.some(s => /HDR|SDR/.test(s))) {
        notices.push("被控端显示器未开启系统 HDR（若仅开启了 Windows 自动色彩管理 ACM 需开启“使用 HDR”），已回退至 SDR");
      }
      if (draftStreamSettings.chroma_444 && chroma === false && !notices.some(s => s.includes("4:4:4"))) {
        notices.push("当前编解码器不支持 4:4:4，已回退至 4:2:0");
      }
      return notices;
    }
    function settleApply(app, view) {
      if (!pendingApply) return;
      const { target, downgrades, deadline } = pendingApply;
      if (hasLiveFrame && view === target) {
        showStreamNotice(launchDowngrades(app, view, downgrades), null, "已应用");
      } else if (Date.now() >= deadline || (view !== target && app._standbyView !== target) || reconnect) {
        showStreamNotice(downgrades, "串流设置已保存，重新连接失败");
      } else return;
      pendingApply = null;
    }
    function refreshPermissionBanner(app) {
      const currentHost = app?.hostListView?.hosts?.find?.(host => host.uuid === nativeHostUuid);
      const permission = app?._selectedHost?.nativeDisplay?.input_permission
        ?? currentHost?.nativeDisplay?.input_permission
        ?? app?._lastStreamHost?.nativeDisplay?.input_permission;
      if (permission === true) permDismissed = false;
      permBanner.hidden = permDismissed || !(permission === false
        || (permission !== true && ctx.remoteOs === "macos" && ctx.inputPermissionOk === false));
    }
    let privacyChanging = false;
    let privacyCoverageUnverified = false;
    let nullCurtainPolls = 0;
    let activePrivacyGen = 0;
    let clientPrivacySeq = 0;
    let nextPrivacyPoll = 0;

    function refreshPrivacyButton() {
      privacyButton.classList.toggle("is-active", privacyModeActive && !privacyCoverageUnverified);
      privacyButton.title = privacyCoverageUnverified ? "物理屏隐私遮罩未确认" : "";
      privacyButton.setAttribute("aria-pressed", String(privacyModeActive));
    }
    function syncOthersOff(app) {
      mergeStored(streamKey, { others_off: false });
      if (app?._lastStreamingSettings) app._lastStreamingSettings.others_off = false;
    }
    let physicalExcludedActive = false;
    function updatePrivacyMode(enabled, privacyGen = 0, physicalExcluded = false) {
      privacyModeActive = enabled;
      physicalExcludedActive = enabled && Boolean(physicalExcluded);
      if (physicalExcludedActive) pendingVddReexclude = false;
      privacyCoverageUnverified = false;
      nullCurtainPolls = 0;
      activePrivacyGen = enabled ? privacyGen : 0;
      nextPrivacyPoll = Date.now() + 4000;
      refreshPrivacyButton();
    }
    function isStreamingVirtualDisplay(app = window.__HOMELOOK_APP__) {
      if (vddState === "active") return true;
      const currentCard = cachedDisplays[currentDisplayIdx];
      if (currentCard?.virtual) return true;
      if (app?._lastStreamApp && isAppModelVirtual(app._lastStreamApp)) return true;
      return false;
    }
    async function setPrivacyCurtain(app, enabled, current = () => !closingSent, excludeOverride = null) {
      const seq = ++clientPrivacySeq;
      privacyChanging = true;
      if (enabled && !privacyModeActive) playCrtTransition();
      const excludePhysical = enabled && (typeof excludeOverride === "boolean"
        ? excludeOverride
        : isStreamingVirtualDisplay(app));
      const res = await postWindowAction("set_privacy_curtain", enabled ? {
        enabled: true, excludePhysical
      } : {
        enabled: false, ...(activePrivacyGen > 0 ? { privacyGen: activePrivacyGen } : {})
      });
      privacyChanging = false;
      if (seq !== clientPrivacySeq || !current()) return false;
      if (!res?.ok || res.curtainActive !== enabled) {
        showToast(enabled ? "无法开启隐私屏" : "无法关闭隐私屏");
        return false;
      }
      updatePrivacyMode(enabled, res.privacyGen, res.physicalExcluded === true);
      syncOthersOff(app);
      return true;
    }

    let splitDisplayId = null;
    let nextSplitPoll = 0;
    const launchTimeout = 30000;
    const connectTimeout = 25000;
    const firstFrameWait = 30000;
    let bootstrapDeadline = Date.now() + launchTimeout;
    const triedDisplayIds = new Set();
    let pinSubmitted = false;
    let launchAttemptAt = 0;
    let fallbackAttemptAt = 0;
    let displayListEnteredAt = 0;
    let everStreamed = false;
    let switchingScreen = false;
    let stoppingStream = false;
    let checkingLockAfterFailure = false;
    let currentDisplayIdx = 0;
    let queuedDisplayId = null;
    let ignoredView = null;
    let activeViewRef = null;
    let streamViewEnteredAt = 0;
    let viewConnectedAt = 0;
    let viewGapStartedAt = 0;
    let relaunchStartedAt = 0;
    let startedViewEpoch = -1;
    let reconnectViewCount = 0;
    let lastLaunchEpoch = 0;
    let pendingSwitch = null;
    const vddDiscoveryTimeout = 26000;
    let vddState = preAcquiredVdd ? "active" : "off";
    const vddBusy = () => vddState === "entering" || vddState === "exiting";
    let defaultVddPending = vddAvailable && !preAcquiredVdd && ctx.defaultVirtualDisplay === true;
    let previousPhysicalDisplayId = null;
    let vddTransition = null;
    let vddCleanup = null;
    let vddListRefreshing = false;
    let macVddChecked = false, macVddResizing = false;
    let nextVddListRefresh = 0;
    const guardedApps = new WeakSet();
    const scaledViews = new WeakSet();
    const presetBitrates = { smooth: 20, hd: 40, original: 60 };
    const allowedDpiScales = [0, 100, 125, 150, 175, 200, 225, 250, 300];
    let draftStreamSettings = normalizeStreamDraft(ctx.rawStreamSettings || {});
    syncPerfModeGlobals(draftStreamSettings);
    let displayScale;
    let displayScalePercent = draftStreamSettings.scale_percent;
    let activeVddMode = preAcquiredVdd && ctx.preAcquiredVddMode ? { ...ctx.preAcquiredVddMode } : null;
    let preAcquiredRelayVdd = Boolean(preAcquiredVdd && ctx.preAcquiredVddRelayCapped === true);
    let stunHijackNotified = false;
    let initialDpiApplied = false;
    let pendingVddReexclude = Boolean(preAcquiredVdd && !isRemoteMac);
    let pendingDpiReapply = false;
    const popover = document.getElementById("hl-stream-popover");
    const keys = document.getElementById("hl-keys");
    const keysButton = document.getElementById("hl-cap-keys");
    const clipButton = document.getElementById("hl-cap-clip");
    const clipPopover = document.getElementById("hl-clip-popover");
    const clipList = document.getElementById("hl-clip-list");
    const clipClear = document.getElementById("hl-clip-clear");
    const clipText = document.getElementById("hl-clip-text");
    const clipMeta = document.getElementById("hl-clip-meta");
    const hdrHint = document.getElementById("hl-hdr-hint");
    const micField = document.getElementById("hl-sp-mic");
    const micDevField = document.getElementById("hl-sp-mic-dev");
    const padField = document.getElementById("hl-sp-gamepad");
    const dpiFieldWrap = document.getElementById("hl-sp-dpi-field");
    if (dpiFieldWrap && isSplitWindow) dpiFieldWrap.hidden = true;
    const applyButton = document.getElementById("hl-sp-apply");
    popover.onkeydown = popover.onkeyup = keys.onkeydown = keys.onkeyup = clipPopover.onkeydown = clipPopover.onkeyup = event => {
      event.stopPropagation();
      if (event.key === "Escape" && !applyButton.disabled) closePopover();
    };
    const fields = Object.fromEntries(Object.entries({
      performance_mode: "perf", quality_preset: "quality", bitrate_mbps: "bitrate",
      resolution: "resolution", custom_width: "custom-w", custom_height: "custom-h",
      fps: "fps", scale_mode: "scale", scale_percent: "scale-pct",
      remote_dpi_scale: "dpi", video_codec: "codec", chroma_444: "chroma",
      hdr: "hdr", video_enhancement: "enhance", mute_host_audio: "mute",
    }).map(([key, id]) => [key, document.getElementById("hl-sp-" + id)]));
    const toggleFields = ["chroma_444", "hdr", "video_enhancement", "mute_host_audio"];
    if (fields.performance_mode) {
      fields.performance_mode.onchange = () => {
        if (fields.performance_mode.value === "latency") {
          fields.chroma_444.checked = false;
          fields.hdr.checked = false;
          if (!desktopEnhancer) fields.video_enhancement.checked = false;
        }
      };
    }
    fields.chroma_444.onchange = () => {
      if (fields.chroma_444.checked && fields.performance_mode?.value === "latency") {
        fields.performance_mode.value = "balanced";
      }
      if (fields.chroma_444.checked && fields.hdr.checked) {
        fields.hdr.checked = false;
        showToast("4:4:4 与 HDR 不能同时开启，已自动取消 HDR");
      }
    };
    fields.hdr.onchange = () => {
      if (fields.hdr.checked && fields.performance_mode?.value === "latency") {
        fields.performance_mode.value = "balanced";
      }
      if (fields.hdr.checked && fields.chroma_444.checked) {
        fields.chroma_444.checked = false;
        showToast("HDR 与 4:4:4 不能同时开启，已自动取消 4:4:4");
      }
    };
    fields.video_enhancement.onchange = () => {
      if (!desktopEnhancer && fields.video_enhancement.checked && fields.performance_mode?.value === "latency") {
        fields.performance_mode.value = "balanced";
      }
    };
    function clampBitrate(value) {
      const bitrate = Number(value ?? presetBitrates.original);
      return Number.isFinite(bitrate) ? Math.min(120, Math.max(5, Math.round(bitrate))) : presetBitrates.original;
    }
    function clampCustomWidth(value) {
      const n = Number(value ?? 1920);
      return Number.isFinite(n) ? Math.min(4096, Math.max(640, Math.round(n) & ~1)) : 1920;
    }
    function clampCustomHeight(value) {
      const n = Number(value ?? 1080);
      return Number.isFinite(n) ? Math.min(2560, Math.max(480, Math.round(n) & ~1)) : 1080;
    }
    function clampScalePercent(value) {
      const n = Number(value ?? 100);
      return Number.isFinite(n) ? Math.min(200, Math.max(50, Math.round(n))) : 100;
    }
    function clampDpiScale(value) {
      const n = Number(value ?? 0);
      if (!Number.isFinite(n) || n <= 0) return 0;
      let best = 100, diff = Infinity;
      for (const step of allowedDpiScales) {
        if (step === 0) continue;
        const d = Math.abs(step - n);
        if (d < diff) { diff = d; best = step; }
      }
      return best;
    }
    function normalizeScaleMode(mode) {
      return mode === "fill" || mode === "native" || mode === "custom" ? mode : "contain";
    }
    function normalizePerfMode(mode) {
      return mode === "latency" || mode === "quality" ? mode : "balanced";
    }
    function normalizeStreamDraft(settings) {
      const preset = settings.quality_preset;
      const perf = normalizePerfMode(settings.performance_mode);
      return {
        ...settings,
        performance_mode: perf,
        quality_preset: preset === "custom" || Object.hasOwn(presetBitrates, preset) ? preset : "original",
        bitrate_mbps: clampBitrate(settings.bitrate_mbps),
        custom_width: clampCustomWidth(settings.custom_width),
        custom_height: clampCustomHeight(settings.custom_height),
        scale_mode: normalizeScaleMode(settings.scale_mode),
        scale_percent: clampScalePercent(settings.scale_percent),
        remote_dpi_scale: clampDpiScale(settings.remote_dpi_scale),
        ...(perf === "latency" ? { chroma_444: false, hdr: false, video_enhancement: false } : {}),
      };
    }
    let hasLiveFrame = false;
    let nextAttemptId = 0;
    const retiredViews = new WeakSet();
    let route = ctx.route ?? ctx.connectionPath;
    let icePath = null;
    let sampleView, mediaStats, nextSample = 0, nextRouteCheck = 0, nextNetworkRelaunchAt = 0;
    let badSamples = 0, goodSamples = 0, congested = false;
    function connectionPath() {
      const path = String(route?.path ?? route ?? "").toLowerCase();
      if (icePath) return icePath;
      if (/relay|turn/.test(path)) return "relay";
      if (/^(direct|lan|p2p)$/.test(path)) return "direct";
      // Start conservatively until EasyTier reports the path. Never guess a
      // public route for a LAN connection or a user-operated relay.
      if (windowsToMac && publicRelay && ctx.tunnel && ctx.lanDirect === false) return "relay";
      return null;
    }
    function adaptiveBitrate(settings) {
      // On the public relay a saved 120 Mbps Windows profile can stall before
      // the first Mac frame. Keep that value as the ceiling for a direct route.
      return settings?.stream_bitrate_auto !== true
        && ((windowsToMac && publicRelay)
            || (settings?.quality_preset ?? draftStreamSettings.quality_preset) !== "custom"
            || (useRelayFallback && connectionPath() === "relay"));
    }
    function limitedRate(kbps, adaptive) {
      if (!adaptive) return kbps;
      if (connectionPath() === "relay") return Math.min(kbps, RELAY_ADAPTIVE_BITRATE_KBPS);
      if (congested && draftStreamSettings.quality_preset !== "custom") {
        return Math.min(kbps, CONGESTED_ADAPTIVE_BITRATE_KBPS);
      }
      return kbps;
    }
    // Clamp only the outgoing request. Moonlight's settings and saved CBR remain the user's ceiling.
    prepareLaunch = (settings, targetId) => {
      // MoonlightWeb checks browser support before launch. Preserve its veto.
      const mic = !isRemoteMac && inputPrefs.mic && settings.mic_enabled !== false;
      settings = { ...settings, ...streamInputs(), mic, mic_enabled: mic, mic_chosen: mic };
      const app = window.__HOMELOOK_APP__;
      const targetCard = targetId != null
        ? cachedDisplays.find(card => String(card.id) === String(targetId))
        : null;
      const targetModel = targetId != null ? findAppModel(app, targetId) : null;
      const isVirtual = targetCard || targetModel
        ? Boolean(targetCard?.virtual || (targetModel && isAppModelVirtual(targetModel)) || String(targetId) === "1000")
        : (String(targetId) === "1000" || isStreamingVirtualDisplay(app));
      if (!isVirtual || (!usesInprocessVdd && String(targetId) === "1000" && activeVddMode)) {
        settings.stream_match_display = false;
        settings.stream_allow_upscale = false;
      }
      const perf = draftStreamSettings.performance_mode;
      if (perf === "latency") {
        settings.hdr_enabled = false;
        settings.chroma_444_enabled = false;
        settings.video_enhancement = "off";
        settings.tearing_enabled = true;
        settings.tearing_default_v2 = true;
        settings.video_worker = "off";
      } else {
        if (perf === "quality") {
          settings.tearing_enabled = false;
          settings.tearing_default_v2 = true;
        }
        const wantHdr = Boolean(draftStreamSettings.hdr && !draftStreamSettings.chroma_444);
        const wantChroma = Boolean(draftStreamSettings.chroma_444 && !draftStreamSettings.hdr);
        if (wantChroma) {
          settings.hdr_enabled = false;
          if (settings.chroma_444_enabled !== false) settings.chroma_444_enabled = true;
        } else if (wantHdr) {
          settings.chroma_444_enabled = false;
          if (settings.hdr_enabled !== false) settings.hdr_enabled = true;
        } else {
          settings.hdr_enabled = false;
          settings.chroma_444_enabled = false;
        }
      }
      if (isRemoteMac && Number(settings.stream_fps) > MAC_MAX_STREAM_FPS) {
        // macOS displays & CGVirtualDisplay cap at 120Hz; asking for 240fps makes VideoToolbox
        // inflate per-frame bitrate budgets beyond encoder limits (-12900) and causes LinkFreezes.
        settings = { ...settings, stream_fps: MAC_MAX_STREAM_FPS, stream_fps_max: MAC_MAX_STREAM_FPS };
      }
      const onRelay = connectionPath() === "relay";
      syncPerfModeGlobals(draftStreamSettings, onRelay);
      const adaptive = adaptiveBitrate(settings);
      let enhancer = null;
      if (desktopEnhanceEnabled) {
        enhancer = desktopEnhancer;
      } else if (adaptive && onRelay && publicRelay && ctx.controllerOs === "macos" && globalThis.navigator?.gpu) {
        enhancer = "mwsr-dbq";
      }
      if (enhancer) {
        settings.video_enhancement = "on";
        settings.video_enhancement_algo = enhancer;
      } else if (windowsToMac && desktopEnhancer) {
        settings.video_enhancement = "off";
      } else if (settings.video_enhancement === "on" && globalThis.navigator?.gpu
          && (!settings.video_enhancement_algo || settings.video_enhancement_algo === "auto")) {
        settings.video_enhancement_algo = "mwsr-dbq";
      }
      const capRelay = adaptive && onRelay;
      if (capRelay) {
        if (windowsToMac) {
          settings.tearing_enabled = false;
          settings.tearing_default_v2 = true;
        }
        const fpsLimit = windowsToMac && publicRelay && useRelayFallback ? 20 : RELAY_MAX_STREAM_FPS;
        settings.stream_fps = Math.min(Number(settings.stream_fps) || fpsLimit, fpsLimit);
        settings.stream_fps_max = Math.min(Number(settings.stream_fps_max) || settings.stream_fps, fpsLimit);
      }
      const custom = settings.stream_resolution === "custom";
      const width = clampCustomWidth(settings.stream_custom_width);
      const height = clampCustomHeight(settings.stream_custom_height);
      if (windowsToMac) {
        const [minW, minH] = ctx.macDesktopMin;
        const h = Number(settings.stream_height) || 0;
        const aspect = String(settings.stream_aspect || "").split(":").map(Number);
        const narrow = aspect[1] > 0 && h * aspect[0] / aspect[1] < minW;
        if (capRelay || h < minH || narrow || (custom && (width < minW || height < minH))) {
          // For non-custom desktops, ask the native host to preserve height
          // instead of fitting an ultrawide screen into a short 16:9 box.
          const size = custom ? macDesktopSize(width, height, capRelay, true)
            : { width: minW, height: minH };
          setLaunchSize(settings, size, false);
        }
      } else if (capRelay) {
        if (publicRelay) {
          const size = publicRelaySize(custom, width, height);
          if (!Number(settings.stream_height) || Number(settings.stream_height) >= size.height || custom) {
            setLaunchSize(settings, size);
          }
        } else if (settings.stream_resolution === "device"
            || settings.stream_resolution === "auto"
            || settings.stream_resolution === "source"
            || (settings.stream_resolution === "fixed" && Number(settings.stream_height) > 1080)) {
          settings = { ...settings, stream_resolution: "fixed", stream_height: 1080 };
          delete settings.stream_aspect;
        } else if (settings.stream_resolution === "custom" && Number(settings.stream_custom_height) > 1080) {
          const cw = Number(settings.stream_custom_width) || 1920;
          const ch = Number(settings.stream_custom_height) || 1080;
          const scaledW = Math.max(640, Math.round((cw * 1080) / ch) & ~1);
          settings = { ...settings, stream_custom_width: scaledW, stream_custom_height: 1080, stream_height: 1080 };
        }
      }
      const rate = limitedRate(settings.stream_bitrate, adaptive);
      if (rate > 0 && rate < settings.stream_bitrate) {
        settings = { ...settings, stream_bitrate: rate, stream_bitrate_auto: false };
      }
      return {
        settings, adaptive, enhancer, capped: windowsToMac && capRelay,
        retryRelayStart: publicRelay && onRelay && settings.stream_bitrate_auto !== true
          && (windowsToMac ? settings.stream_fps > 20
            : !adaptive && Number(settings.stream_bitrate) > RELAY_ADAPTIVE_BITRATE_KBPS),
      };
    };
    function configuredRate() {
      return presetBitrates[draftStreamSettings.quality_preset] ?? draftStreamSettings.bitrate_mbps;
    }
    function streamRate(app) {
      const launched = launchRates.get(app?.streamView);
      if (launched) return launched;
      const requested = app?._degradeOverrides?.stream_bitrate || app?._lastStreamingSettings?.stream_bitrate || configuredRate() * 1000;
      return { requested, effective: requested, adaptive: adaptiveBitrate(app?._lastStreamingSettings) };
    }
    function codecName(codec) {
      const name = String(codec ?? "").toLowerCase().replace(/^video\//, "").replace(".", "");
      if (/^(hevc|h265|hev1|hvc1)/.test(name)) return "HEVC";
      if (/^(av1|av01)/.test(name)) return "AV1";
      if (/^(h264|avc)/.test(name)) return "H.264";
      if (/^vp[89]$/.test(name)) return name.toUpperCase();
      return null;
    }
    function refreshStreamStatusBadge(app = window.__HOMELOOK_APP__) {
      const view = app?.streamView;
      const live = hasLiveFrame && view && (codecName(sampleView === view && mediaStats?.codec) || codecName(view.videoCodec));
      const configured = codecName(draftStreamSettings.video_codec) || "自动";
      const codec = live ? "实况 " + live : "配置 " + configured;
      const path = connectionPath();
      const rawProto = typeof route?.proto === "string" ? route.proto.trim().toUpperCase() : "";
      const protoSuffix = rawProto && icePath !== "direct" ? " " + rawProto : "";
      const pathLabel = (path === "relay" ? "中继" : path === "direct" ? "直连" : "路径未知")
        + (path === "direct" || path === "relay" ? protoSuffix : "");
      const { requested, effective } = streamRate(app);
      const rate = effective / 1000 + "M";
      const bitrate = effective < requested
        ? (path === "relay" ? "中继自适应 " : pathLabel + " · 弱网自适应 ") + rate
        : pathLabel + " · " + (app?._lastStreamingSettings?.stream_bitrate_auto ? "动态" : "CBR " + rate);
      const status = codec + " · " + bitrate;
      if (streamStatus.textContent !== status) streamStatus.textContent = status;
      hostButton.title = hostName + " · 串流设置 · " + status + "（配置 " + configured + " · CBR " + configuredRate() + "M）";
    }
    function readMediaStats(report, sample) {
      let pair, selected, inbound;
      report.forEach(stat => {
        if (stat.type === "transport" && stat.selectedCandidatePairId) selected = report.get(stat.selectedCandidatePairId);
        if (stat.type === "candidate-pair" && (stat.selected || (stat.nominated && stat.state === "succeeded"))) pair = stat;
        if (stat.type === "inbound-rtp" && (stat.kind ?? stat.mediaType) === "video" && !stat.isRemote
            && (!inbound || stat.bytesReceived > inbound.bytesReceived)) inbound = stat;
      });
      pair = selected || pair;
      if (pair) {
        const local = report.get(pair.localCandidateId);
        const remote = report.get(pair.remoteCandidateId);
        const types = [local?.candidateType, remote?.candidateType];
        const address = remote?.address ?? remote?.ip;
        // The injected loopback ICE candidate can itself be carried over an EasyTier relay.
        if (types.includes("relay")) icePath = "relay";
        else if (types.every(t => ["host", "srflx", "prflx"].includes(t))) {
          icePath = ctx.tunnel && (!address || address === "127.0.0.1" || address === "::1") ? null : "direct";
        }
      }
      let loss;
      if (inbound) {
        sample.codec = report.get(inbound.codecId)?.mimeType;
        const prev = sample.previous;
        if (prev && prev.id === inbound.id) {
          const received = inbound.packetsReceived - prev.packetsReceived;
          const lost = Math.max(0, inbound.packetsLost - prev.packetsLost);
          if (received >= 0 && received + lost > 0) loss = lost / (received + lost);
        }
        sample.previous = inbound;
      }
      return { rtt: pair?.currentRoundTripTime * 1000, loss };
    }
    function observeQuality(rtt, loss) {
      if (!Number.isFinite(rtt) && !Number.isFinite(loss)) return;
      const poor = rtt >= 180 || loss >= 0.05;
      badSamples = poor ? badSamples + 1 : 0;
      goodSamples = !poor && !(rtt > 120 || loss > 0.02) ? goodSamples + 1 : 0;
      if (badSamples >= 3) congested = true;
      if (goodSamples >= 5) congested = false;
    }
    function adjustMacRelayFps(view, sample) {
      // DataChannel video has no inbound-rtp packet loss counters. Use the
      // same frame-ID gaps as MoonlightWeb's stats overlay, per sample rather
      // than over the whole session. Idle desktops must not trigger a change.
      if (!windowsToMac || !publicRelay || !view._nativeHost || typeof view._sendToHost !== "function") return;
      const onRelay = connectionPath() === "relay";
      const id = view._lastFrameId, lost = view.stats?.networkLost;
      const previous = sample.frames;
      sample.frames = Number.isFinite(id) && id >= 0 && Number.isFinite(lost) ? { id, lost } : null;
      if (!onRelay || view._decodeRateCap > 0) {
        // A decoder limit owns this control until it clears.
        if (sample.fpsReduced && !(view._decodeRateCap > 0)) view._sendToHost({ type: "clientfpscap", fps: 0 });
        sample.fpsReduced = false;
        sample.lossStreak = sample.cleanStreak = 0;
        return;
      }
      if (!sample.frames || !previous || id - previous.id < 20 || lost < previous.lost) {
        sample.lossStreak = sample.cleanStreak = 0;
        return;
      }
      const loss = (lost - previous.lost) / (id - previous.id);
      sample.lossStreak = loss >= 0.03 ? (sample.lossStreak || 0) + 1 : 0;
      sample.cleanStreak = loss <= 0.01 ? (sample.cleanStreak || 0) + 1 : 0;
      // 30 -> 20 stays on the 60 Hz grid and gives each encoded frame 50%
      // more of the same bitrate budget. Release slowly, without reconnecting.
      if (!sample.fpsReduced && sample.lossStreak >= 2 && !useRelayFallback
          && !(view._streamFps > 0 && view._streamFps <= 20)) {
        view._sendToHost({ type: "clientfpscap", fps: 20 });
        sample.fpsReduced = true;
      } else if (sample.fpsReduced && sample.cleanStreak >= 5) {
        view._sendToHost({ type: "clientfpscap", fps: 0 });
        sample.fpsReduced = false;
      }
    }
    async function sampleNetwork(app, view, now) {
      const pc = view.webrtc?.pc ?? view.pc;
      if (view !== sampleView || mediaStats?.pc !== pc) {
        sampleView = view;
        mediaStats = { pc };
        nextSample = 0;
        if (!pc) icePath = null;
      }
      if (now < nextSample || mediaStats.pending) return;
      nextSample = now + 2000;
      const sample = mediaStats;
      sample.pending = true;
      const current = () => sample === mediaStats && view === app.streamView && hasLiveFrame && !closingSent && !reconnect;
      try {
        let tunnelStats;
        if (ctx.tunnel && now >= nextRouteCheck) {
          nextRouteCheck = now + (connectionPath() === "direct" && !congested ? 20000 : 6000);
          const status = await postWindowAction("tunnel_status");
          if (!current()) return;
          if (status?.tunnelDown) return beginReconnect(app, 3, Date.now());
          if (status?.route) {
            route = status.route;
            const loss = String(route.loss);
            tunnelStats = { rtt: parseFloat(route.rttMs), loss: parseFloat(loss) / (loss.endsWith("%") ? 100 : 1) };
          }
        }
        let media;
        if (pc?.getStats) {
          let report;
          try { report = await pc.getStats(); } catch (_) {}
          if (!current()) return;
          if (report) media = readMediaStats(report, sample);
        }
        adjustMacRelayFps(view, sample);
        observeQuality(Number.isFinite(media?.rtt) ? media.rtt : tunnelStats?.rtt, media?.loss ?? tunnelStats?.loss);
        refreshStreamStatusBadge(app);
        const { requested, effective, adaptive } = streamRate(app);
        const target = limitedRate(requested, adaptive);
        if (sample.rateTarget !== target) {
          sample.rateTarget = target;
          sample.rateFailures = sample.retryAt = 0;
        }
        const index = app._transportIndex || 0;
        const canSeamless = !isSplitWindow && !splitOpen && !openingSplit && !privacyModeActive
          && app._dualSupported !== false && !app._relaunching && !app._standbyView
          && !app._standbyLaunching && typeof app._seamlessRelaunch === "function";
        const path = connectionPath();
        const pathChange = (path === "relay" && effective > RELAY_ADAPTIVE_BITRATE_KBPS)
          || (path !== "relay" && effective < requested && !congested);
        const upgradeRelayVdd = preAcquiredRelayVdd && path === "direct"
          && vddState === "active" && !usesInprocessVdd;
        if ((target === effective && !upgradeRelayVdd) || !canSwitch(app) || vddBusy() || openingSplit
            || (!canSeamless && !pathChange && !upgradeRelayVdd)
            || (!canSeamless && typeof app._relaunchTransport !== "function")
            || now < nextNetworkRelaunchAt || now < sample.retryAt || sample.rateFailures > 3) return;
        if ((pathChange || upgradeRelayVdd) && vddState === "active" && !usesInprocessVdd) {
          preAcquiredRelayVdd = false;
          const nextVddMode = computeVddTargetMode(app);
          const modeChanged = !activeVddMode
            || activeVddMode.width !== nextVddMode.width
            || activeVddMode.height !== nextVddMode.height
            || activeVddMode.fps !== nextVddMode.fps
            || (isRemoteMac && activeVddMode.scale !== nextVddMode.scale);
          if (modeChanged) {
            const vddRes = await postWindowAction(formatVddEnterAction(nextVddMode));
            if (!current()) return;
            if (vddRes?.ok === true) {
              activeVddMode = nextVddMode;
              pendingVddReexclude = !isRemoteMac;
              if (!isRemoteMac) initialDpiApplied = false;
              try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
              if (!current()) return;
            }
          } else if (target === effective) {
            return;
          }
        }
        // sample.pending serializes launches. Retry an unchanged view after 2, 4 and 8 seconds.
        try {
          if (canSeamless) await app._seamlessRelaunch(index);
          else await app._relaunchTransport(index);
        } catch (_) {}
        if (!current() || app._standbyView) {
          nextNetworkRelaunchAt = Date.now() + 15000;
        } else {
          sample.rateFailures++;
          if (sample.rateFailures > 3) showToast("网络码率调整失败");
          else sample.retryAt = Date.now() + 2000 * 2 ** (sample.rateFailures - 1);
        }
      } finally {
        sample.pending = false;
      }
    }
    let mediaBoxW = 0, mediaBoxH = 0, mediaPanX = 0, mediaPanY = 0;
    function setRootCssVar(name, value) {
      try {
        const style = document.documentElement?.style;
        if (!style) return;
        if (value == null) style.removeProperty?.(name);
        else style.setProperty?.(name, value);
      } catch (_) {}
    }
    function updateDisplayPan(clientX, clientY, sv = window.__HOMELOOK_APP__?.streamView) {
      if (displayScale !== "native" && displayScale !== "custom") return;
      const vw = window.innerWidth || 0;
      const vh = window.innerHeight || 0;
      const maxX = vw > 0 ? Math.max(0, (mediaBoxW - vw) / 2) : 0;
      const maxY = vh > 0 ? Math.max(0, (mediaBoxH - vh) / 2) : 0;
      const nx = vw > 0 && Number.isFinite(clientX) ? Math.max(0, Math.min(1, clientX / vw)) : 0.5;
      const ny = vh > 0 && Number.isFinite(clientY) ? Math.max(0, Math.min(1, clientY / vh)) : 0.5;
      const nextX = maxX > 0 ? Math.round((0.5 - nx) * 2 * maxX) : 0;
      const nextY = maxY > 0 ? Math.round((0.5 - ny) * 2 * maxY) : 0;
      if (nextX === mediaPanX && nextY === mediaPanY) return;
      mediaPanX = nextX;
      mediaPanY = nextY;
      setRootCssVar("--hl-pan-x", mediaPanX + "px");
      setRootCssVar("--hl-pan-y", mediaPanY + "px");
      sv?._invalidateMediaRect?.();
    }
    function readStreamIntrinsicSize(sv) {
      if (!sv) return [0, 0];
      const el = sv._displayEl?.() || sv.canvas || sv.videoEl;
      if (typeof sv._surfaceIntrinsic === "function" && el) {
        const pair = sv._surfaceIntrinsic(el);
        if (Array.isArray(pair) && pair[0] > 0 && pair[1] > 0) return pair;
      }
      const w = (el === sv.videoEl ? el?.videoWidth : el?.width) || sv._frameSize?.width || sv._frameSize?.w || 0;
      const h = (el === sv.videoEl ? el?.videoHeight : el?.height) || sv._frameSize?.height || sv._frameSize?.h || 0;
      return w > 0 && h > 0 ? [w, h] : [0, 0];
    }
    function syncDisplayScaleLayout(sv = window.__HOMELOOK_APP__?.streamView) {
      const exact = displayScale === "native" || displayScale === "custom";
      if (!exact) {
        if (mediaBoxW || mediaBoxH || mediaPanX || mediaPanY) {
          mediaBoxW = mediaBoxH = mediaPanX = mediaPanY = 0;
          setRootCssVar("--hl-media-w", null);
          setRootCssVar("--hl-media-h", null);
          setRootCssVar("--hl-pan-x", null);
          setRootCssVar("--hl-pan-y", null);
        }
        return;
      }
      const [iw, ih] = readStreamIntrinsicSize(sv);
      const vw = window.innerWidth || 1280;
      const vh = window.innerHeight || 800;
      let targetW, targetH;
      if (displayScale === "native") {
        if (!(iw > 0 && ih > 0)) return;
        const dpr = window.devicePixelRatio > 0 ? window.devicePixelRatio : 1;
        targetW = Math.max(160, Math.round(iw / dpr));
        targetH = Math.max(120, Math.round(ih / dpr));
      } else {
        const factor = clampScalePercent(displayScalePercent) / 100;
        if (iw > 0 && ih > 0) {
          const fit = Math.min(vw / iw, vh / ih);
          targetW = Math.max(160, Math.round(iw * fit * factor));
          targetH = Math.max(120, Math.round(ih * fit * factor));
        } else {
          targetW = Math.max(160, Math.round(vw * factor));
          targetH = Math.max(120, Math.round(vh * factor));
        }
      }
      if (targetW !== mediaBoxW || targetH !== mediaBoxH) {
        mediaBoxW = targetW;
        mediaBoxH = targetH;
        setRootCssVar("--hl-media-w", targetW + "px");
        setRootCssVar("--hl-media-h", targetH + "px");
        sv?._invalidateMediaRect?.();
      }
      updateDisplayPan(lastPointerX, lastPointerY, sv);
    }
    function applyDisplayScale(mode, percent = displayScalePercent) {
      displayScale = normalizeScaleMode(mode);
      displayScalePercent = clampScalePercent(percent);
      try { localStorage.setItem("mw-hl-display-scale", displayScale); } catch (_) {}
      document.body.classList.toggle("hl-scale-fill", displayScale === "fill");
      document.body.classList.toggle("hl-scale-exact", displayScale === "native" || displayScale === "custom");
      const sv = window.__HOMELOOK_APP__?.streamView;
      syncDisplayScaleLayout(sv);
      sv?._invalidateMediaRect?.();
      sv?._applyHostCursor?.();
      sv?._placeClientCursor?.();
    }
    let lastPointerX = Math.round((window.innerWidth || 1280) / 2);
    let lastPointerY = Math.round((window.innerHeight || 800) / 2);
    applyDisplayScale(draftStreamSettings.scale_mode, draftStreamSettings.scale_percent);
    refreshStreamStatusBadge();

    const handleButton = document.getElementById("hl-cap-handle");
    function refreshConditionalFields() {
      const bitrateWrap = document.getElementById("hl-sp-bitrate-field");
      if (bitrateWrap) bitrateWrap.hidden = fields.quality_preset.value !== "custom";
      const customResWrap = document.getElementById("hl-sp-custom-res-field");
      if (customResWrap) customResWrap.hidden = fields.resolution.value !== "custom";
      const scalePctWrap = document.getElementById("hl-sp-scale-pct-field");
      if (scalePctWrap) scalePctWrap.hidden = fields.scale_mode.value !== "custom";
    }
    fields.quality_preset.onchange = refreshConditionalFields;
    fields.resolution.onchange = refreshConditionalFields;
    fields.scale_mode.onchange = refreshConditionalFields;
    function isLocalFocusTarget(el) {
      if (!el || el === document.body || el === document.documentElement) return false;
      const tag = String(el.tagName || "").toLowerCase();
      if (tag === "input" || tag === "textarea" || tag === "select") return true;
      if (el.isContentEditable) return true;
      return Boolean(el.closest?.("#hl-stream-popover, #hl-clip-popover, #hl-ime-bar, #hl-keys, #hl-unlock-box"));
    }
    function focusStreamKeyField(view = window.__HOMELOOK_APP__?.streamView) {
      if (!view || closingSent) return;
      if (view._kbdCapture && document.activeElement === view._kbdCapture) {
        view._kbdCapture.blur?.();
      }
      if (view._gamingMode || !view._keyField) return;
      const active = document.activeElement;
      if (active === view._keyField || isLocalFocusTarget(active)) return;
      if (typeof view._focusKeyField === "function") view._focusKeyField();
      else view._keyField.focus?.({ preventScroll: true });
    }
    function refocusStream(view = window.__HOMELOOK_APP__?.streamView) {
      if (!view || closingSent) return;
      // Never focus MoonlightWeb's mobile soft-keyboard _kbdCapture on desktop: its Gboard
      // sentinel diff echoes every Windows IME insertCompositionText update ("ccacao...").
      if (!view._kbdCapture && typeof view._refocusCapture === "function") {
        view._refocusCapture();
      }
      focusStreamKeyField(view);
    }
    let lastFocusClipPoll = 0;
    window.addEventListener("focus", () => {
      focusStreamKeyField();
      if (!hasLiveFrame || closingSent) return;
      const now = Date.now();
      if (now - lastFocusClipPoll < 1500) return;
      lastFocusClipPoll = now;
      void postWindowAction("read_clipboard").then(result => {
        if (result?.ok && typeof result.text === "string" && result.text) {
          recordClipboardHistory(result.text);
        }
      });
    });
    document.addEventListener?.("visibilitychange", () => {
      if (document.visibilityState !== "hidden") focusStreamKeyField();
    });
    function closePopover() {
      popover.hidden = true;
      keys.hidden = true;
      clipPopover.hidden = true;
      zone.classList.remove("is-pinned");
      hostButton.setAttribute("aria-expanded", "false");
      keysButton.setAttribute("aria-expanded", "false");
      clipButton.setAttribute("aria-expanded", "false");
      refocusStream();
    }
    function setBarOpen(open) {
      zone.classList.toggle("is-open", open);
      handleButton?.setAttribute("aria-expanded", String(open));
      if (!open) closePopover();
    }
    if (handleButton) {
      handleButton.onclick = () => {
        if (applyButton.disabled) return;
        setBarOpen(!zone.classList.contains("is-open"));
      };
    }
    keysButton.onclick = () => {
      if (applyButton.disabled) return;
      const open = keys.hidden;
      closePopover();
      if (!open) return;
      keys.hidden = false;
      zone.classList.add("is-pinned");
      keysButton.setAttribute("aria-expanded", "true");
    };
    let imeMeasureCtx = null;
    function measureImeTextWidth(text) {
      if (!text) return 0;
      try {
        if (!imeMeasureCtx && typeof document.createElement === "function") {
          const c = document.createElement("canvas");
          imeMeasureCtx = c?.getContext?.("2d") || null;
          if (imeMeasureCtx) {
            imeMeasureCtx.font = '500 14px -apple-system, BlinkMacSystemFont, "PingFang SC", "Helvetica Neue", sans-serif';
          }
        }
        if (imeMeasureCtx) return Math.ceil(imeMeasureCtx.measureText(text).width);
      } catch (_) {}
      return text.length * 14;
    }
    function positionKeyField(kf, widthOverride = 0) {
      if (!kf?.style) return;
      const w = window.innerWidth || 1280;
      const h = window.innerHeight || 800;
      const boxW = widthOverride > 0 ? widthOverride : 160;
      kf.style.left = Math.max(8, Math.min(w - boxW - 8, Math.round(lastPointerX))) + "px";
      kf.style.top = Math.max(8, Math.min(h - 38, Math.round(lastPointerY))) + "px";
    }
    function syncKeyFieldComposition(kf, text) {
      if (!kf) return;
      const value = typeof text === "string" ? text : "";
      if (!value) {
        kf.classList?.remove?.("hl-ime-composing");
        if (kf.style) kf.style.width = "";
        positionKeyField(kf);
        return;
      }
      const pillW = Math.max(56, Math.min(360, measureImeTextWidth(value) + 26));
      if (kf.style) kf.style.width = pillW + "px";
      positionKeyField(kf, pillW);
      kf.classList?.add?.("hl-ime-composing");
    }
    window.addEventListener("pointermove", event => {
      if (Number.isFinite(event.clientX) && Number.isFinite(event.clientY)) {
        lastPointerX = event.clientX;
        lastPointerY = event.clientY;
        if (mediaBoxW > (window.innerWidth || 0) || mediaBoxH > (window.innerHeight || 0)) {
          updateDisplayPan(event.clientX, event.clientY);
        }
      }
    }, true);
    window.addEventListener("pointerdown", event => {
      if (Number.isFinite(event.clientX) && Number.isFinite(event.clientY)) {
        lastPointerX = event.clientX;
        lastPointerY = event.clientY;
        const kf = window.__HOMELOOK_APP__?.streamView?._keyField;
        const activeW = kf?.classList?.contains?.("hl-ime-composing") ? parseInt(kf.style?.width || "0", 10) || 0 : 0;
        positionKeyField(kf, activeW);
      }
      if (zone.contains?.(event.target)) return;
      if (!keys.hidden || !popover.hidden || !clipPopover.hidden) closePopover();
    }, true);
    window.addEventListener("pointerup", event => {
      if (zone.contains?.(event.target) || isLocalFocusTarget(event.target)) return;
      focusStreamKeyField();
    }, true);
    window.addEventListener("keydown", event => {
      if (event.key !== "Escape" || applyButton.disabled) return;
      if (!popover.hidden || !keys.hidden || !clipPopover.hidden) {
        event.preventDefault?.();
        event.stopPropagation?.();
        closePopover();
      }
    }, true);
    let hdrProbeSeq = 0;
    async function probeLocalHdrCapability() {
      const fn = window.__HOMELOOK_HDR_CAPABILITY__ || window.hdrClientCapability;
      if (typeof fn === "function") {
        try { return await fn(); } catch (_) {}
      }
      const display = window.matchMedia?.("(dynamic-range: high)")?.matches === true;
      const gpu = globalThis.navigator?.gpu;
      let webgpu = false;
      if (gpu) {
        try { webgpu = typeof gpu.requestAdapter === "function" ? Boolean(await gpu.requestAdapter()) : true; }
        catch (_) { webgpu = false; }
      }
      const decode = typeof globalThis.VideoDecoder !== "undefined";
      return { display, webgpu, decode, ok: display && webgpu && decode };
    }
    async function refreshHdrHint() {
      if (!hdrHint) return;
      const seq = ++hdrProbeSeq;
      const cap = await probeLocalHdrCapability();
      if (seq !== hdrProbeSeq || closingSent) return;
      if (!cap || cap.ok) {
        hdrHint.hidden = true;
        hdrHint.textContent = "";
        return;
      }
      const reason = cap.reason
        || (cap.webgpu === false ? "当前窗口 WebView 暂不支持 WebGPU HDR，将自动以 SDR 串流"
          : cap.display === false ? "当前显示器未开启 HDR，将自动以 SDR 串流"
          : cap.decode === false ? "当前设备不支持 10-bit HDR 解码，将自动以 SDR 串流"
          : "当前环境暂不支持 HDR，将自动以 SDR 串流");
      hdrHint.textContent = reason;
      hdrHint.hidden = false;
    }
    let codecProbeSeq = 0;
    async function refreshCodecOptions() {
      const sel = fields.video_codec;
      if (!sel || typeof window.__HOMELOOK_PROBE_HW_CODECS__ !== "function") return;
      const seq = ++codecProbeSeq;
      let hw;
      try { hw = await window.__HOMELOOK_PROBE_HW_CODECS__(); } catch (_) { return; }
      if (seq !== codecProbeSeq || closingSent || !hw) return;
      const app = window.__HOMELOOK_APP__;
      const hostMask = app?._lastStreamHost?.serverCodecModeSupport ?? app?._selectedHost?.serverCodecModeSupport ?? 0;
      const best = typeof window.__HOMELOOK_PICK_AUTO_CODEC__ === "function"
        ? window.__HOMELOOK_PICK_AUTO_CODEC__(hostMask, hw, {
            hdr: Boolean(fields.hdr?.checked),
            chroma444: Boolean(fields.chroma_444?.checked),
          })
        : (hw.hevc ? "hevc" : "h264");
      const labelMap = {
        auto: `自动（${best === "av1" ? "AV1" : best === "hevc" ? "HEVC" : "H.264"} 硬解）`,
        hevc: hw.hevc ? "HEVC（硬解）" : "HEVC（无硬解）",
        av1: hw.av1 ? "AV1（硬解）" : "AV1（无硬解）",
        h264: hw.h264 ? "H.264（硬解）" : "H.264",
      };
      for (const opt of sel.options || []) {
        if (labelMap[opt.value]) opt.textContent = labelMap[opt.value];
      }
    }
    hostButton.onclick = () => {
      if (applyButton.disabled) return;
      if (!popover.hidden) return closePopover();
      if (!keys.hidden || !clipPopover.hidden) closePopover();
      refreshMicField();
      void refreshMicDevices();
      void refreshHdrHint();
      void refreshCodecOptions();
      padField.checked = inputPrefs.gamepad;
      for (const [key, field] of Object.entries(fields)) {
        if (!field) continue;
        if (toggleFields.includes(key)) field.checked = Boolean(draftStreamSettings[key]);
        else field.value = String(draftStreamSettings[key] ?? "");
      }
      if (desktopEnhancer) fields.video_enhancement.checked = desktopEnhanceEnabled;
      fields.scale_mode.value = displayScale;
      if (fields.scale_percent) fields.scale_percent.value = String(displayScalePercent);
      refreshConditionalFields();
      popover.hidden = false;
      zone.classList.add("is-pinned");
      hostButton.setAttribute("aria-expanded", "true");
      (fields.performance_mode || fields.quality_preset).focus();
    };
    document.getElementById("hl-sp-cancel").onclick = () => {
      if (!applyButton.disabled) closePopover();
    };
    async function applyRemoteDpiScale(percent, silent = false) {
      if (isSplitWindow || closingSent) return true;
      if (isRemoteMac && vddState !== "active") {
        if (!silent && percent > 0) showToast("已保存缩放偏好，开启虚拟屏后生效");
        return true;
      }
      if (windowsToMac && vddState === "active" && activeVddMode
          && (percent > 200 || activeVddMode.scale > 200)) {
        const mode = computeVddTargetMode(window.__HOMELOOK_APP__);
        const updated = await postWindowAction(formatVddEnterAction(mode));
        if (updated?.ok === true) activeVddMode = mode;
        else if (!silent) showToast("Mac 虚拟屏缩放失败");
        return updated?.ok === true;
      }
      const res = await postWindowAction("set_dpi_scale", { percent: clampDpiScale(percent) });
      if (res?.ok === true) return true;
      if (!silent) showToast(res?.error || "设置远程系统缩放失败");
      return false;
    }
    applyButton.onclick = async () => {
      if (applyButton.disabled) return;
      const nextSettings = { ...draftStreamSettings };
      for (const [key, field] of Object.entries(fields)) {
        if (!field) continue;
        nextSettings[key] = toggleFields.includes(key) ? field.checked : field.value;
      }
      nextSettings.fps = Number(nextSettings.fps);
      nextSettings.bitrate_mbps = Number(nextSettings.bitrate_mbps);
      nextSettings.custom_width = clampCustomWidth(nextSettings.custom_width);
      nextSettings.custom_height = clampCustomHeight(nextSettings.custom_height);
      nextSettings.scale_percent = clampScalePercent(nextSettings.scale_percent);
      nextSettings.remote_dpi_scale = clampDpiScale(nextSettings.remote_dpi_scale);
      if (nextSettings.quality_preset === "custom" && !fields.bitrate_mbps.reportValidity()) return;
      if (nextSettings.resolution === "custom"
          && ((fields.custom_width && !fields.custom_width.reportValidity())
              || (fields.custom_height && !fields.custom_height.reportValidity()))) return;
      if (nextSettings.scale_mode === "custom" && fields.scale_percent && !fields.scale_percent.reportValidity()) return;
      // The Windows-to-Mac enhancer switch is session-local. It must not
      // flip the user's global performance preset when changing other options.
      const enhanceChanged = desktopEnhancer && nextSettings.video_enhancement !== desktopEnhanceEnabled;
      if (desktopEnhancer) nextSettings.video_enhancement = draftStreamSettings.video_enhancement;
      const nonCoreKeys = new Set(["scale_mode", "scale_percent", "remote_dpi_scale"]);
      const coreChanged = Object.keys(fields).some(key =>
        !nonCoreKeys.has(key) && nextSettings[key] !== draftStreamSettings[key]);
      const mic = micField.checked, gamepad = padField.checked;
      const micChanged = mic !== micChecked;
      const savedMicDev = loadMicDevicePref();
      const nextMicDevId = micDevField ? String(micDevField.value || "") : (savedMicDev?.id || "");
      const micDevChanged = Boolean(micDevField) && nextMicDevId !== (savedMicDev?.id || "");
      const padChanged = gamepad !== inputPrefs.gamepad;
      const scaleModeChanged = nextSettings.scale_mode !== displayScale;
      const scalePctChanged = nextSettings.scale_percent !== displayScalePercent;
      const scaleChanged = scaleModeChanged || scalePctChanged;
      const dpiChanged = !isSplitWindow
        && nextSettings.remote_dpi_scale !== draftStreamSettings.remote_dpi_scale;
      const relaunchNeeded = coreChanged || micChanged || enhanceChanged;
      if (!relaunchNeeded && !scaleChanged && !dpiChanged && !micDevChanged && !padChanged) return closePopover();
      const app = window.__HOMELOOK_APP__;
      if (relaunchNeeded && (!canSwitch(app) || openingSplit || vddBusy())) return showToast("请在画面稳定后重试");
      if (micChanged && mic && (globalThis.isSecureContext === false || !globalThis.navigator?.mediaDevices?.getUserMedia)) {
        refreshMicField();
        return showToast("当前窗口不支持麦克风");
      }

      const previousScale = displayScale;
      const previousScalePct = displayScalePercent;
      applyButton.disabled = true;
      applyDisplayScale(nextSettings.scale_mode, nextSettings.scale_percent);
      const patch = !coreChanged
        ? {
            ...(scaleModeChanged ? { scale_mode: nextSettings.scale_mode } : {}),
            ...(scalePctChanged ? { scale_percent: nextSettings.scale_percent } : {}),
            ...(dpiChanged ? { remote_dpi_scale: nextSettings.remote_dpi_scale } : {}),
          }
        : Object.fromEntries(Object.keys(fields).map(key => [key, nextSettings[key]]));
      const res = coreChanged || scaleChanged || dpiChanged
        ? await postWindowAction("save_stream_settings", { settings: patch })
        : { ok: true };
      applyButton.disabled = false;
      if (!res?.ok) {
        applyDisplayScale(previousScale, previousScalePct);
        return showToast(coreChanged ? "保存串流设置失败" : "保存缩放设置失败");
      }
      if (coreChanged) useRelayFallback = false;
      if (enhanceChanged) desktopEnhanceEnabled = !desktopEnhanceEnabled;
      draftStreamSettings = normalizeStreamDraft(res.streamSettings || { ...draftStreamSettings, ...patch });
      syncPerfModeGlobals(draftStreamSettings);
      applyDisplayScale(draftStreamSettings.scale_mode, draftStreamSettings.scale_percent);
      if (micDevChanged) {
        const picked = nextMicDevId
          ? { id: nextMicDevId, label: micDeviceLabels.get(nextMicDevId) || nextMicDevId }
          : null;
        saveMicDevicePref(picked);
      }
      if (micChanged || padChanged) {
        saveInputPrefs({ ...(micChanged ? { mic } : {}), ...(padChanged ? { gamepad } : {}) });
      }
      closePopover();
      if (!relaunchNeeded) {
        if (dpiChanged) {
          const ok = await applyRemoteDpiScale(draftStreamSettings.remote_dpi_scale, false);
          if (ok) {
            showToast(draftStreamSettings.remote_dpi_scale > 0
              ? "远程缩放已设为 " + draftStreamSettings.remote_dpi_scale + "%"
              : "远程缩放已恢复自动");
          }
          return;
        }
        if (micDevChanged && inputPrefs.mic) {
          await switchLiveMicDevice(app, loadMicDevicePref());
          showToast("已切换麦克风");
        } else {
          showToast("已应用");
        }
        return;
      }

      if (vddState === "active" && !usesInprocessVdd) {
        const nextVddMode = computeVddTargetMode(app, res.moonlight);
        const modeChanged = !activeVddMode
          || activeVddMode.width !== nextVddMode.width
          || activeVddMode.height !== nextVddMode.height
          || activeVddMode.fps !== nextVddMode.fps
          || (isRemoteMac && activeVddMode.scale !== nextVddMode.scale);
        if (modeChanged) {
          const vddRes = await postWindowAction(formatVddEnterAction(nextVddMode));
          if (vddRes?.ok === true) {
            activeVddMode = nextVddMode;
            pendingVddReexclude = !isRemoteMac;
            if (!isRemoteMac && draftStreamSettings.remote_dpi_scale > 0) pendingDpiReapply = true;
            try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
          } else {
            showToast("虚拟屏分辨率切换失败，已保持当前屏幕");
          }
        }
      }
      if (dpiChanged && !pendingDpiReapply) {
        void applyRemoteDpiScale(draftStreamSettings.remote_dpi_scale, true);
      }

      const settings = { ...app._lastStreamingSettings, ...res.moonlight, ...streamInputs(),
        quality_preset: draftStreamSettings.quality_preset, others_off: wantsOthersOff() };
      if (typeof window.__HOMELOOK_CLAMP_STREAM_SETTINGS__ === "function") {
        try {
          await window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(settings, app._lastStreamHost, app);
        } catch (_) {}
      }
      const downgrades = settings._hlDowngrades;
      pendingDowngrades.clear();
      delete settings._hlDowngrades;
      // The clamp may have awaited hardware checks while the other window changed inputs.
      Object.assign(settings, streamInputs());
      if (coreChanged) {
        const coreKeys = [...Object.keys(res.moonlight || {}), "quality_preset", "codec_auto"];
        mergeStored(streamKey, Object.fromEntries(coreKeys.map(key => [key, settings[key]])));
      }
      // Recompute the native launch fields that are normally resolved by launchApp.
      app._fpsAuto = draftStreamSettings.fps === 0;
      delete settings.stream_fps_max;
      app._applyResolvedFps?.(settings);
      if (isRemoteMac && Number(settings.stream_fps) > MAC_MAX_STREAM_FPS) {
        settings.stream_fps = MAC_MAX_STREAM_FPS;
        settings.stream_fps_max = MAC_MAX_STREAM_FPS;
      }
      // Clamp only in prepareLaunch. Keep requested FPS for the next direct relaunch.
      const size = window.__HOMELOOK_RESOLVE_STREAM_SIZE__?.({
        mode: settings.stream_resolution,
        height: settings.stream_height,
        customWidth: settings.stream_custom_width,
        customHeight: settings.stream_custom_height,
      }, {
        nativeHost: true,
        virtualDisplay: app._lastStreamApp?.isMadeForStream === true,
        autoMaxHeight: app._autoMaxHeight,
      });
      const fixedOrAuto = settings.stream_resolution === "fixed" || settings.stream_resolution === "auto";
      const frame = app.streamView?._frameSize;
      const frameW = frame?.width || frame?.w || 0;
      const frameH = frame?.height || frame?.h || 0;
      const cleanFrameAspect = (w, h) => {
        if (!(w > 0 && h > 0)) return null;
        const r = w / h;
        if (w * 9 !== h * 16 && Math.abs(r - 16 / 9) < 0.005) return "16:9";
        if (w * 10 !== h * 16 && Math.abs(r - 16 / 10) < 0.005) return "16:10";
        return `${w}:${h}`;
      };
      const cleanAspect = cleanFrameAspect(frameW, frameH);
      if (size) {
        const budgeted = app._applyPixelBudget?.(settings, size, settings.stream_resolution, app._fpsAuto) || size;
        const bounded = app._capToDecoder?.(budgeted, null) || budgeted;
        app._applyResolvedSize?.(settings, bounded);
        if (fixedOrAuto && size.aspect == null) {
          if (cleanAspect) settings.stream_aspect = cleanAspect;
          else delete settings.stream_aspect;
          settings.stream_fit_box = false;
          settings.stream_match_display = false;
          app._aspectAuto = true;
        }
        app._sizeFollowsScreen = size.followsScreen && app._lastStreamApp?.isGamescope !== true;
      } else if (fixedOrAuto) {
        if (cleanAspect) settings.stream_aspect = cleanAspect;
        else delete settings.stream_aspect;
        settings.stream_fit_box = false;
        settings.stream_match_display = false;
        app._aspectAuto = true;
      }
      if (app._lastStreamingSettings) {
        Object.assign(app._lastStreamingSettings, settings);
        if (!Object.hasOwn(settings, "stream_aspect")) delete app._lastStreamingSettings.stream_aspect;
      } else {
        app._lastStreamingSettings = settings;
      }
      if (!settings.stream_fps_max) delete app._lastStreamingSettings.stream_fps_max;
      app._degradeOverrides = null;
      refreshStreamStatusBadge(app);
      if (closingSent || app.state !== "streaming") {
        showStreamNotice(downgrades, null, "已保存串流设置");
        return;
      }
      const index = app._transportIndex || 0;
      const seamless = !isSplitWindow && !splitOpen && !privacyModeActive && app._dualSupported !== false
        && !app._relaunching && !app._standbyView && !app._standbyLaunching && typeof app._seamlessRelaunch === "function";
      showToast("正在应用串流参数并重连");
      const previousView = app.streamView;
      let reconnectFailure;
      try {
        const relaunch = seamless ? app._seamlessRelaunch(index) : app._relaunchTransport(index);
        scheduleTick();
        await relaunch;
        if (app.state !== "streaming" || (!app.streamView && !app._standbyView) || reconnect) {
          reconnectFailure = "串流设置已保存，重连未完成";
        }
      } catch (_) {
        reconnectFailure = "串流设置已保存，重新连接失败";
      }
      refreshStreamStatusBadge(app);
      const target = app._standbyView || app.streamView;
      if (!reconnectFailure && target !== previousView) {
        pendingApply = { target, downgrades, deadline: Date.now() + firstFrameWait };
        scheduleTick(0);
      } else {
        showStreamNotice(downgrades, reconnectFailure, "已应用");
      }
    };

    refreshPrivacyButton();
    refreshPermissionBanner(window.__HOMELOOK_APP__);

    function showVeil(title, sub, showErrorActions) {
      const t = document.getElementById("hl-veil-title");
      const s = document.getElementById("hl-veil-sub");
      const sp = document.getElementById("hl-veil-spinner");
      const act = document.getElementById("hl-veil-actions");
      if (t) t.textContent = title;
      if (s) s.textContent = sub || "";
      if (sp) sp.style.display = showErrorActions ? "none" : "block";
      if (act) act.style.display = showErrorActions ? "flex" : "none";
      if (unlockBox) unlockBox.hidden = true;
      veil.classList.remove("is-hidden");
    }

    function showUnlockVeil(preloginMode = remotePrelogin) {
      remotePrelogin = Boolean(preloginMode);
      remoteScreenLocked = true;
      const t = document.getElementById("hl-veil-title");
      const s = document.getElementById("hl-veil-sub");
      const sp = document.getElementById("hl-veil-spinner");
      const act = document.getElementById("hl-veil-actions");
      if (t) t.textContent = preloginMode ? "远程 Mac 处于登录界面" : "远程 Mac 已锁屏";
      if (s) s.textContent = hostName + (preloginMode ? " · 请输入 Mac 账户密码登录并进入桌面" : " · 请输入 Mac 登录密码解锁");
      if (sp) sp.style.display = "none";
      if (act) act.style.display = "none";
      if (unlockErr) unlockErr.hidden = true;
      if (unlockBox) unlockBox.hidden = false;
      veil.classList.remove("is-hidden");
      unlockPw?.focus?.();
    }

    function waitForPreloginHandoff() {
      if (preloginPolling || closingSent) return;
      preloginPolling = true;
      showVeil("正在登录远程 Mac", hostName + " · 等待桌面服务启动…", false);
      const deadline = Date.now() + 60000;
      const poll = async () => {
        if (closingSent || !preloginPolling) return;
        const res = await postWindowAction("reprobe_handshake");
        if (closingSent || !preloginPolling) return;
        if (res?.refused) {
          preloginPolling = false;
          return void disconnect("远程身份验证失败，已断开");
        }
        if (res?.ok && !res.prelogin && !res.screenLocked) {
          preloginPolling = false;
          try {
            globalThis.sessionStorage?.setItem?.("hl-handoff-pin", res.safePin || "");
          } catch (_) {}
          location.reload?.();
          return;
        }
        if (Date.now() >= deadline) {
          preloginPolling = false;
          showUnlockVeil(true);
          if (unlockErr) {
            unlockErr.textContent = "等待桌面服务超时，请重试登录";
            unlockErr.hidden = false;
          }
          return;
        }
        setTimeout(poll, 800);
      };
      setTimeout(poll, 1200);
    }

    function hideVeil() {
      if (unlockBox) unlockBox.hidden = true;
      veil.classList.add("is-hidden");
    }

    function queryDisplayCards(app) {
      const nativeSelector = '#view-hosts .host-card[data-uuid="moonlightweb-native-host"]';
      const appHostUuid = app._nav?.mainState?.hostUuid;
      if (app.state === "app_list" && appHostUuid && appHostUuid !== nativeHostUuid) return [];
      const cardSelector = " .app-card:not(.app-card--off)";
      const roots = app.state === "app_list"
        ? ["#view-apps", "#main-content .apps-grid", nativeSelector]
        : [nativeSelector];
      const hostEntry = app.hostListView?.appsByHost?.[nativeHostUuid];
      const models = hostEntry?.apps;
      const useHostModels = hostEntry?.fromCache !== true && models?.length && findNativeLaunchHost(app);
      const displays = [];
      for (const root of roots) {
        for (const el of document.querySelectorAll(root + cardSelector)) {
          const hostCard = el.closest(".host-card");
          if (hostCard && hostCard.getAttribute("data-uuid") !== nativeHostUuid) continue;
          const id = el.getAttribute("data-app-id");
          if (!id) continue;
          const hostModel = models?.find(model => String(model.id) === id);
          if (useHostModels && !hostModel) continue;
          const model = hostModel || findAppModel(app, id);
          const name = el.querySelector(".app-card-name")?.textContent?.trim() || "";
          const virtual = isVirtualDisplay(model, id, name);
          if (isModelHostApp(model, virtual) || isModelOff(model)) continue;
          if (el.querySelector(".app-card-image img")) continue;
          if (!el.querySelector(".app-card-image--host") && !virtual) continue;
          displays.push({ id, label: name || "屏幕", virtual, el });
        }
        if (displays.length) break;
      }
      if (useHostModels) {
        for (const model of models) {
          const id = String(model.id);
          const virtual = isAppModelVirtual(model);
          if (!isModelHostApp(model, virtual) && !isModelOff(model) && !displays.some(card => card.id === id)) {
            displays.push({ id, label: model.displayName || model.name || "屏幕", virtual, el: null });
          }
        }
      }
      return displays;
    }

    function alignInitialMacDisplay(app) {
      if (!windowsToMac || !preAcquiredVdd || macVddChecked) return macVddResizing;
      macVddChecked = true;
      // A first visit has no cached OS. The handshake may have provisioned a
      // generic 900p VDD or the full manual 4K mode. Correct it before /start.
      const mode = computeVddTargetMode(app);
      const [minW, minH] = ctx.macDesktopMin;
      const relay = publicRelay && connectionPath() === "relay";
      if (activeVddMode && activeVddMode.width >= minW && activeVddMode.height >= minH
          && (!relay || (mode.width === activeVddMode.width && mode.height === activeVddMode.height
            && mode.scale === activeVddMode.scale && mode.fps === activeVddMode.fps))) return false;
      macVddResizing = true;
      void postWindowAction(formatVddEnterAction(mode)).then(async result => {
        if (closingSent || vddState !== "active") return;
        if (result?.ok !== true) {
          showToast("Mac 虚拟屏未能切换分辨率，已保留当前屏幕");
          return;
        }
        activeVddMode = mode;
        preAcquiredRelayVdd = relay;
        try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
      }).finally(() => {
        macVddResizing = false;
        displayListEnteredAt = 0;
      });
      return true;
    }

    function findActiveVdd(app, cards, now, elapsed) {
      // After unlocking, the launcher may still carry the previous GPU while
      // the new monitor has not yet appeared. Give it two fresh enumerations.
      const canRefresh = typeof app.hostListView?._refreshApps === "function";
      const display = selectManagedVdd(app, cards, null, !canRefresh || elapsed >= 1000);
      if (!display && canRefresh && !vddListRefreshing && now >= nextVddListRefresh) {
        vddListRefreshing = true;
        nextVddListRefresh = now + 500;
        Promise.resolve(app.hostListView._refreshApps(nativeHostUuid))
          .catch(() => {})
          .finally(() => { vddListRefreshing = false; });
      }
      return display;
    }

    function physicalDisplaysOf(list = cachedDisplays) {
      return list.filter(card => !card.virtual && !card.off);
    }

    function refreshScreenButton() {
      const btn = document.getElementById("hl-cap-screen");
      if (!btn) return;
      btn.disabled = vddState !== "off";
      const physicals = physicalDisplaysOf();
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = physicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      splitButton.disabled = isSplitWindow || !(ctx.controllerMonitors >= 2) || physicals.length < 2;
      splitButton.style.display = splitButton.disabled ? "none" : "inline-flex";
      if (physicals.length > 1) {
        btn.style.display = "inline-flex";
        btn.textContent = "切屏 (" + (physIdx + 1) + "/" + physicals.length + ")";
      } else {
        btn.style.display = "none";
      }
    }

    function attemptCurrent(attempt) {
      return attempt && reconnect?.attempt === attempt && !closingSent
        && !attempt.failed && Date.now() < attempt.deadline;
    }
    function mayStartView(source) {
      if (closingSent || retiredViews.has(source)) return false;
      if (!reconnect) return true;
      const attempt = reconnect.attempt;
      return attemptCurrent(attempt) && attempt.launched && source !== ignoredView
        && (!viewAttempts.has(source) || viewAttempts.get(source) === attempt.id);
    }
    function bindView(view, source) {
      if (!view || !mayStartView(view)) return false;
      bindStreamInput(view);
      const attempt = reconnect?.attempt;
      const id = viewAttempts.get(view) ?? viewAttempts.get(source) ?? attempt?.id ?? 0;
      viewAttempts.set(view, id);
      attempt?.views.add(view);
      if (launchRates.has(source)) launchRates.set(view, launchRates.get(source));
      if (micRequestedViews.has(source)) micRequestedViews.add(view);
      if (micRefusedReasons.has(source)) micRefusedReasons.set(view, micRefusedReasons.get(source));
      return true;
    }

    // MoonlightWeb's async methods keep their receiver across awaits.
    function guardedReceiver(app, epoch) {
      const isCurrent = () => !closingSent && epoch === launchEpoch;
      return new Proxy(app, {
        get(target, key, receiver) {
          if (key === "_homeLookMayQuitAbortedLaunch") return epoch === lastLaunchEpoch;
          if (!isCurrent()) {
            if (key === "_startupAborted") return true;
            if (key === "streamView" || key === "hostListView") return null;
          }
          const value = Reflect.get(target, key, receiver);
          if (typeof value !== "function") return value;
          return (...args) => {
            if (isCurrent()) return value.apply(receiver, args);
          };
        },
        set(target, key, value) {
          if (!isCurrent()) return true;
          if (key === "streamView" && value && !bindView(value)) return true;
          return Reflect.set(target, key, value);
        }
      });
    }
    function installLaunchGuards(app) {
      if (guardedApps.has(app)) return;
      guardedApps.add(app);

      const startView = app._startStreamView;
      const createView = app._createStreamView;
      if (typeof createView === "function") {
        app._createStreamView = function(result, ...args) {
          if (!mayStartView(result)) return null;
          // MoonlightWeb passes the original profile to _createStreamView
          // (result, host, settings, ...). Give this view its real frame rate,
          // size and renderer without mutating the next direct launch.
          const media = viewOptions.get(result)?.media;
          if (media && args[1]) args[1] = { ...args[1], ...media };
          const view = createView.call(this, result, ...args);
          bindView(view, result);
          return view;
        };
      }
      const transportFailed = app._onTransportFailed;
      if (typeof transportFailed === "function") {
        app._onTransportFailed = function(reason) {
          // A recovery owns its own retry budget, including failures reported asynchronously.
          if (!reconnect) return transportFailed.call(this, reason);
          if (["certificate_changed", "key_refused", "host_key_missing", "reconnect_refused"].includes(reason)) {
            return void disconnect("远端拒绝重连");
          }
          if (reconnect.attempt) reconnect.attempt.failed = true;
        };
      }
      const linkLost = app._onLiveLinkLost;
      if (typeof linkLost === "function") {
        app._onLiveLinkLost = function(view) {
          if (!everStreamed || switchingScreen) return linkLost.call(this, view);
          if (view === app.streamView && !view._takenOver && !view._manualQuitting && !app._relaunching) {
            beginReconnect(app, view.webrtc?.pc ? 1 : 2, Date.now());
          }
        };
      }
      if (typeof startView === "function") {
        app._startStreamView = function(...args) {
          if (!mayStartView(args[0])) return;
          const result = startView.apply(this, args);
          bindView(this.streamView, args[0]);
          startedViewEpoch = launchEpoch;
          return result;
        };
      }
      const launch = app.launchApp;
      if (typeof launch === "function") {
        app.launchApp = function(...args) {
          if (closingSent || (reconnect && !reconnect.attempt?.launched)) return;
          if (app.state === "launching" || app.state === "streaming") {
            return launch.apply(this, args);
          }
          const epoch = ++launchEpoch;
          lastLaunchEpoch = epoch;
          return launch.apply(guardedReceiver(app, epoch), args);
        };
      }
      const relaunch = app._doRelaunchTransport;
      if (typeof relaunch === "function") {
        app._doRelaunchTransport = async function(...args) {
          const epoch = launchEpoch;
          const isCurrent = () => epoch === launchEpoch;
          if (isCurrent()) {
            relaunchStartedAt = Date.now();
            viewGapStartedAt = Date.now();
          }
          const result = await relaunch.apply(guardedReceiver(app, epoch), args);
          if (isCurrent() && app.state === "streaming" && app.streamView) startedViewEpoch = epoch;
          return isCurrent() ? result : null;
        };
      }
      const seamless = app._seamlessRelaunch;
      if (typeof seamless === "function") {
        app._seamlessRelaunch = function(index) {
          if (isSplitWindow || splitOpen || openingSplit || privacyModeActive) {
            return app._relaunchTransport?.(index);
          }
          return seamless.call(guardedReceiver(app, launchEpoch), index);
        };
      }
      const screenChanged = app._onClientScreenChanged;
      if (typeof screenChanged === "function") {
        app._onClientScreenChanged = function(...args) {
          if (vddState === "off") return screenChanged.apply(this, args);
        };
      }
      const noteNativeAspect = app._noteNativeAspect;
      if (typeof noteNativeAspect === "function") {
        app._noteNativeAspect = function(...args) {
          const settings = this._lastStreamingSettings;
          const preserveAspect = Boolean(settings) && (
            settings.stream_fit_box === true
            || settings.stream_resolution === "device"
            || settings.stream_resolution === "custom"
          );
          const hasAspect = preserveAspect && Object.hasOwn(settings, "stream_aspect");
          const savedAspect = hasAspect ? settings.stream_aspect : undefined;
          const result = noteNativeAspect.apply(this, args);
          if (preserveAspect && this._lastStreamingSettings === settings) {
            if (hasAspect) settings.stream_aspect = savedAspect;
            else delete settings.stream_aspect;
          }
          return result;
        };
      }
      const restore = app._restoreLiveQuality;
      if (typeof restore === "function") {
        app._restoreLiveQuality = function(...args) {
          const result = restore.apply(this, args);
          if (!isSplitWindow && this._lastStreamingSettings) {
            this._lastStreamingSettings.others_off = wantsOthersOff();
          }
          return result;
        };
      }
    }

    async function stopStream(app) {
      const view = app.streamView;
      const wasIgnored = view === ignoredView;
      ignoredView = view || ignoredView;
      const epoch = ++launchEpoch;
      app._relaunching = false;
      try {
        if (view && !wasIgnored) await view.quit?.({ silent: true });
      } catch (_) {}
      if (epoch !== launchEpoch || closingSent) return;
      if (!view || wasIgnored || app.state === "launching" || app.state === "streaming") {
        try {
          await guardedReceiver(app, epoch)._abortStreamStartup?.();
        } catch (_) {}
      }
    }

    function stopForRecovery(app) {
      if (stoppingStream) return;
      stoppingStream = true;
      void stopStream(app).finally(() => { stoppingStream = false; });
    }

    function findNativeLaunchHost(app) {
      return [app._selectedHost, app._lastStreamHost].find(host => host?.uuid === nativeHostUuid)
        || app.hostListView?.hosts?.find(host => host.uuid === nativeHostUuid);
    }

    function launchDisplay(app, cards, display, now, isFallback = false) {
      let liveEl = display.el && display.el.isConnected !== false ? display.el : null;
      if (!liveEl && display.el) {
        liveEl = queryDisplayCards(app).find(card => card.id === display.id)?.el || null;
        if (liveEl?.isConnected === false) liveEl = null;
      }
      const host = liveEl ? null : findNativeLaunchHost(app);
      const model = liveEl ? null : findAppModel(app, display.id);
      if (!liveEl && (!host || !model || isModelHostApp(model) || isModelOff(model)
        || typeof app.launchApp !== "function")) return false;
      cachedDisplays = cards;
      currentDisplayIdx = cards.indexOf(display);
      refreshScreenButton();
      triedDisplayIds.add(display.id);
      queuedDisplayId = null;
      launchAttemptAt = now;
      launchFailure = null;
      retryRelayStart = false;
      fallbackAttemptAt = isFallback ? now : 0;
      activeViewRef = null;
      streamViewEnteredAt = viewConnectedAt = viewGapStartedAt = relaunchStartedAt = 0;
      reconnectViewCount = 0;
      if (!reconnect) showVeil("正在开启桌面画面", display.label, false);
      if (liveEl) liveEl.click();
      else void app.launchApp(host, model);
      return true;
    }

    function showLaunchFailure() {
      disconnectVirtualDisplay();
      stopWatchdog();
      const reason = launchFailure?.message || (useRelayFallback
        ? "中继降至 " + relayRateLabel + " 后仍未收到首帧，请检查被控端和网络"
        : "未收到桌面首帧，请检查网络或编解码状态");
      showVeil("建立桌面画面失败", reason, true);
    }

    function recoverDisplay(app, now) {
      if (checkingLockAfterFailure) return;
      if (everStreamed && !switchingScreen && !vddBusy() && !fallbackAttemptAt) {
        return beginReconnect(app, 2, now);
      }
      if (isSplitWindow) {
        stopWatchdog();
        showVeil("无法建立分屏画面", "请检查网络后重试", true);
        stopForRecovery(app);
        return;
      }
      // Keep a working VDD/curtain while retrying the same screen. Do this at
      // most once, before falling back to a different (possibly physical) display.
      const current = cachedDisplays[currentDisplayIdx];
      if (!everStreamed && !useRelayFallback && retryRelayStart && current && !vddBusy()
          && connectionPath() === "relay" && launchFailure?.retry !== false) {
        useRelayFallback = true;
        fallbackAttemptAt = now;
        queuedDisplayId = current.id;
        if (windowsToMac) showVeil("正在重试当前屏幕", "保持 1080p，暂时改用 20 帧", false);
        else showVeil("正在降低中继码率", "正在以 " + relayRateLabel + " 重试当前屏幕", false);
        return stopForRecovery(app);
      }
      if (vddState === "entering") return failVirtualDisplay(app, vddTransition);
      if (vddState === "active" && cachedDisplays[currentDisplayIdx]?.virtual) return exitVirtualDisplay(app);
      const latest = queryDisplayCards(app);
      const physicalStillPresent = latest.length === 0 || latest.some(card => !card.virtual);
      const cards = physicalStillPresent
        ? [...latest, ...cachedDisplays.filter(card => !latest.some(other => other.id === card.id))]
        : latest;
      const untried = cards.filter(card => !card.off && !triedDisplayIds.has(card.id) && card.id !== queuedDisplayId);
      const allowVirtual = !privacyModeActive && !physicalDisplaysOf(cards).length;
      const next = physicalDisplaysOf(untried)[0] || (allowVirtual && untried.find(card => card.virtual));
      if (next) {
        fallbackAttemptAt = now;
        queuedDisplayId = next.id;
        showVeil("正在开启桌面画面", next.label, false);
      } else if (isRemoteMac && !remoteScreenLocked) {
        checkingLockAfterFailure = true;
        void postWindowAction("lock_status").then(status => {
          checkingLockAfterFailure = false;
          if (closingSent || hasLiveFrame) return;
          if (status?.screenLocked) {
            showUnlockVeil(Boolean(status.prelogin));
            return;
          }
          showLaunchFailure();
        });
      } else {
        showLaunchFailure();
      }
      stopForRecovery(app);
    }

    function fastSwitchDisplay(app, nextCard, forceInPlace = false) {
      const nextModel = findAppModel(app, nextCard.id);
      function applyLaunchOverrides() {
        lastLaunchEpoch = ++launchEpoch;
        app._lastStreamApp = nextModel;
        app._sizeOnVirtualDisplay = Boolean(
          (usesInprocessVdd || String(nextCard?.id) !== "1000")
          && (nextModel?.isMadeForStream || nextCard?.virtual)
        );
        if (app._lastStreamingSettings) app._lastStreamingSettings.others_off = wantsOthersOff();
        currentDisplayIdx = cachedDisplays.findIndex(card => card.id === nextCard.id);
        refreshScreenButton();
      }

      const index = app._transportIndex || 0;
      if (!forceInPlace && !isSplitWindow && !splitOpen && !openingSplit && !privacyModeActive
          && app.state === "streaming" && app._dualSupported !== false
          && typeof app._seamlessRelaunch === "function"
          && !app._standbyView && !app._standbyLaunching && nextModel) {
        pendingSwitch = {
          view: app.streamView, app: app._lastStreamApp, index: currentDisplayIdx,
          sizeOnVirtualDisplay: app._sizeOnVirtualDisplay
        };
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void Promise.resolve(app._seamlessRelaunch(index)).catch(() => {
          if (pendingSwitch && app.state === "streaming") fastSwitchDisplay(app, nextCard, true);
        });
        return;
      }
      if (app.state === "streaming" && !app._relaunching && typeof app._relaunchTransport === "function" && nextModel) {
        pendingSwitch = null;
        switchingScreen = true;
        launchAttemptAt = relaunchStartedAt = Date.now();
        triedDisplayIds.clear();
        triedDisplayIds.add(nextCard.id);
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void Promise.resolve(app._relaunchTransport(index)).catch(() => {});
        return;
      }
      switchingScreen = true;
      launchAttemptAt = Date.now();
      fallbackAttemptAt = 0;
      triedDisplayIds.clear();
      queuedDisplayId = nextCard.id;
      scheduleTick();
      showVeil("正在切换屏幕", nextCard.label, false);
      stopForRecovery(app);
    }

    function canSwitch(app) {
      return app?.state === "streaming" && !closingSent && !reconnect && !pendingApply && !switchingScreen && !pendingSwitch
        && !privacyChanging && !applyButton.disabled
        && !app._relaunching && !app._standbyView && !app._standbyLaunching;
    }

    let lastViewportSize = null;
    function setVddState(state) {
      if (vddState !== state) lastViewportSize = null;
      vddState = state;
      vddButton.disabled = vddBusy();
      const pressed = state === "active" || state === "exiting";
      vddButton.classList.toggle("is-active", pressed);
      vddButton.setAttribute("aria-pressed", String(pressed));
      refreshScreenButton();
    }

    function releaseVirtualDisplay() {
      if (vddCleanup) return vddCleanup;
      const needsExit = vddState === "active" || vddState === "exiting" || vddTransition?.requested;
      clearTimeout(vddTransition?.timeout);
      vddTransition = null;
      if (usesInprocessVdd) {
        physicalExcludedActive = false;
        activeVddMode = null;
        pendingVddReexclude = false;
        pendingDpiReapply = false;
        setVddState("off");
        return;
      }
      setVddState(needsExit ? "exiting" : "off");
      if (!needsExit) return;
      vddCleanup = postWindowAction("vdd_exit", {}, true).then(result => {
        if (result?.ok === true) {
          physicalExcludedActive = false;
          activeVddMode = null;
          pendingVddReexclude = false;
          pendingDpiReapply = false;
          setVddState("off");
        } else {
          setVddState("active");
          showToast("虚拟屏退出未确认，请点击重试");
        }
      }).finally(() => { vddCleanup = null; });
      return vddCleanup;
    }

    function switchVddStream(app, cards, display) {
      if (vddTransition) {
        vddTransition.displayId = display.id;
        vddTransition.view = app.streamView;
      }
      cachedDisplays = cards;
      fastSwitchDisplay(app, display, true);
    }

    function restorePhysicalDisplay(app) {
      const latest = queryDisplayCards(app);
      const cards = physicalDisplaysOf(latest).length ? latest : cachedDisplays;
      const physicals = physicalDisplaysOf(cards);
      const display = physicals.find(card => card.id === previousPhysicalDisplayId) || physicals[0];
      if (display) switchVddStream(app, cards, display);
      return Boolean(display);
    }

    function failVirtualDisplay(app, transition, rejected = false) {
      if (transition !== vddTransition) return;
      void releaseVirtualDisplay();
      if (transition.displayId) restorePhysicalDisplay(app);
      showToast(rejected ? "无法开启虚拟屏，已保留物理屏" : "虚拟屏启动超时，已保留物理屏");
    }

    function computeAutoWindowsVddDpi(mode) {
      if (isRemoteMac || draftStreamSettings.remote_dpi_scale > 0 || !mode) return 0;
      const dpr = window.devicePixelRatio || 1;
      if (mode.width >= 3200) return 200;
      if (mode.width >= 2400 && dpr >= 1.5) return 150;
      return 0;
    }

    function computeVddTargetMode(app, settings = app?._lastStreamingSettings) {
      const relayAdaptive = connectionPath() === "relay" && adaptiveBitrate(settings);
      const streamFps = Number(settings?.stream_fps) || Number(draftStreamSettings.fps) || 60;
      const maxFps = relayAdaptive ? Math.max(60, RELAY_MAX_STREAM_FPS) : (isRemoteMac ? MAC_MAX_STREAM_FPS : 240);
      const fps = Math.max(30, Math.min(maxFps, Math.round(streamFps)));
      const res = draftStreamSettings.resolution;
      let width, height;
      if (res === "custom") {
        width = clampCustomWidth(draftStreamSettings.custom_width);
        height = clampCustomHeight(draftStreamSettings.custom_height);
      } else if (res === "1080p") {
        width = 1920; height = 1080;
      } else if (res === "1440p") {
        width = 2560; height = 1440;
      } else if (res === "2160p") {
        width = 3840; height = 2160;
      } else {
        const ratio = window.devicePixelRatio || 1;
        const evenClamped = (size, min, max) => Math.max(min, Math.min(max, Math.round(size * ratio) & ~1));
        width = evenClamped(window.innerWidth, 1280, 3840);
        height = evenClamped(window.innerHeight, 720, 2400);
        if (!relayAdaptive && draftStreamSettings.performance_mode === "latency") {
          const capH = fps >= 144 ? 1080 : 1440;
          if (height > capH) {
            width = Math.max(640, Math.round((width * capH) / height) & ~1);
            height = capH & ~1;
          }
        }
      }
      let scale = clampDpiScale(draftStreamSettings.remote_dpi_scale);
      if (windowsToMac) {
        ({ width, height } = macDesktopSize(width, height, relayAdaptive, res === "custom", scale));
      } else if (relayAdaptive && publicRelay) {
        ({ width, height } = publicRelaySize(res === "custom", width, height));
      } else if (relayAdaptive && height > 1080) {
        width = Math.max(640, Math.round((width * 1080) / height) & ~1);
        height = 1080;
      }
      if (isRemoteMac && scale === 0) {
        const dpr = window.devicePixelRatio || 1;
        if (windowsToMac && relayAdaptive) {
          scale = 150;
        } else if (dpr >= 1.15) {
          scale = clampDpiScale(Math.round(dpr * 100));
          if (windowsToMac) scale = Math.min(scale, 200);
        } else if (width >= 3200) {
          scale = 200;
        } else if (width >= 2400) {
          scale = 150;
        } else {
          scale = 100;
        }
      }
      return { width, height, fps, scale };
    }
    function formatVddEnterAction(mode) {
      const base = `vdd_enter:${mode.width}x${mode.height}@${mode.fps}`;
      return isRemoteMac && mode.scale > 0 ? `${base}s${mode.scale}` : base;
    }

    async function enterVirtualDisplay(app) {
      if (!vddAvailable || vddState !== "off" || vddCleanup || openingSplit || !canSwitch(app)) return;
      defaultVddPending = false;
      const transition = vddTransition = {};
      setVddState("entering");
      if (usesInprocessVdd) {
        transition.timeout = setTimeout(() => failVirtualDisplay(app, transition), connectTimeout);
        try {
          let entry = null;
          try { entry = await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
          if (vddTransition !== transition) return;
          const cards = queryDisplayCards(app);
          const models = new Map((entry?.fromCache === true ? [] : entry?.apps ?? [])
            .map(model => [String(model.id), model]));
          const display = cards.find(card => card.id === "1000" || card.virtual)
            || (models.has("1000") ? { id: "1000", label: "虚拟屏", virtual: true, off: false, el: null } : null);
          if (!display || !canSwitch(app)) return failVirtualDisplay(app, transition, true);
          const current = cachedDisplays[currentDisplayIdx];
          previousPhysicalDisplayId = current && !current.virtual ? current.id : physicalDisplaysOf(cards)[0]?.id;
          const nextCards = cards.some(c => c.id === display.id) ? cards : [...cards, display];
          switchVddStream(app, nextCards, display);
          return;
        } catch (_) {
          return failVirtualDisplay(app, transition);
        }
      }
      await new Promise(resolve => setTimeout(resolve, 350));
      if (vddTransition !== transition) return;
      transition.timeout = setTimeout(() => failVirtualDisplay(app, transition), vddDiscoveryTimeout);
      const targetMode = computeVddTargetMode(app);
      try {
        transition.requested = true;
        const result = await postWindowAction(formatVddEnterAction(targetMode));
        if (result?.ok !== true) return failVirtualDisplay(app, transition, result?.ok === false);
        activeVddMode = targetMode;
        const discoveryStarted = Date.now();
        while (vddTransition === transition) {
          const entry = await app.hostListView?._refreshApps?.(nativeHostUuid);
          if (vddTransition !== transition) return;
          const cards = queryDisplayCards(app);
          const models = new Map((entry?.fromCache === true ? [] : entry?.apps ?? [])
            .map(model => [String(model.id), model]));
          const display = selectManagedVdd(app, cards, models, Date.now() - discoveryStarted >= 1000);
          if (display && canSwitch(app)) {
            const current = cachedDisplays[currentDisplayIdx];
            previousPhysicalDisplayId = current && !current.virtual ? current.id : physicalDisplaysOf(cards)[0]?.id;
            clearTimeout(transition.timeout);
            transition.timeout = setTimeout(() => failVirtualDisplay(app, transition), connectTimeout);
            switchVddStream(app, cards, display);
            return;
          }
          await new Promise(resolve => setTimeout(resolve, 250));
        }
      } catch (_) {
        failVirtualDisplay(app, transition);
      }
    }

    function exitVirtualDisplay(app) {
      if (vddState !== "active" || closingSent) return;
      if (!cachedDisplays[currentDisplayIdx]?.virtual) return releaseVirtualDisplay();
      setVddState("exiting");
      if (isRemoteMac) {
        // On macOS, physical displays mirror the virtual display (making them non-active
        // mirror slaves in ScreenCaptureKit). Unmirror & destroy the virtual display first
        // so ScreenCaptureKit can immediately capture the restored physical display.
        return (async () => {
          await releaseVirtualDisplay();
          if (closingSent || vddState !== "off") return;
          try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
          if (closingSent) return;
          restorePhysicalDisplay(app);
        })();
      }
      const transition = vddTransition = {};
      const finishRestore = () => {
        if (vddTransition !== transition) return;
        if (!restorePhysicalDisplay(app)) return releaseVirtualDisplay();
        vddTransition.timeout = setTimeout(releaseVirtualDisplay, connectTimeout);
      };
      if (physicalExcludedActive) {
        return (async () => {
          if (privacyModeActive && !privacyChanging) {
            await setPrivacyCurtain(app, true, () => !closingSent && vddTransition === transition, false);
          } else {
            const restored = await postWindowAction("restore_physical");
            if (restored?.ok === true && restored.physical_excluded === false) {
              physicalExcludedActive = false;
            }
          }
          if (vddTransition !== transition) return;
          try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
          finishRestore();
        })();
      }
      return finishRestore();
    }

    function disconnectVirtualDisplay() {
      defaultVddPending = false;
      if (vddState !== "off") void releaseVirtualDisplay();
    }

    setVddState(vddState);
    vddButton.onclick = () => {
      const app = window.__HOMELOOK_APP__;
      if (vddState === "active") return exitVirtualDisplay(app);
      return enterVirtualDisplay(app);
    };
    window.addEventListener("pagehide", unloadStream);
    window.addEventListener("beforeunload", unloadStream);

    async function switchDisplay() {
      const app = window.__HOMELOOK_APP__;
      const physicals = physicalDisplaysOf();
      if (!canSwitch(app) || physicals.length < 2 || openingSplit || vddState !== "off") return;
      if (splitOpen) await refreshSplitStatus();
      const nextPhysicals = physicalDisplaysOf();
      if (!canSwitch(app) || openingSplit || nextPhysicals.length < 2 || vddState !== "off") return;
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = nextPhysicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      fastSwitchDisplay(app, nextPhysicals[(physIdx + 1) % nextPhysicals.length]);
    }
    document.getElementById("hl-cap-screen").onclick = switchDisplay;

    splitButton.onclick = async () => {
      const app = window.__HOMELOOK_APP__;
      if (!(ctx.controllerMonitors >= 2)) return showToast("控制端仅有一台显示器，无法开启分屏");
      const physicals = physicalDisplaysOf();
      if (isSplitWindow || openingSplit || !canSwitch(app) || physicals.length < 2 || vddBusy()) return;
      openingSplit = true;
      try {
        await refreshSplitStatus();
        if (!canSwitch(app)) return;
        const activeCard = cachedDisplays[currentDisplayIdx];
        const nextPhysicals = physicalDisplaysOf();
        const display = (splitOpen && nextPhysicals.find(card => card.id === splitDisplayId))
          || nextPhysicals.find(card => card.id !== activeCard?.id);
        if (!display) {
          showToast("被控端仅有一台物理显示器，无法开启分屏");
          return;
        }
        if (!splitOpen && app._activeSlot === 1) {
          // The upstream seamless switch can leave the primary on slot 1.
          // Move it back before reserving slot 1 for the second window.
          await app._relaunchTransport?.(app._transportIndex || 0);
          if (app.state !== "streaming" || app._activeSlot !== 0) {
            showToast("当前画面无法开启分屏");
            return;
          }
        }
        const result = await postWindowAction("open_split", { display_id: display.id, display_name: display.label });
        if (result?.ok) {
          splitOpen = true;
          splitDisplayId = display.id;
        } else {
          if (result?.single_monitor) {
            void syncWindowState();
            showToast("控制端仅有一台显示器，无法开启分屏");
          } else {
            showToast(result?.split_busy ? "请先关闭当前分屏窗口" : "无法打开分屏窗口");
          }
        }
      } catch (_) {
        showToast("无法打开分屏窗口");
      } finally {
        openingSplit = false;
      }
    };

    privacyButton.onclick = async () => {
      const app = window.__HOMELOOK_APP__;
      if (isSplitWindow || !canSwitch(app)) return;
      const enabled = !privacyModeActive;
      if (await setPrivacyCurtain(app, enabled) && !closingSent) {
        showToast(enabled ? "已开启隐私屏保护" : "已关闭隐私屏");
      }
    };

    const swap = document.getElementById("hl-swap");
    const micLabel = document.getElementById("hl-mic-state");
    const micDeviceStorageKey = "mw-mic-device";
    const micDeviceLabels = new Map();
    let micCapture = null;
    let micChecked = false;
    let preMicView = null;
    function loadMicDevicePref() {
      try {
        const parsed = JSON.parse(localStorage.getItem(micDeviceStorageKey) || "null");
        if (parsed && typeof parsed.id === "string" && parsed.id) {
          return { id: parsed.id, label: typeof parsed.label === "string" ? parsed.label : "" };
        }
      } catch (_) {}
      return null;
    }
    function saveMicDevicePref(device) {
      try {
        if (device && device.id) {
          localStorage.setItem(micDeviceStorageKey, JSON.stringify({ id: device.id, label: device.label || "" }));
        } else {
          localStorage.removeItem(micDeviceStorageKey);
        }
      } catch (_) {}
    }
    async function refreshMicDevices() {
      if (!micDevField) return;
      const saved = loadMicDevicePref();
      const selectedId = saved?.id || "";
      const options = [{ id: "", label: "系统默认" }];
      micDeviceLabels.clear();
      const mediaDevices = window.navigator?.mediaDevices || globalThis.navigator?.mediaDevices;
      const enumFn = mediaDevices?.enumerateDevices;
      if (typeof enumFn === "function") {
        try {
          const raw = await enumFn.call(mediaDevices);
          const named = (raw || []).filter(d =>
            d && d.kind === "audioinput" && d.deviceId && d.label
            && d.deviceId !== "default" && d.deviceId !== "communications"
          );
          for (const d of named) {
            if (!micDeviceLabels.has(d.deviceId)) {
              micDeviceLabels.set(d.deviceId, d.label);
              options.push({ id: d.deviceId, label: d.label });
            }
          }
        } catch (_) {}
      }
      if (selectedId && !micDeviceLabels.has(selectedId)) {
        const fallbackLabel = saved?.label || selectedId;
        micDeviceLabels.set(selectedId, fallbackLabel);
        options.push({ id: selectedId, label: fallbackLabel });
      }
      if (typeof document.createElement === "function") {
        const nodes = options.map(opt => {
          const o = document.createElement("option");
          o.value = opt.id;
          o.textContent = opt.label;
          return o;
        });
        if (typeof micDevField.replaceChildren === "function") {
          micDevField.replaceChildren(...nodes);
        } else {
          micDevField.innerHTML = "";
          for (const n of nodes) micDevField.appendChild?.(n);
        }
      }
      micDevField.value = selectedId;
    }
    async function switchLiveMicDevice(app, device) {
      const view = app?.streamView;
      const mic = micUplink(app, view);
      if (!mic) return;
      mic._device = device || null;
      if (mic.muted || typeof mic.setMuted !== "function") return;
      try {
        await mic.setMuted(true);
        if (closingSent || !inputPrefs.mic || app?.streamView !== view) return;
        const sending = await mic.setMuted(false);
        const live = mic.state ? mic.state === "live" : sending === true;
        if (micCapture && micCapture.mic === mic) {
          setMicState(micCapture, live ? "live" : mic.state === "denied" ? "denied" : "error");
        }
      } catch (_) {
        if (micCapture && micCapture.mic === mic) setMicState(micCapture, "error");
      }
    }
    (window.navigator?.mediaDevices || globalThis.navigator?.mediaDevices)?.addEventListener?.("devicechange", () => {
      if (!popover.hidden) void refreshMicDevices();
    });
    function formatMicRefusal(raw) {
      const text = String(raw || "").trim();
      if (!text) return "";
      if (/cannot be played into a mac host/i.test(text)) {
        return "macOS 被控端暂不支持麦克风透传";
      }
      if (/virtual.*(mic|audio|cable)|no virtual/i.test(text)) {
        return "被控端缺少虚拟声卡（如 VB-CABLE）";
      }
      if (/denied|permission|not allowed/i.test(text)) {
        return "麦克风权限未授权";
      }
      return text;
    }
    const micDevRow = document.getElementById("hl-mic-dev-row");
    function refreshMicField(keepDraft = false) {
      if (isRemoteMac) {
        micChecked = false;
        micField.indeterminate = false;
        micField.checked = false;
        micField.disabled = true;
        if (micDevRow) micDevRow.hidden = true;
        micLabel.textContent = "麦克风透传（macOS 暂不支持）";
        return;
      }
      micField.disabled = false;
      if (micDevRow) micDevRow.hidden = false;
      const state = inputPrefs.mic ? micCapture?.state ?? "waiting" : "off";
      const edited = keepDraft && !popover.hidden && micField.checked !== micChecked;
      micChecked = Boolean(inputPrefs.mic);
      micField.indeterminate = false;
      if (!edited) {
        micField.checked = micChecked;
      }
      micLabel.textContent = state === "error"
        ? (micCapture?.reason || "被控端缺少虚拟声卡（如 VB-CABLE）")
        : ({
          off: "麦克风透传（已关闭）",
          waiting: "麦克风待连接",
          pending: "麦克风开启中",
          live: "麦克风已连接",
          denied: "麦克风未授权",
          muted: "麦克风已静音"
        })[state] || "麦克风透传";
    }
    function micUplink(app, view) {
      return view?._mic ?? view?._micUplink ?? app?._micUplink ?? null;
    }
    function muteMic(mic) {
      if (!mic) return;
      try {
        if (mic.setMuted) Promise.resolve(mic.setMuted(true)).catch(() => mic.close?.());
        else mic.close?.();
      } catch (_) { mic.close?.(); }
    }
    function setMicState(capture, state) {
      capture.observed = capture.mic?.state;
      capture.state = state;
      refreshMicField(true);
      if (state === "live") void refreshMicDevices();
      if (state === "denied") showToast("麦克风权限被拒绝，请允许访问后重试");
      if (state === "error") {
        showToast(capture.reason
          ? "麦克风透传失败：" + capture.reason
          : "麦克风透传失败，请检查设备和被控端支持");
      }
    }
    async function syncMicCapture(app, view) {
      if (isRemoteMac || !inputPrefs.mic || closingSent || view._standby) return;
      const mic = micUplink(app, view);
      // A pre-existing view started before mic opt-in cannot add an uplink until relaunch finishes.
      if (!mic && (view === preMicView || app?._relaunching || app?._standbyLaunching)) return;
      if (micCapture?.view === view && (micCapture.mic ?? null) === mic) {
        // Respect later mutes from Moonlight's own shortcut. Never re-open on every tick.
        if (micCapture.state !== "pending" && mic?.state && mic.state !== micCapture.observed) {
          setMicState(micCapture, mic.state);
        }
        return;
      }
      if (!mic) {
        const refusedWhy = micRefusedReasons.get(view) || view._micWhy || app?._lastMicWhy;
        const reason = refusedWhy
          ? formatMicRefusal(refusedWhy)
          : (globalThis.isSecureContext === false || !globalThis.navigator?.mediaDevices?.getUserMedia)
            ? "当前窗口不支持麦克风采集"
            : "被控端缺少虚拟声卡（如 VB-CABLE）或未授权";
        const capture = micCapture = { view, mic: null, state: "error", reason };
        return setMicState(capture, "error");
      }
      const capture = micCapture = { view, mic, state: "pending" };
      // A promoted standby may already be opening its inherited live microphone.
      if (mic?.state === "idle" && mic.muted === false) return setMicState(capture, "waiting");
      if (["live", "denied", "error"].includes(mic?.state)) return setMicState(capture, mic.state);
      if (!mic?.setMuted) return setMicState(capture, "error");
      refreshMicField(true);
      let state;
      try {
        const sending = await mic.setMuted(false);
        const live = mic.state ? mic.state === "live" : sending === true;
        state = live ? "live" : mic.state === "denied" ? "denied" : "error";
      } catch (error) {
        state = ["NotAllowedError", "SecurityError"].includes(error?.name) ? "denied" : "error";
      }
      if (capture !== micCapture || closingSent || app.streamView !== view || micUplink(app, view) !== mic) return;
      if (state !== "live" && mic.muted === false) muteMic(mic);
      setMicState(capture, state);
    }
    function syncInputPrefs(saved) {
      const app = window.__HOMELOOK_APP__;
      const previous = inputPrefs;
      inputPrefs = controllerInputs(saved);
      const changed = {};
      if (previous.swap !== inputPrefs.swap) {
        app?.streamView?._releaseAllPhysKeys?.();
        swap.checked = inputPrefs.swap;
      }
      if (previous.gamepad !== inputPrefs.gamepad) {
        padField.checked = changed.gamepad = inputPrefs.gamepad;
        syncGamepad(app?.streamView);
        syncGamepad(app?._standbyView);
      }
      if (previous.mic !== inputPrefs.mic) {
        changed.mic = inputPrefs.mic;
        micCapture = null;
        preMicView = inputPrefs.mic ? (app?.streamView || null) : null;
        if (!inputPrefs.mic) {
          muteMic(micUplink(app, app?.streamView));
          muteMic(micUplink(null, app?._standbyView));
        }
        refreshMicField();
      }
      if (app?._lastStreamingSettings) Object.assign(app._lastStreamingSettings, streamInputs(changed));
    }
    function saveInputPrefs(patch) {
      const saved = mergeStored(inputKey, patch);
      if ("mic" in patch || "gamepad" in patch) mergeStored(streamKey, streamInputs(patch));
      syncInputPrefs(saved || { ...inputPrefs, ...patch });
    }
    swap.checked = inputPrefs.swap;
    swap.onchange = () => saveInputPrefs({ swap: swap.checked });
    window.addEventListener("storage", event => {
      if (event.key !== inputKey && event.key !== null) return;
      // Another write may have overtaken the queued event.
      const saved = readStored(inputKey);
      if (saved) syncInputPrefs(saved);
    });
    const swapName = name => name === "Meta" ? "Control" : name === "Control" ? "Meta" : name;
    // Map at Moonlight's keyboard handler, before it records held keys. This
    // leaves browser shortcuts, native paste events and local edits untouched.
    function mappedKey(event) {
      const key = swapName(event.key);
      const code = event.code?.replace(/^(Meta|Control)(?=Left|Right)/, swapName);
      const keyCode = key === "Control" ? 17 : key === "Meta" ? (code === "MetaRight" ? 92 : 91) : event.keyCode;
      const overrides = { key, code, keyCode, which: keyCode, ctrlKey: event.metaKey, metaKey: event.ctrlKey, hlSwapped: true };
      if (event.getModifierState) overrides.getModifierState = name => event.getModifierState(swapName(name));
      return new Proxy(event, {
        get(target, prop) {
          if (Object.hasOwn(overrides, prop)) return overrides[prop];
          const value = target[prop];
          return typeof value === "function" ? value.bind(target) : value;
        }
      });
    }
    function syncGamepad(view) {
      // Moonlight also applies pending holds when its lazy manager starts.
      if (inputPrefs.gamepad) view?._releasePads?.("homelook");
      else view?._holdPads?.("homelook");
    }
    const inputViews = new WeakSet();
    const imeKeyFields = new WeakSet();
    const composingViews = new WeakSet();
    const localSwallowedCodes = new WeakMap();
    const deadConsumedViews = new WeakMap();
    const imeKeyPendingViews = new WeakMap();
    const imeJustComposedViews = new WeakMap();
    function isLocalUiTarget(target, keyField) {
      if (!target || target === keyField) return false;
      if (target === ime) return true;
      const tag = String(target.tagName || "").toUpperCase();
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
      return Boolean(target.closest?.("#homelook-capsule-zone, #hl-stream-popover, #hl-clip-popover, #hl-ime-bar, #hl-unlock-box"));
    }
    function swallowedSet(view) {
      let set = localSwallowedCodes.get(view);
      if (!set) {
        set = new Set();
        localSwallowedCodes.set(view, set);
      }
      return set;
    }
    function bindStreamInput(view) {
      if (!inputViews.has(view)) {
        inputViews.add(view);
        if (isRemoteMac && typeof view._sendToHost === "function") {
          const origSend = view._sendToHost;
          let lastMoveAt = -Infinity;
          let pendingMove = null;
          let flushTimer = null;
          const clockNow = () => Date.now();
          const clearPending = () => {
            if (flushTimer !== null) {
              clearTimeout(flushTimer);
              flushTimer = null;
            }
            const msg = pendingMove;
            pendingMove = null;
            return msg;
          };
          view._sendToHost = function(msg) {
            const isAbsMove = !this._gamingMode
              && msg && typeof msg === "object"
              && msg.type === "mousemove"
              && typeof msg.x === "number" && typeof msg.y === "number";
            if (!isAbsMove) {
              const queued = clearPending();
              if (queued && !closingSent) {
                lastMoveAt = clockNow();
                origSend.call(this, queued);
              }
              return origSend.call(this, msg);
            }
            const now = clockNow();
            const elapsed = now - lastMoveAt;
            const minInterval = macAbsMouseMinIntervalMs();
            if (elapsed >= minInterval) {
              clearPending();
              lastMoveAt = now;
              return origSend.call(this, msg);
            }
            pendingMove = msg;
            if (flushTimer === null) {
              const wait = Math.max(1, Math.ceil(minInterval - elapsed));
              flushTimer = setTimeout(() => {
                flushTimer = null;
                const queued = pendingMove;
                pendingMove = null;
                if (queued && !closingSent && this === window.__HOMELOOK_APP__?.streamView) {
                  lastMoveAt = clockNow();
                  origSend.call(this, queued);
                }
              }, wait);
            }
          };
        }
        if (!inputPrefs.gamepad) syncGamepad(view);
        for (const method of ["handleKeyDown", "handleKeyUp"]) {
          const handle = view[method];
          if (typeof handle !== "function") continue;
          view[method] = function(event) {
            const keyField = this._keyField;
            const localUi = isLocalUiTarget(event.target, keyField);
            const isImeKey = composingViews.has(this) || event.isComposing || event.keyCode === 229 || event.key === "Process";
            const isModified = Boolean(event.ctrlKey || event.metaKey || event.altKey);
            const isLocalPrintable = isMac && !isModified && typeof event.key === "string"
              && [...event.key].length === 1 && event.code !== "Space" && !this._deadPending;
            if (!this._gamingMode && keyField && !localUi) {
              if (method === "handleKeyDown" && ((isImeKey && !this._deadPending) || isLocalPrintable)) {
                imeJustComposedViews.delete(this);
                if (typeof keyField.focus === "function" && document.activeElement !== keyField) {
                  try { keyField.focus({ preventScroll: true }); } catch (_) { keyField.focus(); }
                }
                if (event.code) swallowedSet(this).add(event.code);
                imeKeyPendingViews.set(this, true);
                return;
              }
              if (method === "handleKeyUp" && ((isImeKey && !this._deadPending) || (event.code && swallowedSet(this).delete(event.code)))) {
                return;
              }
            }
            if (method === "handleKeyDown" && !isImeKey && !isLocalPrintable) imeKeyPendingViews.delete(this);
            const hadDead = method === "handleKeyDown" && this._deadPending === true;
            const forwarded = (!inputPrefs.swap || event.isComposing || event.target === ime)
              ? event
              : mappedKey(event);
            if (forwarded !== event && this._appleKeyboard && method === "handleKeyUp" && event.key === "Meta") {
              this._releaseKeysHeldUnderMeta?.();
            }
            const res = handle.call(this, forwarded);
            if (hadDead && !this._deadPending) {
              deadConsumedViews.set(this, true);
              setTimeout(() => deadConsumedViews.delete(this), 0);
            }
            return res;
          };
        }
      }
      if (view._kbdCapture) {
        view._refocusCapture = () => focusStreamKeyField(view);
        if (typeof view._kbdCapture.addEventListener === "function" && !view._kbdCapture._hlDesktopGuarded) {
          view._kbdCapture._hlDesktopGuarded = true;
          view._kbdCapture.addEventListener("focus", () => {
            view._kbdCapture?.blur?.();
            focusStreamKeyField(view);
          }, true);
        }
      }
      // StreamView only creates _keyField on Apple controllers; create the same invisible
      // textarea on Windows/Linux desktop so local IME composes cleanly without _kbdCapture.
      if (!view._keyField && view._rootEl && typeof document.createElement === "function") {
        const field = document.createElement("textarea");
        field.className = "stream-kbd-capture";
        field.setAttribute?.("autocomplete", "off");
        field.setAttribute?.("autocorrect", "off");
        field.setAttribute?.("autocapitalize", "off");
        field.setAttribute?.("spellcheck", "false");
        field.setAttribute?.("aria-hidden", "true");
        field.setAttribute?.("tabindex", "-1");
        view._rootEl.appendChild?.(field);
        view._keyField = field;
        if (typeof view._focusKeyField !== "function") {
          view._focusKeyField = () => {
            if (!view._keyField || view._gamingMode || view._quitting) return;
            const active = document.activeElement;
            if (active === view._keyField || isLocalFocusTarget(active)) return;
            try { view._keyField.focus({ preventScroll: true }); } catch (_) { view._keyField.focus?.(); }
          };
        }
      }
      const keyField = view._keyField;
      if (keyField && typeof keyField.addEventListener === "function" && !imeKeyFields.has(keyField)) {
        imeKeyFields.add(keyField);
        keyField.rows = 1;
        keyField.wrap = "off";
        positionKeyField(keyField);
        keyField.addEventListener("compositionstart", event => {
          if (!view._gamingMode) {
            composingViews.add(view);
            syncKeyFieldComposition(keyField, event?.data || keyField.value || "");
          }
        }, true);
        keyField.addEventListener("compositionupdate", event => {
          if (view._gamingMode) return syncKeyFieldComposition(keyField, "");
          composingViews.add(view);
          syncKeyFieldComposition(keyField, event?.data || keyField.value || "");
        }, true);
        keyField.addEventListener("blur", () => {
          composingViews.delete(view);
          swallowedSet(view).clear();
          syncKeyFieldComposition(keyField, "");
        }, true);
        keyField.addEventListener("compositionend", event => {
          composingViews.delete(view);
          syncKeyFieldComposition(keyField, "");
          const deadConsumed = deadConsumedViews.get(view) === true;
          deadConsumedViews.delete(view);
          imeKeyPendingViews.delete(view);
          if (view._gamingMode || !event.data || typeof view._sendTextInput !== "function") return;
          if ((deadConsumed || view._deadPending) && event.data.length === 1) return;
          imeJustComposedViews.set(view, event.data);
          setTimeout(() => imeJustComposedViews.delete(view), 0);
          event.stopImmediatePropagation?.();
          view._sendTextInput(event.data);
          setTimeout(() => { keyField.value = ""; }, 0);
        }, true);
        keyField.addEventListener("input", event => {
          if (view._gamingMode) return syncKeyFieldComposition(keyField, "");
          if (event.isComposing || composingViews.has(view) || /Composition/.test(event.inputType || "")) {
            event.stopImmediatePropagation?.();
            syncKeyFieldComposition(keyField, keyField.value || event.data || "");
            return;
          }
          if (!event.data) return;
          if (event.inputType !== "insertText" && event.inputType !== "insertFromComposition") return;
          if ((!imeKeyPendingViews.get(view) && !isMac) || imeJustComposedViews.get(view) === event.data) return;
          if (typeof view._sendTextInput !== "function") return;
          const deadConsumed = deadConsumedViews.get(view) === true;
          if ((deadConsumed || view._deadPending) && event.data.length === 1) return;
          imeKeyPendingViews.delete(view);
          event.stopImmediatePropagation?.();
          view._sendTextInput(event.data);
          setTimeout(() => { keyField.value = ""; }, 0);
        }, true);
      }
    }

    const imeBar = document.getElementById("hl-ime-bar");
    const ime = document.getElementById("hl-ime");
    const imeButton = document.getElementById("hl-cap-ime");
    function toggleIme(open) {
      if (isMac) return;
      closePopover();
      imeBar.hidden = !open;
      imeButton.setAttribute("aria-pressed", String(open));
      imeButton.classList.toggle("is-active", open);
      const view = window.__HOMELOOK_APP__?.streamView;
      if (open) {
        view?._releaseAllPhysKeys?.();
        ime.focus();
      } else {
        ime.blur();
        view?._focusKeyField?.();
      }
    }
    imeButton.onclick = () => toggleIme(imeBar.hidden);
    document.getElementById("hl-ime-close").onclick = () => toggleIme(false);
    let composing = false;
    function sendImeText() {
      const text = ime.value;
      if (!text || composing || imeBar.hidden) return;
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!hasLiveFrame || !view?.webrtc?.send) return showToast("请在画面稳定后重试");
      if (view._sendTextInput) view._sendTextInput(text);
      else view.webrtc.send({ type: "textinput", text });
      ime.value = "";
    }
    ime.oncompositionstart = () => { composing = true; };
    ime.oncompositionend = () => { composing = false; };
    imeBar.onkeyup = imeBar.onkeypress = event => event.stopPropagation();
    imeBar.onkeydown = event => {
      event.stopPropagation();
      if (composing || event.isComposing || event.keyCode === 229) return;
      if (event.key === "Enter" || event.key === "Escape") {
        event.preventDefault();
        if (event.key === "Enter") sendImeText();
        else toggleIme(false);
      }
    };

    document.getElementById("hl-cap-lock").onclick = async () => {
      closePopover();
      const privacySeq = ++clientPrivacySeq;
      const result = await postWindowAction("lock_remote");
      showToast(result?.ok ? "已锁定远程主机" : "远程锁屏失败");
      if (result?.ok && !isSplitWindow && privacySeq === clientPrivacySeq && !privacyChanging
          && result.curtainActive === false && result.curtainDesired !== true) {
        updatePrivacyMode(false);
      }
    };

    const imagePath = "/homelook/clipboard-image";
    async function transfer(path, body) {
      const response = await fetch(path, {
        method: body ? "POST" : "GET", body, cache: "no-store",
        headers: { "X-HomeLook-Window": ctx.windowToken, ...(body && {
          "Content-Type": path === imagePath ? "image/png" : "application/octet-stream"
        }) }
      });
      if (!response.ok || response.status === 204) throw new Error("传输失败");
      return response;
    }
    const drop = document.getElementById("hl-drop");
    const draggingFiles = event => Array.from(event.dataTransfer?.types || []).includes("Files");
    function dragOver(event) {
      if (!draggingFiles(event)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
      drop.hidden = false;
    }
    window.addEventListener("dragenter", dragOver, true);
    window.addEventListener("dragover", dragOver, true);
    window.addEventListener("dragleave", event => {
      if (!event.relatedTarget) drop.hidden = true;
    }, true);
    window.addEventListener("dragend", () => { drop.hidden = true; }, true);
    let uploadQueue = Promise.resolve();
    async function uploadFiles(files) {
      let failures = 0;
      for (const [i, file] of files.entries()) {
        if (closingSent) return;
        try {
          if (file.size > maxUpload) throw new Error("文件过大");
          showToast("正在发送 " + (i + 1) + "/" + files.length + " · " + file.name, 600000);
          // Fetch reads the File directly. Keep only one upload in flight.
          const result = await transfer("/homelook/file-upload?name=" + encodeURIComponent(file.name), file);
          const saved = await result.json();
          if (!saved.ok) throw new Error("发送失败");
          showToast("已发送 " + (saved.saved_name || file.name) + " 到被控端下载目录");
        } catch (_) {
          failures++;
          showToast((file.size > maxUpload ? "超过 " + maxUpload / 1048576 + " MB · " : "发送失败 · ") + file.name);
        }
      }
      if (files.length > 1 && failures) showToast("已发送 " + (files.length - failures) + " 个文件，" + failures + " 个失败");
    }
    window.addEventListener("drop", event => {
      drop.hidden = true;
      const files = Array.from(event.dataTransfer?.files || []);
      if (!files.length && !draggingFiles(event)) return;
      event.preventDefault();
      event.stopPropagation();
      uploadQueue = uploadQueue.then(() => uploadFiles(files));
      return uploadQueue;
    }, true);

    async function sendPng(png, pasteView) {
      if (!png || png.type !== "image/png" || !png.size) return showToast("剪贴板没有 PNG 图片");
      if (png.size > maxPng) return showToast("图片不能超过 16 MB");
      try {
        await transfer(imagePath, png);
        // Empty text replays the chord against the host clipboard. Never
        // replay into a different view if the transport changed mid-upload.
        if (pasteView?._clipboardEnabled && pasteView === window.__HOMELOOK_APP__?.streamView && !closingSent) {
          pasteView.webrtc.send({ type: "clipboardpaste", text: "", injectCtrl: true });
        }
        showToast("已同步图片剪贴板");
      } catch (_) { showToast("同步图片失败"); }
    }
    window.addEventListener("paste", event => {
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!view || event.target === ime || (event.target !== view._keyField && event.target?.closest?.(
        "input, textarea, select, [contenteditable=true], #homelook-capsule-zone, #hl-ime-bar"
      ))) return;
      const data = event.clipboardData;
      const png = Array.from(data?.files || []).find(file => file.type === "image/png")
        || Array.from(data?.items || []).find(item => item.type === "image/png")?.getAsFile();
      if (!png) return; // Moonlight handles text pastes.
      event.preventDefault();
      event.stopImmediatePropagation();
      const pending = view._pendingPasteKey;
      if (pending) {
        clearTimeout(pending.timer);
        view._pendingPasteKey = null;
        view._suppressPasteKeyUpCode = pending.code;
        if (pending.injectCtrl) view._releaseHeldMeta?.();
        else view._releaseHeldModifiers?.();
      }
      return sendPng(png, view);
    }, true);
    async function sendClipboardImage() {
      closePopover();
      try {
        const items = await navigator.clipboard.read();
        const item = items.find(entry => entry.types.includes("image/png"));
        await sendPng(await item?.getType("image/png"));
      } catch (_) { showToast("无法读取图片，请在画面中粘贴"); }
    }
    async function readClipboardImage() {
      closePopover();
      try {
        // Start the write within the click gesture, including on WebKit.
        const image = new ClipboardItem({ "image/png": transfer(imagePath).then(r => r.blob()) });
        await navigator.clipboard.write([image]);
        showToast("已取回被控端图片");
      } catch (_) { showToast("无法取回被控端图片"); }
    }
    document.getElementById("hl-image-send").onclick = sendClipboardImage;
    document.getElementById("hl-image-read").onclick = readClipboardImage;
    document.getElementById("hl-clip-img-send").onclick = sendClipboardImage;
    document.getElementById("hl-clip-img-read").onclick = readClipboardImage;

    const clipHistoryKey = "homelook_clip_history_v1";
    const clipHistoryLimit = 20;
    let clipHistory = (() => {
      try {
        const parsed = JSON.parse(localStorage.getItem(clipHistoryKey) || "[]");
        if (Array.isArray(parsed)) {
          return parsed.filter(item => typeof item === "string" && item.length > 0).slice(0, clipHistoryLimit);
        }
      } catch (_) {}
      return [];
    })();
    function saveClipboardHistory() {
      try { localStorage.setItem(clipHistoryKey, JSON.stringify(clipHistory)); } catch (_) {}
    }
    function updateClipMeta(statusText = "") {
      if (!clipMeta) return;
      if (statusText) {
        clipMeta.textContent = statusText;
        return;
      }
      clipMeta.textContent = clipHistory.length > 0 ? clipHistory.length + " 条" : "空";
    }
    function pasteClipboardText(text) {
      const sv = window.__HOMELOOK_APP__?.streamView;
      if (!sv?._clipboardEnabled || typeof sv.webrtc?.send !== "function") {
        return showToast("当前连接未启用剪贴板");
      }
      if (!text) return showToast("本地剪贴板没有文本");
      if (sv !== window.__HOMELOOK_APP__?.streamView) return;
      recordClipboardHistory(text);
      sv.webrtc.send({ type: "clipboardpaste", text, injectCtrl: true });
      closePopover();
      refocusStream(sv);
      showToast("已粘贴到远程");
    }
    function renderClipboardHistory() {
      if (clipClear) clipClear.hidden = clipHistory.length === 0;
      updateClipMeta();
      if (!clipList || typeof document.createElement !== "function") return;
      const nodes = [];
      if (!clipHistory.length) {
        const empty = document.createElement("div");
        empty.className = "hl-clip-empty";
        empty.textContent = "暂无剪贴板记录";
        nodes.push(empty);
      } else {
        for (let idx = 0; idx < clipHistory.length; idx++) {
          const entry = clipHistory[idx];
          const row = document.createElement("div");
          row.className = "hl-clip-item";
          row.setAttribute?.("role", "listitem");
          const bodyBtn = document.createElement("button");
          bodyBtn.type = "button";
          bodyBtn.className = "hl-clip-item-body";
          bodyBtn.title = entry.length > 120 ? entry.slice(0, 120) + "…" : entry;
          const preview = document.createElement("span");
          preview.className = "hl-clip-item-text";
          preview.textContent = entry.replace(/\r?\n+/g, " ↵ ");
          bodyBtn.appendChild?.(preview);
          bodyBtn.onclick = () => pasteClipboardText(entry);
          const delBtn = document.createElement("button");
          delBtn.type = "button";
          delBtn.className = "hl-clip-item-del";
          delBtn.setAttribute?.("aria-label", "删除此条");
          delBtn.textContent = "×";
          delBtn.onclick = event => {
            event?.stopPropagation?.();
            clipHistory.splice(idx, 1);
            saveClipboardHistory();
            renderClipboardHistory();
          };
          row.appendChild?.(bodyBtn);
          row.appendChild?.(delBtn);
          nodes.push(row);
        }
      }
      if (typeof clipList.replaceChildren === "function") {
        clipList.replaceChildren(...nodes);
      } else {
        clipList.innerHTML = "";
        for (const n of nodes) clipList.appendChild?.(n);
      }
    }
    function recordClipboardHistory(text) {
      if (typeof text !== "string" || !text) return;
      const prevIdx = clipHistory.indexOf(text);
      if (prevIdx === 0) return;
      if (prevIdx > 0) clipHistory.splice(prevIdx, 1);
      clipHistory.unshift(text);
      if (clipHistory.length > clipHistoryLimit) clipHistory.length = clipHistoryLimit;
      saveClipboardHistory();
      renderClipboardHistory();
    }
    clipText.onkeydown = event => {
      event.stopPropagation?.();
      if (event.key === "Enter" && !event.isComposing) {
        event.preventDefault?.();
        pasteClipboardText(clipText.value);
      } else if (event.key === "Escape") {
        event.preventDefault?.();
        closePopover();
      }
    };
    let clipReadSeq = 0;
    async function refreshClipboardPreview() {
      const seq = ++clipReadSeq;
      updateClipMeta("读取中…");
      const result = await postWindowAction("read_clipboard");
      if (seq !== clipReadSeq || closingSent) return false;
      if (!result?.ok) {
        updateClipMeta("读取失败");
        showToast("读取本地剪贴板失败");
        return false;
      }
      const latest = result.text || "";
      if (latest) recordClipboardHistory(latest);
      clipText.value = latest;
      renderClipboardHistory();
      return true;
    }
    async function openClipboardPopover(toggle = false) {
      if (applyButton.disabled) return;
      if (toggle && !clipPopover.hidden) return closePopover();
      closePopover();
      clipPopover.hidden = false;
      zone.classList.add("is-pinned");
      clipButton.setAttribute("aria-expanded", "true");
      renderClipboardHistory();
      await refreshClipboardPreview();
    }
    clipButton.onclick = () => openClipboardPopover(true);
    document.getElementById("hl-clip-refresh").onclick = () => refreshClipboardPreview();
    if (clipClear) {
      clipClear.onclick = () => {
        clipHistory = [];
        saveClipboardHistory();
        clipText.value = "";
        renderClipboardHistory();
      };
    }
    document.getElementById("hl-clip-cancel").onclick = () => closePopover();
    document.getElementById("hl-clip-send").onclick = () => pasteClipboardText(clipText.value);
    renderClipboardHistory();

    function toggleRemoteSound() {
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (!sv || typeof sv.toggleMute !== "function") return;
      const muted = sv.toggleMute();
      for (const id of ["hl-cap-sound", "hl-mini-sound"]) {
        const btn = document.getElementById(id);
        if (btn) {
          btn.textContent = muted ? "已静音" : "声音";
          btn.classList.toggle("is-muted", Boolean(muted));
        }
      }
      refocusStream(sv);
    }
    document.getElementById("hl-cap-sound").onclick = toggleRemoteSound;
    const miniSoundButton = document.getElementById("hl-mini-sound");
    if (miniSoundButton) miniSoundButton.onclick = toggleRemoteSound;

    const comboKeyTable = {
      ctrl: { keyCode: 17, code: "ControlLeft", key: "Control", mod: "ctrlKey" },
      shift: { keyCode: 16, code: "ShiftLeft", key: "Shift", mod: "shiftKey" },
      alt: { keyCode: 18, code: "AltLeft", key: "Alt", mod: "altKey" },
      meta: { keyCode: 91, code: "MetaLeft", key: "Meta", mod: "metaKey" },
      esc: { keyCode: 27, code: "Escape", key: "Escape" },
      tab: { keyCode: 9, code: "Tab", key: "Tab" },
      space: { keyCode: 32, code: "Space", key: " " },
      f4: { keyCode: 115, code: "F4", key: "F4" },
      printscreen: { keyCode: 44, code: "PrintScreen", key: "PrintScreen" },
      arrowup: { keyCode: 38, code: "ArrowUp", key: "ArrowUp" },
      comma: { keyCode: 188, code: "Comma", key: "," },
      "3": { keyCode: 51, code: "Digit3", key: "3" },
      "4": { keyCode: 52, code: "Digit4", key: "4" },
      "5": { keyCode: 53, code: "Digit5", key: "5" },
      a: { keyCode: 65, code: "KeyA", key: "a" },
      c: { keyCode: 67, code: "KeyC", key: "c" },
      d: { keyCode: 68, code: "KeyD", key: "d" },
      e: { keyCode: 69, code: "KeyE", key: "e" },
      h: { keyCode: 72, code: "KeyH", key: "h" },
      i: { keyCode: 73, code: "KeyI", key: "i" },
      m: { keyCode: 77, code: "KeyM", key: "m" },
      n: { keyCode: 78, code: "KeyN", key: "n" },
      p: { keyCode: 80, code: "KeyP", key: "p" },
      q: { keyCode: 81, code: "KeyQ", key: "q" },
      r: { keyCode: 82, code: "KeyR", key: "r" },
      s: { keyCode: 83, code: "KeyS", key: "s" },
      v: { keyCode: 86, code: "KeyV", key: "v" },
      w: { keyCode: 87, code: "KeyW", key: "w" },
    };
    function sendKeyCombo(spec) {
      closePopover();
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!view?.webrtc?.send) return;
      const parts = String(spec || "").toLowerCase().split("+").filter(Boolean);
      const defs = parts.map(part => comboKeyTable[part]).filter(Boolean);
      if (!defs.length) return;
      const mods = defs.filter(d => d.mod);
      const mains = defs.filter(d => !d.mod);
      view._releaseHeldModifiers?.();
      const state = { ctrlKey: false, shiftKey: false, altKey: false, metaKey: false };
      const emit = (type, def) => {
        const event = {
          type, keyCode: def.keyCode, code: def.code, key: def.key,
          ctrlKey: state.ctrlKey, shiftKey: state.shiftKey, altKey: state.altKey, metaKey: state.metaKey,
        };
        if (view._sendKeyEvent) view._sendKeyEvent(event);
        else view.webrtc.send(event);
      };
      for (const m of mods) {
        state[m.mod] = true;
        emit("keydown", m);
      }
      for (const k of mains) {
        emit("keydown", k);
        emit("keyup", k);
      }
      for (let i = mods.length - 1; i >= 0; i--) {
        const m = mods[i];
        state[m.mod] = false;
        emit("keyup", m);
      }
    }
    const comboButtonIds = [
      "hl-key-taskmgr", "hl-key-start", "hl-key-settings", "hl-key-run",
      "hl-key-taskview", "hl-key-desktop", "hl-key-close", "hl-key-explorer", "hl-key-project",
      "hl-key-snip", "hl-key-prtscr", "hl-key-cliphist", "hl-key-search", "hl-key-minall", "hl-key-restoreall",
    ];
    for (const id of comboButtonIds) {
      const btn = document.getElementById(id);
      if (!btn) continue;
      btn.onclick = () => {
        const spec = btn.getAttribute?.("data-combo") || btn.attributes?.get?.("data-combo") || "";
        if (spec) sendKeyCombo(spec);
      };
    }

    document.getElementById("hl-cap-cad").onclick = () => {
      closePopover();
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (ctx.remoteOs !== "macos" && typeof sv?.webrtc?.send === "function") {
        sv.webrtc.send({ type: "secureattention" });
      }
    };
    document.getElementById("hl-cap-tab").onclick = () => {
      sendKeyCombo(ctx.remoteOs === "macos" ? "meta+tab" : "alt+tab");
    };

    document.getElementById("hl-cap-stats").onclick = () => {
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (sv && typeof sv._toggleStatsFromMenu === "function") {
        sv._toggleStatsFromMenu();
      }
      refocusStream(sv);
    };

    const fullscreenButton = document.getElementById("hl-cap-fs");
    const miniButton = document.getElementById("hl-cap-mini");
    const miniRestoreButton = document.getElementById("hl-mini-restore");
    const miniOpacityButton = document.getElementById("hl-mini-opacity");
    const miniQuitButton = document.getElementById("hl-mini-quit");
    const miniOpacitySteps = [1, 0.85, 0.7, 0.55];
    let miniOpacityIdx = 0;
    function refreshMiniOpacityLabel() {
      if (miniOpacityButton) {
        miniOpacityButton.textContent = Math.round(miniOpacitySteps[miniOpacityIdx] * 100) + "%";
      }
    }
    if (miniOpacityButton) {
      miniOpacityButton.onclick = async () => {
        miniOpacityIdx = (miniOpacityIdx + 1) % miniOpacitySteps.length;
        const opacity = miniOpacitySteps[miniOpacityIdx];
        refreshMiniOpacityLabel();
        await postWindowAction("set_window_opacity", { opacity });
      };
    }
    if (miniQuitButton) miniQuitButton.onclick = closeRemoteWindow;
    let windowStateRequest = 0;
    let resizeTimer;
    let viewportTimers = [];
    function syncCanvasBacking(sv) {
      const rect = sv?.canvasArea?.getBoundingClientRect?.();
      if (!rect) return;
      const dpr = window.devicePixelRatio || 1;
      const w = Math.round(rect.width * dpr);
      const h = Math.round(rect.height * dpr);
      if (w > 0 && h > 0 && (sv._outW !== w || sv._outH !== h)) {
        sv._outW = w;
        sv._outH = h;
        sv._applyOutputSize?.();
      }
    }
    function refreshViewport() {
      const app = window.__HOMELOOK_APP__;
      const sv = app?.streamView;
      if (sv) {
        syncCanvasBacking(sv);
        syncDisplayScaleLayout(sv);
        sv._invalidateMediaRect?.();
        sv._applyHostCursor?.();
        sv._placeClientCursor?.();
      }
      if (vddState !== "off") {
        lastViewportSize = null;
        return;
      }
      if (typeof app?._onClientScreenChanged !== "function") return;
      const size = window.__HOMELOOK_DEVICE_PIXEL_SIZE__?.();
      const view = app.streamView ?? null;
      const width = Number(size?.width);
      const height = Number(size?.height);
      const sameSize = lastViewportSize
        && lastViewportSize.app === app
        && lastViewportSize.view === view
        && Number.isFinite(width) && Number.isFinite(height)
        && lastViewportSize.width === width && lastViewportSize.height === height;
      if (sameSize) return;
      lastViewportSize = Number.isFinite(width) && Number.isFinite(height)
        ? { app, view, width, height } : null;
      app._onClientScreenChanged(size);
    }
    function applyPrivacyStatus(state, privacySeq) {
      if (closingSent || privacySeq !== clientPrivacySeq || !privacyModeActive || privacyChanging) return;
      if (typeof state?.curtainActive !== "boolean") {
        if (++nullCurtainPolls === 3 && !privacyCoverageUnverified) {
          privacyCoverageUnverified = true;
          refreshPrivacyButton();
          showToast("与被控端隐私状态失联");
        }
        return;
      }
      nullCurtainPolls = 0;
      if (!state.curtainActive && state.curtainDesired !== true) {
        updatePrivacyMode(false);
        showToast("宿主已关闭隐私屏保护");
        return;
      }
      const unverified = !state.curtainActive;
      if (privacyCoverageUnverified === unverified) return;
      privacyCoverageUnverified = unverified;
      refreshPrivacyButton();
      showToast(unverified ? "物理屏隐私遮罩未确认，正在重新保护" : "物理屏隐私保护已恢复");
    }
    function applyWindowState(state) {
      if (closingSent || !state?.ok) return;
      if (typeof state.controllerMonitors === "number") {
        ctx.controllerMonitors = state.controllerMonitors;
        refreshScreenButton();
      }
      if (typeof state.mini === "boolean") {
        miniButton.classList.toggle("is-active", state.mini);
        document.body.classList.toggle("hl-mini-mode", state.mini);
        if (state.mini) {
          closePopover();
          setBarOpen(false);
        } else {
          miniOpacityIdx = 0;
          refreshMiniOpacityLabel();
        }
      }
      if (state.streamSettings) {
        draftStreamSettings = normalizeStreamDraft(state.streamSettings);
        syncPerfModeGlobals(draftStreamSettings);
        applyDisplayScale(draftStreamSettings.scale_mode, draftStreamSettings.scale_percent);
        refreshStreamStatusBadge();
      }
      if (typeof state.fullscreen === "boolean" && state.fullscreen !== globalThis.__HOMELOOK_FULLSCREEN__) {
        globalThis.__HOMELOOK_FULLSCREEN__ = state.fullscreen;
        fullscreenButton.classList.toggle("is-active", state.fullscreen);
        for (const timer of viewportTimers) clearTimeout(timer);
        viewportTimers = [setTimeout(refreshViewport, 250), setTimeout(refreshViewport, 800)];
      }
    }
    async function syncWindowState() {
      const request = ++windowStateRequest;
      const res = await postWindowAction("window_state");
      if (request === windowStateRequest) applyWindowState(res);
    }
    function onViewportResize() {
      if (closingSent) return;
      clearTimeout(resizeTimer);
      resizeTimer = setTimeout(async () => {
        await syncWindowState();
        if (closingSent) return;
        if (displayScale === "native" || displayScale === "custom") {
          syncDisplayScaleLayout(window.__HOMELOOK_APP__?.streamView);
        }
        if (ctx.controllerOs === "macos" && (window.__HOMELOOK_APP__?.state === "streaming"
            || globalThis.__HOMELOOK_FULLSCREEN__)) refreshViewport();
      }, 100);
    }
    window.addEventListener("resize", onViewportResize);
    function watchPixelRatio() {
      const query = window.matchMedia?.(`(resolution: ${window.devicePixelRatio}dppx)`);
      query?.addEventListener?.("change", () => {
        watchPixelRatio();
        onViewportResize();
      }, { once: true });
    }
    if (ctx.controllerOs === "macos") watchPixelRatio();
    async function toggleWindowMode(action) {
      const res = await postWindowAction(action);
      if (res?.ok) {
        ++windowStateRequest;
        applyWindowState(res);
      }
    }
    miniButton.onclick = () => toggleWindowMode("toggle_mini");
    if (miniRestoreButton) miniRestoreButton.onclick = () => toggleWindowMode("toggle_mini");
    fullscreenButton.onclick = () => toggleWindowMode("toggle_fullscreen");

    if (ctx.controllerOs === "windows") {
      window.addEventListener("keydown", event => {
        if (!event.ctrlKey || !event.altKey || !event.shiftKey || event.metaKey) return;
        const code = event.code;
        if (code === "KeyF") {
          event.preventDefault();
          event.stopImmediatePropagation();
          void toggleWindowMode("toggle_fullscreen");
        } else if (code === "KeyM") {
          event.preventDefault();
          event.stopImmediatePropagation();
          window.__HOMELOOK_MENU_ACTION__?.("toggle_bar");
        }
      }, true);
    }

    window.__HOMELOOK_MENU_ACTION__ = action => {
      switch (action) {
        case "toggle_bar":
          if (!applyButton.disabled) setBarOpen(!zone.classList.contains("is-open"));
          break;
        case "stream_settings":
          if (!applyButton.disabled) {
            setBarOpen(true);
            if (popover.hidden) hostButton.onclick?.();
          }
          break;
        case "keys":
          if (!applyButton.disabled) {
            setBarOpen(true);
            if (keys.hidden) keysButton.onclick?.();
          }
          break;
        case "clipboard":
          if (!applyButton.disabled) {
            setBarOpen(true);
            void openClipboardPopover(false);
          }
          break;
        case "privacy":
          if (!privacyButton.hidden) privacyButton.onclick?.();
          break;
        case "vdd":
          if (vddButton.style.display !== "none" && !vddButton.disabled) vddButton.onclick?.();
          break;
        case "fullscreen":
          fullscreenButton.onclick?.();
          break;
        case "mini":
          miniButton.onclick?.();
          break;
        case "ime":
          if (!isMac) imeButton.onclick?.();
          break;
        case "stats":
          document.getElementById("hl-cap-stats")?.onclick?.();
          break;
        case "disconnect":
          document.getElementById("hl-cap-quit")?.onclick?.();
          break;
      }
    };

    function cancelLaunchWork() {
      switchingScreen = false;
      closingSent = true;
      ++clientPrivacySeq;
      ++launchEpoch;
      pendingSwitch = pendingApply = null;
      reconnect = null;
      stopWatchdog();
      clearTimeout(resizeTimer);
      for (const timer of viewportTimers) clearTimeout(timer);
      disconnectVirtualDisplay();
    }
    function unloadStream() {
      if (closingSent) return;
      const app = window.__HOMELOOK_APP__;
      const attempt = reconnect?.attempt;
      const starting = app?.state === "launching" || app?._relaunching || app?._standbyLaunching
        || (app?.state === "streaming" && !hasLiveFrame);
      cancelLaunchWork();
      if (attempt) discardAttempt(app, attempt);
      if (starting) {
        try { Promise.resolve(app._abortStreamStartup?.()).catch(() => {}); } catch (_) {}
      }
    }
    async function closeRemoteWindow() {
      const result = await postWindowAction("close", {}, true);
      if (result?.ok) return;
      retryButton.hidden = true;
      closeButton.onclick = closeRemoteWindow;
      closeButton.textContent = "重试关闭";
      showVeil("窗口未能自动关闭", "请重试或手动关闭窗口", true);
    }
    async function disconnect(reason = "正在断开连接") {
      if (closingSent) return;
      cancelLaunchWork();
      showVeil(reason, "", false);
      const app = window.__HOMELOOK_APP__;
      const sv = app && app.streamView;
      try {
        if (sv && typeof sv.quit === "function") {
          await Promise.race([sv.quit({ silent: true }), new Promise(r => setTimeout(r, 900))]);
        } else {
          app?._abortStreamStartup?.();
          if (typeof window.__HOMELOOK_QUIT_HOST__ === "function") {
            await Promise.race([window.__HOMELOOK_QUIT_HOST__(nativeHostUuid), new Promise(r => setTimeout(r, 900))]);
          }
        }
      } catch (_) {}
      await closeRemoteWindow();
    }
    document.getElementById("hl-cap-quit").onclick = () => disconnect();

    let tickTimer;
    let watchdogStopped = false;
    let frameAcknowledged = isSplitWindow;
    let reportingFrame = false;
    let connectedView = null;
    let mutedSince = 0;
    let mutedPackets = -1;
    const iceDisconnectedAt = new WeakMap();
    function dropLevel(view, now) {
      const transport = view?.webrtc;
      const pc = transport?.pc ?? view?.pc;
      const usesSocket = !pc || transport?._wssMode || transport?._wsFallback;
      if (transport?.ws?.readyState >= 2 || (usesSocket && transport?.signalingWs?.readyState >= 2)) return 2;
      if (view?.connected === false && (view._everConnected || connectedView === view)) return pc ? 1 : 2;
      const hardBroken = state => state === "failed" || state === "closed";
      if (hardBroken(pc?.connectionState) || hardBroken(pc?.iceConnectionState)) return 1;
      const iceDisc = pc?.connectionState === "disconnected" || pc?.iceConnectionState === "disconnected";
      if (iceDisc) {
        let since = iceDisconnectedAt.get(view);
        if (!since) {
          since = now;
          iceDisconnectedAt.set(view, since);
        }
        if (now - since >= 6000) return 1;
      } else if (!pc || pc.connectionState === "connected" || pc.connectionState === "completed"
          || pc.iceConnectionState === "connected" || pc.iceConnectionState === "completed") {
        iceDisconnectedAt.delete(view);
      }
      const isMediaTransport = view?._transport === "webrtc-media"
        || (typeof view?._transport === "string" && view._transport.startsWith("webrtc-media"));
      if (isMediaTransport) {
        const track = view?.videoEl?.srcObject?.getVideoTracks?.()[0]
          ?? pc?.getReceivers?.().find(receiver => receiver.track?.kind === "video")?.track;
        if (view?.videoEl?.ended || track?.readyState === "ended") return 1;
        const packets = sampleView === view ? (mediaStats?.previous?.packetsReceived ?? -1) : -1;
        if (!track?.muted || view !== activeViewRef) {
          mutedSince = 0;
          mutedPackets = -1;
        } else if (pc?.iceConnectionState === "connected" && track?.readyState !== "ended"
            && packets >= 0 && mutedPackets >= 0 && packets > mutedPackets) {
          mutedSince = now;
          mutedPackets = packets;
        } else if (!mutedSince) {
          mutedSince = now;
          mutedPackets = packets;
        }
        return mutedSince && now - mutedSince >= 10000 ? 1 : 0;
      }
      mutedSince = 0;
      mutedPackets = -1;
      if ((view?._everConnected || connectedView === view)
          && transport?.dataChannels?.video?.readyState === "closed") {
        return 1;
      }
      return 0;
    }
    const tunnelDelays = [1000, 2000, 4000, 8000];
    function showRecovery() {
      const { level, tries, attempt } = reconnect;
      const title = ["", "正在恢复视频画面...", "正在重连远程桌面...", "正在重连隧道..."][level];
      const limit = level === 3 ? tunnelDelays.length : 2;
      showVeil(title, hostName + " · " + (tries + (attempt ? 0 : 1)) + "/" + limit, true);
      document.getElementById("hl-veil-spinner").style.display = "block";
      retryButton.hidden = level !== 3;
      retryButton.disabled = Boolean(attempt);
      retryButton.textContent = "立即重连";
      closeButton.textContent = "断开";
    }
    function beginReconnect(app, level, now) {
      if (reconnect || closingSent || watchdogStopped) return;
      if (level === 1 && (typeof app._relaunchTransport !== "function"
          || (vddState === "active" && cachedDisplays[currentDisplayIdx]?.id === "1000"))) level = 2;
      ++launchEpoch;
      hasLiveFrame = false;
      ignoredView = app.streamView || activeViewRef;
      reconnect = {
        level, tries: 0, at: now + (level === 3 ? tunnelDelays[0] : 0),
        displayId: cachedDisplays[currentDisplayIdx]?.id ?? targetDisplayId,
        privacyRequired: privacyModeActive || defaultPrivacyMode || privacyChanging,
      };
      closeButton.onclick = () => disconnect();
      retryButton.onclick = () => {
        if (!reconnect || reconnect.attempt) return;
        reconnect.at = Date.now();
        scheduleTick(0);
      };
      showRecovery();
      scheduleTick(0);
    }
    async function launchReconnect(app, state, attempt, cards, display) {
      attempt.starting = true;
      const current = () => attemptCurrent(attempt);
      try {
        // The handshake can outlive the host's curtain. Confirm it again for every launch.
        if (state.privacyRequired || privacyModeActive) {
          if (privacyChanging || !await setPrivacyCurtain(app, true, current)) {
            attempt.failed = true;
            return;
          }
        }
        if (!current()) return;
        attempt.launched = true;
        attempt.deadline = Date.now() + 12000;
        if (state.level === 1) {
          await guardedReceiver(app, launchEpoch)._relaunchTransport(app._transportIndex || 0);
          if (current() && viewAttempts.get(app.streamView) !== attempt.id) attempt.failed = true;
        } else if (!launchDisplay(app, cards, display, Date.now())) {
          attempt.failed = true;
        }
      } catch (_) {
        if (current()) attempt.failed = true;
      }
    }
    async function attemptReconnect(app, state, attempt) {
      if (state.level === 1) return launchReconnect(app, state, attempt);
      try {
        const response = await postWindowAction("reprobe_handshake");
        if (!attemptCurrent(attempt)) return;
        if (response?.refused) return disconnect("远程身份验证失败，已断开");
        if (!response?.ok) {
          attempt.failed = true;
          return;
        }
        if (response.screenLocked && isRemoteMac && !isSplitWindow) {
          finishReconnect();
          if (app.state === "streaming" || app.state === "launching") await stopStream(app);
          if (!closingSent) showUnlockVeil(Boolean(response.prelogin));
          return;
        }
        if (response.safePin) {
          safePin = response.safePin;
          pinSubmitted = false;
        }
        if (app.state === "streaming" || app.state === "launching") await stopStream(app);
        if (!attemptCurrent(attempt)) return;
        // A long tunnel outage can outlive the Windows VDD lease. Reprobe
        // does not acquire it, so restore the desktop before choosing a card.
        if (!isRemoteMac && vddState === "active" && response.virtualDisplayActive === false) {
          const mode = computeVddTargetMode(app);
          attempt.deadline = Date.now() + vddDiscoveryTimeout;
          const acquired = await postWindowAction(formatVddEnterAction(mode));
          if (!attemptCurrent(attempt)) return;
          if (acquired?.ok !== true) {
            attempt.failed = true;
            return;
          }
          activeVddMode = mode;
          initialDpiApplied = false;
          pendingVddReexclude = true;
          try { await app.hostListView?._refreshApps?.(nativeHostUuid); } catch (_) {}
          if (!attemptCurrent(attempt)) return;
        }
        attempt.ready = true;
        attempt.readyAt = Date.now();
        attempt.deadline = attempt.readyAt + 12000;
      } catch (_) {
        if (attemptCurrent(attempt)) attempt.failed = true;
      }
    }
    function discardAttempt(app, attempt) {
      ++launchEpoch;
      attempt.failed = true;
      pendingDowngrades.clear();
      cancelFrameProbe();
      app._relaunching = false;
      if (attempt.launched && app.streamView && app.streamView !== ignoredView) {
        attempt.views.add(app.streamView);
      }
      for (const view of attempt.views) {
        retiredViews.add(view);
        if (app.streamView === view) app.streamView = null;
        if (app._standbyView === view) app._standbyView = null;
        try {
          const stopped = view.quit ? view.quit({ silent: true }) : view.destroy?.();
          Promise.resolve(stopped).catch(() => {});
        } catch (_) {}
      }
      if (!closingSent && attempt.launched && app.state === "launching") {
        try { Promise.resolve(guardedReceiver(app, launchEpoch)._abortStreamStartup?.()).catch(() => {}); } catch (_) {}
      }
    }
    function advanceReconnect(app, now, inDisplayList) {
      const state = reconnect;
      const attempt = state.attempt;
      if (attempt) {
        if (attemptCurrent(attempt) && attempt.ready && inDisplayList && !attempt.starting) {
          const cards = queryDisplayCards(app);
          const display = vddState === "active"
            ? findActiveVdd(app, cards, now, now - attempt.readyAt)
            : cards.find(card => card.id === state.displayId);
          if (display) void launchReconnect(app, state, attempt, cards, display);
        } else if (attempt.launched && inDisplayList) attempt.failed = true;
        if (!attempt.failed && now < attempt.deadline) return;
        state.attempt = null;
        discardAttempt(app, attempt);
        if (state.level === 3 && state.tries >= tunnelDelays.length) {
          return void disconnect("重连失败，正在断开");
        }
        if (state.level < 3 && (state.tries >= 2 || (state.level === 1 && !app.streamView && inDisplayList))) {
          state.level++;
          state.tries = 0;
        }
        state.at = now + (state.level === 3 ? tunnelDelays[state.tries] : 350);
        showRecovery();
      }
      if (now < state.at) return;
      state.tries++;
      ignoredView = app.streamView || ignoredView;
      state.attempt = { id: ++nextAttemptId, views: new Set(), deadline: now + 12000 };
      showRecovery();
      void attemptReconnect(app, state, state.attempt);
    }
    function finishReconnect() {
      reconnect = null;
      retryButton.hidden = retryButton.disabled = false;
      retryButton.textContent = "重试";
      retryButton.onclick = () => location.reload();
      closeButton.textContent = "关闭";
      closeButton.onclick = closeRemoteWindow;
    }
    let frameProbe = null;
    function cancelFrameProbe() {
      const probe = frameProbe;
      frameProbe = null;
      if (probe && !probe.rendered) probe.video.cancelVideoFrameCallback?.(probe.handle);
    }
    function hasRenderedFrame(view) {
      const video = view?.videoEl;
      if (frameProbe && (frameProbe.view !== view || frameProbe.video !== video || view?._firstFrameRendered)) {
        cancelFrameProbe();
      }
      if (view?._firstFrameRendered === true) return true;
      if (typeof video?.requestVideoFrameCallback !== "function") return false;
      if (!frameProbe) {
        const probe = frameProbe = { view, video, rendered: false };
        probe.handle = video.requestVideoFrameCallback(() => {
          if (frameProbe !== probe || closingSent || view.videoEl !== video
              || window.__HOMELOOK_APP__?.streamView !== view) return;
          probe.rendered = true;
          scheduleTick(0);
        });
      }
      return frameProbe.rendered;
    }
    function stopWatchdog() {
      watchdogStopped = true;
      clearTimeout(tickTimer);
      cancelFrameProbe();
    }
    function scheduleTick(delay) {
      clearTimeout(tickTimer);
      if (watchdogStopped) return;
      const app = window.__HOMELOOK_APP__;
      const steady = hasLiveFrame && !switchingScreen && !pendingSwitch
        && !app?._relaunching && !app?._standbyView && !app?._standbyLaunching;
      tickTimer = setTimeout(() => {
        try {
          tick();
        } catch (_) {
        } finally {
          scheduleTick();
        }
      }, delay ?? (steady ? 1000 : 150));
    }
    function tick() {
      const now = Date.now();
      const app = window.__HOMELOOK_APP__;
      if (remoteScreenLocked) {
        if (!frameAcknowledged && !reportingFrame) {
          reportingFrame = true;
          void postWindowAction("first_frame").then(result => {
            frameAcknowledged = result?.ok === true;
            reportingFrame = false;
          });
        }
        return;
      }
      const isStreaming = app?.state === "streaming";
      const inDisplayList = app?.state === "host_list" || app?.state === "app_list";
      const streamEndedInDisplayList = inDisplayList && everStreamed && !switchingScreen && !fallbackAttemptAt;
      const view = app?.streamView;
      refreshPermissionBanner(app);
      if (app) installLaunchGuards(app);
      if (view) bindStreamInput(view);
      if (privacyModeActive && !privacyChanging && !reconnect && !streamEndedInDisplayList && now >= nextPrivacyPoll) {
        nextPrivacyPoll = now + 4000;
        const privacySeq = clientPrivacySeq;
        const windowRequest = windowStateRequest;
        void postWindowAction("window_state", { includeCurtain: true }).then(state => {
          applyPrivacyStatus(state, privacySeq);
          if (windowRequest === windowStateRequest) applyWindowState(state);
        });
      }
      if (splitOpen && !openingSplit && now >= nextSplitPoll) {
        nextSplitPoll = now + 1000;
        void refreshSplitStatus();
      }
      if (view && !view._hlClipHooked && typeof view._applyHostClipboard === "function") {
        view._hlClipHooked = true;
        const apply = view._applyHostClipboard.bind(view);
        view._applyHostClipboard = text => {
          if (typeof text === "string" && text) recordClipboardHistory(text);
          void postWindowAction("write_clipboard", { text }).then(res => {
            if (res?.ok !== true) return apply(text);
          }).catch(() => apply(text));
        };
      }
      if (view && !scaledViews.has(view) && typeof view._computeMediaRect === "function") {
        scaledViews.add(view);
        const computeRect = view._computeMediaRect;
        view._computeMediaRect = function(el, ...args) {
          if (displayScale === "fill" || displayScale === "native" || displayScale === "custom") {
            const rect = (el || this._displayEl?.() || this.canvas || this.videoEl)?.getBoundingClientRect?.();
            if (rect) return { left: rect.left, top: rect.top, width: rect.width, height: rect.height };
          }
          return computeRect.call(this, el, ...args);
        };
        view._invalidateMediaRect?.();
      }
      if (pendingSwitch && !app?._standbyLaunching && !app?._standbyView && !app?._relaunching) {
        if (view === pendingSwitch.view) {
          app._lastStreamApp = pendingSwitch.app;
          app._sizeOnVirtualDisplay = pendingSwitch.sizeOnVirtualDisplay;
          currentDisplayIdx = pendingSwitch.index;
          refreshScreenButton();
          showToast("切屏失败");
        }
        pendingSwitch = null;
      }
      const dropped = view ? dropLevel(view, now) : 0;
      if (view?.connected === true) connectedView = view;
      // Metadata and buffered video don't prove that this launch presented a frame.
      const attempt = reconnect?.attempt;
      const eligible = isStreaming && queuedDisplayId === null && view && !dropped && !retiredViews.has(view)
        && (view !== ignoredView || (!reconnect && startedViewEpoch === launchEpoch))
        && (!reconnect || (attemptCurrent(attempt) && attempt.launched && viewAttempts.get(view) === attempt.id))
        && !app._relaunching;
      const wasLive = hasLiveFrame;
      hasLiveFrame = hasRenderedFrame(eligible ? view : null);
      refreshStreamStatusBadge(app);
      settleApply(app, view);
      if (hasLiveFrame) {
        if (!wasLive) focusStreamKeyField();
        if (displayScale === "native" || displayScale === "custom") syncDisplayScaleLayout(view);
        if (!initialDpiApplied && !isRemoteMac && !isSplitWindow) {
          const targetDpi = draftStreamSettings.remote_dpi_scale > 0
            ? draftStreamSettings.remote_dpi_scale
            : (vddState === "active" ? computeAutoWindowsVddDpi(activeVddMode) : 0);
          if (targetDpi > 0) {
            initialDpiApplied = true;
            void applyRemoteDpiScale(targetDpi, true);
          }
        }
        if (pendingVddReexclude && vddState === "active") {
          pendingVddReexclude = false;
          if (privacyModeActive && !privacyChanging) {
            void setPrivacyCurtain(app, true);
          } else if (!privacyModeActive && !usesInprocessVdd) {
            void postWindowAction("exclude_physical").then(res => {
              if (res?.ok === true && res.physical_excluded === true) physicalExcludedActive = true;
            });
          }
        }
        if (pendingDpiReapply) {
          pendingDpiReapply = false;
          if (draftStreamSettings.remote_dpi_scale > 0) {
            void applyRemoteDpiScale(draftStreamSettings.remote_dpi_scale, true);
          }
        }
        if (reconnect) finishReconnect();
        if (!checkedFormats.has(view)) showStreamNotice(launchDowngrades(app, view));
        if (!stunHijackNotified && ctx.stunProxyHijack === true && connectionPath() === "relay") {
          stunHijackNotified = true;
          showToast("检测到代理劫持打洞，当前走公共中继；将 easytier-core 加入代理直连可解锁高速 P2P", 6500);
        }
        void syncMicCapture(app, view);
        if (!frameAcknowledged && !reportingFrame) {
          reportingFrame = true;
          void postWindowAction("first_frame").then(result => {
            frameAcknowledged = result?.ok === true;
            reportingFrame = false;
          });
        }
        everStreamed = true;
        switchingScreen = false;
        fallbackAttemptAt = 0;
        ignoredView = null;
        activeViewRef = view;
        streamViewEnteredAt = now;
        viewConnectedAt = viewGapStartedAt = relaunchStartedAt = reconnectViewCount = 0;
        hideVeil();
        void sampleNetwork(app, view, now);
        if (vddTransition?.displayId && vddTransition.displayId === cachedDisplays[currentDisplayIdx]?.id
            && view !== vddTransition.view) {
          if (vddState === "entering") {
            clearTimeout(vddTransition.timeout);
            vddTransition = null;
            setVddState("active");
            if (!isRemoteMac) {
              const targetDpi = draftStreamSettings.remote_dpi_scale > 0
                ? draftStreamSettings.remote_dpi_scale
                : computeAutoWindowsVddDpi(activeVddMode);
              if (targetDpi > 0) {
                initialDpiApplied = true;
                void applyRemoteDpiScale(targetDpi, true);
              }
            }
            if (privacyModeActive && !privacyChanging) {
              void setPrivacyCurtain(app, true);
            } else if (!privacyModeActive && !usesInprocessVdd && !isRemoteMac) {
              void postWindowAction("exclude_physical").then(res => {
                if (res?.ok === true && res.physical_excluded === true) {
                  physicalExcludedActive = true;
                }
              });
            }
          } else if (vddState === "exiting") {
            void releaseVirtualDisplay();
          }
        }
        if (defaultVddPending) void enterVirtualDisplay(app);
        return;
      }

      const input = document.getElementById("login-pin-input");
      const btn = document.getElementById("btn-login-unlock");
      if (safePin && !pinSubmitted && input && btn && !input.disabled && (!reconnect || reconnect.attempt?.ready)) {
        input.value = safePin;
        input.dispatchEvent(new Event("input", { bubbles: true }));
        input.dispatchEvent(new Event("change", { bubbles: true }));
        if (!btn.disabled) {
          btn.click();
          pinSubmitted = true;
        }
      }
      if (reconnect) {
        advanceReconnect(app, now, inDisplayList);
        return;
      }
      if (everStreamed && !switchingScreen && !fallbackAttemptAt && !pendingSwitch && !app?._relaunching) {
        if (activeViewRef?._takenOver || (streamEndedInDisplayList && activeViewRef?._manualQuitting)) {
          return void disconnect("远控已结束");
        }
        if (streamEndedInDisplayList || app?.state === "login") return beginReconnect(app, 2, now);
        if (isStreaming && dropped) return beginReconnect(app, dropped, now);
        if (isStreaming && !view && !relaunchStartedAt) return beginReconnect(app, 2, now);
      }
      if (queuedDisplayId !== null) {
        if (inDisplayList && !stoppingStream) {
          const cards = queryDisplayCards(app);
          const display = cards.find(card => card.id === queuedDisplayId);
          if (display && launchDisplay(app, cards, display, now, fallbackAttemptAt !== 0)) return;
        }
        if (now - (fallbackAttemptAt || launchAttemptAt) >= launchTimeout) recoverDisplay(app, now);
        return;
      }

      if (isStreaming) {
        if (view !== activeViewRef) {
          activeViewRef = view;
          streamViewEnteredAt = view ? now : 0;
          viewConnectedAt = 0;
          if (view && view !== ignoredView) {
            reconnectViewCount += 1;
            viewGapStartedAt = 0;
          } else if (!view) {
            viewGapStartedAt = now;
          }
        }
        if (view?.connected === true) {
          if (!viewConnectedAt) viewConnectedAt = now;
          if (reconnectViewCount > 7 || now - viewConnectedAt >= firstFrameWait) recoverDisplay(app, now);
        } else if (view) {
          if (reconnectViewCount > 7 || now - streamViewEnteredAt >= connectTimeout) recoverDisplay(app, now);
        } else {
          if (!viewGapStartedAt) viewGapStartedAt = now;
          const gapStart = Math.max(viewGapStartedAt || now, relaunchStartedAt || 0);
          if (reconnectViewCount > 6 || now - gapStart >= connectTimeout) recoverDisplay(app, now);
        }
        return;
      }

      if (inDisplayList) {
        if (launchAttemptAt) {
          const listWait = launchFailure ? 0 : (switchingScreen || fallbackAttemptAt ? launchTimeout : 6000);
          if (now - (fallbackAttemptAt || launchAttemptAt) >= listWait) recoverDisplay(app, now);
          return;
        }
        if (!displayListEnteredAt) displayListEnteredAt = now;
        const elapsed = now - displayListEnteredAt;
        const cards = queryDisplayCards(app);
        const physicals = physicalDisplaysOf(cards);
        let display;
        if (isSplitWindow) {
          display = physicals.find(card => card.id === targetDisplayId);
        } else if (vddState === "active") {
          if (alignInitialMacDisplay(app)) return;
          display = findActiveVdd(app, cards, now, elapsed);
          if (!display && elapsed < 6000) return;
          if (!display) {
            display = cards.find(card => card.virtual && card.id !== "1000") || physicals[0];
          }
        } else {
          display = physicals[0] || (!defaultPrivacyMode && cards[0]);
        }
        if (display && defaultPrivacyMode && !privacyModeActive) {
          if (!privacyChanging) {
            void setPrivacyCurtain(app, true).then(ok => {
              if (closingSent) return;
              if (ok) {
                scheduleTick(0);
              } else {
                stopWatchdog();
                document.getElementById("hl-btn-retry").hidden = true;
                showVeil("无法开启隐私屏", "物理屏幕隐私保护未确认，已停止自动发起串流", true);
              }
            });
          }
          return;
        }
        if (display && launchDisplay(app, cards, display, now)) return;
        if (elapsed >= 15000) {
          stopWatchdog();
          const hint = defaultPrivacyMode ? "请确认被控端已连接物理显示器" : "请确认被控端已连接显示器或已启用虚拟屏";
          showVeil("未检测到可用桌面显示器", hint, true);
        }
        return;
      }

      const attemptExpired = launchAttemptAt > 0 && now - (fallbackAttemptAt || launchAttemptAt) >= launchTimeout;
      if (app?.state === "launching" && attemptExpired) {
        recoverDisplay(app, now);
      } else if (!launchAttemptAt && now >= bootstrapDeadline && !input?.disabled) {
        stopWatchdog();
        showVeil("连接远程桌面超时", "请检查被控端的连接状态后重试", true);
      }
    }

    onSplitFailure = () => {
      stopWatchdog();
      document.getElementById("hl-btn-retry").hidden = true;
      showVeil("无法开启分屏", "被控端当前仅允许单路画面，无法开启分屏", true);
    };
    if (splitFailed) onSplitFailure();
    else {
      if (remoteScreenLocked) {
        showUnlockVeil(remotePrelogin);
        if (!frameAcknowledged && !reportingFrame) {
          reportingFrame = true;
          void postWindowAction("first_frame").then(result => {
            frameAcknowledged = result?.ok === true;
            reportingFrame = false;
          });
        }
      }
      void syncWindowState();
      scheduleTick();
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initShell, { once: true });
  } else {
    initShell();
  }
})();