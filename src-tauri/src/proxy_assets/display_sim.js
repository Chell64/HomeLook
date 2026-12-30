const assert = require("node:assert/strict");
const vm = require("node:vm");
const ordinaryApps = [
  { id: "10", name: "Desktop Manager", art: "none" },
  { id: "11", name: "Desktop Manager", art: "image" },
  { id: "12", name: "Another App", art: "loading" },
  { id: "13", name: "Virtual Desktop Utility", art: "host" }
];
const physical = { id: "1", name: "Primary Monitor", art: "host" };
const secondPhysical = { id: "3", name: "Secondary Monitor", art: "host" };
const virtual = { id: "2", name: "VirtualDisplay", art: "host" };
const cards = [...ordinaryApps, virtual, physical];
const models = [
  { id: 13, device: true, isHostApp: true },
  { id: 1, device: true },
  { id: 2, device: true },
  { id: 3, device: true }
];

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function setup({
  state = "app_list", hostUuid, appCards = cards, hostCards = cards,
  apps = models, launch, search = "", context = {}, appBindings = {},
  storage = new Map([["mw-streaming-settings", '{"others_off":true}']]), onAction, onTransfer
} = {}) {
  const nativeHost = "moonlightweb-native-host";
  const launches = [], actions = [], stopped = [], keepaliveActions = [];
  let now = 1;
  let nextTimer = 0;
  let mockPrivacyGen = 0;
  let mockCurtainActive = false;
  const timers = new Map();
  const listeners = new Map();
  const requests = [];
  const delays = [];
  const elements = new Map();
  const sessionStore = new Map();
  let reloads = 0;
  function defaultAction({ action, enabled, excludePhysical, includeCurtain }) {
    if (action === "window_state" && includeCurtain) {
      return { ok: true, curtainActive: mockCurtainActive, curtainDesired: mockCurtainActive };
    }
    if (action !== "set_privacy_curtain") return { ok: true };
    if (enabled) {
      assert.equal(typeof excludePhysical, "boolean");
      mockPrivacyGen++;
    }
    mockCurtainActive = enabled;
    return { ok: true, curtainActive: enabled, curtainDesired: enabled, privacyGen: enabled ? mockPrivacyGen : 0 };
  }
  function element() {
    return {
      style: {}, disabled: false, value: "", innerHTML: "", attributes: new Map(), children: [],
      listeners: new Map(),
      addEventListener(name, fn) {
        const list = this.listeners.get(name) || [];
        list.push(fn);
        this.listeners.set(name, list);
      },
      appendChild(child) { this.children.push(child); return child; },
      replaceChildren(...nodes) { this.children = nodes; },
      dispatchEvent() {},
      get max() { return this.attributes.get("max") ?? ""; },
      setAttribute(name, value) { this.attributes.set(name, value); },
      focus() { this.focused = true; },
      blur() { this.focused = false; },
      reportValidity() { return true; },
      classList: {
        names: new Set(),
        add(name) { this.names.add(name); },
        remove(name) { this.names.delete(name); },
        contains(name) { return this.names.has(name); },
        toggle(name, enabled) { enabled ? this.add(name) : this.remove(name); }
      }
    };
  }
  function select(list) {
    return list.map(card => ({
      get isConnected() { return card.isConnected !== false; },
      closest: () => card.host ? { getAttribute: () => card.host } : null,
      getAttribute: key => key === "data-app-id" ? card.id : null,
      querySelector(selector) {
        if (selector === ".app-card-name") return { textContent: card.name };
        if (selector === ".app-card-image img" && ["image", "loading"].includes(card.art)) return {};
        if (selector === ".app-card-image--host" && ["host", "loading"].includes(card.art)) return {};
        return null;
      },
      click() {
        launches.push(card.id);
        void app.launchApp(card.id);
      }
    }));
  }
  const app = {
    state, streamView: null, _nav: { mainState: { hostUuid } },
    init() {},
    hostListView: {
      appsByHost: { [nativeHost]: { apps } },
      clearLaunching() { stopped.push("clear"); }
    },
    transition(state) { this.state = state; },
    async launchApp(hostOrId, model) {
      const id = model ? String(model.id) : hostOrId;
      if (model) launches.push(id);
      this.transition("launching");
      this._startupAborted = false;
      try {
        if (launch) await launch(this, id, hostOrId, model);
      } catch (_) {
        this.hostListView?.clearLaunching();
        this.transition("app_list");
        this.streamView = null;
      }
    },
    async _doRelaunchTransport(next) {
      this.streamView = null;
      const view = await next;
      if (!this._startupAborted) this._startStreamView(view);
    },
    _startStreamView(view) {
      this.streamView = view;
      this.transition("streaming");
    },
    async _abortStreamStartup() {
      stopped.push("abort");
      this._startupAborted = true;
      this.streamView = null;
      this.state = "app_list";
    }
  };
  const window = {
    __HOMELOOK_APP__: app,
    devicePixelRatio: 1,
    matchMedia(query) {
      return { addEventListener: (_, fn) => listeners.set(query, fn) };
    },
    addEventListener: (name, fn) => listeners.set(name, fn)
  };
  window.top = window;
  const initScript = initTemplate.replace(defaultContext, () => JSON.stringify({
    ...JSON.parse(defaultContext), ...context
  }));
  const body = element();
  body.appendChild = node => {
    elements.set(node.id, node);
    for (const match of node.innerHTML.matchAll(/<[^>]+ id="([^"]+)"[^>]*>/g)) {
      const el = element();
      el.hidden = /\shidden[\s>]/.test(match[0]);
      for (const [, name, value] of match[0].matchAll(/([\w-]+)="([^"]*)"/g)) el.setAttribute(name, value);
      elements.set(match[1], el);
    }
  };
  const sandbox = vm.createContext({
    ...appBindings, MoonlightApp: app, window, URLSearchParams,
    devicePixelSize: () => ({ width: 1920, height: 1200 }),
    location: { origin: "http://localhost:49200", search, reload() { reloads++; } },
    sessionStorage: {
      getItem: key => sessionStore.get(key) ?? null,
      setItem: (key, value) => sessionStore.set(key, value),
      removeItem: key => sessionStore.delete(key),
    },
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key),
    },
    document: {
      getElementById: id => elements.get(id) || null,
      readyState: "complete",
      createElement: element,
      body,
      querySelectorAll(selector) {
        assert.ok(selector.endsWith(" .app-card:not(.app-card--off)"));
        if (selector.startsWith("#view-apps ")) return select(appCards);
        if (selector.startsWith("#main-content .apps-grid ")) return [];
        if (selector.startsWith('#view-hosts .host-card[data-uuid="moonlightweb-native-host"] ')) {
          return select(hostCards);
        }
        throw new Error("unscoped display query: " + selector);
      }
    },
    Date: { now: () => now },
    Event: class {},
    setTimeout(fn, ms) {
      delays.push(ms);
      timers.set(++nextTimer, { at: now + ms, fn });
      return nextTimer;
    },
    clearTimeout(id) { timers.delete(id); },
    fetch(url, opts) {
      if (url !== "/__homelook__/window") {
        actions.push(url);
        if (onTransfer) return Promise.resolve(onTransfer(url, opts));
        return Promise.resolve({ ok: false });
      }
      const data = JSON.parse(opts.body);
      actions.push(data.action);
      if (opts.keepalive) keepaliveActions.push(data.action);
      requests.push(data);
      return Promise.resolve({ json: async () => onAction?.(data, now) ?? defaultAction(data) });
    }
  });
  vm.runInContext(initScript, sandbox);
  vm.runInContext(appScript, sandbox);

  return {
    app, window, body, launches, actions, requests, delays, elements, element, stopped, storage, sessionStore, keepaliveActions,
    reloads: () => reloads,
    fullscreen: () => sandbox.__HOMELOOK_FULLSCREEN__,
    resize: () => listeners.get("resize")(),
    emit: (name, event) => listeners.get(name)(event),
    changePixelRatio(ratio) {
      const query = "(resolution: " + window.devicePixelRatio + "dppx)";
      window.devicePixelRatio = ratio;
      listeners.get(query)();
    },
    configure: backend => window.__HOMELOOK_CONFIGURE_BACKEND__(backend),
    view(transport, connected = false) {
      return { transport, connected, async quit() { stopped.push("quit"); } };
    },
    hidden() { return elements.get("homelook-veil").classList.names.has("is-hidden"); },
    runTo: async time => {
      for (;;) {
        const [id, timer] = [...timers].sort((a, b) => a[1].at - b[1].at)[0] ?? [];
        if (!timer || timer.at > time) break;
        timers.delete(id);
        now = timer.at;
        timer.fn();
        // Drain asynchronous fetch, quit/abort and relaunch callbacks between polls.
        await new Promise(setImmediate);
      }
      now = time;
    }
  };
}

async function run() {
  const foreignCard = { id: "14", name: "Foreign display", art: "host", host: "another-host" };
  const sim = setup({
    appCards: [foreignCard, ...cards],
    hostCards: [{ id: "9", name: "Hidden display", art: "host" }]
  });
  await sim.runTo(300);
  assert.deepEqual(sim.launches, ["1"]);

  // Rung zero connects at 2s and its 25s no-video watchdog fires at 27s.
  const first = sim.view("webrtc-dc-udp");
  sim.app._startStreamView(first);
  await sim.runTo(2000);
  first.connected = true;
  await sim.runTo(27000);
  const firstGap = deferred();
  const retry = sim.app._doRelaunchTransport(firstGap.promise);
  assert.equal(sim.app.streamView, null);
  await sim.runTo(29000);
  firstGap.resolve(sim.view("webrtc-dc-udp"));
  await retry;
  // Leave time for the poll to observe each failed view, including rung zero's retry.
  for (const [time, transport] of [
    [30500, "webrtc-dc-tcp"],
    [32000, "webrtc-media-udp"],
    [33500, "webrtc-media-tcp"],
    [35000, "wss"]
  ]) {
    await sim.runTo(time);
    await sim.app._doRelaunchTransport(sim.view(transport));
  }
  const wss = sim.app.streamView;
  assert.equal(wss.connected, false);
  await sim.runTo(54000);
  wss.connected = true;
  await sim.runTo(76000);
  assert.equal(sim.hidden(), false);
  assert.ok(!sim.actions.includes("first_frame"));
  wss._firstFrameRendered = true;
  await sim.runTo(76200);
  assert.equal(sim.hidden(), true);
  assert.deepEqual(sim.stopped, []);
  assert.deepEqual(sim.launches, ["1"]);
  sim.app.state = "app_list";
  await sim.runTo(77400);
  assert.deepEqual(sim.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  assert.equal(sim.hidden(), false);

  const noModels = setup({ state: "host_list", apps: [], hostCards: [...ordinaryApps.slice(0, 3), virtual, physical] });
  await noModels.runTo(300);
  assert.deepEqual(noModels.launches, ["1"]);
  const otherHost = setup({ hostUuid: "another-host" });
  await otherHost.runTo(300);
  assert.deepEqual(otherHost.launches, []);

  // A stale catch cannot clear the new view after a timed-out /start.
  const late = deferred();
  const fallback = setup({
    appCards: [...cards, secondPhysical],
    launch: (app, id) => id === "1" ? late.promise : app._startStreamView({ connected: true })
  });
  await fallback.runTo(25000);
  assert.deepEqual(fallback.launches, ["1"]);
  assert.equal(fallback.app.pendingDisplayId, undefined);
  await fallback.runTo(31000);
  assert.deepEqual(fallback.launches, ["1", "3"]);
  late.reject(new Error("late /start rejection"));
  await fallback.runTo(33000);
  assert.equal(fallback.app.state, "streaming");
  assert.deepEqual(fallback.stopped, ["abort"]);
  fallback.app.streamView.videoEl = { readyState: 2, videoWidth: 1920, videoHeight: 1080, paused: false };
  fallback.app.streamView._firstFrameRendered = true;
  await fallback.runTo(33200);
  assert.equal(fallback.hidden(), true);

  // An active transport gap may stall after a frame was already rendered.
  const afterLive = setup({ appCards: [...cards, secondPhysical] });
  await afterLive.runTo(300);
  afterLive.app._startStreamView({ _firstFrameRendered: true });
  await afterLive.runTo(700);
  const lateTransport = deferred();
  const stalled = afterLive.app._doRelaunchTransport(lateTransport.promise);
  await afterLive.runTo(25000);
  assert.deepEqual(afterLive.launches, ["1"]);
  await afterLive.runTo(27000);
  assert.deepEqual(afterLive.launches, ["1", "1"]);
  assert.deepEqual(afterLive.stopped, ["abort"]);
  lateTransport.resolve(afterLive.view("wss", true));
  await stalled;
  assert.equal(afterLive.app.streamView, null);

  const physicalOnlyRecovery = setup();
  await physicalOnlyRecovery.runTo(31000);
  assert.deepEqual(physicalOnlyRecovery.launches, ["1"]);
  assert.equal(physicalOnlyRecovery.elements.get("hl-veil-actions").style.display, "flex");

  const switchScreen = setup({ appCards: [...cards, secondPhysical] });
  await switchScreen.runTo(300);
  const live = switchScreen.view("wss");
  live._firstFrameRendered = true;
  switchScreen.app._startStreamView(live);
  await switchScreen.runTo(600);
  assert.equal(switchScreen.elements.get("hl-cap-screen").style.display, "inline-flex");
  assert.equal(switchScreen.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  await switchScreen.elements.get("hl-cap-screen").onclick();
  await switchScreen.runTo(1300);
  assert.deepEqual(switchScreen.launches, ["1", "3"]);
  assert.deepEqual(switchScreen.stopped, ["quit", "abort"]);
  await switchScreen.runTo(25100);
  assert.equal(switchScreen.elements.get("hl-veil-actions").style.display, "none");
  await switchScreen.runTo(31500);
  assert.deepEqual(switchScreen.launches, ["1", "3", "1"]);
  await switchScreen.runTo(62000);
  assert.equal(switchScreen.elements.get("hl-veil-actions").style.display, "flex");

  // Single physical display + virtual display must never enable screen switch or split.
  const singlePhys = setup({ appCards: cards, hostCards: cards });
  await singlePhys.runTo(300);
  assert.equal(singlePhys.elements.get("hl-cap-screen").style.display, "none");
  assert.equal(singlePhys.elements.get("hl-cap-split").style.display, "none");

  const pin = setup({ state: "login" });
  const input = pin.element();
  const unlock = pin.element();
  let submissions = 0;
  unlock.click = () => { submissions++; input.disabled = true; };
  pin.elements.set("login-pin-input", input);
  pin.elements.set("btn-login-unlock", unlock);
  unlock.disabled = true;
  await pin.runTo(400);
  assert.equal(submissions, 0);
  unlock.disabled = false;
  await pin.runTo(32000);
  assert.equal(submissions, 1);
  assert.equal(input.value, "123456");
  assert.equal(pin.elements.get("hl-veil-actions").style.display, undefined);

  const fastCards = [physical, secondPhysical, { ...virtual, id: "1000" }];
  const fast = setup({
    appCards: fastCards, hostCards: fastCards,
    apps: [...models, { id: 1000, device: { display: "virtual" } }]
  });
  await fast.runTo(300);
  const oldView = { _firstFrameRendered: true };
  fast.app._startStreamView(oldView);
  fast.app._transportIndex = 2;
  const switches = [];
  fast.app._seamlessRelaunch = function(index) {
    switches.push(["seamless", index, this._lastStreamApp.id]);
    this._standbyView = { _firstFrameRendered: true };
  };
  fast.app._promoteStandby = function() {
    this.streamView = this._standbyView;
    this._standbyView = null;
  };
  fast.app._relaunchTransport = function(index) {
    switches.push(["in-place", index, this._lastStreamApp.id, this._lastStreamingSettings.others_off]);
    this._startStreamView({ _firstFrameRendered: true });
  };
  fast.app._lastStreamingSettings = {};
  await fast.runTo(600);
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches, [["seamless", 2, 3]]);
  assert.equal(fast.app.streamView, oldView);
  assert.equal(fast.hidden(), true);
  fast.app._promoteStandby();
  await fast.runTo(800);
  fast.app._dualSupported = false;
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 1, false]);
  await fast.runTo(1000);

  assert.equal(fast.app._sizeOnVirtualDisplay, false);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  assert.deepEqual(fast.stopped, []);

  await fast.elements.get("hl-cap-privacy").onclick();
  fast.app._dualSupported = true;
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 3, false]);
  await fast.runTo(1200);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (2/2)");
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 1, false]);
  await fast.runTo(1400);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  assert.equal(fast.elements.get("hl-cap-privacy").classList.contains("is-active"), true);

  const splitStorage = new Map([["mw-streaming-settings", '{"others_off":true,"stream_bitrate":60000,"quality_preset":"original"}']]);
  const split = setup({
    appCards: [...cards, secondPhysical], search: "?hl_display=3&hl_slot=1", storage: splitStorage,
    context: { route: "relay", moonlightSettings: customCbrSettings,
      rawStreamSettings: { quality_preset: "custom", bitrate_mbps: 100 } }
  });
  await split.runTo(300);
  assert.deepEqual(split.launches, ["3"]);
  assert.deepEqual(JSON.parse(splitStorage.get("mw-streaming-settings")),
    { ...customCbrSettings, others_off: true, quality_preset: "custom",
      mic_chosen: false, mic_enabled: false, mic: false, gamepad_enabled: true });
  assert.equal(split.elements.get("hl-cap-privacy").hidden, true);
  const quit = [], splitLaunch = [];
  const slot1 = { session_slot: 1, quit_ticket: "second" };
  const backend = {
    clientUniqueIdForSlot: slot => "id-" + slot,
    quitBeaconBodies: host => host === "native"
      ? [null, {}, { session_slot: 0, quit_ticket: "primary" }, slot1] : [{}],
    quitApp: async (_, data) => quit.push(data),
    launchApp: async (_, id, data) => {
      splitLaunch.push([id, data]);
      return { status: id === "3" ? "streaming" : "dual_unavailable" };
    }
  };
  split.configure(backend);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("native")), [slot1]);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("other")), []);
  await backend.quitApp("native", { session_slot: 0 });
  assert.equal(quit[0].session_slot, 1);
  assert.equal(quit[0].client_uniqueid, "id-1");
  await backend.launchApp("native", "3", { others_off: true, session_slot: 0 });
  assert.equal(splitLaunch[0][1].session_slot, 1);
  assert.equal(splitLaunch[0][1].standby, true);
  assert.equal(splitLaunch[0][1].others_off, false);
  split.elements.get("hl-cap-host").onclick();
  assert.equal(split.elements.get("hl-sp-quality").value, "custom");
  assert.equal(split.elements.get("hl-sp-bitrate").value, "100");
  for (const [request, expected] of [
    [{ stream_bitrate: 100000, stream_bitrate_auto: false }, 100000],
    [{ stream_bitrate: 60000, quality_preset: "original", stream_bitrate_auto: false }, 5000],
    [{ stream_bitrate: 60000, quality_preset: "original", stream_bitrate_auto: true }, 60000],
  ]) {
    await backend.launchApp("native", "3", request);
    assert.equal(splitLaunch.at(-1)[1].stream_bitrate, expected);
  }
  await backend.launchApp("native", "1");
  assert.deepEqual(split.actions, ["window_state", "split_failed"]);
  assert.equal(split.elements.get("hl-veil-sub").textContent, "被控端当前仅允许单路画面，无法开启分屏");
  assert.deepEqual(Array.from(backend.quitBeaconBodies("native")), []);

  let splitOpen = false;
  const open = deferred();
  const controller = setup({
    appCards: [...cards, secondPhysical],
    onAction({ action }) {
      if (action === "split_status") return { ok: true, open: splitOpen };
      if (action === "open_split") return open.promise;
    }
  });
  await controller.runTo(300);
  controller.app._startStreamView({ _firstFrameRendered: true });
  await controller.runTo(600);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(controller.elements.get("hl-toast").textContent, "已开启隐私屏保护");
  const opening = controller.elements.get("hl-cap-split").onclick();
  await new Promise(setImmediate);
  assert.equal(controller.requests.find(r => r.action === "open_split").display_id, "3");
  splitOpen = true;
  open.resolve({ ok: true });
  await opening;
  const primarySettings = [];
  const primaryBackend = {
    launchApp: async (_, __, settings) => primarySettings.push(settings),
    clientUniqueIdForSlot: slot => "primary-" + slot
  };
  controller.configure(primaryBackend);
  await primaryBackend.launchApp("native", "1");
  assert.equal(primarySettings[0].session_slot, 0);
  assert.equal(primarySettings[0].standby, true);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(controller.elements.get("hl-toast").textContent, "已关闭隐私屏");
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, false);
  splitOpen = false;
  await primaryBackend.launchApp("native", "1");
  assert.equal(primarySettings[1].standby, undefined);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, false);

  const mac = setup({ context: { remoteOs: "macos", inputPermissionOk: false } });
  assert.equal(mac.elements.get("hl-perm-banner").hidden, false);
  assert.equal(mac.elements.get("hl-cap-cad").hidden, true);
  mac.app.hostListView.hosts = [{ uuid: "moonlightweb-native-host", nativeDisplay: { input_permission: true } }];
  await mac.runTo(300);
  assert.equal(mac.elements.get("hl-perm-banner").hidden, true);
}

