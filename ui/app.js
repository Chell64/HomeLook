const invoke = (cmd, args = {}) => window.__TAURI__.core.invoke(cmd, args);
const listen = (ev, cb) => window.__TAURI__.event.listen(ev, cb);

const els = {
  dot: document.getElementById("status-dot"),
  pill: document.getElementById("status-pill"),
  p2pPill: document.getElementById("p2p-pill"),
  hostToggle: document.getElementById("host-toggle"),
  hostIp: document.getElementById("host-ip"),
  deviceId: document.getElementById("device-id"),
  passcode: document.getElementById("passcode"),
  btnCopyId: document.getElementById("btn-copy-id"),
  btnTogglePass: document.getElementById("btn-toggle-pass"),
  btnRotatePass: document.getElementById("btn-rotate-pass"),
  btnCopyBundle: document.getElementById("btn-copy-bundle"),
  connectForm: document.getElementById("connect-form"),
  inputTargetId: document.getElementById("input-target-id"),
  inputTargetPass: document.getElementById("input-target-pass"),
  btnConnect: document.getElementById("btn-connect"),
  recentWrap: document.getElementById("recent-wrap"),
  recentList: document.getElementById("recent-list"),
  btnMobile: document.getElementById("btn-mobile"),
  modalMobile: document.getElementById("modal-mobile"),
  mobileQr: document.getElementById("mobile-qr"),
  mobileKv: document.getElementById("mobile-kv"),
  btnSettings: document.getElementById("btn-settings"),
  modalSettings: document.getElementById("modal-settings"),
  inputPeers: document.getElementById("input-peers"),
  btnSavePeers: document.getElementById("btn-save-peers"),
  btnResetPeers: document.getElementById("btn-reset-peers"),
  toast: document.getElementById("toast"),
};

let state = null;
let showPass = false;
let toastTimer = null;

function formatDeviceId(raw) {
  const digits = String(raw || "").replace(/\D/g, "").slice(0, 9);
  return digits.replace(/(\d{3})(?=\d)/g, "$1 ").trim();
}

function showToast(msg) {
  els.toast.textContent = msg;
  els.toast.classList.remove("hidden");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => els.toast.classList.add("hidden"), 2200);
}

async function copyText(text, label) {
  try {
    await navigator.clipboard.writeText(text);
    showToast(`已复制${label}`);
  } catch {
    showToast("复制失败");
  }
}

function renderState(s) {
  state = s;
  els.deviceId.textContent = formatDeviceId(s.device_id);
  els.passcode.textContent = showPass ? s.passcode : "••••••";
  els.btnTogglePass.textContent = showPass ? "隐藏" : "显示";
  els.hostToggle.checked = Boolean(s.host_enabled);
  els.hostIp.textContent = s.host_ip || "--";

  els.dot.className = "brand-dot";
  if (!s.host_enabled) {
    els.dot.classList.add("stopped");
    els.pill.textContent = "已停止";
  } else if (s.host_status === "ready") {
    els.dot.classList.add("ready");
    els.pill.textContent = s.tun_mode === "no-tun" ? "就绪 (No-TUN)" : "就绪";
  } else if (s.host_status === "error") {
    els.dot.classList.add("error");
    els.pill.textContent = "异常";
  } else {
    els.pill.textContent = "启动中";
  }

  if (s.p2p_active) {
    els.p2pPill.classList.remove("hidden");
  } else {
    els.p2pPill.classList.add("hidden");
  }

  const recents = s.recent_peers || [];
  if (recents.length > 0) {
    els.recentWrap.classList.remove("hidden");
    els.recentList.innerHTML = "";
    for (const item of recents) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "recent-chip";
      btn.innerHTML = `<span class="mono">${formatDeviceId(item.device_id)}</span><span>${item.hostname || ""}</span>`;
      btn.addEventListener("click", () => {
        els.inputTargetId.value = formatDeviceId(item.device_id);
        els.inputTargetPass.value = item.passcode || "";
        els.inputTargetPass.focus();
      });
      els.recentList.appendChild(btn);
    }
  } else {
    els.recentWrap.classList.add("hidden");
  }
}

