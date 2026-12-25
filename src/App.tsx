import React, { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Check,
  Copy,
  Eye,
  EyeOff,
  ExternalLink,
  Gauge,
  Laptop,
  LoaderCircle,
  Monitor,
  Pencil,
  Play,
  Power,
  QrCode,
  RefreshCw,
  Settings,
  SlidersHorizontal,
  Trash2,
  X,
} from "lucide-react";
import packageJson from "../package.json";
import type {
  ConnectResult,
  MobileWebAccess,
  PeerProbeResult,
  RecentPeer,
  StreamSettings,
  StreamSettingsPatch,
  ThemeMode,
  UiState,
  UpdateInfo,
} from "./types";

type NavTab = "remote" | "devices" | "media" | "settings";

const THEME_STORAGE_KEY = "homelook-theme";
const MACOS_PERMISSIONS = [
  {
    kind: "screen",
    flag: "screen_recording_ok",
    label: "未授权录屏",
    action: "开启录屏权限",
  },
  {
    kind: "accessibility",
    flag: "accessibility_ok",
    label: "未授权辅助功能",
    action: "开启辅助功能",
  },
] as const;
const DEFAULT_PEERS = [
  "udp://183.230.36.171:11010",
  "tcp://183.230.36.171:11010",
  "udp://easytier.weiai.org.cn:11010",
];
const CLASH_DIRECT_RULES = [
  "# HomeLook Direct Rules (Clash / Mihomo)",
  "  - PROCESS-NAME,homelook.exe,DIRECT",
  "  - PROCESS-NAME,easytier-core.exe,DIRECT",
  "  - PROCESS-NAME,MoonlightWeb.exe,DIRECT",
  "  - PROCESS-NAME,homelook,DIRECT",
  "  - PROCESS-NAME,easytier-core,DIRECT",
  "  - PROCESS-NAME,MoonlightWeb,DIRECT",
  "  - IP-CIDR,10.64.0.0/10,DIRECT,no-resolve",
].join("\n");

const DEFAULT_STREAM_SETTINGS: StreamSettings = {
  quality_preset: "original",
  bitrate_mbps: 60,
  fps: 60,
  resolution: "device",
  custom_width: 1920,
  custom_height: 1080,
  scale_mode: "contain",
  scale_percent: 100,
  remote_dpi_scale: 0,
  performance_mode: "balanced",
  video_codec: "auto",
  chroma_444: false,
  hdr: false,
  gaming_mode: false,
  mute_host_audio: true,
  audio_source: "system",
  video_enhancement: false,
};

function formatDeviceId(raw: string): string {
  const digits = String(raw || "")
    .replace(/\D/g, "")
    .slice(0, 9);
  return digits.replace(/(\d{3})(?=\d)/g, "$1 ").trim();
}

function osShortLabel(os?: string): string {
  const v = (os || "").toLowerCase();
  if (v.includes("macos") || v.includes("darwin")) return "Mac";
  if (v.includes("linux")) return "Linux";
  if (v.includes("windows")) return "Win";
  return "PC";
}

function probeFailureLabel(error: PeerProbeResult["error"]) {
  if (error === "不支持TCP测速" || error === "不支持测速") return "不支持";
  if (error === "连接超时") return "超时";
  return "连接失败";
}

function Switch({
  checked,
  onChange,
  ariaLabel,
  disabled,
}: {
  checked: boolean;
  onChange: () => void;
  ariaLabel?: string;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={onChange}
      className={`relative inline-flex h-5 w-9 shrink-0 cursor-pointer items-center rounded-full transition-colors disabled:cursor-default ${
        checked ? "bg-sky-500" : "bg-slate-300 dark:bg-slate-600"
      }`}
    >
      <span
        className={`inline-block h-4 w-4 transform rounded-full bg-white shadow-sm transition-transform ${
          checked ? "translate-x-4" : "translate-x-0.5"
        }`}
      />
    </button>
  );
}

function SegmentedGroup<T extends string | number>({
  value,
  options,
  onChange,
}: {
  value: T;
  options: readonly { value: T; label: string }[];
  onChange: (val: T) => void;
}) {
  return (
    <div className="inline-flex flex-wrap gap-1 rounded-xl bg-slate-200/75 dark:bg-slate-800/90 p-1">
      {options.map((opt) => {
        const active = opt.value === value;
        return (
          <button
            key={String(opt.value)}
            type="button"
            onClick={() => onChange(opt.value)}
            className={`px-3 py-1 rounded-lg text-xs font-semibold transition cursor-pointer ${
              active
                ? "bg-white dark:bg-slate-700 text-sky-600 dark:text-sky-400 shadow-xs"
                : "text-slate-600 dark:text-slate-400 hover:text-slate-900 dark:hover:text-slate-200"
            }`}
          >
            {opt.label}
          </button>
        );
      })}
    </div>
  );
}

function WakeButton({
  peer,
  compact = false,
  showToast,
}: {
  peer: RecentPeer;
  compact?: boolean;
  showToast: (message: string) => void;
}) {
  const [waking, setWaking] = useState(false);
  if (!peer.mac_address?.trim()) return null;

  const wake = async () => {
    setWaking(true);
    try {
      await invoke("wake_recent_peer", { deviceId: peer.device_id });
      showToast("已发送唤醒请求");
    } catch (err) {
      showToast(String(err));
    } finally {
      setWaking(false);
    }
  };

  return (
    <button
      type="button"
      title="唤醒"
      aria-label="唤醒"
      disabled={waking}
      onClick={(e) => {
        e.stopPropagation();
        void wake();
      }}
      onDoubleClick={(e) => e.stopPropagation()}
      className={`inline-flex shrink-0 whitespace-nowrap items-center justify-center gap-1 text-xs font-semibold text-sky-600 dark:text-sky-400 hover:bg-sky-500/15 transition cursor-pointer disabled:opacity-60 ${
        compact ? "size-5 rounded" : "px-2 py-1.5 rounded-lg bg-sky-500/10"
      }`}
    >
      {waking ? <LoaderCircle className="size-3.5 animate-spin" /> : <Power className="size-3.5" />}
      {!compact && "唤醒"}
    </button>
  );
}

type MobileDialogAccess = MobileWebAccess & { release_id: number };

function releaseMobilePin(access: MobileDialogAccess) {
  void invoke("release_mobile_web_pin", { releaseId: access.release_id }).catch(console.error);
}