async function checkDisplayDetection() {
  const nativeHost = "moonlightweb-native-host";
  const virtualCard = { id: "1000", name: "HomeLook", art: "none" };
  const virtualModel = { id: 1000, name: "HomeLook" };
  const physicalModel = { id: 1, name: "Display 1", device: { display: "external" } };
  const launcher = { id: 13, name: "Virtual Desktop Utility", device: { screen: "primary" } };

  const ordinaryHeadless = setup({ appCards: [virtualCard], hostCards: [virtualCard], apps: [virtualModel] });
  await ordinaryHeadless.runTo(300);
  assert.deepEqual(ordinaryHeadless.launches, ["1000"]);

  const privateHeadless = setup({
    context: { defaultPrivacyMode: true }, appCards: [virtualCard], hostCards: [virtualCard], apps: [virtualModel]
  });
  await privateHeadless.runTo(15500);
  assert.deepEqual(privateHeadless.launches, []);
  assert.deepEqual(privateHeadless.actions, ["window_state"]);
  assert.equal(privateHeadless.elements.get("hl-veil-sub").textContent, "请确认被控端已连接物理显示器");

  const host = { uuid: nativeHost };
  const offDisplay = { id: 3, name: "Display 2", device: { off: true } };
  const freshModels = setup({
    appCards: [virtualCard, ordinaryApps[3], secondPhysical], hostCards: [],
    apps: [physicalModel, offDisplay, launcher],
    launch(app, id, launchHost, model) {
      assert.equal(launchHost, host);
      assert.equal(model, physicalModel);
      app._startStreamView({ _firstFrameRendered: true });
    }
  });
  freshModels.app._selectedHost = host;
  await freshModels.runTo(600);
  assert.deepEqual(freshModels.launches, ["1"]);
  assert.equal(freshModels.elements.get("hl-cap-screen").style.display, "none");
}

async function checkCurtainPrivacy() {
  const nativeHost = "moonlightweb-native-host";
  const virtualCard = { id: "1000", name: "VDD by MTT", art: "host" };
  const physicalModel = { id: 1, name: "Display 1", device: true };
  const virtualModel = { id: 1000, name: "VDD by MTT", device: { display: "virtual" } };
  const opening = deferred();
  const launches = [];
  const startup = setup({
    context: { defaultPrivacyMode: true, virtualDisplayReady: true },
    appCards: [{ ...physical, name: "Display 1" }, virtualCard],
    hostCards: [virtualCard],
    apps: [physicalModel, virtualModel],
    onAction: ({ action }) => action === "set_privacy_curtain" ? opening.promise : undefined,
    launch(app, id) {
      app._lastStreamApp = physicalModel;
      app._startStreamView({ _firstFrameRendered: true });
      return backend.launchApp("native", id, { others_off: true });
    }
  });
  const backend = { launchApp: (_, id, settings) => launches.push([id, settings.others_off]) };
  startup.configure(backend);
  startup.app.hostListView.appsByHost[nativeHost].fromCache = true;
  await startup.runTo(151);
  assert.deepEqual(startup.launches, []);
  assert.deepEqual(startup.requests[1], { action: "set_privacy_curtain", enabled: true, excludePhysical: false });
  assert.equal(startup.elements.get("hl-crt-fx").classList.contains("is-playing"), true);
  opening.resolve({ ok: true, curtainActive: true, privacyGen: 5 });
  await new Promise(setImmediate);
  await startup.runTo(300);
  assert.deepEqual(startup.launches, ["1"]);
  assert.deepEqual(launches, [["1", false]]);
  assert.equal(startup.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "true");
  assert.equal(JSON.parse(startup.storage.get("mw-streaming-settings")).others_off, false);
  assert.deepEqual(startup.actions, ["window_state", "set_privacy_curtain"]);

  const noVdd = setup({ context: { defaultPrivacyMode: true, virtualDisplayReady: true }, appCards: [physical] });
  await noVdd.runTo(151);
  assert.deepEqual(noVdd.launches, ["1"]);
  assert.deepEqual(noVdd.actions, ["window_state", "set_privacy_curtain"]);

  const manual = setup({
    appCards: [physical, secondPhysical, virtualCard], apps: [...models, virtualModel],
    launch(app) {
      app._lastStreamApp = physicalModel;
      app._lastStreamingSettings = { others_off: true };
      app._sizeOnVirtualDisplay = false;
      app._startStreamView({ _firstFrameRendered: true });
    }
  });
  await manual.runTo(300);
  const view = manual.app.streamView;
  manual.app._relaunchTransport = () => assert.fail("privacy changed the stream");
  const button = manual.elements.get("hl-cap-privacy");
  await button.onclick();
  assert.equal(button.classList.contains("is-active"), true);
  assert.equal(manual.elements.get("hl-toast").textContent, "已开启隐私屏保护");
  assert.equal(manual.elements.get("hl-cap-screen").style.display, "inline-flex");
  assert.equal(manual.elements.get("hl-cap-split").style.display, "inline-flex");
  await manual.runTo(5000);
  await button.onclick();
  assert.equal(button.classList.contains("is-active"), false);
  assert.equal(manual.elements.get("hl-toast").textContent, "已关闭隐私屏");
  assert.equal(manual.app.streamView, view);
  assert.equal(manual.app._lastStreamApp, physicalModel);
  assert.equal(manual.app._sizeOnVirtualDisplay, false);
  assert.equal(manual.app._lastStreamingSettings.others_off, false);
  assert.deepEqual(manual.launches, ["1"]);
  assert.deepEqual(manual.requests, [
    { action: "window_state" },
    { action: "set_privacy_curtain", enabled: true, excludePhysical: false },
    { action: "first_frame" },
    { action: "window_state", includeCurtain: true },
    { action: "set_privacy_curtain", enabled: false, privacyGen: 1 }
  ]);
  assert.deepEqual(manual.actions, manual.requests.map(request => request.action));

  const fallback = setup({
    context: { defaultPrivacyMode: true },
    appCards: [physical, secondPhysical, virtualCard], apps: [...models, virtualModel],
    launch(app, id) {
      if (id === "3") app._startStreamView({ _firstFrameRendered: true });
    }
  });
  await fallback.runTo(31000);
  assert.deepEqual(fallback.launches, ["1", "3"]);
}

async function checkVirtualDisplay() {
  const nativeHost = "moonlightweb-native-host";
  const builtIn = { id: 1000, name: "MoonlightWeb Virtual Display", isMadeForStream: true };
  const owned = { ...builtIn, device: { key: "moonlightweb-virtual-display", gpu: "Test GPU" } };
  const gameViewer = { id: 6, name: "GameViewer Virtual Display" };
  const mtt = { id: 7, name: "VDD by MTT", device: { model: "VDD by MTT" } };
  const enterAction = "vdd_enter:3024x1964@240";
  const failureToast = "虚拟屏启动超时，已保留物理屏";
  const retryToast = "虚拟屏退出未确认，请点击重试";
  const vddActions = sim => sim.actions.filter(action => action.startsWith("vdd_"));

  function streaming({
    context, search, onAction, existingDisplays = [gameViewer], discoveredDisplay = mtt, frameReady = () => true
  } = {}) {
    const apps = [models[1], models[3], builtIn, ...existingDisplays];
    const sim = setup({
      context: { virtualDisplayReady: true, controllerOs: "macos", ...context }, search, onAction,
      appCards: [physical, secondPhysical], hostCards: [physical, secondPhysical], apps,
      launch(app, id) {
        app._lastStreamHost = { uuid: nativeHost };
        app._lastStreamApp = apps.find(model => String(model.id) === id);
        app._lastStreamingSettings = { stream_fps: 240 };
        // This VDD-only mock starts the view without the backend launch wrapper.
        if (context?.usingPublicRelay) app._lastStreamingSettings.stream_bitrate = 3400;
        app._startStreamView({ _firstFrameRendered: true });
      }
    });
    const switches = [];
    let refreshes = 0;
    let redraws = 0;
    sim.window.innerWidth = 1512;
    sim.window.innerHeight = 982;
    sim.changePixelRatio(2);
    sim.app._onClientScreenChanged = () => assert.fail("viewport changes relaunched an enabled VDD");
    sim.app.hostListView._refreshApps = async uuid => {
      assert.equal(uuid, nativeHost);
      const refreshed = { apps: discoveredDisplay && ++refreshes > 1
        ? [...apps.filter(model => model.id !== discoveredDisplay.id), discoveredDisplay] : apps };
      sim.app.hostListView.appsByHost[uuid] = refreshed;
      return refreshed;
    };
    sim.app._dualSupported = false;
    sim.app._relaunchTransport = function() {
      const id = this._lastStreamApp.id;
      switches.push(id);
      this._startStreamView({
        _firstFrameRendered: frameReady(id), _invalidateMediaRect: () => redraws++
      });
    };
    return { ...sim, switches, redraws: () => redraws, button: sim.elements.get("hl-cap-vdd") };
  }

  for (const options of [
    { context: { virtualDisplayReady: false, defaultVirtualDisplay: true } },
    { context: { defaultVirtualDisplay: true }, search: "?hl_display=3&hl_slot=1" }
  ]) {
    const hidden = streaming(options);
    assert.equal(hidden.button.style.display, "none");
    await hidden.runTo(2000);
    assert.deepEqual(vddActions(hidden), []);
  }

  let physicalFrameReady = true;
  const headless = setup({
    context: { virtualDisplayReady: true, virtualDisplayActive: true, defaultVirtualDisplay: true },
    appCards: [], hostCards: [], apps: [owned, gameViewer, mtt],
    launch: app => app._startStreamView({ _firstFrameRendered: true })
  });
  headless.app._selectedHost = { uuid: nativeHost };
  await headless.runTo(2500);
  assert.deepEqual(headless.launches, ["7"]);
  assert.equal(headless.elements.get("hl-cap-vdd").attributes.get("aria-pressed"), "true");
  assert.deepEqual(vddActions(headless), []);
  headless.emit("beforeunload");
  headless.emit("pagehide");
  assert.deepEqual(vddActions(headless), ["vdd_exit"]);

  // Pre-acquired default VDD with physical monitors present must refresh and launch MTT directly.
  let preAcquiredRefreshes = 0;
  const preAcquiredWithPhysical = setup({
    context: { virtualDisplayReady: true, virtualDisplayActive: true, defaultVirtualDisplay: true },
    appCards: [physical, secondPhysical], hostCards: [physical, secondPhysical],
    apps: [models[1], models[3], owned, gameViewer],
    launch: app => app._startStreamView({ _firstFrameRendered: true })
  });
  preAcquiredWithPhysical.app._selectedHost = { uuid: nativeHost };
  preAcquiredWithPhysical.app.hostListView._refreshApps = async uuid => {
    assert.equal(uuid, nativeHost);
    const refreshed = { apps: ++preAcquiredRefreshes >= 2 ? [models[1], models[3], owned, gameViewer, mtt] : [models[1], models[3], owned, gameViewer] };
    preAcquiredWithPhysical.app.hostListView.appsByHost[uuid] = refreshed;
    return refreshed;
  };
  await preAcquiredWithPhysical.runTo(1500);
  assert.deepEqual(preAcquiredWithPhysical.launches, ["7"]);
  assert.deepEqual(vddActions(preAcquiredWithPhysical), []);

  // A reprobe can report a lost lease after a long outage. Reacquire at
  // relay size and follow the new monitor ID, even when 1000 is listed first.
  const reconnectVdd = setup({
    context: { virtualDisplayReady: true, virtualDisplayActive: true, defaultVirtualDisplay: true,
      route: { path: "relay" }, usingPublicRelay: true },
    appCards: [], hostCards: [], apps: [models[1], owned, mtt],
    onAction: ({ action }) => action === "reprobe_handshake"
      ? { ok: true, virtualDisplayActive: false } : undefined,
    launch: app => app._startStreamView({ _firstFrameRendered: true })
  });
  reconnectVdd.app._selectedHost = { uuid: nativeHost };
  await reconnectVdd.runTo(500);
  reconnectVdd.app.hostListView._refreshApps = async uuid =>
    reconnectVdd.app.hostListView.appsByHost[uuid] = { apps: [models[1], owned, { ...mtt, id: 9 }] };
  reconnectVdd.app.state = "app_list";
  reconnectVdd.app.streamView = null;
  await reconnectVdd.runTo(3500);
  assert.deepEqual(vddActions(reconnectVdd), ["vdd_enter:1600x900@60"]);
  assert.deepEqual(reconnectVdd.launches, ["7", "9"]);

  // Transient 502 / DXGI 0x80070005 on backend.launchApp retries once after 600ms.
  const retrySim = setup({ state: "streaming" });
  let transientCalls = 0;
  const retryBackend = {
    launchApp: async () => {
      transientCalls++;
      if (transientCalls === 1) throw new Error("HTTP 502: could not start Desktop Duplication (0x80070005)");
      return { status: "streaming" };
    }
  };
  retrySim.configure(retryBackend);
  const retryPromise = retryBackend.launchApp("native", "1", {});
  await new Promise(setImmediate);
  await retrySim.runTo(600);
  assert.equal(transientCalls, 1);
  await retrySim.runTo(601);
  assert.deepEqual(await retryPromise, { status: "streaming" });
  assert.equal(transientCalls, 2);

  let persistentCalls = 0;
  const failBackend = {
    launchApp: async () => {
      persistentCalls++;
      throw Object.assign(new Error("Bad Gateway"), { status: 502 });
    }
  };
  retrySim.configure(failBackend);
  const failPromise = failBackend.launchApp("native", "1", {}).then(() => "ok", err => err.message);
  await new Promise(setImmediate);
  await retrySim.runTo(1300);
  assert.equal(await failPromise, "Bad Gateway");
  assert.equal(persistentCalls, 2);

  const exitReply = deferred();
  let exitAttempts = 0;
  const mac = streaming({
    frameReady: id => id === mtt.id || physicalFrameReady,
    onAction: ({ action }) => action === "vdd_exit" && ++exitAttempts === 1 ? exitReply.promise : undefined
  });
  assert.equal(mac.button.style.display, "inline-flex");
  await mac.runTo(500);
  assert.deepEqual(vddActions(mac), []);
  await mac.elements.get("hl-cap-screen").onclick();
  await mac.runTo(700);
  mac.window.innerHeight = 950;
  const entering = mac.button.onclick();
  await mac.runTo(900);
  mac.window.innerHeight = 982;
  mac.resize();
  await mac.button.onclick();
  await mac.runTo(1049);
  assert.deepEqual(vddActions(mac), []);
  await mac.runTo(1500);
  await entering;
  assert.deepEqual(vddActions(mac), [enterAction]);
  assert.deepEqual(mac.switches, [3, mtt.id]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "false");

  const redrawsBeforeNotch = mac.redraws();
  mac.window.innerHeight = 949;
  mac.resize();
  await mac.runTo(1700);
  mac.changePixelRatio(1);
  await mac.runTo(1850);
  assert.equal(mac.redraws() - redrawsBeforeNotch, 2);
  assert.deepEqual(vddActions(mac), [enterAction]);
  await mac.elements.get("hl-cap-privacy").onclick();
  assert.equal(mac.requests.find(r => r.action === "set_privacy_curtain")?.excludePhysical, true);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  physicalFrameReady = false;
  mac.button.onclick();
  assert.deepEqual(mac.switches, [3, mtt.id, 3]);
  await mac.runTo(14500);
  assert.deepEqual(vddActions(mac), [enterAction]);
  mac.app.streamView._firstFrameRendered = true;
  await mac.runTo(14800);
  assert.deepEqual(vddActions(mac), [enterAction, "vdd_exit"]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.button.disabled, true);
  exitReply.resolve({ ok: false });
  await new Promise(setImmediate);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.button.disabled, false);
  assert.equal(mac.app._lastStreamApp.id, 3);
  assert.equal(mac.elements.get("hl-toast").textContent, retryToast);
  await mac.button.onclick();
  assert.deepEqual(mac.switches, [3, mtt.id, 3]);
  assert.deepEqual(vddActions(mac), [enterAction, "vdd_exit", "vdd_exit"]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "false");
  assert.equal(mac.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "true");

  const available = streaming({ existingDisplays: [owned, gameViewer, mtt], discoveredDisplay: null,
    context: { route: "relay", usingPublicRelay: true, rawStreamSettings: {
      resolution: "custom", custom_width: 2560, custom_height: 1600,
    } } });
  await available.runTo(500);
  void available.button.onclick();
  await available.runTo(1500);
  assert.deepEqual(available.switches, [mtt.id]);
  assert.deepEqual(vddActions(available), ["vdd_enter:1440x900@60"]);
  assert.equal(available.button.attributes.get("aria-pressed"), "true");

  const delayedActivation = deferred();
  const delayed = streaming({
    onAction: ({ action }) => action === enterAction ? delayedActivation.promise : undefined
  });
  await delayed.runTo(500);
  void delayed.button.onclick();
  await delayed.runTo(24850);
  assert.deepEqual(vddActions(delayed), [enterAction]);
  delayedActivation.resolve({ ok: true });
  await new Promise(setImmediate);
  await delayed.runTo(26000);
  assert.deepEqual(vddActions(delayed), [enterAction]);
  assert.deepEqual(delayed.switches, [mtt.id]);
  assert.equal(delayed.button.attributes.get("aria-pressed"), "true");

  const refused = streaming({ onAction: ({ action }) => action.startsWith("vdd_enter:") ? { ok: false } : undefined });
  await refused.runTo(500);
  refused.window.innerWidth = 2001;
  refused.window.innerHeight = 351;
  void refused.button.onclick();
  await refused.runTo(900);
  assert.deepEqual(vddActions(refused), ["vdd_enter:3840x720@240", "vdd_exit"]);
  assert.deepEqual(refused.switches, []);
  assert.equal(refused.button.disabled, false);
  assert.equal(refused.button.attributes.get("aria-pressed"), "false");
  assert.equal(refused.elements.get("hl-toast").textContent, "无法开启虚拟屏，已保留物理屏");
  const screenButton = refused.elements.get("hl-cap-screen");
  assert.equal(screenButton.disabled, false);
  await screenButton.onclick();
  assert.deepEqual(refused.switches, [3]);
  refused.emit("pagehide");
  assert.deepEqual(vddActions(refused), ["vdd_enter:3840x720@240", "vdd_exit"]);

  const cancelled = streaming();
  await cancelled.runTo(500);
  void cancelled.button.onclick();
  cancelled.emit("pagehide");
  await cancelled.runTo(900);
  assert.deepEqual(vddActions(cancelled), []);
  assert.equal(cancelled.button.attributes.get("aria-pressed"), "false");

  for (const failedReply of [{ ok: false }, null]) {
    let exitAttempts = 0;
    const unconfirmed = streaming({
      onAction({ action }) {
        if (action === enterAction || (action === "vdd_exit" && ++exitAttempts === 1)) {
          return Promise.resolve(failedReply);
        }
      }
    });
    await unconfirmed.runTo(500);
    void unconfirmed.button.onclick();
    await unconfirmed.runTo(900);
    assert.deepEqual(vddActions(unconfirmed), [enterAction, "vdd_exit"]);
    assert.equal(unconfirmed.button.disabled, false);
    assert.equal(unconfirmed.button.attributes.get("aria-pressed"), "true");
    assert.equal(unconfirmed.elements.get("hl-toast").textContent, retryToast);
    await unconfirmed.button.onclick();
    assert.deepEqual(vddActions(unconfirmed), [enterAction, "vdd_exit", "vdd_exit"]);
    assert.deepEqual(unconfirmed.switches, []);
    assert.equal(unconfirmed.button.attributes.get("aria-pressed"), "false");
    assert.equal(unconfirmed.elements.get("hl-cap-screen").disabled, false);
  }

  const hostReply = deferred();
  const newVirtual = { id: 8, name: "Display 8", isVirtualDisplay: true };
  for (const options of [
    { onAction: ({ action }) => action.startsWith("vdd_enter:") ? hostReply.promise : undefined },
    { discoveredDisplay: null },
    { discoveredDisplay: newVirtual }
  ]) {
    const stalled = streaming(options);
    await stalled.runTo(500);
    void stalled.button.onclick();
    await stalled.runTo(26849);
    assert.deepEqual(vddActions(stalled), [enterAction]);
    await stalled.runTo(26850);
    assert.deepEqual(vddActions(stalled), [enterAction, "vdd_exit"]);
    assert.equal(stalled.button.disabled, false);
    assert.equal(stalled.button.attributes.get("aria-pressed"), "false");
    assert.equal(stalled.app._lastStreamApp.id, 1);
    assert.equal(stalled.elements.get("hl-toast").textContent, failureToast);
    assert.deepEqual(stalled.switches, []);
    if (options.onAction) {
      hostReply.resolve({ ok: true });
      await stalled.runTo(27500);
      assert.deepEqual(stalled.switches, []);
    }
  }

  for (const receivesFrame of [true, false]) {
    const slow = streaming({ frameReady: id => id !== mtt.id });
    await slow.runTo(500);
    void slow.button.onclick();
    await slow.runTo(receivesFrame ? 25000 : 26099);
    assert.deepEqual(slow.switches, [mtt.id]);
    assert.deepEqual(vddActions(slow), [enterAction]);
    assert.equal(slow.button.disabled, true);
    if (receivesFrame) {
      slow.app.streamView._firstFrameRendered = true;
      await slow.runTo(26400);
      assert.deepEqual(slow.switches, [mtt.id]);
      assert.deepEqual(vddActions(slow), [enterAction]);
      assert.equal(slow.button.attributes.get("aria-pressed"), "true");
    } else {
      await slow.runTo(26100);
      assert.deepEqual(slow.switches, [mtt.id, 1]);
      assert.deepEqual(vddActions(slow), [enterAction, "vdd_exit"]);
      assert.equal(slow.button.attributes.get("aria-pressed"), "false");
      assert.equal(slow.elements.get("hl-toast").textContent, failureToast);
    }
  }

  for (const disconnect of ["quit", "app_list", "pagehide", "beforeunload"]) {
    const automatic = streaming({ context: { defaultVirtualDisplay: true } });
    await automatic.runTo(500);
    assert.deepEqual(vddActions(automatic), []);
    await automatic.runTo(1500);
    assert.deepEqual(vddActions(automatic), [enterAction]);
    assert.equal(automatic.button.attributes.get("aria-pressed"), "true");
    if (disconnect === "quit") await automatic.elements.get("hl-cap-quit").onclick();
    else if (disconnect === "app_list") {
      automatic.app.transition("app_list");
      automatic.app.streamView = null;
      await automatic.runTo(2800);
      assert.deepEqual(vddActions(automatic), [enterAction]);
      assert.ok(!automatic.actions.includes("close"));
    } else automatic.emit(disconnect);
    automatic.emit("beforeunload");
    automatic.emit("pagehide");
    assert.deepEqual(vddActions(automatic), [enterAction, "vdd_exit"]);
    assert.deepEqual(automatic.keepaliveActions, disconnect === "quit" ? ["vdd_exit", "close"] : ["vdd_exit"]);
    if (automatic.actions.includes("close")) {
      assert.ok(automatic.actions.indexOf("vdd_exit") < automatic.actions.indexOf("close"));
    }
  }

  for (const cancel of [false, true]) {
    const pending = deferred();
    let probes = 0;
    const lost = streaming({
      context: { defaultVirtualDisplay: true },
      onAction({ action }) {
        if (action === "reprobe_handshake") {
          probes++;
          if (cancel && probes === 3) return pending.promise;
          return { ok: false };
        }
      }
    });
    await lost.runTo(1500);
    lost.app.transition("app_list");
    lost.app.streamView = null;
    await lost.runTo(5000);
    assert.deepEqual(vddActions(lost), [enterAction]);
    assert.equal(lost.elements.get("hl-veil-title").textContent, "正在重连隧道...");
    if (cancel) {
      assert.equal(probes, 3);
      await lost.elements.get("hl-btn-close").onclick();
      pending.resolve({ ok: true });
    }
    await lost.runTo(40000);
    assert.equal(probes, cancel ? 3 : 6);
    assert.deepEqual(vddActions(lost), [enterAction, "vdd_exit"]);
    assert.ok(lost.actions.indexOf("vdd_exit") < lost.actions.indexOf("close"));
    assert.deepEqual(lost.launches, ["1"]);
  }
}