async function refresh() {
  try {
    const s = await invoke("get_state");
    renderState(s);
  } catch (err) {
    showToast(String(err));
  }
}

els.inputTargetId.addEventListener("input", () => {
  els.inputTargetId.value = formatDeviceId(els.inputTargetId.value);
});

els.inputTargetPass.addEventListener("input", () => {
  els.inputTargetPass.value = els.inputTargetPass.value.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 6);
});

els.btnCopyId.addEventListener("click", () => {
  if (state) copyText(state.device_id, "设备码");
});

els.btnTogglePass.addEventListener("click", () => {
  showPass = !showPass;
  if (state) renderState(state);
});

els.btnRotatePass.addEventListener("click", async () => {
  try {
    const s = await invoke("rotate_passcode");
    showPass = true;
    renderState(s);
    showToast("验证码已刷新");
  } catch (err) {
    showToast(String(err));
  }
});

els.btnCopyBundle.addEventListener("click", () => {
  if (!state) return;
  copyText(`设备码: ${formatDeviceId(state.device_id)}\n验证码: ${state.passcode}`, "连接信息");
});

els.hostToggle.addEventListener("change", async () => {
  try {
    const s = await invoke("set_host_enabled", { enabled: els.hostToggle.checked });
    renderState(s);
  } catch (err) {
    showToast(String(err));
    await refresh();
  }
});

els.connectForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  const targetId = els.inputTargetId.value.replace(/\D/g, "");
  const passcode = els.inputTargetPass.value.trim().toUpperCase();
  if (targetId.length !== 9 || passcode.length < 4) {
    showToast("请输入 9 位设备码和验证码");
    return;
  }
  els.btnConnect.disabled = true;
  els.btnConnect.textContent = "连接中...";
  try {
    const res = await invoke("connect_remote", { deviceId: targetId, passcode });
    showToast(`已连接 ${res.hostname}`);
    await refresh();
  } catch (err) {
    showToast(String(err));
  } finally {
    els.btnConnect.disabled = false;
    els.btnConnect.textContent = "连接";
  }
});

els.btnMobile.addEventListener("click", async () => {
  try {
    const g = await invoke("get_mobile_guide");
    els.mobileQr.innerHTML = g.qr_svg;
    els.mobileKv.innerHTML = "";
    const rows = [
      ["网络名", g.network_name],
      ["密钥", g.network_secret],
      ["地址", g.url],
      ["PIN", g.access_pin || "--"],
    ];
    for (const [k, v] of rows) {
      const row = document.createElement("div");
      row.className = "kv-row";
      const keySpan = document.createElement("span");
      keySpan.className = "kv-key";
      keySpan.textContent = k;
      const valSpan = document.createElement("span");
      valSpan.className = "kv-val mono";
      valSpan.textContent = v;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "ghost-btn";
      btn.textContent = "复制";
      btn.addEventListener("click", () => copyText(v, k));
      row.append(keySpan, valSpan, btn);
      els.mobileKv.appendChild(row);
    }
    els.modalMobile.classList.remove("hidden");
  } catch (err) {
    showToast(String(err));
  }
});

els.btnSettings.addEventListener("click", () => {
  if (state) {
    els.inputPeers.value = (state.bootstrap_peers || []).join("\n");
  }
  els.modalSettings.classList.remove("hidden");
});

els.btnResetPeers.addEventListener("click", () => {
  els.inputPeers.value = "tcp://public.easytier.cn:11010\ntcp://public.easytier.top:11010";
});

els.btnSavePeers.addEventListener("click", async () => {
  const peers = els.inputPeers.value
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
  try {
    const s = await invoke("save_bootstrap_peers", { peers });
    renderState(s);
    els.modalSettings.classList.add("hidden");
    showToast("已保存");
  } catch (err) {
    showToast(String(err));
  }
});

for (const btn of document.querySelectorAll("[data-close]")) {
  btn.addEventListener("click", () => {
    document.getElementById(btn.dataset.close).classList.add("hidden");
  });
}

window.addEventListener("DOMContentLoaded", async () => {
  await refresh();
  await listen("homelook://state", (event) => {
    renderState(event.payload);
  });
  setInterval(refresh, 5000);
});
