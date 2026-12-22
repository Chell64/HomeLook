use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct VirtualMicStatus {
    pub supported: bool,
    pub installed: bool,
    pub device_name: Option<String>,
    pub needs_reboot: bool,
}

pub fn matches_virtual_mic_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains("steam streaming microphone") {
        return false;
    }
    lower.contains("cable") || lower.contains("vb-audio") || lower.contains("voicemeeter")
}

pub fn is_valid_zip_payload(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == b"PK\x03\x04"
}

pub fn detect_virtual_mic() -> VirtualMicStatus {
    #[cfg(windows)]
    {
        windows::detect_virtual_mic()
    }
    #[cfg(target_os = "macos")]
    {
        macos::detect_virtual_mic()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        VirtualMicStatus::default()
    }
}

pub async fn install_virtual_mic() -> Result<VirtualMicStatus, String> {
    #[cfg(windows)]
    {
        windows::install_virtual_mic().await
    }
    #[cfg(not(windows))]
    {
        Err("当前系统暂不支持自动安装虚拟麦克风声卡".into())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::VirtualMicStatus;
    use std::fs;

    pub(super) fn detect_virtual_mic() -> VirtualMicStatus {
        let mut status = VirtualMicStatus::default();
        let Ok(entries) = fs::read_dir("/Library/Audio/Plug-Ins/HAL") else {
            return status;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            if lower.contains("vbcable") || lower.contains("blackhole") {
                let display = name.strip_suffix(".driver").unwrap_or(&name).to_string();
                status.installed = true;
                status.device_name = Some(display);
                return status;
            }
        }
        status
    }
}

#[cfg(windows)]
mod windows {
    use super::{is_valid_zip_payload, matches_virtual_mic_name, VirtualMicStatus};
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::time::Duration;
    use tokio::process::Command;

    const VBCABLE_URL_PRIMARY: &str =
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip";
    const VBCABLE_URL_FALLBACK: &str =
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip";

    const MMDEVICES_RENDER_KEY: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render";
    const VBCABLE_SERVICE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\VBAudioVACMME";
    const PKEY_DEVICE_FRIENDLY_NAME: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},14";
    const PKEY_DEVICE_DESC: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
    const PKEY_ADAPTER_FRIENDLY_NAME: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";

    const DEVICE_STATE_ACTIVE: u32 = 1;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    type HKey = *mut c_void;
    const HKEY_LOCAL_MACHINE: HKey = 0x8000_0002usize as HKey;
    const KEY_READ: u32 = 0x20019;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_NO_MORE_ITEMS: i32 = 259;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: HKey,
            subkey: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut HKey,
        ) -> i32;
        fn RegEnumKeyExW(
            hkey: HKey,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write_time: *mut c_void,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: HKey,
            value_name: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: HKey) -> i32;
    }

    struct RegKey(HKey);

    impl RegKey {
        fn open(root: HKey, subkey: &str) -> Option<Self> {
            let subkey_w = wide(subkey);
            let mut handle: HKey = null_mut();
            let status =
                unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut handle) };
            (status == ERROR_SUCCESS && !handle.is_null()).then_some(Self(handle))
        }

        fn enum_subkeys(&self) -> Vec<String> {
            let mut names = Vec::new();
            let mut index = 0u32;
            loop {
                let mut buf = [0u16; 256];
                let mut len = buf.len() as u32;
                let status = unsafe {
                    RegEnumKeyExW(
                        self.0,
                        index,
                        buf.as_mut_ptr(),
                        &mut len,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null_mut(),
                    )
                };
                if status == ERROR_NO_MORE_ITEMS {
                    break;
                }
                if status == ERROR_SUCCESS {
                    names.push(String::from_utf16_lossy(&buf[..len as usize]));
                }
                index = index.saturating_add(1);
                if index > 4096 {
                    break;
                }
            }
            names
        }

        fn query_dword(&self, value_name: &str) -> Option<u32> {
            let name_w = wide(value_name);
            let mut kind = 0u32;
            let mut value = 0u32;
            let mut len = std::mem::size_of::<u32>() as u32;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name_w.as_ptr(),
                    null_mut(),
                    &mut kind,
                    (&mut value as *mut u32).cast(),
                    &mut len,
                )
            };
            (status == ERROR_SUCCESS && kind == REG_DWORD && len == 4).then_some(value)
        }

        fn query_string(&self, value_name: &str) -> Option<String> {
            let name_w = wide(value_name);
            let mut kind = 0u32;
            let mut byte_len = 0u32;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name_w.as_ptr(),
                    null_mut(),
                    &mut kind,
                    null_mut(),
                    &mut byte_len,
                )
            };
            if status != ERROR_SUCCESS
                || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
                || byte_len == 0
                || byte_len > 16_384
            {
                return None;
            }
            let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
            let mut actual = (buf.len() * 2) as u32;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name_w.as_ptr(),
                    null_mut(),
                    &mut kind,
                    buf.as_mut_ptr().cast(),
                    &mut actual,
                )
            };
            if status != ERROR_SUCCESS {
                return None;
            }
            let u16_len = (actual as usize) / 2;
            let slice = &buf[..u16_len.min(buf.len())];
            let trimmed = slice.split(|&ch| ch == 0).next().unwrap_or_default();
            let text = String::from_utf16_lossy(trimmed).trim().to_string();
            (!text.is_empty()).then_some(text)
        }
    }

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    pub(super) fn detect_virtual_mic() -> VirtualMicStatus {
        if let Some(render_root) = RegKey::open(HKEY_LOCAL_MACHINE, MMDEVICES_RENDER_KEY) {
            for endpoint_id in render_root.enum_subkeys() {
                let Some(endpoint) = RegKey::open(render_root.0, &endpoint_id) else {
                    continue;
                };
                if endpoint.query_dword("DeviceState") != Some(DEVICE_STATE_ACTIVE) {
                    continue;
                }
                let Some(props) = RegKey::open(endpoint.0, "Properties") else {
                    continue;
                };
                let friendly = props.query_string(PKEY_DEVICE_FRIENDLY_NAME);
                let desc = props.query_string(PKEY_DEVICE_DESC);
                let adapter = props.query_string(PKEY_ADAPTER_FRIENDLY_NAME);
                let candidates = [friendly.as_deref(), desc.as_deref(), adapter.as_deref()];
                if candidates.iter().flatten().any(|s| {
                    s.to_ascii_lowercase()
                        .contains("steam streaming microphone")
                }) {
                    continue;
                }
                if candidates
                    .iter()
                    .flatten()
                    .any(|s| matches_virtual_mic_name(s))
                {
                    let display_name = friendly
                        .or_else(|| match (desc, adapter) {
                            (Some(d), Some(a)) => Some(format!("{d} ({a})")),
                            (Some(d), None) => Some(d),
                            (None, Some(a)) => Some(a),
                            (None, None) => None,
                        })
                        .unwrap_or_else(|| "VB-Audio Virtual Cable".into());
                    return VirtualMicStatus {
                        supported: true,
                        installed: true,
                        device_name: Some(display_name),
                        needs_reboot: false,
                    };
                }
            }
        }

        if RegKey::open(HKEY_LOCAL_MACHINE, VBCABLE_SERVICE_KEY).is_some() {
            return VirtualMicStatus {
                supported: true,
                installed: true,
                device_name: Some("VB-Audio Virtual Cable".into()),
                needs_reboot: true,
            };
        }

        VirtualMicStatus {
            supported: true,
            installed: false,
            device_name: None,
            needs_reboot: false,
        }
    }

    enum DownloadError {
        NotFound,
        Other(String),
    }

    async fn fetch_zip_with_client(
        client: &reqwest::Client,
        url: &str,
    ) -> Result<Vec<u8>, DownloadError> {
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| DownloadError::Other(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(DownloadError::NotFound);
        }
        if !resp.status().is_success() {
            return Err(DownloadError::Other(format!("HTTP {}", resp.status())));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| DownloadError::Other(e.to_string()))?
            .to_vec();
        if !is_valid_zip_payload(&bytes) {
            return Err(DownloadError::Other("下载的文件不是有效的 ZIP 压缩包".into()));
        }
        Ok(bytes)
    }

    async fn download_vbcable_zip() -> Result<Vec<u8>, String> {
        let default_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("创建下载客户端失败: {e}"))?;
        let direct_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("创建直连下载客户端失败: {e}"))?;

        let mut last_error = String::new();
        for url in [VBCABLE_URL_PRIMARY, VBCABLE_URL_FALLBACK] {
            match fetch_zip_with_client(&default_client, url).await {
                Ok(bytes) => return Ok(bytes),
                Err(DownloadError::NotFound) => {
                    last_error = format!("未找到安装包 ({url})");
                    continue;
                }
                Err(DownloadError::Other(_)) => {}
            }
            match fetch_zip_with_client(&direct_client, url).await {
                Ok(bytes) => return Ok(bytes),
                Err(DownloadError::NotFound) => {
                    last_error = format!("未找到安装包 ({url})");
                    continue;
                }
                Err(DownloadError::Other(err)) => {
                    last_error = err;
                }
            }
        }
        Err(format!("下载 VB-CABLE 驱动包失败: {last_error}"))
    }

    fn ps_single_quote(value: &str) -> String {
        value.replace('\'', "''")
    }

    fn find_setup_x64(root: &Path) -> Option<PathBuf> {
        let direct = root.join("VBCABLE_Setup_x64.exe");
        if direct.is_file() {
            return Some(direct);
        }
        let entries = fs::read_dir(root).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let nested = path.join("VBCABLE_Setup_x64.exe");
                if nested.is_file() {
                    return Some(nested);
                }
            }
        }
        None
    }

    fn render_elevated_install_script(setup_exe: &Path, log_path: &Path) -> String {
        let setup_dir = setup_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy();
        let setup_exe_str = setup_exe.to_string_lossy();
        let log_path_str = log_path.to_string_lossy();
        format!(
            "\u{FEFF}$ErrorActionPreference = 'Stop'\r\n\
$setupExe = '{}'\r\n\
$setupDir = '{}'\r\n\
$logPath = '{}'\r\n\
\r\n\
$audioHelperCode = @'\r\n\
using System;\r\n\
using System.Runtime.InteropServices;\r\n\
public static class HomeLookAudioPolicy {{\r\n\
    [ComImport, Guid(\"BCDE0395-E52F-467C-8E3D-C4579291692E\")]\r\n\
    private class MMDeviceEnumeratorCom {{}}\r\n\
    [Guid(\"A95664D2-9614-4F35-A746-DE8DB63617E6\"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]\r\n\
    private interface IMMDeviceEnumerator {{\r\n\
        int EnumAudioEndpoints(int dataFlow, int dwStateMask, out IntPtr ppDevices);\r\n\
        int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice ppEndpoint);\r\n\
    }}\r\n\
    [Guid(\"D666063F-1587-4E43-81F1-B948E807363F\"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]\r\n\
    private interface IMMDevice {{\r\n\
        int Activate(ref Guid iid, int dwClsCtx, IntPtr pActivationParams, out IntPtr ppInterface);\r\n\
        int OpenPropertyStore(int stgmAccess, out IntPtr ppProperties);\r\n\
        int GetId([MarshalAs(UnmanagedType.LPWStr)] out string ppstrId);\r\n\
    }}\r\n\
    [ComImport, Guid(\"870af99c-171d-4f9e-af0d-e63df40c2bc9\")]\r\n\
    private class PolicyConfigClientCom {{}}\r\n\
    [Guid(\"f8679f50-850a-41cf-9c72-430f290290c8\"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]\r\n\
    private interface IPolicyConfig {{\r\n\
        int GetMixFormat(string id, IntPtr fmt);\r\n\
        int GetDeviceFormat(string id, int def, IntPtr fmt);\r\n\
        int ResetDeviceFormat(string id);\r\n\
        int SetDeviceFormat(string id, IntPtr fmt, IntPtr mix);\r\n\
        int GetProcessingPeriod(string id, int def, IntPtr defP, IntPtr minP);\r\n\
        int SetProcessingPeriod(string id, IntPtr p);\r\n\
        int GetShareMode(string id, IntPtr mode);\r\n\
        int SetShareMode(string id, IntPtr mode);\r\n\
        int GetPropertyValue(string id, IntPtr key, IntPtr val);\r\n\
        int SetPropertyValue(string id, IntPtr key, IntPtr val);\r\n\
        int SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string wszDeviceId, int role);\r\n\
    }}\r\n\
    public static string GetDefaultRenderId(int role) {{\r\n\
        try {{\r\n\
            var enumerator = (IMMDeviceEnumerator)(new MMDeviceEnumeratorCom());\r\n\
            IMMDevice dev;\r\n\
            if (enumerator.GetDefaultAudioEndpoint(0, role, out dev) == 0 && dev != null) {{\r\n\
                string id;\r\n\
                if (dev.GetId(out id) == 0) return id;\r\n\
            }}\r\n\
        }} catch {{}}\r\n\
        return null;\r\n\
    }}\r\n\
    public static void SetDefaultRenderId(string deviceId, int role) {{\r\n\
        if (string.IsNullOrEmpty(deviceId)) return;\r\n\
        try {{\r\n\
            var policy = (IPolicyConfig)(new PolicyConfigClientCom());\r\n\
            policy.SetDefaultEndpoint(deviceId, role);\r\n\
        }} catch {{}}\r\n\
    }}\r\n\
}}\r\n\
'@\r\n\
\r\n\
function Get-EndpointName([string]$endpointId) {{\r\n\
    if ([string]::IsNullOrWhiteSpace($endpointId)) {{ return '' }}\r\n\
    $idx = $endpointId.LastIndexOf('.')\r\n\
    if ($idx -lt 0) {{ return '' }}\r\n\
    $guid = $endpointId.Substring($idx + 1)\r\n\
    $regPath = \"HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Render\\$guid\\Properties\"\r\n\
    try {{\r\n\
        $item = Get-ItemProperty -LiteralPath $regPath -ErrorAction Stop\r\n\
        $n1 = $item.'{{a45c254e-df1c-4efd-8020-67d146a850e0}},14'\r\n\
        $n2 = $item.'{{a45c254e-df1c-4efd-8020-67d146a850e0}},2'\r\n\
        $n3 = $item.'{{b3f8fa53-0004-438e-9003-51a46e139bfc}},6'\r\n\
        return \"$n1 $n2 $n3\"\r\n\
    }} catch {{\r\n\
        return ''\r\n\
    }}\r\n\
}}\r\n\
\r\n\
function Test-IsCableEndpoint([string]$endpointId) {{\r\n\
    $name = (Get-EndpointName $endpointId).ToLowerInvariant()\r\n\
    return ($name.Contains('cable input') -or $name.Contains('vb-audio'))\r\n\
}}\r\n\
\r\n\
$prevConsole = $null\r\n\
$prevMultimedia = $null\r\n\
try {{\r\n\
    Add-Type -TypeDefinition $audioHelperCode -ErrorAction Stop\r\n\
    $prevConsole = [HomeLookAudioPolicy]::GetDefaultRenderId(0)\r\n\
    $prevMultimedia = [HomeLookAudioPolicy]::GetDefaultRenderId(1)\r\n\
}} catch {{}}\r\n\
\r\n\
try {{\r\n\
    $proc = Start-Process -FilePath $setupExe -ArgumentList @('-i','-h') -WorkingDirectory $setupDir -WindowStyle Hidden -PassThru\r\n\
    $null = $proc.Handle\r\n\
    if (-not $proc.WaitForExit(60000)) {{\r\n\
        try {{ $proc.Kill() }} catch {{}}\r\n\
        throw 'VBCABLE_Setup_x64.exe 安装超时'\r\n\
    }}\r\n\
    if ($null -ne $proc.ExitCode -and $proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) {{\r\n\
        throw \"VBCABLE_Setup_x64.exe 退出码 $($proc.ExitCode)\"\r\n\
    }}\r\n\
    Start-Sleep -Seconds 2\r\n\
    try {{\r\n\
        $curConsole = [HomeLookAudioPolicy]::GetDefaultRenderId(0)\r\n\
        if ($prevConsole -and -not (Test-IsCableEndpoint $prevConsole) -and (Test-IsCableEndpoint $curConsole)) {{\r\n\
            [HomeLookAudioPolicy]::SetDefaultRenderId($prevConsole, 0)\r\n\
        }}\r\n\
        $curMultimedia = [HomeLookAudioPolicy]::GetDefaultRenderId(1)\r\n\
        if ($prevMultimedia -and -not (Test-IsCableEndpoint $prevMultimedia) -and (Test-IsCableEndpoint $curMultimedia)) {{\r\n\
            [HomeLookAudioPolicy]::SetDefaultRenderId($prevMultimedia, 1)\r\n\
        }}\r\n\
    }} catch {{}}\r\n\
    [System.IO.File]::WriteAllText($logPath, 'OK', [System.Text.Encoding]::UTF8)\r\n\
    exit 0\r\n\
}} catch {{\r\n\
    $msg = $_.Exception.Message\r\n\
    [System.IO.File]::WriteAllText($logPath, \"ERR: $msg\", [System.Text.Encoding]::UTF8)\r\n\
    exit 1\r\n\
}}\r\n",
            ps_single_quote(&setup_exe_str),
            ps_single_quote(&setup_dir),
            ps_single_quote(&log_path_str),
        )
    }

    pub(super) async fn install_virtual_mic() -> Result<VirtualMicStatus, String> {
        let initial = detect_virtual_mic();
        if initial.installed && !initial.needs_reboot {
            return Ok(initial);
        }

        let zip_bytes = download_vbcable_zip().await?;

        let base_dir = dirs::data_local_dir()
            .ok_or_else(|| "无法定位本地应用数据目录".to_string())?
            .join("io.homelook.app")
            .join("vbcable-setup");
        let zip_path = base_dir.join("VBCABLE_Driver_Pack.zip");
        let unpacked_dir = base_dir.join("unpacked");
        let script_path = base_dir.join("install_vbcable.ps1");
        let log_path = base_dir.join("install_vbcable.log");

        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&unpacked_dir)
            .map_err(|e| format!("创建临时安装目录失败: {e}"))?;
        fs::write(&zip_path, &zip_bytes).map_err(|e| format!("保存 VB-CABLE 压缩包失败: {e}"))?;

        let expand_cmd = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            ps_single_quote(&zip_path.to_string_lossy()),
            ps_single_quote(&unpacked_dir.to_string_lossy()),
        );
        let mut expand = Command::new("powershell.exe");
        expand
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &expand_cmd,
            ])
            .creation_flags(CREATE_NO_WINDOW);
        let expand_out = tokio::time::timeout(Duration::from_secs(30), expand.output())
            .await
            .map_err(|_| {
                let _ = fs::remove_dir_all(&base_dir);
                "解压 VB-CABLE 驱动包超时".to_string()
            })?
            .map_err(|e| {
                let _ = fs::remove_dir_all(&base_dir);
                format!("解压 VB-CABLE 驱动包失败: {e}")
            })?;
        if !expand_out.status.success() {
            let stderr = String::from_utf8_lossy(&expand_out.stderr).trim().to_string();
            let _ = fs::remove_dir_all(&base_dir);
            return Err(format!("解压 VB-CABLE 驱动包失败: {stderr}"));
        }

        let Some(setup_exe) = find_setup_x64(&unpacked_dir) else {
            let _ = fs::remove_dir_all(&base_dir);
            return Err("驱动包中未找到 VBCABLE_Setup_x64.exe".into());
        };

        let script = render_elevated_install_script(&setup_exe, &log_path);
        fs::write(&script_path, script.as_bytes()).map_err(|e| {
            let _ = fs::remove_dir_all(&base_dir);
            format!("写入安装脚本失败: {e}")
        })?;

        let elevate_cmd = format!(
            "$p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-WindowStyle','Hidden','-File','{}') -Verb RunAs -Wait -PassThru; if ($null -eq $p.ExitCode) {{ exit 0 }} else {{ exit $p.ExitCode }}",
            ps_single_quote(&script_path.to_string_lossy()),
        );
        let mut runner = Command::new("powershell.exe");
        runner
            .args(["-NoProfile", "-Command", &elevate_cmd])
            .creation_flags(CREATE_NO_WINDOW);
        let run_result = tokio::time::timeout(Duration::from_secs(90), runner.output())
            .await
            .map_err(|_| "VB-CABLE 安装超时".to_string())
            .and_then(|res| res.map_err(|e| format!("启动安装程序失败: {e}")));

        let log_content = fs::read_to_string(&log_path)
            .ok()
            .map(|s| s.trim_start_matches('\u{FEFF}').trim().to_string());
        let _ = fs::remove_dir_all(&base_dir);

        let output = run_result?;
        if let Some(err) = log_content
            .as_deref()
            .and_then(|s| s.strip_prefix("ERR:"))
        {
            return Err(format!("安装 VB-CABLE 失败: {}", err.trim()));
        }
        if !output.status.success() && log_content.is_none() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("canceled by the user")
                || lower.contains("cancelled by the user")
                || stderr.contains("取消")
            {
                return Err("已取消管理员权限授权，未安装虚拟麦克风声卡".into());
            }
            return Err(if stderr.is_empty() {
                "安装 VB-CABLE 未完成，请确认管理员权限授权".into()
            } else {
                format!("安装 VB-CABLE 失败: {stderr}")
            });
        }

        let status = detect_virtual_mic();
        if status.installed {
            Ok(status)
        } else {
            Err("安装程序已结束，但未检测到 VB-CABLE 虚拟声卡".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_mic_name_matching_follows_moonlightweb_whitelist() {
        assert!(matches_virtual_mic_name(
            "CABLE Input (VB-Audio Virtual Cable)"
        ));
        assert!(matches_virtual_mic_name("VB-Audio Virtual Cable"));
        assert!(matches_virtual_mic_name(
            "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"
        ));
        assert!(matches_virtual_mic_name("VoiceMeeter Aux Input"));
        assert!(!matches_virtual_mic_name("Steam Streaming Microphone"));
        assert!(!matches_virtual_mic_name(
            "Steam Streaming Microphone (Cable)"
        ));
        assert!(!matches_virtual_mic_name(
            "Speakers (Realtek(R) Audio)"
        ));
        assert!(!matches_virtual_mic_name(""));
    }

    #[test]
    fn zip_payload_validation_checks_local_file_header_magic() {
        assert!(is_valid_zip_payload(b"PK\x03\x04rest"));
        assert!(!is_valid_zip_payload(b"PK\x03"));
        assert!(!is_valid_zip_payload(b"<html>404</html>"));
        assert!(!is_valid_zip_payload(b""));
    }
}