async function checkWindowState() {
  const mac = setup({ context: { controllerOs: "macos" } });
  await mac.runTo(300);
  let refreshes = 0;
  mac.app._startStreamView({ _firstFrameRendered: true, _invalidateMediaRect: () => refreshes++ });
  mac.changePixelRatio(2);
  mac.resize();
  await mac.runTo(400);
  assert.equal(refreshes, 1);
  mac.changePixelRatio(1);
  await mac.runTo(500);
  assert.equal(refreshes, 2);

  let fullscreen = false;
  let monitors = 1;
  const sim = setup({
    appCards: [...cards, secondPhysical],
    context: { controllerMonitors: monitors },
    onAction({ action }) {
      if (action === "split_status") return { ok: true, open: false };
      if (action === "toggle_fullscreen") {
        fullscreen = !fullscreen;
        monitors = 1;
      }
      return { ok: true, fullscreen, controllerMonitors: monitors };
    }
  });
  const updated = [];
  let invalidated = 0;
  sim.app._onClientScreenChanged = device => updated.push(device);
  await sim.runTo(300);
  sim.app._startStreamView({ _firstFrameRendered: true, _invalidateMediaRect: () => invalidated++ });
  await sim.runTo(600);
  assert.equal(sim.delays[0], 150);
  assert.equal(sim.delays.at(-1), 1000);
  const split = sim.elements.get("hl-cap-split");
  assert.equal(split.style.display, "none");
  assert.equal(split.disabled, true);
  await split.onclick();
  assert.deepEqual(sim.actions, ["window_state", "first_frame"]);
  assert.match(sim.elements.get("hl-toast").textContent, /无法开启分屏/);

  monitors = 2;
  sim.resize();
  await sim.runTo(650);
  sim.resize();
  await sim.runTo(749);
  assert.deepEqual(sim.actions, ["window_state", "first_frame"]);
  await sim.runTo(750);
  assert.deepEqual(sim.actions, ["window_state", "first_frame", "window_state"]);
  assert.equal(split.style.display, "inline-flex");
  assert.equal(split.disabled, false);
  await split.onclick();
  assert.deepEqual(sim.requests.at(-1), { action: "open_split", display_id: "3", display_name: "Secondary Monitor" });

  await sim.elements.get("hl-cap-fs").onclick();
  assert.equal(sim.fullscreen(), true);
  assert.equal(split.style.display, "none");
  await sim.runTo(999);
  assert.equal(invalidated, 0);
  await sim.runTo(1000);
  assert.deepEqual(updated, [{ width: 1920, height: 1200 }]);
  await sim.runTo(1550);
  assert.equal(invalidated, 2);
  // Deduplicated: unchanged 1920x1200 pixel size does not re-trigger _onClientScreenChanged.
  assert.equal(updated.length, 1);

  fullscreen = false;
  let nextPixelSize = { width: 1920, height: 1200 };
  sim.window.__HOMELOOK_DEVICE_PIXEL_SIZE__ = () => nextPixelSize;
  sim.resize();
  await sim.runTo(1650);
  assert.equal(sim.fullscreen(), false);
  await sim.runTo(2450);
  assert.equal(invalidated, 4);
  assert.equal(updated.length, 1);

  // Changing devicePixelSize() forwards once and deduplicates subsequent unchanged timers.
  fullscreen = true;
  nextPixelSize = { width: 2560, height: 1600 };
  sim.resize();
  await sim.runTo(2550);
  assert.equal(sim.fullscreen(), true);
  await sim.runTo(3400);
  assert.deepEqual(updated, [{ width: 1920, height: 1200 }, { width: 2560, height: 1600 }]);

  // Guard _noteNativeAspect so fit_box / device / custom stream_aspect is never overwritten.
  const aspectSim = setup();
  let observedHostAspect = null;
  aspectSim.app._lastStreamingSettings = {
    stream_fit_box: true, stream_resolution: "device", stream_aspect: "3024:1964"
  };
  aspectSim.app._noteNativeAspect = function(w, h) {
    observedHostAspect = `${w}:${h}`;
    if (this._lastStreamingSettings) this._lastStreamingSettings.stream_aspect = `${w}:${h}`;
  };
  await aspectSim.runTo(300);
  aspectSim.app._noteNativeAspect(2216, 1246);
  assert.equal(observedHostAspect, "2216:1246");
  assert.equal(aspectSim.app._lastStreamingSettings.stream_aspect, "3024:1964");
  aspectSim.app._lastStreamingSettings = { stream_fit_box: false, stream_resolution: "1080p", stream_aspect: "16:9" };
  aspectSim.app._noteNativeAspect(2216, 1246);
  assert.equal(aspectSim.app._lastStreamingSettings.stream_aspect, "2216:1246");

  // A transient throw inside one tick must not kill future watchdog ticks.
  const tickCountBefore = sim.delays.length;
  sim.app._onClientScreenChanged = () => {};
  const brokenHost = sim.app.hostListView;
  Object.defineProperty(sim.app, "hostListView", {
    configurable: true,
    get() {
      Object.defineProperty(sim.app, "hostListView", { value: brokenHost, configurable: true, writable: true });
      throw new Error("transient hostListView read error");
    }
  });
  await sim.runTo(5500);
  assert.ok(sim.delays.length > tickCountBefore + 1);
}

async function checkPrivacyAcknowledgement() {
  let allow = false;
  const pendingOff = deferred();
  const sim = setup({
    appCards: [physical], hostCards: [physical],
    onAction({ action, enabled }) {
      if (action === "window_state") return { ok: true, fullscreen: true };
      if (action === "lock_screen" || action === "lock_remote") return { ok: true, curtainActive: false };
      assert.equal(action, "set_privacy_curtain");
      return enabled ? { ok: allow, curtainActive: allow } : pendingOff.promise;
    }
  });
  await sim.runTo(300);
  assert.equal(sim.fullscreen(), true);
  sim.app._startStreamView({ _firstFrameRendered: true });
  await sim.runTo(600);
  const button = sim.elements.get("hl-cap-privacy");
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), false);
  assert.equal(sim.elements.get("hl-toast").textContent, "无法开启隐私屏");
  allow = true;
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  await sim.elements.get("hl-cap-lock").onclick();
  assert.equal(button.classList.names.has("is-active"), false);
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  assert.deepEqual(sim.launches, ["1"]);
  const disabling = button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  pendingOff.resolve({ ok: false });
  await disabling;
  assert.equal(button.classList.names.has("is-active"), true);
  assert.equal(sim.elements.get("hl-toast").textContent, "无法关闭隐私屏");

  const failedPhysical = setup({
    context: { defaultPrivacyMode: true },
    appCards: [physical],
    onAction: ({ action }) => action === "set_privacy_curtain" ? { ok: true, curtainActive: false } : { ok: true }
  });
  await failedPhysical.runTo(300);
  assert.deepEqual(failedPhysical.launches, []);
  assert.equal(failedPhysical.elements.get("hl-veil-title").textContent, "无法开启隐私屏");

  let status = { curtainActive: false, curtainDesired: true };
  const dropped = setup({
    context: { defaultPrivacyMode: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction: ({ action, includeCurtain }) =>
      action === "window_state" && includeCurtain ? { ok: true, ...status } : undefined
  });
  await dropped.runTo(600);
  const droppedButton = dropped.elements.get("hl-cap-privacy");
  const view = dropped.app.streamView;
  assert.equal(droppedButton.classList.contains("is-active"), true);
  await dropped.runTo(5000);
  assert.equal(droppedButton.classList.contains("is-active"), false);
  assert.equal(droppedButton.attributes.get("aria-pressed"), "true");
  status = { curtainActive: true, curtainDesired: true };
  await dropped.runTo(9000);
  assert.equal(droppedButton.classList.contains("is-active"), true);
  status = { curtainActive: false, curtainDesired: false };
  await dropped.runTo(13000);
  assert.equal(droppedButton.attributes.get("aria-pressed"), "false");
  assert.equal(dropped.elements.get("hl-toast").textContent, "宿主已关闭隐私屏保护");
  await dropped.runTo(18000);
  assert.equal(dropped.app.streamView, view);
  assert.deepEqual(dropped.launches, ["1"]);
  assert.deepEqual(dropped.actions, ["window_state", "set_privacy_curtain", "first_frame", ...Array(3).fill("window_state")]);

  const pendingStatus = deferred();
  const staleStatus = setup({
    context: { defaultPrivacyMode: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction: ({ action, includeCurtain }) =>
      action === "window_state" && includeCurtain ? pendingStatus.promise : undefined
  });
  await staleStatus.runTo(5000);
  const staleButton = staleStatus.elements.get("hl-cap-privacy");
  await staleButton.onclick();
  await staleButton.onclick();
  pendingStatus.resolve({ ok: true, curtainActive: false, curtainDesired: false });
  await new Promise(setImmediate);
  assert.equal(staleButton.classList.contains("is-active"), true);
  assert.deepEqual(staleStatus.launches, ["1"]);

  const relaunch = setup({ context: { defaultPrivacyMode: true } });
  const launchSettings = [];
  const backend = { launchApp: (_, __, settings) => launchSettings.push(settings) };
  relaunch.configure(undefined);
  relaunch.configure(backend);
  relaunch.app._lastStreamingSettings = { others_off: true };
  relaunch.app._restoreLiveQuality = function() { this._lastStreamingSettings.others_off = true; };
  relaunch.app._seamlessRelaunch = () => assert.fail("privacy must use an in-place relaunch");
  relaunch.app._relaunchTransport = index => backend.launchApp("native", "1", { index, others_off: true });
  await relaunch.runTo(300);
  assert.equal(relaunch.app._lastStreamingSettings.others_off, false);
  relaunch.app._restoreLiveQuality();
  await relaunch.app._seamlessRelaunch(2);
  assert.equal(relaunch.app._lastStreamingSettings.others_off, false);
  assert.equal(launchSettings[0].others_off, false);
  assert.equal(launchSettings[0].index, 2);

  // Quitting mid-relaunch (streamView === null) aborts startup and asks host to quit.
  const midRelaunchSim = setup();
  const quitHostTargets = [];
  midRelaunchSim.window.__HOMELOOK_QUIT_HOST__ = id => {
    quitHostTargets.push(id);
    return Promise.resolve();
  };
  await midRelaunchSim.runTo(300);
  midRelaunchSim.app.streamView = null;
  midRelaunchSim.app._relaunching = true;
  await midRelaunchSim.elements.get("hl-cap-quit").onclick();
  assert.deepEqual(midRelaunchSim.stopped, ["abort"]);
  assert.deepEqual(quitHostTargets, ["moonlightweb-native-host"]);
  assert.ok(midRelaunchSim.actions.includes("close"));
}

async function checkStreamInput() {
  const sent = [], pads = [], keys = [], launches = [];
  const sim = setup({
    context: { controllerOs: "macos", remoteOs: "windows" },
    appBindings: { navigator: { mediaDevices: { getUserMedia() {} } } },
  });
  const el = id => sim.elements.get(id);
  const view = {
    _firstFrameRendered: true, _appleKeyboard: true, webrtc: { send: msg => sent.push({ ...msg }) },
    handleKeyDown(e) {
      e.preventDefault();
      keys.push([e.key, e.code, e.keyCode, e.ctrlKey, e.metaKey, e.getModifierState("Control")]);
    },
    handleKeyUp(e) { keys.push([e.key, e.code, e.keyCode, e.ctrlKey, e.metaKey]); },
    _holdPads: source => pads.push("hold " + source),
    _releasePads: source => pads.push("release " + source)
  };
  await sim.runTo(300);
  sim.app._startStreamView(view);
  await sim.runTo(600);
  const cmd = {
    key: "Meta", code: "MetaRight", keyCode: 92, metaKey: true, ctrlKey: false,
    getModifierState(name) { return name === "Meta"; },
    preventDefault() { this.prevented = true; }
  };
  view.handleKeyDown(cmd);
  assert.deepEqual(keys.pop(), ["Meta", "MetaRight", 92, false, true, false]);
  el("hl-cap-keys").onclick();
  assert.equal(el("hl-keys").hidden, false);
  el("hl-swap").checked = true;
  el("hl-swap").onchange();
  view.handleKeyDown(cmd);
  assert.deepEqual(keys.pop(), ["Control", "ControlRight", 17, true, false, true]);
  view.handleKeyDown({ ...cmd, key: "a", code: "KeyA", keyCode: 65 });
  assert.deepEqual(keys.pop(), ["a", "KeyA", 65, true, false, true]);
  view.handleKeyUp({ ...cmd, metaKey: false });
  assert.deepEqual(keys.pop(), ["Control", "ControlRight", 17, false, false]);
  view.handleKeyUp({ key: "Control", code: "ControlLeft", metaKey: false, ctrlKey: false });
  assert.deepEqual(keys.pop(), ["Meta", "MetaLeft", 91, false, false]);
  el("hl-cap-cad").onclick();
  assert.equal(el("hl-keys").hidden, true);
  assert.deepEqual(sent.pop(), { type: "secureattention" });
  el("hl-cap-keys").onclick();
  el("hl-cap-tab").onclick();
  assert.deepEqual(sent.splice(0).map(m => [m.type, m.keyCode, m.altKey]), [
    ["keydown", 18, true], ["keydown", 9, true], ["keyup", 9, true], ["keyup", 18, false]
  ]);
  el("hl-cap-keys").onclick();
  await el("hl-cap-lock").onclick();
  assert.deepEqual(sim.actions.at(-1), "lock_remote");

  // Sticky toolbar toggle: outside pointerdown closes sub-popovers ONLY, never auto-hides the open toolbar.
  const zoneEl = el("homelook-capsule-zone");
  const handleEl = el("hl-cap-handle");
  assert.equal(zoneEl.classList.contains("is-open"), false);
  handleEl.onclick();
  assert.equal(zoneEl.classList.contains("is-open"), true);
  assert.equal(handleEl.attributes.get("aria-expanded"), "true");
  sim.emit("pointerdown", { target: {} });
  assert.equal(zoneEl.classList.contains("is-open"), true);
  sim.window.__HOMELOOK_MENU_ACTION__("stream_settings");
  assert.equal(el("hl-stream-popover").hidden, false);
  assert.equal(zoneEl.classList.contains("is-pinned"), true);
  sim.emit("pointerdown", { target: {} });
  assert.equal(el("hl-stream-popover").hidden, true);
  assert.equal(zoneEl.classList.contains("is-open"), true);
  sim.window.__HOMELOOK_MENU_ACTION__("toggle_bar");
  assert.equal(zoneEl.classList.contains("is-open"), false);

  // Controller local IME on _keyField: swallow composing/229 keys and forward compositionend + IME punctuation via _sendTextInput.
  const imeListeners = new Map();
  const keyField = {
    value: "nihao",
    style: {},
    addEventListener(name, fn) { imeListeners.set(name, fn); }
  };
  const imeTexts = [];
  const imeKeys = [];
  const imeView = {
    _firstFrameRendered: true, _gamingMode: false, _keyField: keyField,
    _sendTextInput: text => imeTexts.push(text),
    handleKeyDown(e) { if (this._deadPending) this._deadPending = false; imeKeys.push(e.key); },
    handleKeyUp: e => imeKeys.push(e.key),
  };
  sim.app._startStreamView(imeView);
  await sim.runTo(900);
  sim.emit("pointerdown", { target: {}, clientX: 420, clientY: 310 });
  assert.equal(keyField.style.left, "420px");
  assert.equal(keyField.style.top, "310px");
  imeView.handleKeyDown({ target: keyField, key: "Process", keyCode: 229, isComposing: true });
  imeView.handleKeyUp({ target: keyField, key: "Process", keyCode: 229, isComposing: true });
  assert.deepEqual(imeKeys, []);
  let stoppedProp = false;
  imeListeners.get("compositionend")({ data: "你好", stopImmediatePropagation() { stoppedProp = true; } });
  // Trailing input right after compositionend must not double-send.
  imeListeners.get("input")({ isComposing: false, inputType: "insertText", data: "你好", stopImmediatePropagation() {} });
  assert.deepEqual(imeTexts, ["你好"]);
  assert.equal(stoppedProp, true);
  await sim.runTo(910);
  assert.equal(keyField.value, "");
  // Direct IME punctuation (e.g. macOS Pinyin "，") emits keyCode 229 + insertText without compositionend.
  imeView.handleKeyDown({ target: keyField, key: "Process", keyCode: 229, isComposing: false });
  imeListeners.get("input")({ isComposing: false, inputType: "insertText", data: "，", stopImmediatePropagation() {} });
  assert.deepEqual(imeTexts, ["你好", "，"]);
  // Dead-key accent consumed in handleKeyDown must not be double-sent on compositionend.
  imeView._deadPending = true;
  imeView.handleKeyDown({ target: keyField, key: "n", keyCode: 229, isComposing: true });
  assert.equal(imeView._deadPending, false);
  imeListeners.get("compositionend")({ data: "ñ", stopImmediatePropagation() {} });
  assert.deepEqual(imeTexts, ["你好", "，"]);
  sim.app._startStreamView(view);
  await sim.runTo(1000);

  // Switching resolution from device (3024:1964) to 1080p resets stale stream_aspect.
  const resSim = setup({
    context: {
      rawStreamSettings: { resolution: "device", quality_preset: "original", fps: 60, scale_mode: "contain", video_codec: "hevc" }
    },
    onAction({ action, settings }) {
      if (action === "save_stream_settings") {
        return {
          ok: true,
          streamSettings: { ...settings, resolution: "1080p", fps: 60, quality_preset: "original", bitrate_mbps: 60, scale_mode: "contain", video_codec: "hevc" },
          moonlight: { stream_resolution: "fixed", stream_height: 1080, stream_fps: 60, stream_bitrate: 60000 }
        };
      }
    }
  });
  resSim.window.__HOMELOOK_RESOLVE_STREAM_SIZE__ = () => ({ height: 1080, aspect: null, followsScreen: false });
  resSim.app._capToDecoder = (size, limit) => {
    assert.equal(typeof size.height, "number");
    assert.equal(limit, null);
    return size;
  };
  resSim.app._applyResolvedSize = (settings, size) => {
    settings.stream_height = size.height;
    if (size.aspect) settings.stream_aspect = size.aspect;
  };
  await resSim.runTo(300);
  resSim.app._startStreamView({ _firstFrameRendered: true, _frameSize: { width: 1920, height: 1080 } });
  resSim.app._lastStreamingSettings = {
    stream_resolution: "device", stream_aspect: "3024:1964", stream_fit_box: true, stream_match_display: true
  };
  resSim.app._relaunchTransport = () => {};
  await resSim.runTo(600);
  resSim.elements.get("hl-cap-host").onclick();
  resSim.elements.get("hl-sp-resolution").value = "1080p";
  await resSim.elements.get("hl-sp-apply").onclick();
  assert.equal(resSim.app._lastStreamingSettings.stream_height, 1080);
  assert.equal(resSim.app._lastStreamingSettings.stream_aspect, "1920:1080");
  assert.equal(resSim.app._lastStreamingSettings.stream_fit_box, false);
  assert.equal(resSim.app._lastStreamingSettings.stream_match_display, false);
  assert.equal(resSim.app._aspectAuto, true);

  // macOS routes IME transparently via _keyField; manual #hl-ime-bar stays disabled on macOS,
  // while remaining available on Windows controllers.
  el("hl-cap-ime").onclick();
  assert.equal(el("hl-ime-bar").hidden, true);
  const winSent = [];
  const winImeSim = setup({ context: { controllerOs: "windows", remoteOs: "windows" } });
  const winEl = id => winImeSim.elements.get(id);
  await winImeSim.runTo(300);
  winImeSim.app._startStreamView({
    _firstFrameRendered: true, webrtc: { send: msg => winSent.push({ ...msg }) }
  });
  await winImeSim.runTo(600);
  const bar = winEl("hl-ime-bar"), ime = winEl("hl-ime");
  winEl("hl-cap-ime").onclick();
  assert.equal(bar.hidden, false);
  assert.equal(ime.focused, true);
  const enter = { key: "Enter", stopPropagation() {}, preventDefault() {} };
  ime.oncompositionstart();
  ime.value = "zhongwen";
  bar.onkeydown(enter);
  assert.equal(winSent.length, 0);
  ime.value = "中文输入";
  ime.oncompositionend({ data: ime.value });
  await winImeSim.runTo(610);
  assert.equal(winSent.length, 0);
  assert.equal(ime.value, "中文输入");
  bar.onkeydown({ ...enter, isComposing: true });
  bar.onkeydown({ ...enter, keyCode: 229 });
  assert.equal(winSent.length, 0);
  assert.equal(ime.value, "中文输入");
  ime.value += "。";
  bar.onkeydown(enter);
  assert.equal(ime.value, "");
  ime.value = "日本語 한글 🌙";
  bar.onkeydown(enter);
  assert.deepEqual(winSent, [{ type: "textinput", text: "中文输入。" }, { type: "textinput", text: "日本語 한글 🌙" }]);
  assert.equal(ime.value, "");
  winEl("hl-ime-close").onclick();
  assert.equal(bar.hidden, true);

  sim.app._lastStreamingSettings = {};
  const backend = { launchApp: async (_, id, opts) => { launches.push(opts); return {}; } };
  sim.configure(backend);
  sim.app._seamlessRelaunch = () => backend.launchApp("host", "1", sim.app._lastStreamingSettings);
  el("hl-cap-host").onclick();
  assert.equal(el("hl-sp-mic").checked, false);
  assert.equal(el("hl-sp-gamepad").checked, true);
  el("hl-sp-mic").checked = true;
  el("hl-sp-gamepad").checked = false;
  await el("hl-sp-apply").onclick();
  assert.equal(launches.length, 1);
  assert.equal(launches[0].mic_enabled && launches[0].mic && launches[0].mic_chosen, true);
  assert.equal(launches[0].gamepad_enabled, false);
  assert.deepEqual(pads, ["hold homelook"]);
  const restored = setup({ storage: sim.storage });
  restored.elements.get("hl-cap-host").onclick();
  assert.equal(restored.elements.get("hl-sp-mic").checked, true);
  assert.equal(restored.elements.get("hl-sp-gamepad").checked, false);
  assert.equal(restored.elements.get("hl-swap").checked, true);
  const settings = JSON.parse(sim.storage.get("mw-streaming-settings"));
  assert.equal(settings.mic && settings.mic_enabled && settings.mic_chosen, true);
  assert.equal(settings.gamepad_enabled, false);
  // The old view is still visible while the new microphone leg starts.
  await sim.runTo(1700);
  assert.doesNotMatch(el("hl-toast").textContent, /麦克风透传失败/);
  const micCalls = [], permission = deferred();
  const mic = { state: "muted", async setMuted(muted) {
    micCalls.push(muted);
    if (!muted) await permission.promise;
    this.state = muted ? "muted" : "live";
    return !muted;
  } };
  sim.app._startStreamView({ _mic: mic, _releasePads: view._releasePads,
    _holdPads: source => pads.push("new " + source) });
  await sim.runTo(2800);
  assert.deepEqual(micCalls, []);
  sim.app.streamView._firstFrameRendered = true;
  await sim.runTo(4200);
  assert.deepEqual(micCalls, [false]);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-mic-state").textContent, "麦克风开启中");
  permission.resolve();
  await sim.runTo(5600);
  el("hl-cap-host").onclick();
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风已连接");
  el("hl-sp-gamepad").checked = true;
  await el("hl-sp-apply").onclick();
  assert.deepEqual(pads, ["hold homelook", "new homelook", "release homelook"]);
  assert.equal(launches.length, 1);
  mic.state = "muted";
  await sim.runTo(7000);
  assert.deepEqual(micCalls, [false]);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-mic-state").textContent, "麦克风已静音");
}

async function checkMicrophoneRecovery() {
  const storage = new Map([["mw-hl-input", '{"mic":true}']]);
  const sim = setup({ storage, appBindings: { navigator: { mediaDevices: { getUserMedia() {} } } } });
  const el = id => sim.elements.get(id);
  await sim.runTo(300);
  let attempts = 0;
  const denied = { state: "muted", async setMuted(muted) {
    attempts++;
    this.state = "denied";
    return false;
  } };
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: denied });
  await sim.runTo(2000);
  el("hl-cap-host").onclick();
  assert.equal(attempts, 1);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风未授权");
  assert.match(el("hl-toast").textContent, /麦克风权限/);
  const pending = deferred();
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: { setMuted: () => pending.promise } });
  await sim.runTo(3200);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风开启中");
  const calls = [];
  sim.app._micUplink = { async setMuted(value) { calls.push(value); return !value; } };
  sim.app._startStreamView({ _firstFrameRendered: true });
  await sim.runTo(4300);
  pending.reject(new Error("old stream"));
  await new Promise(setImmediate);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风已连接");
  storage.set("mw-hl-input", '{"mic":false}');
  sim.emit("storage", { key: "mw-hl-input" });
  assert.equal(el("hl-sp-mic").checked, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风透传（已关闭）");
  await sim.runTo(5600);
  assert.deepEqual(calls, [false, true]);
  sim.app._micUplink = null;
  storage.set("mw-hl-input", '{"mic":true}');
  sim.emit("storage", { key: "mw-hl-input" });
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: {
    async setMuted() { throw new Error("device lost"); }
  } });
  await sim.runTo(6800);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.match(el("hl-toast").textContent, /麦克风透传失败/);
  // Missing uplink after first frame must NOT stay stuck at "麦克风待连接" forever.
  sim.app._startStreamView({ _firstFrameRendered: false });
  await sim.runTo(7200);
  sim.app.streamView._firstFrameRendered = true;
  await sim.runTo(7600);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.match(el("hl-mic-state").textContent, /VB-CABLE|虚拟声卡/);
  const request = deferred(), toggles = [];
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: {
    setMuted(value) { toggles.push(value); return value ? false : request.promise; }
  } });
  await sim.runTo(8600);
  storage.set("mw-hl-input", '{"mic":false}');
  sim.emit("storage", { key: "mw-hl-input" });
  request.resolve(true);
  await new Promise(setImmediate);
  assert.deepEqual(toggles, [false, true]);
  assert.equal(el("hl-sp-mic").checked, false);
}