function MobileWebButton({ showToast }: { showToast: (message: string) => void }) {
  const [loading, setLoading] = useState(false);
  const [access, setAccess] = useState<MobileDialogAccess | null>(null);
  const dialogRef = useRef<HTMLDialogElement>(null);

  const openAccess = async () => {
    setLoading(true);
    try {
      const next = await invoke<MobileDialogAccess>("get_mobile_web_access");
      if (dialogRef.current) setAccess(next);
      else releaseMobilePin(next);
    } catch (err) {
      showToast(String(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (!access) return;
    dialogRef.current?.showModal();
    return () => releaseMobilePin(access);
  }, [access]);

  return (
    <>
      <button
        type="button"
        aria-haspopup="dialog"
        disabled={loading}
        onClick={() => void openAccess()}
        className="inline-flex shrink-0 whitespace-nowrap items-center gap-1 px-2.5 py-2 rounded-xl text-xs font-semibold bg-sky-500/10 text-sky-600 dark:bg-sky-500/20 dark:text-sky-400 hover:bg-sky-500/18 transition cursor-pointer disabled:opacity-60"
      >
        {loading ? <LoaderCircle className="size-3.5 animate-spin" /> : <QrCode className="size-3.5" />}
        手机扫码
      </button>
      <dialog
        ref={dialogRef}
        aria-labelledby="mobile-web-title"
        onClose={() => setAccess(null)}
        onClick={(e) => {
          if (e.target === e.currentTarget) e.currentTarget.close();
        }}
        className="m-auto w-80 rounded-2xl bg-white text-slate-900 shadow-xl dark:bg-slate-800 dark:text-slate-100 backdrop:bg-slate-950/45"
      >
        {access && (
          <div className="flex flex-col items-center gap-3 p-5">
            <div className="flex w-full items-center justify-between">
              <h2 id="mobile-web-title" className="text-sm font-bold">手机扫码</h2>
              <button
                type="button"
                aria-label="关闭"
                onClick={() => dialogRef.current?.close()}
                className="grid size-7 place-items-center rounded-lg hover:bg-black/[0.06] dark:hover:bg-white/10 cursor-pointer"
              >
                <X className="size-4" />
              </button>
            </div>
            <img
              src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(access.qr_svg)}`}
              alt="手机访问二维码"
              className="size-56 rounded-xl bg-white p-2"
            />
            <span className="mono max-w-full break-all text-center text-xs text-slate-600 dark:text-slate-300 select-all">
              {access.url}
            </span>
            <div className="flex items-center gap-2 text-xs font-semibold">
              PIN
              <span className="mono text-lg font-bold tracking-widest select-all">{access.pin}</span>
            </div>
          </div>
        )}
      </dialog>
    </>
  );
}

export default function App() {
  const [tab, setTab] = useState<NavTab>("remote");
  const [state, setState] = useState<UiState | null>(null);
  const [pendingHostAction, setPendingHostAction] = useState<
    "starting" | "stopping" | null
  >(null);
  const [savingSettings, setSavingSettings] = useState(false);
  const [installingVirtualMic, setInstallingVirtualMic] = useState(false);
  const writesInFlightRef = useRef(0);
  const stateSeqRef = useRef(0);
  const pendingStreamRef = useRef<StreamSettingsPatch | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [checkingUpdates, setCheckingUpdates] = useState(false);
  const updateCheckRef = useRef(false);

  const [showPass, setShowPass] = useState(false);
  const [editingPass, setEditingPass] = useState(false);
  const [inlinePassInput, setInlinePassInput] = useState("");

  const [targetId, setTargetId] = useState("");
  const [targetPass, setTargetPass] = useState("");
  const [connecting, setConnecting] = useState(false);
  const connectingRef = useRef(false);
  const connectSeqRef = useRef(0);

  const [customPassInput, setCustomPassInput] = useState("");
  const [customWidthDraft, setCustomWidthDraft] = useState("1920");
  const [customHeightDraft, setCustomHeightDraft] = useState("1080");
  const [peersDraft, setPeersDraft] = useState<string | null>(null);
  const bootstrapPeers = state?.bootstrap_peers ?? DEFAULT_PEERS;
  const [probing, setProbing] = useState(false);
  const [probeResults, setProbeResults] = useState<Map<string, PeerProbeResult>>(new Map());

  const [toastMsg, setToastMsg] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  const [themeMode, setThemeMode] = useState<ThemeMode>(() => {
    const saved = localStorage.getItem(THEME_STORAGE_KEY);
    if (saved === "system" || saved === "light" || saved === "dark") {
      return saved;
    }
    return "system";
  });

  const handleInstallVirtualMic = async () => {
    if (installingVirtualMic) return;
    setInstallingVirtualMic(true);
    try {
      const next = await invoke<UiState>("install_virtual_mic");
      setState(next);
      if (next.virtual_mic_installed && !next.virtual_mic_needs_reboot) {
        showToast("虚拟麦克风声卡已就绪");
      } else if (next.virtual_mic_installed && next.virtual_mic_needs_reboot) {
        showToast("安装完成，重启电脑后生效");
      } else {
        showToast("安装完成，请稍后刷新查看状态");
      }
    } catch (err) {
      showToast(String(err));
    } finally {
      setInstallingVirtualMic(false);
    }
  };

  const showToast = (msg: string) => {
    setToastMsg(msg);
  };

  useEffect(() => {
    if (!toastMsg) return;
    const t = setTimeout(() => setToastMsg(null), 2200);
    return () => clearTimeout(t);
  }, [toastMsg]);

  useEffect(() => {
    localStorage.setItem(THEME_STORAGE_KEY, themeMode);
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      const dark =
        themeMode === "dark" || (themeMode === "system" && mq.matches);
      document.documentElement.classList.toggle("dark", dark);
      void invoke("set_window_theme", { dark }).catch(() => {});
    };
    apply();
    mq.addEventListener("change", apply);
    return () => mq.removeEventListener("change", apply);
  }, [themeMode]);

  const openReleasePage = (info: UpdateInfo) =>
    invoke<void>("open_release_page", { releaseUrl: info.release_url })
      .catch((err) => showToast(String(err)));

  const checkForUpdates = async (manual = false) => {
    if (updateCheckRef.current) return;
    updateCheckRef.current = true;
    setCheckingUpdates(true);
    try {
      const info = await invoke<UpdateInfo>("check_for_updates");
      setUpdateInfo(info);
      if (manual) {
        if (info.has_update) void openReleasePage(info);
        else showToast("已是最新版本");
      }
    } catch (err) {
      if (manual) showToast(String(err));
    } finally {
      updateCheckRef.current = false;
      setCheckingUpdates(false);
    }
  };

  useEffect(() => {
    void checkForUpdates();
  }, []);

  const refreshState = async () => {
    if (writesInFlightRef.current) return;
    const seq = ++stateSeqRef.current;
    try {
      const next = await invoke<UiState>("get_state");
      if (seq !== stateSeqRef.current) return;
      setState(next);
      // Only a current snapshot can safely re-enable the security switches.
      setSavingSettings(false);
    } catch (err) {
      if (seq === stateSeqRef.current) showToast(String(err));
    }
  };

  // Invalidate reads started before a save. Overlapping writes can return snapshots
  // in either order, so reconcile once after the last one settles.
  const saveSettings = async (write: () => Promise<unknown>) => {
    ++stateSeqRef.current;
    ++writesInFlightRef.current;
    setSavingSettings(true);
    try {
      await write();
      return true;
    } catch (err) {
      showToast(String(err));
      return false;
    } finally {
      if (--writesInFlightRef.current === 0) await refreshState();
    }
  };

  useEffect(() => {
    void refreshState();
    // Events have no revision and can arrive after a newer save has completed.
    const unlisten = listen("homelook://state", () => {
      void refreshState();
    });
    const timer = setInterval(refreshState, 10000);
    return () => {
      void unlisten.then((stop) => stop());
      clearInterval(timer);
    };
  }, []);

  const copyText = async (text: string, label: string, key?: string) => {
    try {
      await navigator.clipboard.writeText(text);
      if (key) {
        setCopiedKey(key);
        setTimeout(() => setCopiedKey(null), 1400);
      }
      showToast(`已复制${label}`);
    } catch {
      showToast("复制失败");
    }
  };

  const handleToggleHost = async () => {
    if (!state || pendingHostAction) return;
    const enabled = !state.host_enabled;
    setPendingHostAction(enabled ? "starting" : "stopping");
    await saveSettings(() => invoke("set_host_enabled", { enabled }));
    setPendingHostAction(null);
  };

  const openPermissionSettings = (kind: "screen" | "accessibility") =>
    saveSettings(() => invoke("open_permission_settings", { kind }));

  const handleToggleAutostart = () =>
    saveSettings(() => invoke("set_autostart", { enabled: !state?.autostart_enabled }));

  const handleTogglePreloginUnlock = () =>
    saveSettings(() =>
      invoke("set_prelogin_unlock", { enabled: !state?.prelogin_unlock_enabled })
    );

  const handleToggleQuitStopsServices = () =>
    saveSettings(() =>
      invoke("set_quit_stops_services", {
        enabled: !(state?.quit_stops_services ?? true),
      })
    );

  const updateSecuritySettings = (
    nextAutoLock: boolean,
    nextDefaultPrivacy: boolean,
    nextDefaultVirtualDisplay: boolean
  ) => {
    if (!state || savingSettings || writesInFlightRef.current) return;
    return saveSettings(() =>
      invoke("save_security_settings", {
        autoLockOnDisconnect: nextAutoLock,
        defaultPrivacyMode: nextDefaultPrivacy,
        defaultVirtualDisplay: nextDefaultVirtualDisplay,
      })
    );
  };

  const handleRotatePass = async () => {
    if (await saveSettings(() => invoke("rotate_passcode"))) {
      setShowPass(true);
      showToast("验证码已刷新");
    }
  };

  const handleApplyPasscode = async (raw: string) => {
    if (await saveSettings(() => invoke("set_custom_passcode", { passcode: raw }))) {
      setEditingPass(false);
      setCustomPassInput((value) => (value === raw ? "" : value));
      setShowPass(true);
      showToast("验证码已更新");
    }
  };

  const connectWithCredentials = async (idRaw: string, passRaw: string) => {
    if (connectingRef.current) return;
    const cleanId = idRaw.replace(/\D/g, "");
    const cleanPass = passRaw.trim().toUpperCase();
    if (cleanId.length !== 9 || cleanPass.length < 4) {
      showToast("请输入 9 位设备码和验证码");
      return;
    }
    connectingRef.current = true;
    const seq = ++connectSeqRef.current;
    setConnecting(true);
    try {
      const res = await invoke<ConnectResult>("connect_remote", {
        deviceId: cleanId,
        passcode: cleanPass,
      });
      showToast(`已连接 ${res.hostname}`);
      void refreshState();
    } catch (err) {
      showToast(String(err));
    } finally {
      if (connectSeqRef.current === seq) {
        connectingRef.current = false;
        setConnecting(false);
      }
    }
  };

  const handleConnectSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    await connectWithCredentials(targetId, targetPass);
  };

  const handleConnectPeer = async (peer: RecentPeer) => {
    setTargetId(formatDeviceId(peer.device_id));
    setTargetPass(peer.passcode || "");
    await connectWithCredentials(peer.device_id, peer.passcode);
  };

  const handleRemovePeer = async (deviceId: string) => {
    if (await saveSettings(() => invoke("remove_recent_peer", { deviceId }))) {
      showToast("已移除设备");
    }
  };

  const streamSettings = state?.stream_settings || DEFAULT_STREAM_SETTINGS;

  useEffect(() => {
    setCustomWidthDraft(String(streamSettings.custom_width || 1920));
    setCustomHeightDraft(String(streamSettings.custom_height || 1080));
  }, [streamSettings.custom_width, streamSettings.custom_height]);

  const updateStreamSettings = async (patch: StreamSettingsPatch) => {
    if (!state) return;
    setState((prev) => prev && {
      ...prev,
      stream_settings: { ...prev.stream_settings, ...patch },
    });
    if (pendingStreamRef.current) {
      Object.assign(pendingStreamRef.current, patch);
      return;
    }

    // Collect edits made during each IPC call in a fresh patch. Once a field is
    // saved, a later slider tick must not replay it over a remote window edit.
    await saveSettings(async () => {
      let dirty = patch;
      try {
        while (Object.keys(dirty).length) {
          const queued: StreamSettingsPatch = {};
          pendingStreamRef.current = queued;
          try {
            await invoke("save_stream_settings", { settings: { patch: dirty } });
            dirty = queued;
          } catch (err) {
            if (!Object.keys(queued).length) throw err;
            dirty = { ...dirty, ...queued };
          }
        }
      } finally {
        pendingStreamRef.current = null;
      }
    });
  };

  const handleProbePeers = async () => {
    setProbing(true);
    try {
      const results = await invoke<PeerProbeResult[]>("probe_bootstrap_peers");
      setProbeResults(new Map(results.map((result) => [result.peer, result])));
    } catch (err) {
      showToast(String(err));
    } finally {
      setProbing(false);
    }
  };

  const handleSavePeers = async () => {
    if (peersDraft === null) return;
    const peers = peersDraft
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (await saveSettings(() => invoke("save_bootstrap_peers", { peers }))) {
      setProbeResults(new Map());
      setPeersDraft((current) => (current === peersDraft ? null : current));
      showToast("节点已保存");
    }
  };

  const hostStatus = useMemo(() => {
    if (!pendingHostAction) {
      if (state?.host_status === "error") {
        return {
          label: "被控异常",
          dot: "bg-rose-500",
          pill: "bg-rose-500/15 text-rose-600 dark:text-rose-400",
        };
      }
      if (!state?.host_enabled) {
        return {
          label: "被控已关闭",
          dot: "bg-slate-400",
          pill: "bg-black/[0.04] dark:bg-white/[0.08] text-slate-600 dark:text-slate-300",
        };
      }
      if (state.host_status === "ready") {
        return {
          label: "被控就绪",
          dot: "bg-emerald-500",
          pill: "bg-emerald-500/15 text-emerald-600 dark:text-emerald-400",
        };
      }
      if (state.host_status === "needs_permission") {
        return {
          label: "待授权",
          dot: "bg-amber-400",
          pill: "bg-amber-500/15 text-amber-600 dark:text-amber-400",
        };
      }
    }
    return {
      label: pendingHostAction === "stopping" ? "正在关闭..." : "正在启动...",
      dot: "bg-amber-400",
      pill: "bg-amber-500/15 text-amber-600 dark:text-amber-400",
    };
  }, [pendingHostAction, state]);

  const isMac = state
    ? state.os === "macos"
    : typeof navigator !== "undefined" && /mac/i.test(navigator.platform);

  useEffect(() => {
    if (isMac) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "q") {
        e.preventDefault();
        void invoke("request_app_quit").catch(() => {});
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isMac]);

  const missingPermissions =
    state?.os === "macos" &&
    state.host_enabled &&
    (state.host_status === "ready" || state.host_status === "needs_permission")
      ? MACOS_PERMISSIONS.filter(({ flag }) => !state[flag])
      : [];

  const navItems: { id: NavTab; label: string; icon: React.ReactNode }[] = [
    { id: "remote", label: "远程控制", icon: <Monitor className="w-4 h-4" /> },
    { id: "devices", label: "设备列表", icon: <Laptop className="w-4 h-4" /> },
    {
      id: "media",
      label: "画面与声音",
      icon: <SlidersHorizontal className="w-4 h-4" />,
    },
  ];

  return (
    <div
      className={`desktop-shell h-screen w-screen text-slate-900 dark:text-slate-100 ${
        isMac
          ? "platform-macos grid grid-cols-[auto_minmax(0,1fr)] grid-rows-[auto_minmax(0,1fr)]"
          : "platform-windows flex"
      }`}
    >
      {/* Left Sidebar */}
      <aside
        className={`sidebar-surface w-44 shrink-0 border-r border-black/[0.06] dark:border-white/[0.08] flex flex-col justify-between p-3 ${
          isMac ? "row-span-2 pt-0" : ""
        }`}
      >
        <div className="flex flex-col gap-5">
          <div
            className={`flex items-center gap-2.5 px-2 ${isMac ? "pt-8" : "pt-1"}`}
            data-tauri-drag-region={isMac ? true : undefined}
          >
            <span className={`w-2.5 h-2.5 rounded-full ${hostStatus.dot}`} />
            <span className="text-[15px] font-bold tracking-tight">
              HomeLook
            </span>
            <span className="mono ml-auto text-[10px] text-slate-500 dark:text-slate-400">
              v{packageJson.version}
            </span>
          </div>

          <nav className="flex flex-col gap-1">
            {navItems.map((item) => {
              const active = tab === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setTab(item.id)}
                  className={`flex items-center gap-2.5 px-3 py-2 rounded-xl text-[13px] font-semibold transition cursor-pointer ${
                    active
                      ? "bg-sky-500/12 text-sky-600 dark:bg-sky-500/20 dark:text-sky-400"
                      : "text-slate-600 dark:text-slate-400 hover:bg-black/[0.04] dark:hover:bg-white/[0.06]"
                  }`}
                >
                  {item.icon}
                  <span>{item.label}</span>
                </button>
              );
            })}
          </nav>
        </div>

        <button
          type="button"
          onClick={() => setTab("settings")}
          className={`flex items-center gap-2.5 px-3 py-2 rounded-xl text-[13px] font-semibold transition cursor-pointer ${
            tab === "settings"
              ? "bg-sky-500/12 text-sky-600 dark:bg-sky-500/20 dark:text-sky-400"
              : "text-slate-600 dark:text-slate-400 hover:bg-black/[0.04] dark:hover:bg-white/[0.06]"
          }`}
        >
          <Settings className="w-4 h-4" />
          <span>设置</span>
          {updateInfo?.has_update && (
            <span className="ml-auto size-1.5 rounded-full bg-sky-500" title="有新版本" />
          )}
        </button>
      </aside>

      {/* Main Content */}
      {isMac && <div className="h-5" data-tauri-drag-region />}
      <main className={`flex-1 min-w-0 overflow-y-auto p-4 min-[840px]:p-6 ${isMac ? "pt-1" : ""}`}>
        {tab === "remote" && (
          <div className="min-h-full flex flex-col justify-between gap-4">
            <div className="grid grid-cols-1 min-[780px]:grid-cols-2 gap-4 min-[840px]:gap-5 flex-1">
              {/* Local Host Card */}
              <section className="card-surface min-w-0 overflow-hidden rounded-2xl p-5 flex flex-col justify-between gap-4">
                <div className="flex flex-col gap-4">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2 min-w-0">
                      <span className="text-sm font-bold truncate">
                        {state?.hostname || "本机"}
                      </span>
                      <span className="shrink-0 text-[11px] font-semibold px-1.5 py-0.5 rounded bg-black/[0.05] dark:bg-white/[0.1] text-slate-500 dark:text-slate-300">
                        {osShortLabel(state?.os)}
                      </span>
                    </div>
                    <div className="flex items-center gap-2 shrink-0 whitespace-nowrap">
                      <span className="text-xs text-slate-500 dark:text-slate-400">
                        允许被控
                      </span>
                      <Switch
                        checked={
                          pendingHostAction
                            ? pendingHostAction === "starting"
                            : Boolean(state?.host_enabled)
                        }
                        disabled={!state || pendingHostAction !== null}
                        onChange={() => void handleToggleHost()}
                        ariaLabel="允许被控"
                      />
                    </div>
                  </div>

                  {missingPermissions.length > 0 && (
                    <div className="flex flex-wrap gap-2">
                      {missingPermissions.map(({ kind, label, action }) => (
                        <div
                          key={kind}
                          className="flex items-center gap-1.5 whitespace-nowrap text-[11px] font-semibold"
                        >
                          <span className="rounded-md bg-amber-500/15 px-2 py-1 text-amber-700 dark:text-amber-400">
                            {label}
                          </span>
                          <button
                            type="button"
                            className="cursor-pointer rounded-md bg-amber-500/20 px-2 py-1 text-amber-800 transition hover:bg-amber-500/30 dark:text-amber-300"
                            onClick={() => void openPermissionSettings(kind)}
                          >
                            {action}
                          </button>
                        </div>
                      ))}
                    </div>
                  )}

                  <div className="flex flex-col gap-1.5 pt-2">
                    <span className="text-xs font-medium text-slate-500 dark:text-slate-400">
                      本机设备码
                    </span>
                    <div className="flex min-w-0 items-center justify-between gap-2">
                      <span className="mono whitespace-nowrap text-[22px] min-[880px]:text-[26px] font-bold tracking-wider select-text">
                        {state ? formatDeviceId(state.device_id) : "--- --- ---"}
                      </span>
                      <button
                        type="button"
                        onClick={() =>
                          state && void copyText(state.device_id, "设备码", "id")
                        }
                        className="h-8 shrink-0 whitespace-nowrap px-2.5 rounded-lg flex items-center gap-1 text-xs font-semibold bg-black/[0.05] dark:bg-white/[0.08] hover:bg-black/[0.09] dark:hover:bg-white/[0.14] transition cursor-pointer"
                      >
                        {copiedKey === "id" ? (
                          <Check className="w-3.5 h-3.5 text-emerald-500" />
                        ) : (
                          <Copy className="w-3.5 h-3.5" />
                        )}
                        <span>复制</span>
                      </button>
                    </div>
                  </div>

                  <div className="flex min-w-0 items-center justify-between gap-2 px-3 py-2.5 rounded-xl bg-black/[0.035] dark:bg-white/[0.06]">
                    <span className="text-xs font-medium text-slate-500 dark:text-slate-400 shrink-0 whitespace-nowrap">
                      验证码
                    </span>
                    {editingPass ? (
                      <div className="flex min-w-0 items-center gap-1 flex-1 justify-end">
                        <input
                          type="text"
                          value={inlinePassInput}
                          maxLength={8}
                          onChange={(e) =>
                            setInlinePassInput(
                              e.target.value
                                .toUpperCase()
                                .replace(/[^A-Z0-9]/g, "")
                            )
                          }
                          className="mono min-w-0 w-24 flex-1 max-w-28 px-2 py-0.5 text-sm font-bold rounded bg-white dark:bg-slate-900 border border-sky-500 outline-none"
                          autoFocus
                        />
                        <button
                          type="button"
                          onClick={() => void handleApplyPasscode(inlinePassInput)}
                          className="w-7 h-7 shrink-0 rounded-lg flex items-center justify-center bg-sky-500 text-white cursor-pointer"
                        >
                          <Check className="w-3.5 h-3.5" />
                        </button>
                        <button
                          type="button"
                          onClick={() => setEditingPass(false)}
                          className="w-7 h-7 shrink-0 rounded-lg flex items-center justify-center hover:bg-black/[0.08] dark:hover:bg-white/[0.12] cursor-pointer"
                        >
                          <X className="w-3.5 h-3.5" />
                        </button>
                      </div>
                    ) : (
                      <>
                        <span className="mono min-w-0 truncate text-[15px] font-bold tracking-[0.12em] select-text">
                          {state
                            ? showPass
                              ? state.passcode
                              : "••••••"
                            : "••••••"}
                        </span>
                        <div className="flex shrink-0 items-center gap-0.5">
                          <button
                            type="button"
                            onClick={() => setShowPass((v) => !v)}
                            aria-label="显示验证码"
                            className="w-7 h-7 rounded-lg flex items-center justify-center hover:bg-black/[0.07] dark:hover:bg-white/[0.12] transition cursor-pointer"
                          >
                            {showPass ? (
                              <EyeOff className="w-3.5 h-3.5" />
                            ) : (
                              <Eye className="w-3.5 h-3.5" />
                            )}
                          </button>
                          <button
                            type="button"
                            onClick={() => {
                              setInlinePassInput(state?.passcode || "");
                              setEditingPass(true);
                            }}
                            aria-label="编辑验证码"
                            className="w-7 h-7 rounded-lg flex items-center justify-center hover:bg-black/[0.07] dark:hover:bg-white/[0.12] transition cursor-pointer"
                          >
                            <Pencil className="w-3.5 h-3.5" />
                          </button>
                          <button
                            type="button"
                            onClick={() => void handleRotatePass()}
                            aria-label="刷新验证码"
                            className="w-7 h-7 rounded-lg flex items-center justify-center hover:bg-black/[0.07] dark:hover:bg-white/[0.12] transition cursor-pointer"
                          >
                            <RefreshCw className="w-3.5 h-3.5" />
                          </button>
                        </div>
                      </>
                    )}
                  </div>

                  <div className="flex gap-2">
                    <button
                      type="button"
                      onClick={() =>
                        state &&
                        void copyText(
                          `设备码: ${formatDeviceId(state.device_id)}\n验证码: ${state.passcode}`,
                          "连接信息",
                          "bundle"
                        )
                      }
                      className="flex-1 whitespace-nowrap px-2.5 py-2 rounded-xl text-xs font-semibold bg-sky-500/10 text-sky-600 dark:bg-sky-500/20 dark:text-sky-400 hover:bg-sky-500/18 transition cursor-pointer"
                    >
                      复制本机连接信息
                    </button>
                    {state?.host_enabled && state.host_status === "ready" && !pendingHostAction && (
                      <MobileWebButton showToast={showToast} />
                    )}
                  </div>
                </div>

                {/* Status Pills */}
                <div className="flex flex-wrap items-center gap-1.5 pt-3 border-t border-black/[0.05] dark:border-white/[0.06]">
                  <span
                    className={`text-[11px] font-semibold px-2 py-0.5 rounded-md ${hostStatus.pill}`}
                    role="status"
                  >
                    {hostStatus.label}
                  </span>
                  <span className="mono text-[11px] px-2 py-0.5 rounded-md bg-black/[0.04] dark:bg-white/[0.08] text-slate-600 dark:text-slate-300">
                    {state?.host_ip || "--"}
                  </span>
                  {state?.p2p_active ? (
                    <span className="text-[11px] font-semibold px-2 py-0.5 rounded-md bg-sky-500/15 text-sky-600 dark:text-sky-400">
                      P2P 直连
                    </span>
                  ) : (
                    state?.host_status === "ready" &&
                    state?.relay_online && (
                      <span className="text-[11px] font-semibold px-2 py-0.5 rounded-md bg-emerald-500/15 text-emerald-600 dark:text-emerald-400">
                        节点在线
                      </span>
                    )
                  )}
                  {state?.last_error && (
                    <span className="text-[11px] font-medium px-2 py-0.5 rounded-md bg-rose-500/15 text-rose-600 dark:text-rose-400 truncate max-w-full">
                      {state.last_error}
                    </span>
                  )}
                  <div className="mt-1 flex w-full items-center justify-between gap-2 border-t border-black/[0.05] pt-2 dark:border-white/[0.06]">
                    <span className="text-xs text-slate-500 dark:text-slate-400">
                      断开自动锁屏
                    </span>
                    <Switch
                      checked={Boolean(state?.auto_lock_on_disconnect)}
                      disabled={!state || savingSettings}
                      onChange={() =>
                        void updateSecuritySettings(
                          !state?.auto_lock_on_disconnect,
                          Boolean(state?.default_privacy_mode),
                          Boolean(state?.default_virtual_display)
                        )
                      }
                      ariaLabel="断开自动锁屏"
                    />
                  </div>
                </div>
              </section>

              {/* Remote Connect Card */}
              <section className="card-surface min-w-0 overflow-hidden rounded-2xl p-5 flex flex-col justify-between gap-4">
                <form
                  onSubmit={(e) => void handleConnectSubmit(e)}
                  className="flex flex-col gap-4"
                >
                  <span className="text-sm font-bold">远程控制</span>

                  <div className="flex flex-col gap-1.5">
                    <label className="text-xs font-medium text-slate-500 dark:text-slate-400">
                      伙伴设备码
                    </label>
                    <input
                      type="text"
                      inputMode="numeric"
                      placeholder="输入 9 位设备码"
                      maxLength={11}
                      value={targetId}
                      onChange={(e) => setTargetId(formatDeviceId(e.target.value))}
                      autoComplete="off"
                      required
                      className="mono w-full px-3.5 py-2.5 text-base font-semibold rounded-xl bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/50"
                    />
                  </div>

                  <div className="flex flex-col gap-1.5">
                    <label className="text-xs font-medium text-slate-500 dark:text-slate-400">
                      验证码
                    </label>
                    <input
                      type="text"
                      placeholder="输入 4-8 位验证码"
                      maxLength={8}
                      value={targetPass}
                      onChange={(e) =>
                        setTargetPass(
                          e.target.value
                            .toUpperCase()
                            .replace(/[^A-Z0-9]/g, "")
                            .slice(0, 8)
                        )
                      }
                      autoComplete="off"
                      required
                      className="mono w-full px-3.5 py-2.5 text-base font-semibold rounded-xl bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/50"
                    />
                  </div>

                  <button
                    type="submit"
                    disabled={connecting}
                    className="mt-1 w-full py-2.5 rounded-xl flex items-center justify-center gap-2 text-sm font-bold bg-sky-500 hover:bg-sky-600 disabled:opacity-60 text-white shadow-sm transition cursor-pointer"
                  >
                    <Play className="w-4 h-4 fill-current" />
                    <span>{connecting ? "正在连接..." : "进入桌面"}</span>
                  </button>
                </form>

                {/* Recent Chips */}
                <div className="pt-3 border-t border-black/[0.05] dark:border-white/[0.06]">
                  {state && state.recent_peers.length > 0 ? (
                    <div className="flex flex-wrap gap-1.5">
                      {state.recent_peers.slice(0, 4).map((peer) => (
                        <div
                          key={peer.device_id}
                          onClick={() => {
                            setTargetId(formatDeviceId(peer.device_id));
                            setTargetPass(peer.passcode || "");
                          }}
                          onDoubleClick={() => {
                            if (connecting || connectingRef.current) return;
                            void handleConnectPeer(peer);
                          }}
                          className="group inline-flex items-center gap-1.5 pl-2.5 pr-1.5 py-1 rounded-lg text-xs bg-black/[0.045] dark:bg-white/[0.08] hover:bg-sky-500/15 dark:hover:bg-sky-500/20 transition cursor-pointer"
                        >
                          <span className="font-semibold truncate max-w-[90px]">
                            {peer.hostname || formatDeviceId(peer.device_id)}
                          </span>
                          <WakeButton peer={peer} compact showToast={showToast} />
                          <button
                            type="button"
                            disabled={connecting}
                            onClick={(e) => {
                              e.stopPropagation();
                              void handleConnectPeer(peer);
                            }}
                            onDoubleClick={(e) => e.stopPropagation()}
                            aria-label="立即连接"
                            className="w-5 h-5 rounded flex items-center justify-center text-sky-600 dark:text-sky-400 hover:bg-sky-500 hover:text-white disabled:opacity-50 transition cursor-pointer"
                          >
                            <Play className="w-3 h-3 fill-current" />
                          </button>
                        </div>
                      ))}
                    </div>
                  ) : (
                    <span className="text-xs text-slate-400 dark:text-slate-500">
                      暂无最近连接记录
                    </span>
                  )}
                  <div className="mt-2 flex items-center justify-between gap-2 border-t border-black/[0.05] pt-2 dark:border-white/[0.06]">
                    <span className="text-xs text-slate-500 dark:text-slate-400">
                      连接即开隐私屏
                    </span>
                    <Switch
                      checked={Boolean(state?.default_privacy_mode)}
                      disabled={!state || savingSettings}
                      onChange={() =>
                        void updateSecuritySettings(
                          Boolean(state?.auto_lock_on_disconnect),
                          !state?.default_privacy_mode,
                          Boolean(state?.default_virtual_display)
                        )
                      }
                      ariaLabel="连接即开隐私屏"
                    />
                  </div>
                </div>
              </section>
            </div>
          </div>
        )}

        {tab === "devices" && (
          <div className="flex flex-col gap-4">
            <h2 className="text-base font-bold">设备列表</h2>
            {state && state.recent_peers.length > 0 ? (
              <div className="grid grid-cols-1 min-[820px]:grid-cols-2 gap-3.5">
                {state.recent_peers.map((peer) => (
                  <div
                    key={peer.device_id}
                    className="card-surface min-w-0 overflow-hidden rounded-2xl p-4 flex items-center justify-between gap-3"
                  >
                    <div className="flex flex-col gap-1 min-w-0">
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="shrink-0 text-[11px] font-bold px-1.5 py-0.5 rounded bg-sky-500/15 text-sky-600 dark:text-sky-400">
                          {osShortLabel(peer.os)}
                        </span>
                        <span className="text-sm font-bold truncate">
                          {peer.hostname || "未命名主机"}
                        </span>
                      </div>
                      <span className="mono whitespace-nowrap text-xs text-slate-500 dark:text-slate-400">
                        {formatDeviceId(peer.device_id)}
                      </span>
                    </div>

                    <div className="flex items-center gap-1.5 shrink-0">
                      <WakeButton peer={peer} showToast={showToast} />
                      <button
                        type="button"
                        disabled={connecting}
                        onClick={() => void handleConnectPeer(peer)}
                        className="shrink-0 whitespace-nowrap px-3 py-1.5 rounded-lg text-xs font-semibold bg-sky-500 hover:bg-sky-600 disabled:opacity-60 text-white transition cursor-pointer"
                      >
                        连接
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleRemovePeer(peer.device_id)}
                        aria-label="删除设备"
                        className="w-8 h-8 rounded-lg flex items-center justify-center text-slate-400 hover:text-rose-500 hover:bg-rose-500/10 transition cursor-pointer"
                      >
                        <Trash2 className="w-4 h-4" />
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            ) : (
              <div className="card-surface rounded-2xl p-10 text-center text-sm text-slate-400 dark:text-slate-500">
                暂无历史设备
              </div>
            )}
          </div>
        )}

        {tab === "media" && (
          <div className="flex flex-col gap-4">
            <h2 className="text-base font-bold">画面与声音</h2>

            <div className="card-surface rounded-2xl p-4 flex flex-col gap-4">
              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  策略
                </span>
                <SegmentedGroup
                  value={streamSettings.performance_mode || "balanced"}
                  options={[
                    { value: "latency", label: "性能优先" },
                    { value: "balanced", label: "均衡" },
                    { value: "quality", label: "画质优先" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings(
                      val === "latency"
                        ? {
                            performance_mode: "latency",
                            chroma_444: false,
                            hdr: false,
                            video_enhancement: false,
                          }
                        : { performance_mode: val }
                    )
                  }
                />
              </div>

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  画质
                </span>
                <SegmentedGroup
                  value={streamSettings.quality_preset}
                  options={[
                    { value: "smooth", label: "流畅 20M" },
                    { value: "hd", label: "高清 40M" },
                    { value: "original", label: "原画 60M" },
                    { value: "custom", label: "自定义" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings({ quality_preset: val })
                  }
                />
              </div>

              {streamSettings.quality_preset === "custom" && (
                <div className="flex items-center justify-between gap-4 pl-2">
                  <span className="shrink-0 whitespace-nowrap text-xs text-slate-500 dark:text-slate-400">
                    目标码率
                  </span>
                  <div className="flex items-center gap-3 flex-1 max-w-xs">
                    <input
                      type="range"
                      min={5}
                      max={120}
                      step={5}
                      value={Math.min(120, Math.max(5, streamSettings.bitrate_mbps))}
                      onChange={(e) =>
                        void updateStreamSettings({
                          bitrate_mbps: Number(e.target.value),
                        })
                      }
                      className="flex-1 accent-sky-500 cursor-pointer"
                    />
                    <span className="mono text-xs font-bold w-16 text-right">
                      {streamSettings.bitrate_mbps} Mbps
                    </span>
                  </div>
                </div>
              )}

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  帧率
                </span>
                <SegmentedGroup
                  value={streamSettings.fps}
                  options={[
                    { value: 0, label: "自动" },
                    { value: 30, label: "30" },
                    { value: 60, label: "60" },
                    { value: 120, label: "120" },
                    { value: 144, label: "144" },
                    { value: 240, label: "240 FPS" },
                  ]}
                  onChange={(val) => void updateStreamSettings({ fps: val })}
                />
              </div>

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  分辨率
                </span>
                <SegmentedGroup
                  value={streamSettings.resolution}
                  options={[
                    { value: "device", label: "匹配窗口" },
                    { value: "source", label: "原画直出" },
                    { value: "1080p", label: "1080P" },
                    { value: "1440p", label: "2K" },
                    { value: "2160p", label: "4K" },
                    { value: "custom", label: "自定义" },
                  ]}
                  onChange={(val) => {
                    if (val === "custom") {
                      setCustomWidthDraft(String(streamSettings.custom_width || 1920));
                      setCustomHeightDraft(String(streamSettings.custom_height || 1080));
                    }
                    void updateStreamSettings({ resolution: val });
                  }}
                />
              </div>

              {streamSettings.resolution === "custom" && (
                <div className="flex items-center justify-between gap-4 pl-2">
                  <span className="shrink-0 whitespace-nowrap text-xs text-slate-500 dark:text-slate-400">
                    宽高 (px)
                  </span>
                  <div className="flex items-center gap-2">
                    <input
                      type="number"
                      min={640}
                      max={4096}
                      step={2}
                      value={customWidthDraft}
                      onChange={(e) => setCustomWidthDraft(e.target.value)}
                      onBlur={() => {
                        const w = Math.max(640, Math.min(4096, Math.round(Number(customWidthDraft) || 1920) & ~1));
                        setCustomWidthDraft(String(w));
                        if (w !== streamSettings.custom_width) {
                          void updateStreamSettings({ custom_width: w });
                        }
                      }}
                      className="mono w-24 px-2.5 py-1 text-xs font-semibold rounded-lg bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/40"
                    />
                    <span className="text-xs text-slate-400">×</span>
                    <input
                      type="number"
                      min={480}
                      max={2560}
                      step={2}
                      value={customHeightDraft}
                      onChange={(e) => setCustomHeightDraft(e.target.value)}
                      onBlur={() => {
                        const h = Math.max(480, Math.min(2560, Math.round(Number(customHeightDraft) || 1080) & ~1));
                        setCustomHeightDraft(String(h));
                        if (h !== streamSettings.custom_height) {
                          void updateStreamSettings({ custom_height: h });
                        }
                      }}
                      className="mono w-24 px-2.5 py-1 text-xs font-semibold rounded-lg bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/40"
                    />
                  </div>
                </div>
              )}

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  本地缩放
                </span>
                <SegmentedGroup
                  value={
                    streamSettings.scale_mode === "fill" ||
                    streamSettings.scale_mode === "native" ||
                    streamSettings.scale_mode === "custom"
                      ? streamSettings.scale_mode
                      : "contain"
                  }
                  options={[
                    { value: "contain", label: "等比适应" },
                    { value: "fill", label: "铺满" },
                    { value: "native", label: "1:1" },
                    { value: "custom", label: "自定义" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings({ scale_mode: val })
                  }
                />
              </div>

              {streamSettings.scale_mode === "custom" && (
                <div className="flex items-center justify-between gap-4 pl-2">
                  <span className="shrink-0 whitespace-nowrap text-xs text-slate-500 dark:text-slate-400">
                    缩放比例
                  </span>
                  <div className="flex items-center gap-3 flex-1 max-w-xs">
                    <input
                      type="range"
                      min={50}
                      max={200}
                      step={5}
                      value={Math.min(200, Math.max(50, streamSettings.scale_percent || 100))}
                      onChange={(e) =>
                        void updateStreamSettings({
                          scale_percent: Number(e.target.value),
                        })
                      }
                      className="flex-1 accent-sky-500 cursor-pointer"
                    />
                    <span className="mono text-xs font-bold w-12 text-right">
                      {streamSettings.scale_percent || 100}%
                    </span>
                  </div>
                </div>
              )}

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  远程系统缩放
                </span>
                <SegmentedGroup
                  value={streamSettings.remote_dpi_scale || 0}
                  options={[
                    { value: 0, label: "自动" },
                    { value: 100, label: "100%" },
                    { value: 125, label: "125%" },
                    { value: 150, label: "150%" },
                    { value: 175, label: "175%" },
                    { value: 200, label: "200%" },
                    { value: 250, label: "250%" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings({ remote_dpi_scale: val })
                  }
                />
              </div>

              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  编码
                </span>
                <SegmentedGroup
                  value={streamSettings.video_codec}
                  options={[
                    { value: "auto", label: "自动" },
                    { value: "hevc", label: "HEVC" },
                    { value: "av1", label: "AV1" },
                    { value: "h264", label: "H.264" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings({ video_codec: val })
                  }
                />
              </div>
            </div>

            <div className="card-surface rounded-2xl p-4 grid grid-cols-1 min-[680px]:grid-cols-2 gap-x-8 gap-y-3.5">
              <div className="flex items-center justify-between">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  4:4:4 真彩
                </span>
                <Switch
                  checked={streamSettings.chroma_444}
                  onChange={() => {
                    const next = !streamSettings.chroma_444;
                    if (next && streamSettings.hdr) {
                      showToast("4:4:4 与 HDR 不能同时开启，已自动关闭 HDR");
                      void updateStreamSettings({ chroma_444: true, hdr: false });
                    } else {
                      void updateStreamSettings({ chroma_444: next });
                    }
                  }}
                />
              </div>
              <div className="flex items-center justify-between">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  HDR
                </span>
                <Switch
                  checked={streamSettings.hdr}
                  onChange={() => {
                    const next = !streamSettings.hdr;
                    if (next && streamSettings.chroma_444) {
                      showToast("HDR 与 4:4:4 不能同时开启，已自动关闭 4:4:4");
                      void updateStreamSettings({ hdr: true, chroma_444: false });
                    } else {
                      void updateStreamSettings({ hdr: next });
                    }
                  }}
                />
              </div>
              <div className="flex items-center justify-between">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  游戏鼠标
                </span>
                <Switch
                  checked={streamSettings.gaming_mode}
                  onChange={() =>
                    void updateStreamSettings({
                      gaming_mode: !streamSettings.gaming_mode,
                    })
                  }
                />
              </div>
              <div className="flex items-center justify-between">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  锐化增强
                </span>
                <Switch
                  checked={streamSettings.video_enhancement}
                  onChange={() =>
                    void updateStreamSettings({
                      video_enhancement: !streamSettings.video_enhancement,
                    })
                  }
                />
              </div>
            </div>

            <div className="card-surface rounded-2xl p-4 flex flex-wrap items-center justify-between gap-4">
              <div className="flex items-center gap-3 shrink-0 whitespace-nowrap">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  被控端静音
                </span>
                <Switch
                  checked={streamSettings.mute_host_audio}
                  onChange={() =>
                    void updateStreamSettings({
                      mute_host_audio: !streamSettings.mute_host_audio,
                    })
                  }
                />
              </div>

              <div className="flex items-center gap-3">
                <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                  音源
                </span>
                <SegmentedGroup
                  value={streamSettings.audio_source}
                  options={[
                    { value: "system", label: "系统全局" },
                    { value: "focused", label: "当前焦点窗口" },
                  ]}
                  onChange={(val) =>
                    void updateStreamSettings({ audio_source: val })
                  }
                />
              </div>
            </div>
          </div>
        )}

        {tab === "settings" && (
          <div className="flex flex-col gap-4">
            <div className="flex items-center justify-between">
              <h2 className="text-base font-bold">设置</h2>
              <div className="flex items-center gap-3 text-xs font-semibold">
                {updateInfo?.has_update && (
                  <button
                    type="button"
                    onClick={() => void openReleasePage(updateInfo)}
                    className="inline-flex items-center gap-1 rounded-full bg-sky-500/10 px-2 py-1 text-sky-600 dark:text-sky-400 hover:bg-sky-500/20 cursor-pointer"
                  >
                    新版 v{updateInfo.latest_version}
                    <ExternalLink className="size-3" />
                  </button>
                )}
                <button
                  type="button"
                  disabled={checkingUpdates}
                  onClick={() => void checkForUpdates(true)}
                  className="inline-flex items-center gap-1.5 text-slate-500 dark:text-slate-400 hover:text-sky-500 cursor-pointer disabled:cursor-default"
                >
                  <RefreshCw className={`size-3 ${checkingUpdates ? "animate-spin" : ""}`} />
                  {checkingUpdates ? "检查中…" : "检查更新"}
                </button>
              </div>
            </div>

            <div className="card-surface rounded-2xl p-4 flex items-center justify-between gap-3">
              <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-slate-600 dark:text-slate-300">
                外观
              </span>
              <SegmentedGroup
                value={themeMode}
                options={[
                  { value: "system", label: "跟随系统" },
                  { value: "light", label: "浅色" },
                  { value: "dark", label: "深色" },
                ]}
                onChange={setThemeMode}
              />
            </div>

            <div className="card-surface rounded-2xl px-4 divide-y divide-black/[0.05] dark:divide-white/[0.06]">
              <div className="flex items-center justify-between gap-4 py-3">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  开机自启动
                </span>
                <Switch
                  checked={Boolean(state?.autostart_enabled)}
                  disabled={!state || savingSettings}
                  onChange={() => void handleToggleAutostart()}
                  ariaLabel="开机自启动"
                />
              </div>
              {state?.prelogin_unlock_supported && (
                <div className="flex items-center justify-between gap-4 py-3">
                  <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                    开机锁屏前可远程解锁
                  </span>
                  <Switch
                    checked={Boolean(state?.prelogin_unlock_enabled)}
                    disabled={!state || savingSettings}
                    onChange={() => void handleTogglePreloginUnlock()}
                    ariaLabel="开机锁屏前可远程解锁"
                  />
                </div>
              )}
              <div className="flex items-center justify-between gap-4 py-3">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  退出时停止后台服务
                </span>
                <Switch
                  checked={state?.quit_stops_services ?? true}
                  disabled={!state || savingSettings}
                  onChange={() => void handleToggleQuitStopsServices()}
                  ariaLabel="退出时停止后台服务"
                />
              </div>
              <div className="flex items-center justify-between gap-4 py-3">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  连接时默认开启虚拟屏
                </span>
                <Switch
                  checked={Boolean(state?.default_virtual_display)}
                  disabled={!state || savingSettings}
                  onChange={() =>
                    void updateSecuritySettings(
                      Boolean(state?.auto_lock_on_disconnect),
                      Boolean(state?.default_privacy_mode),
                      !state?.default_virtual_display
                    )
                  }
                  ariaLabel="连接时默认开启虚拟屏"
                />
              </div>
              {state?.virtual_mic_supported && (
                <div className="flex items-center justify-between gap-4 py-3">
                  <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                    远程麦克风声卡
                  </span>
                  {state.virtual_mic_installed && !state.virtual_mic_needs_reboot ? (
                    <span
                      title={state.virtual_mic_device || "VB-CABLE"}
                      className="inline-flex items-center rounded-md bg-emerald-500/15 px-2 py-0.5 text-[11px] font-semibold text-emerald-700 dark:text-emerald-400"
                    >
                      已就绪
                    </span>
                  ) : state.virtual_mic_installed && state.virtual_mic_needs_reboot ? (
                    <span
                      title={state.virtual_mic_device || "VB-CABLE"}
                      className="inline-flex items-center rounded-md bg-amber-500/15 px-2 py-0.5 text-[11px] font-semibold text-amber-700 dark:text-amber-400"
                    >
                      重启生效
                    </span>
                  ) : (
                    <button
                      type="button"
                      disabled={installingVirtualMic}
                      title="从 VB-Audio 官网 (vb-cable.com) 按需下载并静默安装免费虚拟声卡"
                      onClick={() => void handleInstallVirtualMic()}
                      className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500/10 px-2.5 py-1 text-xs font-semibold text-sky-600 hover:bg-sky-500/20 dark:text-sky-400 transition cursor-pointer disabled:opacity-60 disabled:cursor-default"
                    >
                      {installingVirtualMic && (
                        <LoaderCircle className="size-3.5 animate-spin" />
                      )}
                      {installingVirtualMic ? "安装中…" : "安装 VB-CABLE"}
                    </button>
                  )}
                </div>
              )}
            </div>

            <div className="card-surface rounded-2xl p-4 flex min-w-0 items-center justify-between gap-4">
              <span className="text-xs font-semibold text-slate-600 dark:text-slate-300 shrink-0 whitespace-nowrap">
                固定验证码
              </span>
              <div className="flex min-w-0 flex-1 justify-end items-center gap-2">
                <input
                  type="text"
                  placeholder="4-8 位字母或数字"
                  maxLength={8}
                  value={customPassInput}
                  onChange={(e) =>
                    setCustomPassInput(
                      e.target.value.toUpperCase().replace(/[^A-Z0-9]/g, "")
                    )
                  }
                  className="mono min-w-0 flex-1 max-w-44 px-3 py-1.5 text-xs font-semibold rounded-lg bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/50"
                />
                <button
                  type="button"
                  disabled={customPassInput.trim().length < 4}
                  onClick={() => void handleApplyPasscode(customPassInput)}
                  className="shrink-0 whitespace-nowrap px-3 py-1.5 rounded-lg text-xs font-semibold bg-sky-500 hover:bg-sky-600 disabled:opacity-40 disabled:cursor-not-allowed text-white transition cursor-pointer"
                >
                  应用
                </button>
              </div>
            </div>

            <div className="card-surface rounded-2xl p-4 flex flex-col gap-3">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-xs font-semibold text-slate-600 dark:text-slate-300">
                  组网节点
                </span>
                {peersDraft === null && (
                  <button
                    type="button"
                    disabled={!state || !bootstrapPeers.length || probing}
                    onClick={() => void handleProbePeers()}
                    className="inline-flex items-center gap-1 px-2.5 py-1 rounded-lg text-xs font-semibold bg-sky-500/10 text-sky-600 dark:text-sky-400 hover:bg-sky-500/20 transition cursor-pointer disabled:opacity-60"
                  >
                    {probing ? <LoaderCircle className="size-3.5 animate-spin" /> : <Gauge className="size-3.5" />}
                    {probing ? "测速中" : "测速"}
                  </button>
                )}
                <button
                  type="button"
                  onClick={() =>
                    void copyText(CLASH_DIRECT_RULES, "代理直连规则")
                  }
                  className="ml-auto px-2.5 py-1 rounded-lg text-xs font-semibold bg-black/[0.05] dark:bg-white/[0.08] hover:bg-black/[0.09] dark:hover:bg-white/[0.14] transition cursor-pointer"
                >
                  复制代理直连规则
                </button>
                {peersDraft === null && (
                  <button
                    type="button"
                    disabled={probing}
                    onClick={() => setPeersDraft(bootstrapPeers.join("\n"))}
                    className="inline-flex items-center gap-1 px-2.5 py-1 rounded-lg text-xs font-semibold bg-black/[0.05] dark:bg-white/[0.08] hover:bg-black/[0.09] dark:hover:bg-white/[0.14] transition cursor-pointer disabled:opacity-60"
                  >
                    <Pencil className="size-3" />
                    编辑节点
                  </button>
                )}
              </div>

              {peersDraft === null ? (
                <ul className="flex flex-col gap-1 text-xs" aria-live="polite" aria-busy={probing}>
                  {bootstrapPeers.length === 0 && <li className="text-slate-500">暂无节点</li>}
                  {bootstrapPeers.map((peer) => {
                    const result = probeResults.get(peer);
                    const timed = result?.reachable && result.rtt_ms !== null;
                    return (
                      <li key={peer} className="flex min-h-5 items-center gap-2">
                        <span className="mono break-all select-text">{peer}</span>
                        {result && (
                          <span
                            title={result.error ?? undefined}
                            className={`shrink-0 rounded-md px-2 py-0.5 text-[11px] font-semibold tabular-nums ${
                              timed
                                ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400"
                                : "bg-black/[0.05] text-slate-500 dark:bg-white/[0.08] dark:text-slate-400"
                            }`}
                          >
                            {timed ? `${result.rtt_ms} ms` : probeFailureLabel(result.error)}
                          </span>
                        )}
                      </li>
                    );
                  })}
                </ul>
              ) : (
                <>
                  <textarea
                    rows={4}
                    aria-label="组网节点"
                    autoFocus
                    value={peersDraft}
                    onChange={(e) => setPeersDraft(e.target.value)}
                    className="mono w-full px-3 py-2 text-xs rounded-xl bg-white/80 dark:bg-slate-900/80 border border-black/10 dark:border-white/12 outline-none focus:ring-2 focus:ring-sky-500/50"
                  />
                  <div className="flex items-center justify-end gap-2">
                    <button
                      type="button"
                      onClick={() => setPeersDraft(DEFAULT_PEERS.join("\n"))}
                      className="mr-auto px-3 py-1.5 rounded-lg text-xs font-semibold text-slate-600 dark:text-slate-300 hover:bg-black/[0.05] dark:hover:bg-white/[0.08] transition cursor-pointer"
                    >
                      恢复默认
                    </button>
                    <button
                      type="button"
                      onClick={() => setPeersDraft(null)}
                      disabled={savingSettings}
                      className="px-3 py-1.5 rounded-lg text-xs font-semibold hover:bg-black/[0.05] dark:hover:bg-white/[0.08] transition cursor-pointer"
                    >
                      取消
                    </button>
                    <button
                      type="button"
                      onClick={() => void handleSavePeers()}
                      disabled={savingSettings}
                      className="px-3.5 py-1.5 rounded-lg text-xs font-semibold bg-sky-500 hover:bg-sky-600 text-white transition cursor-pointer"
                    >
                      保存节点
                    </button>
                  </div>
                </>
              )}
            </div>
          </div>
        )}
      </main>

      {toastMsg && (
        <div className="fixed bottom-4 left-1/2 -translate-x-1/2 z-50 px-4 py-1.5 rounded-full text-xs font-semibold bg-slate-900/90 text-white dark:bg-white/90 dark:text-slate-900 shadow-lg backdrop-blur-md">
          {toastMsg}
        </div>
      )}
    </div>
  );
}
