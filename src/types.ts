export type DesignPreference = "auto" | "glass" | "md3" | "fluent";
export type ResolvedDesign = "glass" | "md3" | "fluent";

export interface RecentPeer {
  device_id: string;
  passcode: string;
  hostname: string;
  last_used: number;
}

export interface UiState {
  device_id: string;
  passcode: string;
  host_enabled: boolean;
  host_status: "stopped" | "starting" | "ready" | "error" | string;
  tun_mode: "tun" | "no-tun" | string;
  host_ip: string;
  p2p_active: boolean;
  relay_online?: boolean;
  access_pin: string;
  web_url?: string;
  bootstrap_peers: string[];
  recent_peers: RecentPeer[];
  last_error: string | null;
}

export interface MobileGuide {
  web_url: string;
  network_name: string;
  network_secret: string;
  url: string;
  access_pin: string;
  qr_svg: string;
}

export interface ConnectResult {
  label: string;
  hostname: string;
  access_pin: string;
  local_url: string;
}
