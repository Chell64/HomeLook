export type ThemeMode = "system" | "light" | "dark";

export interface UpdateInfo {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  release_url: string;
  notes: string;
}

export interface StreamSettings {
  quality_preset: "auto" | "smooth" | "hd" | "original" | "custom" | string;
  bitrate_mbps: number;
  fps: number;
  resolution: "device" | "source" | "1080p" | "1440p" | "2160p" | "custom" | string;
  custom_width: number;
  custom_height: number;
  scale_mode: "contain" | "fill" | "native" | "custom" | string;
  scale_percent: number;
  remote_dpi_scale: number;
  performance_mode: "balanced" | "latency" | "quality" | string;
  video_codec: "auto" | "hevc" | "av1" | "h264" | string;
  chroma_444: boolean;
  hdr: boolean;
  gaming_mode: boolean;
  mute_host_audio: boolean;
  audio_source: "system" | "focused" | string;
  video_enhancement: boolean;
}

export type StreamSettingsPatch = Partial<StreamSettings>;

export interface RecentPeer {
  device_id: string;
  passcode: string;
  hostname: string;
  os?: string;
  mac_address?: string | null;
  last_used: number;
}

export interface PeerProbeResult {
  peer: string;
  reachable: boolean;
  rtt_ms: number | null;
  error: string | null;
}

export interface MobileWebAccess {
  url: string;
  pin: string;
  qr_svg: string;
  release_id: number;
}

export interface UiState {
  hostname: string;
  os: string;
  device_id: string;
  passcode: string;
  host_enabled: boolean;
  host_status:
    | "stopped"
    | "starting"
    | "ready"
    | "needs_permission"
    | "error"
    | string;
  auto_lock_on_disconnect: boolean;
  default_privacy_mode: boolean;
  default_virtual_display?: boolean;
  autostart_enabled?: boolean;
  prelogin_unlock_supported?: boolean;
  prelogin_unlock_enabled?: boolean;
  quit_stops_services?: boolean;
  screen_recording_ok: boolean;
  accessibility_ok: boolean;
  virtual_display_supported: boolean;
  virtual_display_installed: boolean;
  virtual_mic_supported?: boolean;
  virtual_mic_installed?: boolean;
  virtual_mic_device?: string | null;
  virtual_mic_needs_reboot?: boolean;
  tun_mode: "tun" | "no-tun" | string;
  host_ip: string;
  p2p_active: boolean;
  relay_online?: boolean;
  access_pin: string;
  web_url: string;
  bootstrap_peers: string[];
  recent_peers: RecentPeer[];
  stream_settings: StreamSettings;
  last_error: string | null;
}

export interface ConnectResult {
  label: string;
  hostname: string;
  access_pin: string;
  local_url: string;
}