async function checkSharedInputs() {
  const storage = new Map([["mw-hl-input", '{"extra":7}']]);
  const main = setup({ storage, appBindings: { navigator: { mediaDevices: { getUserMedia() {} } } } });
  const split = setup({ storage, search: "?hl_slot=1&hl_display=1" });
  const prefs = () => JSON.parse(storage.get("mw-hl-input"));
  const settings = () => JSON.parse(storage.get("mw-streaming-settings"));
  const holds = [];
  let released = 0;
  await main.runTo(300);
  main.app._lastStreamingSettings = {};
  main.app._startStreamView({
    _firstFrameRendered: true, _releaseAllPhysKeys() { released++; },
    _holdPads: source => holds.push(source), _releasePads: source => holds.push("-" + source)
  });
  main.app._standbyView = { _holdPads: source => holds.push("standby " + source) };
  const el = id => main.elements.get(id);
  el("hl-cap-host").onclick();
  // Both windows opened before either edit. Delay delivery of the storage event.
  const swap = split.elements.get("hl-swap");
  swap.checked = true;
  swap.onchange();
  assert.deepEqual(prefs(), { extra: 7, swap: true });
  storage.set("mw-streaming-settings", JSON.stringify({ ...settings(), mic: true, other: 42 }));
  el("hl-sp-gamepad").checked = false;
  await el("hl-sp-apply").onclick();
  assert.deepEqual(prefs(), { extra: 7, swap: true, gamepad: false });
  assert.equal(settings().gamepad_enabled, false);
  assert.equal(settings().mic, true);
  assert.equal(settings().other, 42);
  assert.equal(el("hl-swap").checked, true);
  assert.equal(released, 1);
  // A stale window changing swap must not revert the gamepad preference.
  swap.checked = false;
  swap.onchange();
  assert.deepEqual(prefs(), { extra: 7, swap: false, gamepad: false });
  main.emit("storage", { key: "mw-hl-input", newValue: '{"swap":true}' });
  assert.equal(el("hl-swap").checked, false);
  assert.equal(released, 2);
  assert.deepEqual(holds, ["homelook", "standby homelook"]);
  split.elements.get("hl-cap-host").onclick();
  split.elements.get("hl-sp-gamepad").checked = true;
  await split.elements.get("hl-sp-apply").onclick();
  main.emit("storage", { key: "mw-hl-input" });
  assert.equal(el("hl-sp-gamepad").checked, true);
  assert.equal(main.app._lastStreamingSettings.gamepad_enabled, true);
  assert.equal(holds.at(-1), "-homelook");
  main.app._standbyView = null;
  main.app._seamlessRelaunch = () => {};
  el("hl-cap-host").onclick();
  el("hl-sp-mic").checked = true;
  split.elements.get("hl-cap-host").onclick();
  split.elements.get("hl-sp-gamepad").checked = false;
  await split.elements.get("hl-sp-apply").onclick();
  await el("hl-sp-apply").onclick();
  assert.deepEqual(prefs(), { extra: 7, swap: false, gamepad: false, mic: true });
  assert.equal(settings().gamepad_enabled, false);
  assert.equal(settings().other, 42);
  assert.equal(settings().mic_enabled, true);
  split.emit("storage", { key: "mw-hl-input" });
  assert.equal(split.elements.get("hl-sp-mic").indeterminate, false);
  assert.equal(split.elements.get("hl-sp-mic").checked, true);
}

async function checkStreamTransfers() {
  const sent = [], transfers = [], writes = [];
  const png = { type: "image/png", size: 16 * 1024 * 1024 };
  const item = { types: ["image/png"], getType: async () => png };
  const sim = setup({
    context: { windowToken: "window-test" },
    appBindings: {
      ClipboardItem: class { constructor(data) { this.data = data; } },
      navigator: { clipboard: { read: async () => [item], write: async ([image]) => writes.push(await image.data["image/png"]) } }
    },
    onAction: ({ action }) => action === "read_clipboard" ? { ok: true, text: "纯文本" } : undefined,
    onTransfer(url, opts) {
      transfers.push({ url, ...opts });
      return { ok: true, status: 200, json: async () => ({ ok: true }), blob: async () => png };
    }
  });
  await sim.runTo(300);
  const view = { _firstFrameRendered: true, _clipboardEnabled: true,
    webrtc: { send: msg => sent.push({ ...msg }) }, _applyHostClipboard() {} };
  sim.app._startStreamView(view);
  await sim.runTo(600);
  const file = { name: "报告 + & #.pdf", size: 5 }, other = { name: "b", size: 0 };
  const drag = { dataTransfer: { types: ["Files"], files: [file, other] },
    preventDefault() { this.blocked = true; }, stopPropagation() {} };
  sim.emit("dragover", drag);
  assert.equal(sim.elements.get("hl-drop").hidden, false);
  assert.equal(drag.dataTransfer.dropEffect, "copy");
  await sim.emit("drop", drag);
  assert.equal(drag.blocked, true);
  assert.equal(sim.elements.get("hl-drop").hidden, true);
  assert.deepEqual(transfers.map(t => [t.method, t.url, t.body]), [
    ["POST", "/homelook/file-upload?name=" + encodeURIComponent(file.name), file],
    ["POST", "/homelook/file-upload?name=b", other]
  ]);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.textContent, "已发送 b 到被控端下载目录");
  const paste = { clipboardData: { items: [{ type: "image/png", getAsFile: () => png }] },
    preventDefault() { this.blocked = true; }, stopImmediatePropagation() {} };
  view._pendingPasteKey = { code: "KeyV" };
  await sim.emit("paste", paste);
  assert.equal(paste.blocked, true);
  assert.equal(view._pendingPasteKey, null);
  assert.equal(view._suppressPasteKeyUpCode, "KeyV");
  assert.deepEqual(sent.pop(), { type: "clipboardpaste", text: "", injectCtrl: true });
  await sim.emit("paste", { ...paste, clipboardData: { files: [{ ...png, size: png.size + 1 }] } });
  assert.match(toast.textContent, /16 MB/);
  await sim.elements.get("hl-image-send").onclick();
  await sim.elements.get("hl-image-read").onclick();
  assert.deepEqual(writes, [png]);
  assert.deepEqual(transfers.slice(2).map(t => [t.method, t.url, t.body]), [
    ["POST", "/homelook/clipboard-image", png], ["POST", "/homelook/clipboard-image", png],
    ["GET", "/homelook/clipboard-image", undefined]
  ]);
  assert.ok(transfers.every(t => t.headers["X-HomeLook-Window"] === "window-test"));
  sim.emit("paste", { clipboardData: { items: [{ type: "text/plain" }] } });
  const sentBeforeClip = sent.length;
  await sim.elements.get("hl-cap-clip").onclick();
  assert.equal(sim.elements.get("hl-clip-popover").hidden, false);
  assert.equal(sim.elements.get("hl-clip-text").value, "纯文本");
  assert.equal(sim.elements.get("hl-clip-list").children.length, 1);
  assert.equal(sent.length, sentBeforeClip);
  sim.elements.get("hl-clip-send").onclick();
  assert.equal(sim.elements.get("hl-clip-popover").hidden, true);
  assert.deepEqual(sent.pop(), { type: "clipboardpaste", text: "纯文本", injectCtrl: true });
  view._applyHostClipboard("从远端复制");
  assert.equal(sim.requests.at(-1).text, "从远端复制");
  // Per-item clipboard history lists both remote-copied and local items; clicking an item pastes it directly.
  assert.equal(sim.elements.get("hl-clip-list").children.length, 2);
  sim.elements.get("hl-clip-list").children[0].children[0].onclick();
  assert.deepEqual(sent.pop(), { type: "clipboardpaste", text: "从远端复制", injectCtrl: true });
  // Deleting an item removes only that entry from the list.
  sim.elements.get("hl-clip-list").children[0].children[1].onclick({});
  assert.equal(sim.elements.get("hl-clip-list").children.length, 1);
}

