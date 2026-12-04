import React, { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  App as KonstaApp,
  Button,
  Chip,
  Glass,
  Segmented,
  SegmentedButton,
  Sheet,
  Toggle,
} from "konsta/react";
import {
  Check,
  Copy,
  Eye,
  EyeOff,
  QrCode,
  RefreshCw,
  Settings,
  X,
} from "lucide-react";
import type {
  ConnectResult,
  DesignPreference,
  MobileGuide,
  ResolvedDesign,
  UiState,
} from "./types";

const DESIGN_STORAGE_KEY = "homelook-design";
const DEFAULT_PEERS = [
  "tcp://easytier.weiai.org.cn:11010",
  "tcp://et1.fuis.top:11010",
  "tcp://183.230.36.171:11010",
  "tcp://225284.xyz:11010",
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

function detectPlatformDesign(): ResolvedDesign {
  const ua = navigator.userAgent.toLowerCase();
  if (ua.includes("android")) return "md3";
  if (ua.includes("mac") || ua.includes("iphone") || ua.includes("ipad")) {
    return "glass";
  }
  return "fluent";
}

function formatDeviceId(raw: string): string {
  const digits = String(raw || "")
    .replace(/\D/g, "")
    .slice(0, 9);
  return digits.replace(/(\d{3})(?=\d)/g, "$1 ").trim();
}

export default function App() {
  const [state, setState] = useState<UiState | null>(null);
  const [showPass, setShowPass] = useState(false);
  const [targetId, setTargetId] = useState("");
  const [targetPass, setTargetPass] = useState("");
  const [connecting, setConnecting] = useState(false);

  const [mobileOpen, setMobileOpen] = useState(false);
  const [mobileGuide, setMobileGuide] = useState<MobileGuide | null>(null);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [peersText, setPeersText] = useState(DEFAULT_PEERS.join("\n"));

  const [toastMsg, setToastMsg] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  const [designPref, setDesignPref] = useState<DesignPreference>(() => {
    const saved = localStorage.getItem(DESIGN_STORAGE_KEY);
    if (
      saved === "auto" ||
      saved === "glass" ||
      saved === "md3" ||
      saved === "fluent"
    ) {
      return saved;
    }
    return "auto";
  });

  const [isDark, setIsDark] = useState(() =>
    window.matchMedia("(prefers-color-scheme: dark)").matches
  );

  const resolvedDesign: ResolvedDesign = useMemo(
    () => (designPref === "auto" ? detectPlatformDesign() : designPref),
    [designPref]
  );

  const konstaTheme = resolvedDesign === "glass" ? "ios" : "material";

  const showToast = (msg: string) => {
    setToastMsg(msg);
  };

  useEffect(() => {
    if (!toastMsg) return;
    const t = setTimeout(() => setToastMsg(null), 2200);
    return () => clearTimeout(t);
  }, [toastMsg]);

  useEffect(() => {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = (e: MediaQueryListEvent) => setIsDark(e.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    localStorage.setItem(DESIGN_STORAGE_KEY, designPref);
  }, [designPref]);

  const refreshState = async () => {
    try {
      const s = await invoke<UiState>("get_state");
      setState(s);
    } catch (err) {
      showToast(String(err));
    }
  };

  useEffect(() => {
    void refreshState();
    let unlisten: (() => void) | undefined;
    void listen<UiState>("homelook://state", (ev) => {
      setState(ev.payload);
    }).then((fn) => {
      unlisten = fn;
    });
    const timer = setInterval(() => {
      void refreshState();
    }, 5000);
    return () => {
      if (unlisten) unlisten();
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
    if (!state) return;
    try {
      const next = await invoke<UiState>("set_host_enabled", {
        enabled: !state.host_enabled,
      });
      setState(next);
    } catch (err) {
      showToast(String(err));
      void refreshState();
    }
  };

  const handleRotatePass = async () => {
    try {
      const next = await invoke<UiState>("rotate_passcode");
      setState(next);
      setShowPass(true);
      showToast("验证码已刷新");
    } catch (err) {
      showToast(String(err));
    }
  };

  const handleConnect = async (e: React.FormEvent) => {
    e.preventDefault();
    const cleanId = targetId.replace(/\D/g, "");
    const cleanPass = targetPass.trim().toUpperCase();
    if (cleanId.length !== 9 || cleanPass.length < 4) {
      showToast("请输入 9 位设备码和验证码");
      return;
    }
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
      setConnecting(false);
    }
  };

  const openMobileSheet = async () => {
    try {
      const g = await invoke<MobileGuide>("get_mobile_guide");
      setMobileGuide(g);
      setMobileOpen(true);
    } catch (err) {
      showToast(String(err));
    }
  };

  const openSettingsSheet = () => {
    if (state) {
      setPeersText((state.bootstrap_peers || DEFAULT_PEERS).join("\n"));
    }
    setSettingsOpen(true);
  };

  const handleSavePeers = async () => {
    const peers = peersText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    try {
      const next = await invoke<UiState>("save_bootstrap_peers", { peers });
      setState(next);
      setSettingsOpen(false);
      showToast("已保存");
    } catch (err) {
      showToast(String(err));
    }
  };

  const statusMeta = useMemo(() => {
    if (!state || !state.host_enabled) {
      return { text: "已停止", dot: "bg-slate-400" };
    }
    if (state.host_status === "ready") {
      return {
        text: state.tun_mode === "no-tun" ? "就绪 (No-TUN)" : "就绪",
        dot: "bg-emerald-500",
      };
    }
    if (state.host_status === "error") {
      return { text: "异常", dot: "bg-rose-500" };
    }
    return { text: "启动中", dot: "bg-amber-400" };
  }, [state]);

  const backdropClass =
    resolvedDesign === "glass"
      ? "theme-backdrop-glass"
      : resolvedDesign === "md3"
        ? "theme-backdrop-md3"
        : "theme-backdrop-fluent";

  const surfaceCardClass =
    resolvedDesign === "md3"
      ? "rounded-[28px] bg-slate-200/70 dark:bg-slate-800/80 p-4 shadow-sm"
      : "rounded-[12px] border border-black/[0.06] dark:border-white/[0.09] bg-white/75 dark:bg-slate-900/65 backdrop-blur-xl p-4 shadow-sm";

  const inputSurfaceClass =
    resolvedDesign === "glass"
      ? "rounded-2xl bg-white/50 dark:bg-white/10 border border-white/40 dark:border-white/15 backdrop-blur-md"
      : resolvedDesign === "md3"
        ? "rounded-2xl bg-white/80 dark:bg-slate-900/70 border border-slate-300/70 dark:border-slate-700"
        : "rounded-lg bg-white/80 dark:bg-slate-950/60 border border-black/10 dark:border-white/12";

  const renderPanel = (key: string, children: React.ReactNode) => {
    if (resolvedDesign === "glass") {
      return (
        <Glass
          key={key}
          highlight
          className="rounded-3xl p-4 glass-specular border border-white/45 dark:border-white/15"
        >
          {children}
        </Glass>
      );
    }
    return (
      <div key={key} className={surfaceCardClass}>
        {children}
      </div>
    );
  };

  return (
    <KonstaApp theme={konstaTheme} dark={isDark} safeAreas={false}>
      <div
        className={`min-h-screen w-full p-4 flex flex-col gap-3.5 text-slate-900 dark:text-slate-100 transition-colors ${backdropClass}`}
      >
        {/* Topbar */}
        <header className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <span className={`w-2.5 h-2.5 rounded-full ${statusMeta.dot}`} />
            <span className="text-[16px] font-bold tracking-tight">HomeLook</span>
            <span className="text-[11px] font-semibold px-2 py-0.5 rounded-full bg-black/[0.06] dark:bg-white/[0.1] text-slate-600 dark:text-slate-300">
              {statusMeta.text}
            </span>
            {state?.p2p_active ? (
              <span className="text-[11px] font-semibold px-2 py-0.5 rounded-full bg-sky-500/15 text-sky-600 dark:text-sky-400">
                P2P
              </span>
            ) : (
              state?.host_status === "ready" &&
              state?.relay_online && (
                <span className="text-[11px] font-semibold px-2 py-0.5 rounded-full bg-emerald-500/15 text-emerald-600 dark:text-emerald-400">
                  节点在线
                </span>
              )
            )}
            {state?.web_url && (
              <button
                type="button"
                onClick={() => void openMobileSheet()}
                className="text-[11px] font-semibold px-2 py-0.5 rounded-full bg-indigo-500/15 text-indigo-600 dark:text-indigo-400 hover:bg-indigo-500/25 transition cursor-pointer"
              >
                Web 就绪
              </button>
            )}
          </div>

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void openMobileSheet()}
              aria-label="手机连接"
              title="手机连接"
              className="w-8 h-8 rounded-full flex items-center justify-center bg-white/60 dark:bg-white/10 border border-black/[0.06] dark:border-white/15 hover:bg-white/90 dark:hover:bg-white/20 transition cursor-pointer"
            >
              <QrCode className="w-4 h-4" />
            </button>
            <button
              type="button"
              onClick={openSettingsSheet}
              aria-label="设置"
              title="设置"
              className="w-8 h-8 rounded-full flex items-center justify-center bg-white/60 dark:bg-white/10 border border-black/[0.06] dark:border-white/15 hover:bg-white/90 dark:hover:bg-white/20 transition cursor-pointer"
            >
              <Settings className="w-4 h-4" />
            </button>
            <Toggle
              checked={Boolean(state?.host_enabled)}
              onChange={() => void handleToggleHost()}
            />
          </div>
        </header>

        {/* Host Card */}
        {renderPanel(
          "host-card",
          <div className="flex flex-col gap-3">
            <div className="flex items-center justify-between">
              <span className="text-[13px] font-semibold text-slate-500 dark:text-slate-400">
                本机
              </span>
              <span className="mono text-[11px] px-2 py-0.5 rounded-md bg-black/[0.05] dark:bg-white/[0.08] text-slate-500 dark:text-slate-300">
                {state?.host_ip || "--"}
              </span>
            </div>

            <div className="flex items-center justify-between gap-2">
              <span className="mono text-[28px] font-bold tracking-wider select-text">
                {state ? formatDeviceId(state.device_id) : "--- --- ---"}
              </span>
              <button
                type="button"
                onClick={() =>
                  state && void copyText(state.device_id, "设备码", "id")
                }
                className="h-8 px-2.5 rounded-xl flex items-center gap-1 text-xs font-semibold bg-black/[0.05] dark:bg-white/[0.1] hover:bg-black/[0.1] dark:hover:bg-white/[0.18] transition cursor-pointer"
              >
                {copiedKey === "id" ? (
                  <Check className="w-3.5 h-3.5 text-emerald-500" />
                ) : (
                  <Copy className="w-3.5 h-3.5" />
                )}
                <span>复制</span>
              </button>
            </div>

            <div className="flex items-center justify-between gap-2 px-3 py-2 rounded-xl bg-black/[0.04] dark:bg-white/[0.07]">
              <span className="text-xs text-slate-500 dark:text-slate-400">
                验证码
              </span>
              <span className="mono text-[15px] font-bold tracking-[0.16em] select-text">
                {state ? (showPass ? state.passcode : "••••••") : "••••••"}
              </span>
              <div className="flex items-center gap-1">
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
                  onClick={() => void handleRotatePass()}
                  aria-label="刷新验证码"
                  className="w-7 h-7 rounded-lg flex items-center justify-center hover:bg-black/[0.07] dark:hover:bg-white/[0.12] transition cursor-pointer"
                >
                  <RefreshCw className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>

            <Button
              rounded={resolvedDesign !== "fluent"}
              tonal
              onClick={() =>
                state &&
                void copyText(
                  `设备码: ${formatDeviceId(state.device_id)}\n验证码: ${state.passcode}`,
                  "连接信息",
                  "bundle"
                )
              }
            >
              复制连接信息
            </Button>
          </div>
        )}

        {/* Connect Card */}
        {renderPanel(
          "connect-card",
          <div className="flex flex-col gap-3">
            <div className="flex items-center justify-between">
              <span className="text-[13px] font-semibold text-slate-500 dark:text-slate-400">
                远程连接
              </span>
            </div>

            <form onSubmit={(e) => void handleConnect(e)} className="flex flex-col gap-2.5">
              <div className="grid grid-cols-[1.5fr_1fr] gap-2">
                <input
                  type="text"
                  inputMode="numeric"
                  placeholder="目标设备码"
                  maxLength={11}
                  value={targetId}
                  onChange={(e) => setTargetId(formatDeviceId(e.target.value))}
                  autoComplete="off"
                  required
                  className={`mono px-3 py-2.5 text-sm outline-none focus:ring-2 focus:ring-sky-500/50 ${inputSurfaceClass}`}
                />
                <input
                  type="text"
                  placeholder="验证码"
                  maxLength={6}
                  value={targetPass}
                  onChange={(e) =>
                    setTargetPass(
                      e.target.value
                        .toUpperCase()
                        .replace(/[^A-Z0-9]/g, "")
                        .slice(0, 6)
                    )
                  }
                  autoComplete="off"
                  required
                  className={`mono px-3 py-2.5 text-sm outline-none focus:ring-2 focus:ring-sky-500/50 ${inputSurfaceClass}`}
                />
              </div>

              <Button
                type="submit"
                rounded={resolvedDesign !== "fluent"}
                large
                disabled={connecting}
              >
                {connecting ? "连接中..." : "连接"}
              </Button>
            </form>

            {state && state.recent_peers.length > 0 && (
              <div className="flex flex-wrap gap-1.5 pt-0.5">
                {state.recent_peers.map((item) => (
                  <Chip
                    key={item.device_id}
                    className="cursor-pointer"
                    onClick={() => {
                      setTargetId(formatDeviceId(item.device_id));
                      setTargetPass(item.passcode || "");
                    }}
                  >
                    <span className="mono mr-1">
                      {formatDeviceId(item.device_id)}
                    </span>
                    {item.hostname && <span>{item.hostname}</span>}
                  </Chip>
                ))}
              </div>
            )}
          </div>
        )}

        {/* Mobile QR Sheet */}
        <Sheet
          opened={mobileOpen}
          onBackdropClick={() => setMobileOpen(false)}
          className="pb-4"
        >
          <div className="p-4 flex flex-col gap-3">
            <div className="flex items-center justify-between">
              <span className="text-sm font-bold">网页 / 手机访问</span>
              <button
                type="button"
                onClick={() => setMobileOpen(false)}
                aria-label="关闭"
                className="w-7 h-7 rounded-full flex items-center justify-center bg-black/[0.06] dark:bg-white/10 cursor-pointer"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            {mobileGuide && (
              <>
                <div
                  className="bg-white rounded-2xl p-3 flex justify-center mx-auto [&>svg]:w-40 [&>svg]:h-40"
                  dangerouslySetInnerHTML={{ __html: mobileGuide.qr_svg }}
                />

                <div className="flex flex-col gap-1.5">
                  {(
                    [
                      ["公网 Web", mobileGuide.web_url || "正在分配..."],
                      ["访问 PIN", mobileGuide.access_pin || "--"],
                      ["组网地址", mobileGuide.url],
                      ["网络名", mobileGuide.network_name],
                      ["密钥", mobileGuide.network_secret],
                    ] as const
                  ).map(([label, val]) => (
                    <div
                      key={label}
                      className="flex items-center justify-between gap-2 px-3 py-1.5 rounded-xl bg-black/[0.05] dark:bg-white/[0.08] text-xs"
                    >
                      <span className="text-slate-500 dark:text-slate-400 shrink-0">
                        {label}
                      </span>
                      <span className="mono truncate select-text">{val}</span>
                      <button
                        type="button"
                        onClick={() => void copyText(val, label)}
                        className="px-2 py-0.5 rounded-lg bg-white/70 dark:bg-white/15 font-semibold shrink-0 cursor-pointer"
                      >
                        复制
                      </button>
                    </div>
                  ))}
                </div>
              </>
            )}
          </div>
        </Sheet>

        {/* Settings Sheet */}
        <Sheet
          opened={settingsOpen}
          onBackdropClick={() => setSettingsOpen(false)}
          className="pb-4"
        >
          <div className="p-4 flex flex-col gap-3">
            <div className="flex items-center justify-between">
              <span className="text-sm font-bold">设置</span>
              <button
                type="button"
                onClick={() => setSettingsOpen(false)}
                aria-label="关闭"
                className="w-7 h-7 rounded-full flex items-center justify-center bg-black/[0.06] dark:bg-white/10 cursor-pointer"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div className="flex flex-col gap-1.5">
              <span className="text-xs font-semibold text-slate-500 dark:text-slate-400">
                外观
              </span>
              <Segmented strong rounded>
                {(
                  [
                    ["auto", "自动"],
                    ["glass", "Liquid Glass"],
                    ["md3", "MD3"],
                    ["fluent", "Fluent"],
                  ] as const
                ).map(([val, label]) => (
                  <SegmentedButton
                    key={val}
                    active={designPref === val}
                    onClick={() => setDesignPref(val)}
                  >
                    {label}
                  </SegmentedButton>
                ))}
              </Segmented>
            </div>

            <div className="flex flex-col gap-1.5">
              <span className="text-xs font-semibold text-slate-500 dark:text-slate-400">
                EasyTier 节点
              </span>
              <textarea
                rows={3}
                value={peersText}
                onChange={(e) => setPeersText(e.target.value)}
                className={`mono w-full px-3 py-2 text-xs outline-none focus:ring-2 focus:ring-sky-500/50 ${inputSurfaceClass}`}
              />
            </div>

            <div className="flex items-center justify-between gap-2">
              <Button
                tonal
                small
                onClick={() => void copyText(CLASH_DIRECT_RULES, " Clash 直连规则")}
              >
                复制 Clash 直连规则
              </Button>
              <div className="flex items-center gap-2">
                <Button
                  clear
                  small
                  onClick={() => setPeersText(DEFAULT_PEERS.join("\n"))}
                >
                  恢复默认
                </Button>
                <Button
                  rounded={resolvedDesign !== "fluent"}
                  small
                  onClick={() => void handleSavePeers()}
                >
                  保存
                </Button>
              </div>
            </div>
          </div>
        </Sheet>

        {/* Floating Toast */}
        {toastMsg && (
          <div className="fixed bottom-4 left-1/2 -translate-x-1/2 z-50 px-4 py-1.5 rounded-full text-xs font-semibold bg-slate-900/90 text-white dark:bg-white/90 dark:text-slate-900 shadow-lg backdrop-blur-md">
            {toastMsg}
          </div>
        )}
      </div>
    </KonstaApp>
  );
}