async function checkStreamSettings() {
  const requested = [];
  let hdrSupported = false;
  const legacySettings = { ...JSON.parse(defaultContext).rawStreamSettings, quality_preset: "auto", bitrate_mbps: 150 };
  const sim = setup({
    context: { rawStreamSettings: legacySettings },
    appBindings: {
      CODEC_AUTO: "auto",
      autoLaunchCodec: () => "h264",
      hdrClientCapability: async () => ({ ok: hdrSupported }),
      chroma444ClientCapability: async () => ({ hevc: false, h264: false, decode: false }),
      chroma444Codec: (codec, cap) => cap[codec] ? codec : null,
    },
    onAction({ action, settings, scaleMode }) {
      if (action === "window_state" || action === "first_frame") return { ok: true };
      if (action === "save_scale_mode") {
        requested.push({ action, scaleMode });
        return { ok: true, scaleMode };
      }
      assert.equal(action, "save_stream_settings");
      requested.push(settings);
      const moonlight = {
        ...(settings.quality_preset === "custom" ? customCbrSettings : {}),
        stream_fps: settings.fps,
        video_codec: settings.video_codec,
        hdr_enabled: settings.hdr,
        chroma_444_enabled: settings.chroma_444,
      };
      return { ok: true, streamSettings: settings, moonlight };
    }
  });
  const media = { getBoundingClientRect: () => ({ left: 5, top: 6, width: 1400, height: 900 }) };
  const containRect = { left: 5, top: 56, width: 1400, height: 800 };
  let invalidated = 0, refocused = 0, relaunches = 0;
  sim.app._seamlessRelaunch = () => { relaunches++; };
  sim.app._lastStreamHost = { backendType: "native" };
  sim.app._lastStreamingSettings = { stream_fps: 60 };
  sim.app._degradeOverrides = { stream_height: 720 };
  await sim.runTo(300);
  const badge = sim.elements.get("hl-cap-status");
  assert.equal(badge.textContent, "配置 自动 · 路径未知 · CBR 60M");
  const view = {
    _firstFrameRendered: true, videoEl: media, videoCodec: "video/H.264",
    _computeMediaRect: () => containRect,
    _invalidateMediaRect: () => invalidated++,
    _refocusCapture: () => refocused++
  };
  sim.app._startStreamView(view);
  await sim.runTo(600);
  assert.equal(view._computeMediaRect(media), containRect);
  const host = sim.elements.get("hl-cap-host");
  assert.equal(badge.textContent, "实况 H.264 · 路径未知 · CBR 60M");
  assert.match(host.title, /实况 H\.264 .*配置 自动 · CBR 60M/);
  const popover = sim.elements.get("hl-stream-popover");
  const quality = sim.elements.get("hl-sp-quality");
  const bitrate = sim.elements.get("hl-sp-bitrate");
  const markup = sim.elements.get("homelook-capsule-zone").innerHTML;
  const options = markup.match(/<select id="hl-sp-quality">([\s\S]*?)<\/select>/)[1];
  assert.deepEqual([...options.matchAll(/<option value="([^"]+)">([^<]+)<\/option>/g)].map(([, value, label]) => [value, label]), [
    ["smooth", "流畅 20M"], ["hd", "高清 40M"], ["original", "原画 60M"], ["custom", "自定义 (CBR)"],
  ]);
  assert.equal(bitrate.max, "120");
  const scale = sim.elements.get("hl-sp-scale");
  const fps = sim.elements.get("hl-sp-fps");
  const apply = sim.elements.get("hl-sp-apply");
  host.onclick();
  assert.equal(popover.hidden, false);
  assert.equal(quality.value, "original");
  assert.equal(bitrate.value, "120");
  fps.value = "30";
  sim.elements.get("hl-sp-cancel").onclick();
  assert.equal(popover.hidden, true);
  assert.equal(refocused, 1);
  host.onclick();
  assert.equal(fps.value, "60");
  scale.value = "fill";
  await apply.onclick();
  assert.deepEqual(requested[0], { scale_mode: "fill" });
  assert.equal(relaunches, 0);
  assert.equal(sim.storage.get("mw-hl-display-scale"), "fill");
  assert.equal(sim.body.classList.names.has("hl-scale-fill"), true);
  assert.ok(invalidated > 1);
  assert.deepEqual({ ...view._computeMediaRect() }, media.getBoundingClientRect());
  assert.deepEqual(sim.app._degradeOverrides, { stream_height: 720 });
  host.onclick();
  fps.value = "0";
  await apply.onclick();
  assert.equal(requested[1].fps, 0);
  assert.equal(sim.app._lastStreamingSettings.stream_fps, 0);
  assert.equal(sim.app._degradeOverrides, null);
  assert.equal(relaunches, 1);
  host.onclick();
  assert.equal(fps.value, "0");
  quality.value = "custom";
  quality.onchange();
  assert.equal(sim.elements.get("hl-sp-bitrate-field").hidden, false);
  bitrate.value = "100";
  await apply.onclick();
  const storedSettings = () => JSON.parse(sim.storage.get("mw-streaming-settings"));
  assert.equal(requested[2].bitrate_mbps, 100);
  assert.equal(storedSettings().stream_bitrate, 100000);
  assert.equal(storedSettings().stream_bitrate_auto, false);
  assert.equal(badge.textContent, "实况 H.264 · 路径未知 · CBR 100M");

  const relaunch = deferred();
  sim.app._seamlessRelaunch = () => relaunch.promise;
  const notices = [];
  sim.window.__HOMELOOK_ON_DOWNGRADE__ = reasons => notices.push([...reasons]);
  host.onclick();
  sim.elements.get("hl-sp-hdr").checked = true;
  sim.elements.get("hl-sp-chroma").checked = true;
  const applying = apply.onclick();
  await new Promise(setImmediate);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.textContent, "正在应用串流参数并重连");
  assert.equal(storedSettings().hdr_enabled, false);
  assert.equal(storedSettings().chroma_444_enabled, false);
  assert.equal(Object.hasOwn(storedSettings(), "_hlDowngrades"), false);
  assert.equal(notices.length, 1);
  assert.equal(notices[0].length, 2);
  relaunch.resolve();
  await applying;
  assert.equal(toast.textContent, notices[0].join("；"));
  assert.match(toast.textContent, /回退至 SDR.*回退至 4:2:0/);
  await sim.runTo(5000);
  assert.equal(toast.hidden, false);
  await sim.runTo(5100);
  assert.equal(toast.hidden, true);

  sim.app._seamlessRelaunch = async () => { throw new Error("reconnect failed"); };
  host.onclick();
  fps.value = "60";
  await apply.onclick();
  assert.equal(notices.length, 2);
  assert.equal(toast.textContent, `串流设置已保存，重新连接失败（${notices[1].join("；")}）`);

  hdrSupported = true;
  const autoSettings = { hdr_enabled: true, video_codec: "auto" };
  await sim.window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(autoSettings, sim.app._lastStreamHost, sim.app);
  assert.equal(autoSettings.hdr_enabled, false);
  assert.deepEqual(notices[2], ["当前自动编码不支持 HDR，已回退至 SDR"]);

  // A successful standby /start says nothing about presentation or the granted format.
  sim.app._seamlessRelaunch = async () => {
    sim.app._standbyView = { _firstFrameRendered: false, _hdrEnabled: false };
  };
  host.onclick();
  fps.value = "120";
  await apply.onclick();
  await sim.runTo(5600);
  assert.equal(toast.textContent, "正在应用串流参数并重连");
  sim.app._standbyView = null;
  await sim.runTo(5800);
  assert.match(toast.textContent, /重新连接失败.*4:4:4/);
  host.onclick();
  fps.value = "144";
  await apply.onclick();
  sim.app.streamView = sim.app._standbyView;
  sim.app._standbyView = null;
  sim.app.streamView._firstFrameRendered = true;
  await sim.runTo(6100);
  assert.match(toast.textContent, /4:4:4.*HDR.*回退至 SDR/);
}

async function checkFirstFrameAndNotices() {
  const raw = { ...JSON.parse(defaultContext).rawStreamSettings, hdr: true, chroma_444: true };
  const sim = setup({ context: { rawStreamSettings: raw } });
  await sim.runTo(300);
  const view = sim.view("webrtc-media-udp", true);
  view.canvas = { width: 1920, height: 1080 };
  view._hdrEnabled = view._yuv444 = false;
  sim.app._lastStreamingSettings = { hdr_enabled: true, chroma_444_enabled: true };
  sim.app._startStreamView(view);
  await sim.runTo(1000);
  assert.equal(sim.hidden(), false);
  let present;
  view._firstFrameRendered = false;
  view.videoEl = { readyState: 2, videoWidth: 1920, videoHeight: 1080, paused: false,
    requestVideoFrameCallback(callback) { present = callback; return 1; } };
  await sim.runTo(2000);
  assert.ok(!sim.actions.includes("first_frame"));
  assert.equal(sim.hidden(), false);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.hidden, true);
  await sim.runTo(2101);
  assert.ok(!sim.actions.includes("first_frame"));
  present();
  await sim.runTo(2150);
  assert.equal(sim.hidden(), true);
  assert.match(toast.textContent, /HDR.*回退至 SDR.*4:4:4.*回退至 4:2:0/);
  const notice = toast.textContent;
  sim.elements.get("hl-cap-host").onclick();
  sim.elements.get("hl-sp-scale").value = "fill";
  await sim.elements.get("hl-sp-apply").onclick();
  assert.equal(toast.textContent, notice);
  await sim.runTo(6600);
  assert.equal(toast.hidden, false);
  await sim.runTo(6601);
  assert.equal(toast.hidden, true);
  assert.equal(sim.actions.filter(a => a === "first_frame").length, 1);

  const split = setup({ search: "?hl_display=1&hl_slot=1" });
  await split.runTo(300);
  split.app._startStreamView({ _firstFrameRendered: true });
  await split.runTo(600);
  assert.equal(split.hidden(), true);
  assert.ok(!split.actions.includes("first_frame"));
}

async function checkSmartNetwork() {
  function network({ path, custom = false, tunnel = false, usingPublicRelay, stunProxyHijack,
    controllerOs, remoteOs, webgpu = false, webgl = false, lanDirect,
    performanceMode = "balanced", withVdd = false } = {}) {
    const link = { type: "host", rtt: 0.03, loss: 0, received: 0, lost: 0, path };
    const rates = [];
    const launches = [];
    const pc = {
      async getStats() {
        link.received += 100 - link.loss;
        link.lost += link.loss;
        return new Map([
          ["transport", { type: "transport", selectedCandidatePairId: "used" }],
          ["used", { type: "candidate-pair", currentRoundTripTime: link.rtt, localCandidateId: "l", remoteCandidateId: "r" }],
          ["unused", { type: "candidate-pair", nominated: true, state: "succeeded", localCandidateId: "turn" }],
          ["turn", { candidateType: "relay" }],
          ["l", { candidateType: "host" }],
          ["r", { candidateType: link.type, address: tunnel ? "127.0.0.1" : "192.168.0.1" }],
          ["audio", { type: "inbound-rtp", kind: "audio", codecId: "opus" }],
          ["video", { id: "v", type: "inbound-rtp", mediaType: "video", codecId: "codec",
            packetsReceived: link.received, packetsLost: link.lost }],
          ["codec", { type: "codec", mimeType: "video/AV1" }]
        ]);
      }
    };
    const raw = JSON.parse(defaultContext).rawStreamSettings;
    raw.performance_mode = performanceMode;
    if (withVdd) Object.assign(raw, { resolution: "1440p", fps: 120 });
    if (custom) Object.assign(raw, { quality_preset: "custom", bitrate_mbps: 100 });
    const backend = {
      async launchApp(host, id, settings) {
        rates.push(settings.stream_bitrate);
        launches.push({ ...settings });
        return { status: "streaming" };
      }
    };
    const sim = setup({
      context: {
        rawStreamSettings: raw, route: { path }, tunnel, usingPublicRelay, stunProxyHijack,
        controllerOs, remoteOs, lanDirect,
        virtualDisplayActive: withVdd, preAcquiredVddRelayCapped: withVdd,
        preAcquiredVddMode: withVdd ? { width: 1600, height: 900, fps: 60 } : null,
      },
      appCards: withVdd ? [{ id: "7", name: "VDD by MTT", art: "host" }] : cards,
      appBindings: { navigator: webgpu ? { gpu: {} } : {}, WebGL2RenderingContext: webgl ? class {} : undefined },
      onAction: ({ action }) => action === "tunnel_status" ? { ok: true, route: { path: link.path } } : undefined,
      launch: app => app._relaunchTransport(0)
    });
    sim.configure(backend);
    sim.app._lastStreamingSettings = {
      stream_bitrate: custom ? 100000 : 60000,
      stream_bitrate_auto: false,
      stream_fps: 120,
      video_enhancement: performanceMode === "latency" ? "off" : "on",
    };
    sim.app._createStreamView = (result, host, settings) => ({
      _firstFrameRendered: true, videoCodec: "h264", webrtc: { pc },
      renderer: sim.window.rendererFor(result, settings, "webrtc"),
      mediaRenderer: sim.window.rendererFor(result, settings, "webrtc-media"),
      viewSettings: settings, fpsCapped: sim.window.__HOMELOOK_VIEW_FPS_CAPPED__(result),
    });
    sim.app._relaunchTransport = async function() {
      const result = await backend.launchApp("native", withVdd ? "7" : "1", this._lastStreamingSettings);
      this._startStreamView(this._createStreamView(result, {}, this._lastStreamingSettings));
    };
    return { ...sim, rates, launches, link, badge: sim.elements.get("hl-cap-status") };
  }

  const direct = network();
  await direct.runTo(1000);
  assert.equal(direct.badge.textContent, "实况 AV1 · 直连 · CBR 60M");
  assert.deepEqual(direct.rates, [60000]);
  assert.equal(direct.launches.at(-1).stream_fps, 120);
  assert.equal(direct.launches.at(-1).video_enhancement, "on");
  direct.link.type = "relay";
  await direct.runTo(4000);
  assert.deepEqual(direct.rates, [60000, 5000]);
  assert.equal(direct.launches.at(-1).stream_fps, 60);
  assert.equal(direct.launches.at(-1).stream_fps_max, 60);
  assert.equal(direct.launches.at(-1).video_enhancement, "on");
  assert.equal(direct.badge.textContent, "实况 AV1 · 中继自适应 5M");
  assert.match(direct.elements.get("hl-cap-host").title, /配置 自动 · CBR 60M/);
  direct.link.type = "srflx";
  // Within 15s cooldown, no premature thrashing relaunch.
  await direct.runTo(8500);
  assert.deepEqual(direct.rates, [60000, 5000]);
  await direct.runTo(21000);
  assert.deepEqual(direct.rates, [60000, 5000, 60000]);
  assert.equal(direct.launches.at(-1).stream_fps, 120);
  assert.equal(direct.launches.at(-1).video_enhancement, "on");

  const relay = network({ path: "relay", tunnel: true });
  await relay.runTo(5000);
  assert.deepEqual(relay.rates, [5000]);
  assert.equal(relay.launches.at(-1).stream_fps, 60);
  assert.equal(relay.launches.at(-1).video_enhancement, "on");
  assert.equal(relay.app._lastStreamingSettings.stream_bitrate, 60000);
  assert.match(relay.badge.textContent, /中继自适应 5M/);
  // Adaptive relay must cap fixed 1440p/2160p to 1080p and clear stale stream_aspect so motion stays crisp.
  const relayFixed = network({ path: "relay", tunnel: true });
  relayFixed.app._lastStreamingSettings.stream_resolution = "fixed";
  relayFixed.app._lastStreamingSettings.stream_height = 1440;
  relayFixed.app._lastStreamingSettings.stream_aspect = "1720:968";
  await relayFixed.runTo(5000);
  assert.equal(relayFixed.launches.at(-1).stream_height, 1080);
  assert.equal(relayFixed.launches.at(-1).stream_aspect, undefined);
  relay.link.path = "p2p";
  await relay.runTo(8500);
  assert.deepEqual(relay.rates, [5000, 60000]);
  assert.equal(relay.launches.at(-1).stream_fps, 120);
  assert.match(relay.badge.textContent, /直连 · CBR 60M/);

  const publicLink = { path: "relay", tunnel: true, usingPublicRelay: true, controllerOs: "macos" };
  const pubRelay = network({ ...publicLink, webgpu: true, performanceMode: "latency", stunProxyHijack: true, withVdd: true });
  Object.assign(pubRelay.app._lastStreamingSettings, {
    stream_resolution: "fixed", stream_height: 1440, stream_aspect: "1720:968",
    stream_fps_max: 240, video_enhancement: "off",
  });
  await pubRelay.runTo(5000);
  assert.deepEqual(pubRelay.rates, [3400]);
  assert.match(pubRelay.badge.textContent, /中继自适应 3\.4M/);
  const capped = pubRelay.launches.at(-1);
  assert.equal(capped.stream_fps, 30);
  assert.equal(capped.stream_fps_max, 30);
  assert.equal(capped.stream_height, 900);
  assert.equal(capped.stream_aspect, "1600:900");
  assert.equal(capped.stream_fit_box, true);
  assert.equal(capped.stream_match_display, false);
  assert.equal(pubRelay.app.streamView.renderer, "on/mwsr-dbq");
  assert.equal(pubRelay.app.streamView.mediaRenderer, "off/auto");
  assert.match(pubRelay.elements.get("hl-toast").textContent, /easytier-core/);
  pubRelay.link.path = "p2p";
  await pubRelay.runTo(8500);
  assert.deepEqual(pubRelay.rates, [3400, 60000]);
  assert.deepEqual(pubRelay.actions.filter(a => a.startsWith("vdd_enter:")), ["vdd_enter:2560x1440@120"]);
  assert.equal(pubRelay.launches.at(-1).stream_fps, 120);
  assert.equal(pubRelay.launches.at(-1).stream_height, 1440);
  assert.equal(pubRelay.launches.at(-1).stream_aspect, "1720:968");
  assert.equal(pubRelay.app.streamView.renderer, "off/auto");

  for (const [mode, w, h, expected] of [
    ["device", 3024, 1964, "1600:900"], ["auto", 3840, 2160, "1600:900"],
    ["custom", 2560, 1600, "1440:900"], ["custom", 3440, 1440, "1600:670"],
    ["custom", 1280, 720, "1280:720"],
  ]) {
    const sim = network({ ...publicLink, performanceMode: "latency" });
    Object.assign(sim.app._lastStreamingSettings, {
      stream_resolution: mode, stream_height: h, stream_custom_width: w, stream_custom_height: h,
      stream_aspect: "16:9", stream_match_display: true, stream_allow_upscale: true,
    });
    await sim.runTo(18000);
    assert.deepEqual(sim.rates, [3400]);
    assert.equal(sim.launches[0].stream_aspect, expected);
    assert.equal(sim.launches[0].stream_height, Number(expected.split(":")[1]));
    assert.equal(sim.launches[0].stream_allow_upscale, false);
    assert.equal(sim.launches[0].video_enhancement, "off");
    assert.equal(sim.app.streamView.renderer, "off/auto");
  }

  const privateRelay = network({ ...publicLink, webgpu: true, usingPublicRelay: false });
  Object.assign(privateRelay.app._lastStreamingSettings, { stream_resolution: "fixed", stream_height: 1440 });
  await privateRelay.runTo(5000);
  assert.deepEqual(privateRelay.rates, [8000]);
  assert.equal(privateRelay.launches[0].stream_height, 1080);
  assert.equal(privateRelay.launches[0].stream_fps, 60);
  assert.equal(privateRelay.app.streamView.renderer, "on/auto");

  for (const metric of ["loss", "rtt"]) {
    const weakHard = network();
    await weakHard.runTo(1000);
    weakHard.link[metric] = metric === "loss" ? 8 : 0.21;
    await weakHard.runTo(10000);
    assert.deepEqual(weakHard.rates, [60000]);

    const weak = network();
    weak.app._seamlessRelaunch = async function() {
      return this._relaunchTransport(0);
    };
    await weak.runTo(1000);
    weak.link[metric] = metric === "loss" ? 8 : 0.21;
    await weak.runTo(5000);
    assert.deepEqual(weak.rates, [60000]);
    await weak.runTo(8000);
    assert.deepEqual(weak.rates, [60000, 24000]);
    assert.match(weak.badge.textContent, /直连 · 弱网自适应 24M/);
    weak.link.loss = 0;
    weak.link.rtt = 0.03;
    await weak.runTo(25000);
    assert.deepEqual(weak.rates, [60000, 24000, 60000]);
  }
  const custom = network({ ...publicLink, custom: true, webgpu: true });
  custom.link.rtt = 0.4;
  await custom.runTo(10000);
  assert.deepEqual(custom.rates, [100000]);
  assert.equal(custom.app.streamView.renderer, "on/auto");
  assert.equal(custom.launches.at(-1).stream_fps, 120);
  assert.equal(custom.launches.at(-1).video_enhancement, "on");
  assert.match(custom.badge.textContent, /中继 · CBR 100M/);

  const winMac = { ...publicLink, controllerOs: "windows", remoteOs: "macos",
    webgpu: true, performanceMode: "latency" };
  for (const [mode, width, height, aspect] of [
    ["device", 1500, 900, "1920:1080"], ["auto", 3840, 2160, "1920:1080"],
    ["fixed", 1280, 720, "1920:1080"], ["custom", 1500, 900, "1920:1152"],
    ["custom", 2560, 1600, "1920:1200"],
  ]) {
    const sim = network(winMac);
    Object.assign(sim.app._lastStreamingSettings, {
      stream_resolution: mode, stream_custom_width: width, stream_custom_height: height,
      stream_height: height, stream_aspect: "1500:900", stream_fps_max: 240,
    });
    await sim.runTo(2500);
    const req = sim.launches[0], view = sim.app.streamView;
    assert.equal(req.stream_aspect, aspect);
    assert.ok(req.stream_height >= 1080 && req.stream_custom_width >= 1920);
    assert.equal(req.stream_allow_upscale, false);
    assert.equal(req.stream_fit_box, false);
    assert.equal(req.stream_fps_max, 30);
    assert.equal(view.viewSettings.stream_height, req.stream_height);
    assert.equal(view.viewSettings.stream_fps, 30);
    assert.equal(view.viewSettings.tearing_enabled, false);
    assert.equal(view.fpsCapped, true);
    assert.equal(view.renderer, "on/mwsr-q");
    assert.equal(view.mediaRenderer, "off/auto");
    assert.equal(sim.app._lastStreamingSettings.stream_height, height);
    assert.equal(sim.app._lastStreamingSettings.video_enhancement, "off");
  }

  const toggle = network(winMac);
  await toggle.runTo(1000);
  toggle.elements.get("hl-cap-host").onclick();
  const enhance = toggle.elements.get("hl-sp-enhance");
  assert.equal(enhance.checked, true);
  enhance.checked = false;
  enhance.onchange();
  await toggle.elements.get("hl-sp-apply").onclick();
  await toggle.runTo(2000);
  assert.equal(toggle.app.streamView.renderer, "off/auto");
  assert.ok(!toggle.actions.includes("save_stream_settings"));
  toggle.elements.get("hl-cap-host").onclick();
  enhance.checked = true;
  enhance.onchange();
  assert.equal(toggle.elements.get("hl-sp-perf").value, "latency");
  await toggle.elements.get("hl-sp-apply").onclick();
  await toggle.runTo(3000);
  assert.equal(toggle.app.streamView.renderer, "on/mwsr-q");
  assert.ok(!toggle.actions.includes("save_stream_settings"));

  // No WebGPU: use the WebGL2 quality pass when supported, else keep playback.
  for (const webgl of [true, false]) {
    const sim = network({ ...winMac, webgpu: false, webgl });
    await sim.runTo(1000);
    assert.equal(sim.app.streamView.renderer, webgl ? "on/gl-mwsr-q" : "off/auto");
  }
  const hd = network({ ...winMac, path: "p2p", custom: true });
  Object.assign(hd.app._lastStreamingSettings, { stream_resolution: "fixed", stream_height: 2160 });
  await hd.runTo(1000);
  assert.deepEqual(hd.rates, [100000]);
  assert.equal(hd.app.streamView.viewSettings.stream_height, 2160);
  assert.equal(hd.app.streamView.fpsCapped, false);
  assert.equal(hd.app.streamView.renderer, "on/mwsr-q");

  // A public tunnel without its first route report must not launch at 120M.
  const early = network({ ...winMac, path: undefined, lanDirect: false, custom: true });
  await early.runTo(1000);
  assert.deepEqual(early.rates, [3400]);
  const lan = network({ ...winMac, path: undefined, lanDirect: true, custom: true });
  await lan.runTo(1000);
  assert.deepEqual(lan.rates, [100000]);

  // Reproduce the DataChannel counters in the overlay (no RTP packet loss).
  // One spike, idle time and a decoder rate limit must not trigger a restart.
  const scrolling = network(winMac);
  await scrolling.runTo(700);
  const sv = scrolling.app.streamView, caps = [];
  Object.assign(sv, { _nativeHost: true, _lastFrameId: 0, stats: { networkLost: 0 },
    _sendToHost(msg) { if (msg.type === "clientfpscap") caps.push(msg.fps); } });
  let t = 700;
  const sampleFrames = async (count, lost) => {
    sv._lastFrameId += count;
    sv.stats.networkLost += lost;
    await scrolling.runTo(t += 2000);
  };
  await sampleFrames(60, 0);
  await sampleFrames(60, 3);
  await sampleFrames(3, 1);
  await sampleFrames(60, 3);
  assert.deepEqual(caps, []);
  await sampleFrames(60, 3);
  assert.deepEqual(caps, [20]);
  for (let i = 0; i < 4; i++) await sampleFrames(40, 0);
  assert.deepEqual(caps, [20]);
  await sampleFrames(40, 0);
  assert.deepEqual(caps, [20, 0]);
  sv._decodeRateCap = 15;
  await sampleFrames(30, 3);
  await sampleFrames(30, 3);
  assert.deepEqual(caps, [20, 0]);
  assert.deepEqual(scrolling.rates, [3400]);
  assert.equal(scrolling.app.streamView, sv);
  assert.equal(sv.viewSettings.stream_height, 1080);

  // Keep the high-rate profile for direct connections and the same virtual
  // desktop at full HD during the one public-relay startup retry.
  function manualStart({ path = "relay", error, neverRender = false, ownedVdd = false } = {}) {
    const sent = [];
    const link = { path };
    const settings = {
      quality_preset: "custom", stream_bitrate: 120000, stream_bitrate_auto: false,
      stream_resolution: "fixed", stream_height: 2160, stream_fps: 240,
    };
    const backend = { async launchApp(host, id, options) {
      sent.push({ id, ...options });
      if (error) throw error;
      return { status: "streaming" };
    } };
    const display = ownedVdd ? { id: "7", name: "HomeLook Virtual Display", art: "host" } : physical;
    const sim = setup({
      appCards: [display], hostCards: [display],
      context: {
        controllerOs: "windows", remoteOs: "macos", route: { path }, tunnel: true,
        usingPublicRelay: true, virtualDisplayActive: ownedVdd, defaultPrivacyMode: true,
        preAcquiredVddMode: ownedVdd ? { width: 1500, height: 900, fps: 60, scale: 100 } : null,
        rawStreamSettings: { quality_preset: "custom", bitrate_mbps: 120, resolution: "2160p",
          fps: 240, performance_mode: "latency" },
      },
      onAction: req => req.action === "tunnel_status" ? { ok: true, route: { path: link.path } } : undefined,
      launch: app => app._relaunchTransport(),
    });
    sim.configure(backend);
    sim.app._lastStreamingSettings = settings;
    sim.app._createStreamView = () => ({ connected: true, _firstFrameRendered: !neverRender && sent.length > 1 });
    sim.app._relaunchTransport = async function() {
      const result = await backend.launchApp("native", display.id, settings);
      this._startStreamView(this._createStreamView(result));
    };
    return { ...sim, sent, link, settings };
  }
  const recovered = manualStart({ ownedVdd: true });
  await recovered.runTo(33000);
  assert.deepEqual(recovered.sent.map(s => [s.id, s.stream_bitrate, s.stream_height, s.stream_fps]),
    [["7", 3400, 1080, 30], ["7", 3400, 1080, 20]]);
  assert.equal(recovered.settings.stream_bitrate, 120000);
  assert.equal(recovered.settings.stream_height, 2160);
  assert.ok(recovered.hidden());
  assert.ok(!recovered.actions.includes("vdd_exit"));
  assert.deepEqual(recovered.actions.filter(s => s.startsWith("vdd_enter:")), ["vdd_enter:1920x1080@60s150"]);
  assert.ok(!recovered.requests.some(r => r.action === "set_privacy_curtain" && !r.enabled));
  recovered.link.path = "p2p";
  await recovered.runTo(43000);
  assert.deepEqual(recovered.sent.map(s => s.stream_bitrate), [3400, 3400, 120000]);
  assert.equal(recovered.sent.at(-1).stream_height, 2160);
  assert.ok(recovered.actions.includes("vdd_enter:3840x2160@120s200"));

  const exhausted = manualStart({ neverRender: true });
  await exhausted.runTo(95000);
  assert.deepEqual(exhausted.sent.map(s => s.stream_bitrate), [3400, 3400]);
  assert.match(exhausted.elements.get("hl-veil-sub").textContent, /3\.4 Mbps/);
  const captureFailed = manualStart({ error: {
    statusCode: 503, responseBody: { code: "video_capture_failed" }, message: "private device detail",
  } });
  await captureFailed.runTo(8000);
  assert.equal(captureFailed.sent.length, 1);
  assert.match(captureFailed.elements.get("hl-veil-sub").textContent, /Mac.*屏幕录制权限/);
  assert.doesNotMatch(captureFailed.elements.get("hl-veil-sub").textContent, /private/);
  const rejected = manualStart({ error: { statusCode: 403 } });
  await rejected.runTo(8000);
  assert.equal(rejected.sent.length, 1);
  assert.match(rejected.elements.get("hl-veil-sub").textContent, /拒绝/);
  const directFail = manualStart({ path: "p2p", error: { statusCode: 500 } });
  await directFail.runTo(10000);
  assert.deepEqual(directFail.sent.map(s => s.stream_bitrate), [120000]);
  assert.match(directFail.elements.get("hl-veil-sub").textContent, /HTTP 500/);

  const explicitCustom = network({ path: "relay", tunnel: true });
  explicitCustom.app._lastStreamingSettings.quality_preset = "custom";
  await explicitCustom.runTo(6000);
  assert.deepEqual(explicitCustom.rates, [60000]);
  for (const succeed of [true, false]) {
    const flaky = network();
    await flaky.runTo(1000);
    const relaunch = flaky.app._relaunchTransport;
    let attempts = 0;
    flaky.app._relaunchTransport = function() {
      attempts++;
      if (attempts === 1) throw Error("temporary failure");
      if (succeed && attempts === 3) return relaunch.call(this);
      // A resolved promise can also leave the old view in place.
    };
    flaky.link.type = "relay";
    await flaky.runTo(7000);
    assert.equal(attempts, 2);
    await flaky.runTo(40000);
    assert.equal(attempts, succeed ? 3 : 4);
    assert.deepEqual(flaky.rates, succeed ? [60000, 5000] : [60000]);
  }
}

async function checkReconnect() {
  const track = { kind: "video", readyState: "live" };
  const soft = setup();
  await soft.runTo(300);
  soft.app._startStreamView({
    _firstFrameRendered: true, _transport: "webrtc-media",
    webrtc: { pc: { getReceivers: () => [{ track }] } }
  });
  await soft.runTo(600);
  let attempts = 0;
  soft.app._relaunchTransport = () => {
    if (++attempts === 1) throw Error("dropped");
    soft.app._startStreamView(soft.view("webrtc-media-udp", true));
  };
  track.readyState = "ended";
  await soft.runTo(3000);
  assert.equal(attempts, 2);
  assert.equal(soft.hidden(), false);
  assert.ok(!soft.actions.includes("reprobe_handshake"));
  soft.app.streamView._firstFrameRendered = true;
  await soft.runTo(3500);
  assert.equal(soft.hidden(), true);
  assert.deepEqual(soft.actions, ["window_state", "first_frame"]);

  // DataChannel mode ("webrtc") has a dummy silent rxbuf RTP track that stays muted forever:
  // it must NOT trigger reconnect, whereas a closed video DataChannel after connect must.
  const dcSim = setup();
  let dcReconnects = 0;
  dcSim.app._relaunchTransport = () => { dcReconnects++; };
  await dcSim.runTo(300);
  const dcVideoChannel = { readyState: "open" };
  dcSim.app._startStreamView({
    _firstFrameRendered: true, _transport: "webrtc", connected: true,
    webrtc: {
      pc: { connectionState: "connected", getReceivers: () => [{ track: { kind: "video", readyState: "live", muted: true } }] },
      dataChannels: { video: dcVideoChannel }
    }
  });
  await dcSim.runTo(10000);
  assert.equal(dcReconnects, 0);
  assert.equal(dcSim.hidden(), true);
  dcVideoChannel.readyState = "closed";
  await dcSim.runTo(11500);
  assert.ok(dcReconnects >= 1);

  // Real RTP video mode ("webrtc-media") with a muted video track waits >= 10s before level 1 reconnect.
  const mediaSim = setup();
  let mediaReconnects = 0;
  mediaSim.app._relaunchTransport = () => { mediaReconnects++; };
  await mediaSim.runTo(300);
  const mediaTrack = { kind: "video", readyState: "live", muted: true };
  mediaSim.app._startStreamView({
    _firstFrameRendered: true, _transport: "webrtc-media", connected: true,
    webrtc: { pc: { connectionState: "connected", getReceivers: () => [{ track: mediaTrack }] } }
  });
  await mediaSim.runTo(9500);
  assert.equal(mediaReconnects, 0);
  await mediaSim.runTo(12000);
  assert.ok(mediaReconnects >= 1);

  // Transient WebRTC ICE "disconnected" < 6s must NOT trigger reconnect; >= 6s must.
  const iceSim = setup();
  let iceReconnects = 0;
  iceSim.app._relaunchTransport = () => { iceReconnects++; };
  await iceSim.runTo(300);
  const icePc = { connectionState: "connected", iceConnectionState: "connected" };
  iceSim.app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: icePc } });
  await iceSim.runTo(600);
  icePc.iceConnectionState = "disconnected";
  await iceSim.runTo(4500);
  assert.equal(iceReconnects, 0);
  icePc.iceConnectionState = "connected";
  await iceSim.runTo(5500);
  assert.equal(iceReconnects, 0);
  icePc.iceConnectionState = "disconnected";
  await iceSim.runTo(12500);
  assert.ok(iceReconnects >= 1);

  const times = [];
  let allow = false;
  const sim = setup({
    launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: { connectionState: "connected" } } }),
    onAction({ action }, now) {
      if (action === "reprobe_handshake") {
        times.push(now);
        return { ok: allow };
      }
    }
  });
  await sim.runTo(600);
  let failed = 0;
  sim.app._relaunchTransport = async () => { failed++; throw Error("offline"); };
  sim.app.streamView.webrtc.pc.connectionState = "failed";
  await sim.runTo(3600);
  assert.equal(failed, 2);
  assert.equal(times.length, 2);
  assert.equal(sim.hidden(), false);
  assert.equal(sim.elements.get("hl-veil-title").textContent, "正在重连隧道...");
  const retry = sim.elements.get("hl-btn-retry");
  assert.equal(retry.textContent, "立即重连");
  assert.equal(sim.elements.get("hl-btn-close").textContent, "断开");
  await sim.runTo(7500);
  assert.equal(times.length, 4);
  assert.ok(times[2] - times[1] >= 1000 && times[3] - times[2] >= 2000);
  assert.ok(!sim.actions.includes("close"));
  allow = true;
  retry.onclick();
  await sim.runTo(8200);
  assert.equal(times.length, 5);
  assert.equal(sim.hidden(), true);
  assert.deepEqual(sim.launches, ["1", "1"]);
  assert.ok(!sim.actions.includes("close"));
  assert.equal(sim.actions.filter(action => action === "first_frame").length, 1);

  const ws = setup({ launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } }) });
  await ws.runTo(600);
  ws.app.streamView.webrtc.ws.readyState = 3;
  await ws.runTo(2200);
  assert.deepEqual(ws.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  assert.deepEqual(ws.launches, ["1", "1"]);
  assert.equal(ws.hidden(), true);

  const tunnel = setup({
    context: { tunnel: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction({ action }) {
      if (action === "tunnel_status") return { ok: false, tunnelDown: true };
      if (action === "reprobe_handshake") return { ok: false };
    }
  });
  await tunnel.runTo(900);
  assert.equal(tunnel.hidden(), false);
  assert.equal(tunnel.elements.get("hl-veil-title").textContent, "正在重连隧道...");
  await tunnel.runTo(2000);
  assert.deepEqual(tunnel.actions, ["window_state", "first_frame", "tunnel_status", "reprobe_handshake"]);
  await tunnel.elements.get("hl-btn-close").onclick();
  await tunnel.runTo(30000);
  assert.equal(tunnel.actions.at(-1), "close");
  assert.equal(tunnel.actions.filter(a => a === "reprobe_handshake").length, 1);
}

async function checkRecoveryGuards() {
  for (const defaultPrivacyMode of [false, true]) {
    const confirmation = deferred();
    let checks = 0, launches = 0;
    const sim = setup({
      context: { defaultPrivacyMode, rawStreamSettings: { hdr: true, chroma_444: true } },
      launch(app) {
        const supported = ++launches === 1;
        app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } },
          _hdrEnabled: supported, _yuv444: supported });
      },
      onAction({ action }) {
        if (action !== "set_privacy_curtain" || ++checks === 1) return;
        return checks === 2 ? { ok: true, curtainActive: false } : confirmation.promise;
      }
    });
    await sim.runTo(600);
    if (!defaultPrivacyMode) await sim.elements.get("hl-cap-privacy").onclick();
    sim.app.streamView.webrtc.ws.readyState = 3;
    await sim.runTo(3500);
    assert.equal(checks, 3);
    assert.deepEqual(sim.launches, ["1"]);
    assert.equal(sim.hidden(), false);
    confirmation.resolve({ ok: true, curtainActive: true, privacyGen: 3 });
    await new Promise(setImmediate);
    await sim.runTo(4000);
    assert.deepEqual(sim.launches, ["1", "1"]);
    assert.equal(sim.hidden(), true);
    const toast = sim.elements.get("hl-toast");
    assert.match(toast.textContent, /HDR.*4:4:4/);
    await sim.runTo(10000);
    assert.equal(toast.hidden, true);
    assert.equal(sim.actions.filter(action => action === "first_frame").length, 1);
  }

  for (const failure of ["timeout", "transport"]) {
    let lateFrame, cancelled = 0;
    const failed = { _firstFrameRendered: false, videoEl: {
      requestVideoFrameCallback(callback) { lateFrame = callback; return 7; },
      cancelVideoFrameCallback(handle) { cancelled = handle; }
    }};
    const replacement = { _firstFrameRendered: false };
    let attempts = 0;
    const sim = setup({
      launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: {} } })
    });
    failed.quit = () => sim.stopped.push("failed view");
    sim.app._onTransportFailed = () => assert.fail("unguarded transport failure");
    sim.app._relaunchTransport = function() {
      this._startStreamView(++attempts === 1 ? failed : replacement);
    };
    await sim.runTo(600);
    sim.app.streamView.webrtc.pc.connectionState = "failed";
    await sim.runTo(1800);
    assert.equal(sim.app.streamView, failed);
    if (failure === "transport") {
      sim.app._onTransportFailed("offline");
      failed._firstFrameRendered = true;
    }
    const afterRetry = failure === "timeout" ? 15000 : 3000;
    await sim.runTo(afterRetry);
    assert.equal(attempts, 2);
    assert.deepEqual(sim.stopped, ["failed view"]);
    assert.equal(cancelled, 7);
    failed._firstFrameRendered = true;
    lateFrame();
    sim.app._startStreamView(failed);
    await sim.runTo(afterRetry + 300);
    assert.equal(sim.app.streamView, replacement);
    assert.equal(sim.hidden(), false);
    replacement._firstFrameRendered = true;
    await sim.runTo(afterRetry + 600);
    assert.equal(sim.hidden(), true);
  }

  // A new handshake must not adopt a timed-out display launch or its late completion.
  const delayedStart = deferred();
  const abandoned = { _firstFrameRendered: false };
  const next = { _firstFrameRendered: false };
  let starts = 0;
  const hard = setup({
    async launch(app) {
      if (++starts === 1) {
        app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } });
      } else if (starts === 2) {
        app._startStreamView(abandoned);
        await delayedStart.promise;
        app._startStreamView({ _firstFrameRendered: true });
      } else {
        app._startStreamView(next);
      }
    }
  });
  abandoned.quit = () => hard.stopped.push("retired");
  await hard.runTo(600);
  hard.app.streamView.webrtc.ws.readyState = 3;
  await hard.runTo(15000);
  assert.deepEqual(hard.launches, ["1", "1", "1"]);
  assert.equal(hard.stopped.filter(item => item === "retired").length, 1);
  abandoned._firstFrameRendered = true;
  delayedStart.resolve();
  await hard.runTo(15500);
  assert.equal(hard.app.streamView, next);
  assert.equal(hard.hidden(), false);
  next._firstFrameRendered = true;
  await hard.runTo(16000);
  assert.equal(hard.hidden(), true);

  for (const event of ["pagehide", "beforeunload"]) {
    const pending = deferred();
    const startup = setup({ launch: async app => {
      await pending.promise;
      app._startStreamView({ _firstFrameRendered: true });
    } });
    await startup.runTo(300);
    startup.emit(event);
    pending.resolve();
    await new Promise(setImmediate);
    await startup.runTo(60000);
    assert.deepEqual(startup.stopped, ["abort"]);
    assert.deepEqual(startup.actions, ["window_state"]);
    assert.equal(startup.app.streamView, null);

    const handshake = deferred();
    const lost = setup({
      launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } }),
      onAction: ({ action }) => action === "reprobe_handshake" ? handshake.promise : undefined
    });
    await lost.runTo(600);
    lost.app.streamView.webrtc.ws.readyState = 3;
    await lost.runTo(2000);
    lost.emit(event);
    handshake.resolve({ ok: true });
    await new Promise(setImmediate);
    await lost.runTo(60000);
    assert.deepEqual(lost.launches, ["1"]);
    assert.deepEqual(lost.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  }

  const closeFailed = setup({ onAction: ({ action }) => action === "close" ? { ok: false } : undefined });
  await closeFailed.runTo(300);
  await closeFailed.elements.get("hl-cap-quit").onclick();
  assert.equal(closeFailed.elements.get("hl-veil-title").textContent, "窗口未能自动关闭");
  assert.deepEqual(closeFailed.keepaliveActions, ["close"]);
}

async function checkLanIceMacImeAndHdrHint() {
  // 1. Direct LAN UDP first: fallback loopback candidate uses priority 16777215 after 10ms,
  //    and is skipped if ICE already connected directly.
  const added = [];
  class FakePeerConnection {
    constructor(iceState = "checking", sigState = "have-remote-offer") {
      this.iceConnectionState = iceState;
      this.signalingState = sigState;
    }
    addIceCandidate(cand) { added.push({ pc: this, cand }); return Promise.resolve(); }
  }
  const lanSim = setup({
    context: { mediaPort: 54321, controllerOs: "macos" },
    appBindings: {
      RTCPeerConnection: FakePeerConnection,
      hdrClientCapability: async () => ({ ok: false, display: true, webgpu: false, decode: true }),
    }
  });
  const pcChecking = new FakePeerConnection("checking");
  const pcConnected = new FakePeerConnection("connected");
  pcChecking.addIceCandidate({ candidate: "candidate:1 1 UDP 2114977535 192.0.2.4 48550 typ host", sdpMid: "0", sdpMLineIndex: 0 });
  pcConnected.addIceCandidate({ candidate: "candidate:1 1 UDP 2114977535 192.0.2.4 48550 typ host", sdpMid: "0", sdpMLineIndex: 0 });
  assert.equal(added.length, 2);
  await lanSim.runTo(5);
  assert.equal(added.length, 2);
  await lanSim.runTo(25);
  assert.equal(added.length, 3);
  assert.equal(added[2].pc, pcChecking);
  assert.match(added[2].cand.candidate, /UDP 16777215 127\.0\.0\.1 54321 typ host/);

  // 2. macOS seamless IME: hl-ime-bar stays closed, and focus/first-frame auto-focuses _keyField.
  let keyFieldFocused = 0;
  const macView = {
    _firstFrameRendered: true,
    _gamingMode: false,
    _keyField: { style: {}, addEventListener() {}, focus() { keyFieldFocused++; } },
    _focusKeyField() { keyFieldFocused++; }
  };
  lanSim.app._startStreamView(macView);
  await lanSim.runTo(600);
  assert.ok(keyFieldFocused >= 1);
  const beforeFocus = keyFieldFocused;
  lanSim.emit("focus");
  assert.equal(keyFieldFocused, beforeFocus + 1);
  lanSim.window.__HOMELOOK_MENU_ACTION__("ime");
  assert.equal(lanSim.elements.get("hl-ime-bar").hidden, true);

  // 3. HDR inline hint when WebGPU is unavailable.
  lanSim.elements.get("hl-cap-host").onclick();
  await new Promise(setImmediate);
  assert.equal(lanSim.elements.get("hl-hdr-hint").hidden, false);
  assert.match(lanSim.elements.get("hl-hdr-hint").textContent, /WebGPU HDR/);

  // 4. Menu action "clipboard" opens preview popover without blind-pasting.
  lanSim.window.__HOMELOOK_MENU_ACTION__("clipboard");
  await new Promise(setImmediate);
  assert.equal(lanSim.elements.get("hl-clip-popover").hidden, false);

  // 5. Physical display device launch must force stream_match_display=false (preventing
  //    ChangeDisplaySettings 0x80070005 crash loop), while virtual display keeps true;
  //    and explicit 4:4:4 vs HDR user intent is strictly honored on outgoing /start.
  const physLaunches = [];
  const chromaSim = setup({
    context: {
      rawStreamSettings: {
        ...JSON.parse(defaultContext).rawStreamSettings,
        resolution: "device",
        chroma_444: true,
        hdr: false
      }
    }
  });
  const chromaBackend = {
    async launchApp(_host, _id, opts) {
      physLaunches.push({ id: _id, ...opts });
      return { status: "streaming" };
    }
  };
  chromaSim.configure(chromaBackend);
  await chromaSim.runTo(300);
  await chromaBackend.launchApp("native", "1", {
    stream_resolution: "device",
    stream_match_display: true,
    stream_allow_upscale: true,
    hdr_enabled: true,
    chroma_444_enabled: true
  });
  assert.equal(physLaunches[0].stream_match_display, false);
  assert.equal(physLaunches[0].stream_allow_upscale, false);
  assert.equal(physLaunches[0].chroma_444_enabled, true);
  assert.equal(physLaunches[0].hdr_enabled, false);

  await chromaBackend.launchApp("native", "2", {
    stream_resolution: "device",
    stream_match_display: true,
    stream_allow_upscale: true,
    hdr_enabled: true,
    chroma_444_enabled: true
  });
  assert.equal(physLaunches[1].stream_match_display, true);
  assert.equal(physLaunches[1].stream_allow_upscale, true);
  assert.equal(physLaunches[1].chroma_444_enabled, true);
  assert.equal(physLaunches[1].hdr_enabled, false);

  const hdrLaunches = [];
  const hdrSim = setup({
    context: {
      rawStreamSettings: {
        ...JSON.parse(defaultContext).rawStreamSettings,
        resolution: "device",
        chroma_444: false,
        hdr: true
      }
    }
  });
  const hdrBackend = {
    async launchApp(_host, _id, opts) {
      hdrLaunches.push({ id: _id, ...opts });
      return { status: "streaming" };
    }
  };
  hdrSim.configure(hdrBackend);
  await hdrSim.runTo(300);
  await hdrBackend.launchApp("native", "1", {
    stream_resolution: "device",
    stream_match_display: true,
    stream_allow_upscale: true,
    hdr_enabled: true,
    chroma_444_enabled: true
  });
  assert.equal(hdrLaunches[0].stream_match_display, false);
  assert.equal(hdrLaunches[0].hdr_enabled, true);
  assert.equal(hdrLaunches[0].chroma_444_enabled, false);

  // 6. Full macOS local IME routing: unmodified printable keys (even without keyCode 229)
  //    focus _keyField and stay local so macOS Pinyin composes natively; compositionstart keeps
  //    Space/Backspace/Enter local; shortcuts and Space/Enter outside composition still forward.
  const macImeListeners = new Map();
  let macKeyFieldFocused = false;
  const macKeyFieldClasses = new Set();
  const macKeyField = {
    value: "",
    style: {},
    classList: {
      add(c) { macKeyFieldClasses.add(c); },
      remove(c) { macKeyFieldClasses.delete(c); },
      contains(c) { return macKeyFieldClasses.has(c); }
    },
    focus() { macKeyFieldFocused = true; },
    addEventListener(name, fn) { macImeListeners.set(name, fn); }
  };
  const macImeTexts = [];
  const macImeKeys = [];
  const macImeView = {
    _firstFrameRendered: true, _gamingMode: false, _keyField: macKeyField,
    _sendTextInput: text => macImeTexts.push(text),
    handleKeyDown: e => macImeKeys.push(["down", e.key]),
    handleKeyUp: e => macImeKeys.push(["up", e.key]),
  };
  lanSim.app._startStreamView(macImeView);
  await lanSim.runTo(900);
  assert.equal(macKeyField.rows, 1);
  assert.equal(macKeyField.wrap, "off");
  // First letter 'n' on canvas (NOT keyCode 229) must stay local and focus _keyField.
  macImeView.handleKeyDown({ target: {}, key: "n", code: "KeyN", keyCode: 78, isComposing: false });
  macImeView.handleKeyUp({ target: {}, key: "n", code: "KeyN", keyCode: 78, isComposing: false });
  assert.equal(macKeyFieldFocused, true);
  assert.deepEqual(macImeKeys, []);
  // During active composition, Space/Backspace/Enter stay local and _keyField itself becomes the single visible
  // .hl-ime-composing pill so macOS NSTextInputClient docks the candidate bar with zero overlap.
  assert.equal(macKeyField.classList.contains("hl-ime-composing"), false);
  macImeListeners.get("compositionstart")({ data: "n" });
  assert.equal(macKeyField.classList.contains("hl-ime-composing"), true);
  macImeListeners.get("compositionupdate")({ data: "ni'hao" });
  assert.equal(macKeyField.classList.contains("hl-ime-composing"), true);
  assert.ok(parseInt(macKeyField.style.width, 10) >= 56);
  macImeView.handleKeyDown({ target: macKeyField, key: "Backspace", code: "Backspace", keyCode: 8 });
  macImeView.handleKeyDown({ target: macKeyField, key: " ", code: "Space", keyCode: 32 });
  assert.deepEqual(macImeKeys, []);
  macImeListeners.get("compositionend")({ data: "你好", stopImmediatePropagation() {} });
  assert.equal(macKeyField.classList.contains("hl-ime-composing"), false);
  assert.equal(macKeyField.style.width, "");
  assert.deepEqual(macImeTexts, ["你好"]);
  // Unmodified English letter 'a' arrives via insertText without raw keydown/keyup.
  macImeView.handleKeyDown({ target: macKeyField, key: "a", code: "KeyA", keyCode: 65 });
  macImeListeners.get("input")({ isComposing: false, inputType: "insertText", data: "a", stopImmediatePropagation() {} });
  macImeView.handleKeyUp({ target: macKeyField, key: "a", code: "KeyA", keyCode: 65 });
  assert.deepEqual(macImeTexts, ["你好", "a"]);
  assert.deepEqual(macImeKeys, []);
  // Outside composition, Enter, Space, and Cmd+C still forward normally.
  macImeView.handleKeyDown({ target: macKeyField, key: "Enter", code: "Enter", keyCode: 13 });
  macImeView.handleKeyDown({ target: macKeyField, key: " ", code: "Space", keyCode: 32 });
  macImeView.handleKeyDown({ target: macKeyField, key: "c", code: "KeyC", keyCode: 67, metaKey: true });
  assert.deepEqual(macImeKeys, [["down", "Enter"], ["down", " "], ["down", "c"]]);

  // 7. MoonlightWeb 0.5+ owned virtual display (id 1000 with device.gpu populated once MTT1337 is active)
  //    auto-upgrades active privacy curtain to hardware CCD exclusion (excludePhysical: true)
  //    and restores physical displays (excludePhysical: false) before switching back on VDD exit.
  const inactiveOwned = {
    id: 1000, name: "MoonlightWeb Virtual Display", isMadeForStream: true,
    device: { display: "virtual", key: "moonlightweb-virtual-display", model: "MoonlightWeb Virtual Display", owned: true }
  };
  const activeOwned = {
    id: 1000, name: "MoonlightWeb Virtual Display", isMadeForStream: true,
    device: { display: "virtual", gpu: "Test Virtual GPU", key: "moonlightweb-virtual-display", model: "MoonlightWeb Virtual Display", owned: true }
  };
  let ownedVddEnabled = false;
  const ownedSwitches = [];
  const ownedSim = setup({
    context: {
      virtualDisplayReady: true, defaultVirtualDisplay: true, defaultPrivacyMode: true, controllerOs: "macos"
    },
    appCards: [physical], hostCards: [physical], apps: [models[1], inactiveOwned],
    onAction(req) {
      if (req.action === "set_privacy_curtain") {
        return { ok: true, enabled: req.enabled, curtainActive: req.enabled, privacyGen: 1, physicalExcluded: Boolean(req.enabled && req.excludePhysical) };
      }
      if (req.action.startsWith("vdd_enter:")) {
        ownedVddEnabled = true;
        return { ok: true, virtual_active: true };
      }
      if (req.action === "vdd_exit") {
        ownedVddEnabled = false;
        return { ok: true, virtual_active: false };
      }
    },
    launch(app, id) {
      app._lastStreamHost = { uuid: "moonlightweb-native-host" };
      const list = ownedVddEnabled ? [models[1], activeOwned] : [models[1], inactiveOwned];
      app._lastStreamApp = list.find(m => String(m.id) === id);
      app._lastStreamingSettings = { stream_fps: 120 };
      app._startStreamView({ _firstFrameRendered: true });
    }
  });
  ownedSim.app._dualSupported = false;
  ownedSim.app.hostListView._refreshApps = async uuid => {
    const refreshed = { apps: ownedVddEnabled ? [models[1], activeOwned] : [models[1], inactiveOwned] };
    ownedSim.app.hostListView.appsByHost[uuid] = refreshed;
    return refreshed;
  };
  ownedSim.app._relaunchTransport = function() {
    ownedSwitches.push(this._lastStreamApp.id);
    this._startStreamView({ _firstFrameRendered: true });
  };
  await ownedSim.runTo(2500);
  assert.deepEqual(ownedSwitches, [1000]);
  const privacyReqs = ownedSim.requests.filter(r => r.action === "set_privacy_curtain");
  // First privacy request before VDD is software curtain (excludePhysical: false);
  // second automatically upgrades to hardware CCD blackout (excludePhysical: true) once VDD activates!
  assert.equal(privacyReqs[0].excludePhysical, false);
  assert.equal(privacyReqs.at(-1).excludePhysical, true);
  // Exiting VDD while hardware privacy blackout is active must downgrade to excludePhysical: false BEFORE switching back to display 1.
  await ownedSim.elements.get("hl-cap-vdd").onclick();
  await ownedSim.runTo(4000);
  assert.deepEqual(ownedSwitches, [1000, 1]);
  const afterExitPrivacy = ownedSim.requests.filter(r => r.action === "set_privacy_curtain");
  assert.equal(afterExitPrivacy.at(-1).excludePhysical, false);

  // 8. Physical microphone device selector persists MoonlightWeb's mw-mic-device key and hot-swaps live MicUplink.
  const micMuteCalls = [];
  const liveMic = {
    state: "live", muted: false, _device: null,
    async setMuted(m) {
      micMuteCalls.push([m, this._device?.id || ""]);
      this.muted = m;
      this.state = m ? "muted" : "live";
      return !m;
    }
  };
  const micStorage = new Map([
    ["mw-streaming-settings", '{"others_off":true}'],
    ["mw-hl-input", '{"mic":true,"gamepad":true,"swap":false}']
  ]);
  const micSim = setup({
    state: "streaming",
    context: { controllerOs: "macos" },
    storage: micStorage
  });
  micSim.window.navigator = {
    mediaDevices: {
      getUserMedia: async () => ({}),
      enumerateDevices: async () => [
        { kind: "audioinput", deviceId: "default", label: "Default" },
        { kind: "audioinput", deviceId: "mic-builtin", label: "内置麦克风" },
        { kind: "audioinput", deviceId: "mic-usb", label: "USB 桌面麦克风" }
      ]
    }
  };
  const globalNavDesc = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  Object.defineProperty(globalThis, "navigator", { value: micSim.window.navigator, configurable: true });
  try {
    micSim.app._startStreamView({ _firstFrameRendered: true, _mic: liveMic });
    await micSim.runTo(500);
    micSim.elements.get("hl-cap-host").onclick();
    await new Promise(setImmediate);
    const devSelect = micSim.elements.get("hl-sp-mic-dev");
    assert.equal(devSelect.children.length, 3);
    devSelect.value = "mic-usb";
    await micSim.elements.get("hl-sp-apply").onclick();
    assert.deepEqual(JSON.parse(micStorage.get("mw-mic-device")), { id: "mic-usb", label: "USB 桌面麦克风" });
    assert.deepEqual(micMuteCalls, [[true, "mic-usb"], [false, "mic-usb"]]);
  } finally {
    if (globalNavDesc) Object.defineProperty(globalThis, "navigator", globalNavDesc);
    else delete globalThis.navigator;
  }

  // 9. Custom resolution, local custom/native scaling, live remote Windows DPI scaling, and latency mode Retina capping.
  const dpiActions = [];
  const customSaves = [];
  let resolvedArgs = null;
  const perfSim = setup({
    state: "streaming",
    context: {
      controllerOs: "macos",
      remoteOs: "windows",
      virtualDisplayReady: true,
      rawStreamSettings: {
        quality_preset: "original",
        bitrate_mbps: 60,
        fps: 120,
        resolution: "device",
        custom_width: 1920,
        custom_height: 1080,
        scale_mode: "contain",
        scale_percent: 100,
        remote_dpi_scale: 0,
        performance_mode: "balanced",
        video_codec: "hevc",
        chroma_444: true,
        hdr: false,
        video_enhancement: true,
        mute_host_audio: true,
      },
    },
    onAction(req) {
      if (req.action === "set_dpi_scale") {
        dpiActions.push(req.percent);
        return { ok: true, dpi_scale: req.percent };
      }
      if (req.action === "save_stream_settings") {
        customSaves.push(req.settings);
        const s = req.settings;
        return {
          ok: true,
          streamSettings: s,
          moonlight: {
            stream_resolution: s.resolution === "custom" ? "custom" : "device",
            stream_custom_width: s.custom_width || 1920,
            stream_custom_height: s.custom_height || 1080,
            stream_height: s.custom_height || 1080,
            stream_fps: s.fps || 120,
            chroma_444_enabled: s.performance_mode === "latency" ? false : Boolean(s.chroma_444),
            hdr_enabled: false,
            video_enhancement: s.performance_mode === "latency" ? "off" : (s.video_enhancement ? "on" : "off"),
          },
        };
      }
      return { ok: true };
    },
  });
  perfSim.window.innerWidth = 1512;
  perfSim.window.innerHeight = 949;
  perfSim.window.devicePixelRatio = 2;
  perfSim.window.__HOMELOOK_RESOLVE_STREAM_SIZE__ = choice => {
    resolvedArgs = choice;
    return { height: choice.customHeight || 1080, aspect: `${choice.customWidth || 1920}:${choice.customHeight || 1080}`, followsScreen: false };
  };
  let relaunches = 0;
  perfSim.app._dualSupported = false;
  perfSim.app._lastStreamingSettings = { stream_fps: 120 };
  perfSim.app._relaunchTransport = async () => { relaunches++; };
  perfSim.app._startStreamView({
    _firstFrameRendered: true,
    canvas: { width: 2560, height: 1600, getBoundingClientRect: () => ({ left: 10, top: 20, width: 1280, height: 800 }) },
    _computeMediaRect() { return { left: 0, top: 0, width: 100, height: 100 }; },
    _invalidateMediaRect() {},
  });
  await perfSim.runTo(500);
  // Live remote Windows DPI scale + local custom 125% scaling apply with ZERO stream reconnect.
  perfSim.elements.get("hl-cap-host").onclick();
  perfSim.elements.get("hl-sp-scale").value = "custom";
  perfSim.elements.get("hl-sp-scale").onchange();
  assert.equal(perfSim.elements.get("hl-sp-scale-pct-field").hidden, false);
  perfSim.elements.get("hl-sp-scale-pct").value = "125";
  perfSim.elements.get("hl-sp-dpi").value = "150";
  await perfSim.elements.get("hl-sp-apply").onclick();
  assert.equal(relaunches, 0);
  assert.deepEqual(dpiActions, [150]);
  assert.equal(perfSim.elements.get("hl-sp-scale").value, "custom");
  assert.deepEqual({ ...perfSim.app.streamView._computeMediaRect() }, { left: 10, top: 20, width: 1280, height: 800 });

  // Custom resolution + performance_mode: "latency" forces 4:4:4 & sharpening off and passes customWidth/customHeight.
  perfSim.elements.get("hl-cap-host").onclick();
  perfSim.elements.get("hl-sp-perf").value = "latency";
  perfSim.elements.get("hl-sp-perf").onchange();
  assert.equal(perfSim.elements.get("hl-sp-chroma").checked, false);
  assert.equal(perfSim.elements.get("hl-sp-enhance").checked, false);
  perfSim.elements.get("hl-sp-resolution").value = "custom";
  perfSim.elements.get("hl-sp-resolution").onchange();
  assert.equal(perfSim.elements.get("hl-sp-custom-res-field").hidden, false);
  perfSim.elements.get("hl-sp-custom-w").value = "2560";
  perfSim.elements.get("hl-sp-custom-h").value = "1600";
  await perfSim.elements.get("hl-sp-apply").onclick();
  assert.equal(relaunches, 1);
  assert.deepEqual({ ...resolvedArgs }, { mode: "custom", height: 1600, customWidth: 2560, customHeight: 1600 });

  // 10. UU-style categorized shortcuts (Win+Shift+S / Ctrl+Shift+Esc) and Mini-Mode HUD + opacity control.
  const comboSent = [];
  const opacityReqs = [];
  const miniSim = setup({
    state: "streaming",
    context: { controllerOs: "macos", remoteOs: "windows" },
    onAction(req) {
      if (req.action === "toggle_mini") return { ok: true, mini: true, fullscreen: false };
      if (req.action === "set_window_opacity") {
        opacityReqs.push(req.opacity);
        return { ok: true, opacity: req.opacity };
      }
      return { ok: true };
    },
  });
  miniSim.app._startStreamView({
    _firstFrameRendered: true,
    webrtc: { send(msg) { comboSent.push(msg); } },
  });
  await miniSim.runTo(500);
  miniSim.elements.get("hl-cap-keys").onclick();
  miniSim.elements.get("hl-key-snip").onclick();
  assert.equal(miniSim.elements.get("hl-keys").hidden, true);
  assert.deepEqual(
    comboSent.splice(0).map(m => [m.type, m.code, m.metaKey, m.shiftKey]),
    [
      ["keydown", "MetaLeft", true, false],
      ["keydown", "ShiftLeft", true, true],
      ["keydown", "KeyS", true, true],
      ["keyup", "KeyS", true, true],
      ["keyup", "ShiftLeft", true, false],
      ["keyup", "MetaLeft", false, false],
    ]
  );
  // Entering mini mode collapses full toolbar/popovers and enables compact mini HUD with opacity stepping.
  miniSim.elements.get("hl-cap-keys").onclick();
  assert.equal(miniSim.elements.get("hl-keys").hidden, false);
  await miniSim.elements.get("hl-cap-mini").onclick();
  assert.equal(miniSim.body.classList.contains("hl-mini-mode"), true);
  assert.equal(miniSim.elements.get("hl-keys").hidden, true);
  await miniSim.elements.get("hl-mini-opacity").onclick();
  assert.deepEqual(opacityReqs, [0.85]);
  assert.equal(miniSim.elements.get("hl-mini-opacity").textContent, "85%");

  // 11. Regression tests: missing mic uplink must toast ONCE and auto-hide (no null===undefined 250ms loop);
  // macOS remote host disables mic cleanly, uses in-process CGVirtualDisplay without Windows vdd_enter,
  // and EasyTier UDP route displays "直连 UDP".
  const winNoMicStorage = new Map([["mw-hl-input", JSON.stringify({ mic: true })]]);
  const winNoMic = setup({
    state: "streaming",
    storage: winNoMicStorage,
    context: { controllerOs: "windows", remoteOs: "windows", route: { path: "direct", proto: "udp" } },
  });
  winNoMic.app._startStreamView({ _firstFrameRendered: true, _micWhy: "no virtual microphone installed" });
  await winNoMic.runTo(500);
  assert.equal(winNoMic.elements.get("hl-toast").hidden, false);
  assert.match(winNoMic.elements.get("hl-toast").textContent, /虚拟声卡/);
  assert.match(winNoMic.elements.get("hl-cap-status").textContent, /直连 UDP/);
  // Toast must auto-hide after 2200ms rather than looping forever every 250ms tick.
  await winNoMic.runTo(3500);
  assert.equal(winNoMic.elements.get("hl-toast").hidden, true);

  const macHostStorage = new Map([["mw-hl-input", JSON.stringify({ mic: true })]]);
  const macVddCards = [
    { id: "1", name: "Display 1", art: "host" },
    { id: "1000", name: "MoonlightWeb Virtual Display", art: "host" },
  ];
  const macVddModels = [
    { id: 1, device: { display: "builtin", os: "macos" } },
    { id: 1000, device: { display: "virtual", key: "moonlightweb-virtual-display", os: "macos", owned: true } },
  ];
  const macHiDpiCard = { id: "3", name: "Display 3", art: "host" };
  const macHiDpiModel = { id: 3, device: { display: "external", key: "18508-1-1", model: "HomeLook Virtual Display", os: "macos" } };
  const macActions = [];
  let macVddCreated = false;
  const macHostSim = setup({
    state: "streaming",
    storage: macHostStorage,
    appCards: macVddCards,
    hostCards: macVddCards,
    apps: macVddModels,
    context: {
      controllerOs: "windows",
      remoteOs: "macos",
      virtualDisplayReady: true,
      route: { path: "direct", proto: "udp" },
    },
    onAction(req) {
      macActions.push(req.action);
      if (req.action.startsWith("vdd_enter:")) {
        macVddCreated = true;
        return { ok: true, virtual_active: true, hidpi: true };
      }
      if (req.action === "vdd_exit") {
        macVddCreated = false;
        return { ok: true, virtual_active: false };
      }
      if (req.action === "set_dpi_scale") {
        return { ok: true, dpi_scale: req.percent };
      }
      return { ok: true };
    },
  });
  macHostSim.window.innerWidth = 1920;
  macHostSim.window.innerHeight = 1080;
  macHostSim.window.devicePixelRatio = 2;
  const macRelaunchedIds = [];
  macHostSim.app._selectedHost = { uuid: "moonlightweb-native-host" };
  macHostSim.app._lastStreamingSettings = { stream_fps: 120 };
  macHostSim.app.hostListView._refreshApps = async () => {
    const list = macVddCreated ? [...macVddModels, macHiDpiModel] : macVddModels;
    macHostSim.app.hostListView.appsByHost["moonlightweb-native-host"] = { apps: list };
    return { apps: list };
  };
  macHostSim.app._relaunchTransport = function() {
    macRelaunchedIds.push(this._lastStreamApp?.id);
    this._startStreamView({ _firstFrameRendered: true });
  };
  macHostSim.app._startStreamView({ _firstFrameRendered: true, _micWhy: "a microphone cannot be played into a Mac host yet" });
  await macHostSim.runTo(600);
  // macOS host must never show mic error toast, disables mic toggle, and exposes HiDPI remote scale.
  assert.equal(macHostSim.elements.get("hl-toast").hidden, true);
  macHostSim.elements.get("hl-cap-host").onclick();
  assert.equal(macHostSim.elements.get("hl-sp-mic").disabled, true);
  assert.equal(macHostSim.elements.get("hl-sp-mic").checked, false);
  assert.equal(macHostSim.elements.get("hl-sp-dpi-field").hidden, false);
  assert.match(macHostSim.elements.get("hl-mic-state").textContent, /macOS 暂不支持/);
  macHostSim.elements.get("hl-sp-cancel").onclick();
  // Clicking VDD on macOS calls HiDPI vdd_enter with controller DPR (3840x2160@120s200) and switches to 18508-1-1 (id 3), NOT 1x id 1000.
  void macHostSim.elements.get("hl-cap-vdd").onclick();
  await macHostSim.runTo(1800);
  assert.ok(macActions.includes("vdd_enter:3840x2160@120s200"), `expected HiDPI vdd_enter, got ${macActions}`);
  assert.deepEqual(macRelaunchedIds, [3]);
  assert.equal(macHostSim.elements.get("hl-cap-vdd").classList.contains("is-active"), true);
  // Changing remote DPI scale to 150% while macOS HiDPI VDD is active calls set_dpi_scale live without reconnecting.
  macHostSim.elements.get("hl-cap-host").onclick();
  macHostSim.elements.get("hl-sp-dpi").value = "150";
  await macHostSim.elements.get("hl-sp-apply").onclick();
  assert.ok(macActions.includes("set_dpi_scale"));
  assert.deepEqual(macRelaunchedIds, [3]);
  // Exiting VDD on macOS unmirrors/destroys virtual display first (`vdd_exit`), then refreshes apps and restores physical display 1.
  const macOrder = [];
  const origRelaunch = macHostSim.app._relaunchTransport;
  macHostSim.app._relaunchTransport = function() {
    macOrder.push("relaunch:" + this._lastStreamApp?.id + ":vdd=" + macVddCreated);
    return origRelaunch.call(this);
  };
  await macHostSim.elements.get("hl-cap-vdd").onclick();
  await macHostSim.runTo(2400);
  assert.deepEqual(macRelaunchedIds, [3, 1]);
  assert.ok(macActions.includes("vdd_exit"));
  assert.deepEqual(macOrder, ["relaunch:1:vdd=false"]);
  assert.equal(macVddCreated, false);
  assert.equal(macHostSim.elements.get("hl-cap-vdd").classList.contains("is-active"), false);

  // 12. macOS lock-screen remote unlock: initial locked state acknowledges first_frame immediately,
  // pauses stream launch, rejects wrong password, and launches desktop stream on success.
  const unlockPasswords = [];
  const lockedMac = setup({
    context: { controllerOs: "windows", remoteOs: "macos", screenLocked: true, prelogin: false },
    onAction(req) {
      if (req.action === "unlock_remote") {
        unlockPasswords.push(req.password);
        if (req.password === "bad") {
          return { ok: false, unlocked: false, wrong_password: true, error: "密码错误，请重试" };
        }
        return { ok: true, unlocked: true, screen_locked: false, prelogin_handoff: false };
      }
      return { ok: true };
    },
    launch(app) {
      app._startStreamView({ _firstFrameRendered: true });
    },
  });
  await lockedMac.runTo(500);
  assert.ok(lockedMac.actions.includes("first_frame"));
  assert.equal(lockedMac.launches.length, 0);
  assert.equal(lockedMac.elements.get("hl-unlock-box").hidden, false);
  // Wrong password keeps modal visible and shows error.
  lockedMac.elements.get("hl-unlock-pw").value = "bad";
  await lockedMac.elements.get("hl-unlock-box").onsubmit({ preventDefault() {} });
  assert.equal(lockedMac.elements.get("hl-unlock-err").hidden, false);
  assert.equal(lockedMac.elements.get("hl-unlock-err").textContent, "密码错误，请重试");
  assert.equal(lockedMac.launches.length, 0);
  // Correct password hides unlock box and launches desktop stream.
  lockedMac.elements.get("hl-unlock-pw").value = "goodpass";
  await lockedMac.elements.get("hl-unlock-box").onsubmit({ preventDefault() {} });
  await lockedMac.runTo(1200);
  assert.deepEqual(unlockPasswords, ["bad", "goodpass"]);
  assert.equal(lockedMac.elements.get("hl-unlock-box").hidden, true);
  assert.deepEqual(lockedMac.launches, ["1"]);
  assert.equal(lockedMac.hidden(), true);

  // 13. macOS prelogin LoginWindow handoff: unlock polls reprobe_handshake until Aqua takes over,
  // persists new safePin into sessionStorage, and reloads into the live MoonlightWeb session.
  let reprobeStep = 0;
  const preloginMac = setup({
    context: { controllerOs: "windows", remoteOs: "macos", screenLocked: true, prelogin: true, safePin: "" },
    onAction(req) {
      if (req.action === "unlock_remote") {
        return { ok: true, unlocked: true, screen_locked: false, prelogin_handoff: true };
      }
      if (req.action === "reprobe_handshake") {
        reprobeStep++;
        if (reprobeStep < 2) return { ok: true, prelogin: true, screenLocked: true, safePin: "" };
        return { ok: true, prelogin: false, screenLocked: false, safePin: "654321", certPromoted: true };
      }
      return { ok: true };
    },
  });
  await preloginMac.runTo(400);
  assert.equal(preloginMac.elements.get("hl-unlock-box").hidden, false);
  preloginMac.elements.get("hl-unlock-pw").value = "loginpass";
  await preloginMac.elements.get("hl-unlock-box").onsubmit({ preventDefault() {} });
  await preloginMac.runTo(3500);
  assert.equal(preloginMac.reloads(), 1);
  assert.equal(preloginMac.sessionStore.get("hl-handoff-pin"), "654321");

  // 14. macOS host smoothness guards: clamp outgoing FPS <= 120 (prevents VideoToolbox 640Mbps
  // overshoot & LinkFreeze), disable 1000Hz pointerrawupdate in desktop mode, and coalesce
  // absolute mousemove packets to <= 120Hz while flushing immediately before clicks.
  const launchedSettings = [];
  const vddActions = [];
  const sentHostMsgs = [];
  const macSmoothStorage = new Map();
  let macSmoothView = null;
  const macSmooth = setup({
    storage: macSmoothStorage,
    context: {
      controllerOs: "windows",
      remoteOs: "macos",
      virtualDisplayReady: true,
      defaultVirtualDisplay: true,
      rawStreamSettings: {
        quality_preset: "custom",
        bitrate_mbps: 120,
        fps: 240,
        resolution: "2160p",
        performance_mode: "latency",
        gaming_mode: false,
      },
      moonlightSettings: {
        stream_bitrate: 120000,
        stream_bitrate_auto: false,
        stream_fps: 240,
        stream_resolution: "fixed",
        stream_height: 2160,
        video_codec: "hevc",
      },
    },
    onAction(req) {
      if (typeof req.action === "string" && req.action.startsWith("vdd_enter:")) {
        vddActions.push(req.action);
        return { ok: true, virtual_active: true, hidpi: true };
      }
      return { ok: true };
    },
    launch(app, id, settings) {
      launchedSettings.push({ id, fps: settings?.stream_fps, fpsMax: settings?.stream_fps_max });
      macSmoothView = {
        _firstFrameRendered: true,
        _gamingMode: false,
        _sendToHost(msg) { sentHostMsgs.push(msg); },
      };
      app._startStreamView(macSmoothView);
    },
  });
  // Configure backend wrapper and invoke launchApp with 240fps to verify prepareLaunch clamp.
  const fakeBackend = {
    async launchApp(host, id, opts) {
      launchedSettings.push({ backend: true, id, fps: opts.stream_fps, fpsMax: opts.stream_fps_max });
      return { status: "ok" };
    }
  };
  macSmooth.configure(fakeBackend);
  await fakeBackend.launchApp("h", "1", { stream_fps: 240, stream_bitrate: 120000 });
  assert.equal(macSmoothStorage.get("mw_raw_pointer"), "0");
  assert.equal(launchedSettings[0].fps, 120);
  assert.equal(launchedSettings[0].fpsMax, 120);
  await macSmooth.runTo(1500);
  assert.ok(vddActions.some(a => a.includes("@120")), "expected macOS vdd_enter capped at 120Hz, got: " + JSON.stringify(vddActions));
  assert.ok(macSmoothView, "expected macOS streamView bound");
  // Simulate 1000Hz burst of absolute mouse moves followed by a click.
  sentHostMsgs.length = 0;
  macSmoothView._sendToHost({ type: "mousemove", x: 10, y: 10, referenceWidth: 1920, referenceHeight: 1080 });
  macSmoothView._sendToHost({ type: "mousemove", x: 12, y: 12, referenceWidth: 1920, referenceHeight: 1080 });
  macSmoothView._sendToHost({ type: "mousemove", x: 20, y: 25, referenceWidth: 1920, referenceHeight: 1080 });
  assert.equal(sentHostMsgs.length, 1, "burst moves within 16ms should coalesce");
  assert.equal(sentHostMsgs[0].x, 10);
  // Click must immediately flush latest move (20, 25) right before mousedown!
  macSmoothView._sendToHost({ type: "mousedown", button: 0 });
  assert.equal(sentHostMsgs.length, 3);
  assert.deepEqual(sentHostMsgs.map(m => m.type + (m.x != null ? ":" + m.x : "")), ["mousemove:10", "mousemove:20", "mousedown"]);
  // Trailing flush delivers resting position after 16ms.
  macSmoothView._sendToHost({ type: "mousemove", x: 99, y: 88, referenceWidth: 1920, referenceHeight: 1080 });
  assert.equal(sentHostMsgs.length, 3);
  await macSmooth.runTo(1525);
  assert.equal(sentHostMsgs.length, 4);
  assert.equal(sentHostMsgs[3].x, 99);
  // Relative gaming moves must pass straight through unthrottled.
  macSmoothView._gamingMode = true;
  macSmoothView._sendToHost({ type: "mousemove", deltaX: 3, deltaY: -2 });
  macSmoothView._sendToHost({ type: "mousemove", deltaX: 4, deltaY: -1 });
  assert.equal(sentHostMsgs.length, 6);

  // 15. Desktop Windows controller guards: never trap focus in mobile _kbdCapture, auto-create
  //     _keyField for clean Windows Chinese IME (no "ccacao操作b吧" partial-pinyin echo), and
  //     filter FakeIP (198.18.0.0/15) / Clash ULA (fdfe:dcba::) ICE candidates.
  const iceAdded = [];
  class FilterPeerConnection {
    constructor() { this.iceConnectionState = "checking"; this.signalingState = "have-remote-offer"; }
    addIceCandidate(cand) { iceAdded.push(cand); return Promise.resolve(); }
  }
  const winDesk = setup({
    context: { mediaPort: 55555, controllerOs: "windows", remoteOs: "macos" },
    appBindings: { RTCPeerConnection: FilterPeerConnection },
  });
  const pcFilter = new FilterPeerConnection();
  pcFilter.addIceCandidate({ candidate: "candidate:1 1 UDP 2116025599 fdfe:dcba:9876::1 48550 typ host", sdpMid: "0", sdpMLineIndex: 0 });
  pcFilter.addIceCandidate({ candidate: "candidate:2 1 UDP 2114977279 198.18.0.1 48550 typ host", sdpMid: "0", sdpMLineIndex: 0 });
  pcFilter.addIceCandidate({ candidate: "candidate:3 1 UDP 2114977535 192.0.2.39 48550 typ host", sdpMid: "0", sdpMLineIndex: 0 });
  assert.equal(iceAdded.length, 1);
  assert.match(iceAdded[0].candidate, /192\.0\.2\.39/);
  await winDesk.runTo(25);
  assert.equal(iceAdded.length, 2);
  assert.match(iceAdded[1].candidate, /127\.0\.0\.1 55555/);

  let mobileKbdFocused = 0;
  let mobileKbdBlurred = 0;
  const mobileKbdListeners = new Map();
  const mobileKbd = {
    focus() { mobileKbdFocused++; },
    blur() { mobileKbdBlurred++; },
    addEventListener(name, fn) { mobileKbdListeners.set(name, fn); },
  };
  const appended = [];
  const winTexts = [];
  const winRawKeys = [];
  const winDesktopView = {
    _firstFrameRendered: true,
    _gamingMode: false,
    _rootEl: { appendChild(node) { appended.push(node); } },
    _kbdCapture: mobileKbd,
    _refocusCapture() { mobileKbd.focus(); },
    _sendTextInput(text) { winTexts.push(text); },
    handleKeyDown(e) { winRawKeys.push(e.key); },
    handleKeyUp() {},
  };
  winDesk.app._startStreamView(winDesktopView);
  await winDesk.runTo(600);
  assert.equal(appended.length, 1, "Windows desktop StreamView should mount invisible _keyField");
  assert.equal(winDesktopView._keyField, appended[0]);
  // Closing a popover must refocus _keyField, never mobile _kbdCapture.
  winDesk.elements.get("hl-cap-host").onclick();
  winDesk.elements.get("hl-sp-cancel").onclick();
  assert.equal(mobileKbdFocused, 0);
  // If anything tries to focus mobile _kbdCapture on desktop, blur it immediately.
  mobileKbdListeners.get("focus")();
  assert.equal(mobileKbdBlurred, 1);
  // Simulate Windows Chinese IME typing "操作" (Process/229 + insertCompositionText "c","ca","cao" + compositionend "操作").
  const kf = winDesktopView._keyField;
  winDesktopView.handleKeyDown({ target: kf, key: "Process", keyCode: 229, code: "KeyC", isComposing: true });
  kf.listeners.get("compositionstart")?.[0]({ data: "c" });
  kf.value = "c";
  let stoppedC = false;
  kf.listeners.get("input")?.[0]({ isComposing: true, inputType: "insertCompositionText", data: "c", stopImmediatePropagation() { stoppedC = true; } });
  kf.value = "ca";
  kf.listeners.get("compositionupdate")?.[0]({ data: "ca" });
  let stoppedCa = false;
  kf.listeners.get("input")?.[0]({ isComposing: true, inputType: "insertCompositionText", data: "ca", stopImmediatePropagation() { stoppedCa = true; } });
  assert.equal(stoppedC, true);
  assert.equal(stoppedCa, true);
  assert.deepEqual(winTexts, [], "intermediate pinyin must never be sent");
  assert.deepEqual(winRawKeys, [], "IME Process keys must be swallowed");
  kf.listeners.get("compositionend")?.[0]({ data: "操作", stopImmediatePropagation() {} });
  assert.deepEqual(winTexts, ["操作"]);
  // Outside composition, plain English keys still forward directly on Windows.
  winDesktopView.handleKeyDown({ target: kf, key: "a", keyCode: 65, code: "KeyA", isComposing: false });
  assert.deepEqual(winRawKeys, ["a"]);
}

let simulationCompleted = false;
process.once("beforeExit", () => {
  if (!process.exitCode) assert.ok(simulationCompleted, "display simulation did not finish");
});
run().then(checkDisplayDetection).then(checkCurtainPrivacy).then(checkVirtualDisplay).then(checkWindowState)
  .then(checkPrivacyAcknowledgement).then(checkStreamSettings).then(checkStreamInput)
  .then(checkMicrophoneRecovery).then(checkSharedInputs).then(checkStreamTransfers)
  .then(checkFirstFrameAndNotices).then(checkSmartNetwork).then(checkReconnect).then(checkRecoveryGuards)
  .then(checkLanIceMacImeAndHdrHint)
  .then(() => { simulationCompleted = true; })
  .catch(error => { console.error(error); process.exitCode = 1; });
