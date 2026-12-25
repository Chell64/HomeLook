pub fn launched_from_autostart() -> bool {
    std::env::args().any(|arg| arg == "--autostart")
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn format_windows_run_command(exe: &str) -> String {
    format!("\"{exe}\" --autostart")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MACOS_PRELOGIN_PLIST_PATH: &str = "/Library/LaunchAgents/io.homelook.prelogin.plist";

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .replace('\r', "&#13;")
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn render_macos_launch_agent_plist(exe: &str) -> String {
    let exe = escape_xml(exe);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.homelook.app</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--autostart</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#
    )
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn render_macos_prelogin_plist(exe: &str, user: &str) -> String {
    let exe = escape_xml(exe);
    let user = escape_xml(user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.homelook.prelogin</string>
    <key>LimitLoadToSessionType</key>
    <array>
        <string>LoginWindow</string>
    </array>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--prelogin-host</string>
        <string>--user</string>
        <string>{user}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

pub fn is_prelogin_unlock_supported() -> bool {
    cfg!(target_os = "macos")
}

pub fn is_prelogin_unlock_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::path::Path::new(MACOS_PRELOGIN_PLIST_PATH).is_file()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn set_prelogin_unlock_enabled(enabled: bool) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        use std::fs;
        use std::process::Command;

        if !enabled {
            if !std::path::Path::new(MACOS_PRELOGIN_PLIST_PATH).exists() {
                return Ok(false);
            }
            let script = format!(
                "do shell script \"rm -f '{}'\" with administrator privileges",
                MACOS_PRELOGIN_PLIST_PATH
            );
            let output = Command::new("/usr/bin/osascript")
                .args(["-e", &script])
                .output()
                .map_err(|e| format!("无法调用系统授权移除预登录服务: {e}"))?;
            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(if err.is_empty() {
                    "已取消移除开机锁屏前解锁服务".into()
                } else {
                    format!("移除开机锁屏前解锁服务失败: {err}")
                });
            }
            return Ok(false);
        }

        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe = exe.to_str().ok_or("HomeLook 路径无法编码为文本")?;
        let user = std::env::var("USER")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| {
                dirs::home_dir()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            })
            .ok_or("无法确定当前 macOS 用户名")?;
        let tmp = std::env::temp_dir().join(format!(
            "io.homelook.prelogin.{}.plist",
            std::process::id()
        ));
        let xml = render_macos_prelogin_plist(exe, &user);
        fs::write(&tmp, xml).map_err(|e| format!("写入预登录服务配置失败: {e}"))?;
        let tmp_str = tmp
            .to_str()
            .ok_or("临时路径无法编码")?
            .replace('\'', "'\\''");
        let shell_cmd = format!(
            "install -o root -g wheel -m 644 '{tmp_str}' '{MACOS_PRELOGIN_PLIST_PATH}'"
        );
        let applescript = format!(
            "do shell script \"{}\" with administrator privileges",
            shell_cmd.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let output = Command::new("/usr/bin/osascript")
            .args(["-e", &applescript])
            .output();
        let _ = fs::remove_file(&tmp);
        let output = output.map_err(|e| format!("无法调用系统授权安装预登录服务: {e}"))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "已取消安装开机锁屏前解锁服务".into()
            } else {
                format!("安装开机锁屏前解锁服务失败: {err}")
            });
        }
        // Ensure Aqua LaunchAgent is enabled so normal HomeLook takes over immediately after login.
        let _ = set_autostart_enabled(true);
        Ok(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
        Err("仅 macOS 支持开机未登录前远程解锁服务".into())
    }
}

#[cfg(windows)]
#[allow(unused_imports)]
pub use self::windows::is_autostart_enabled;
#[cfg(windows)]
pub use self::windows::set_autostart_enabled;

#[cfg(windows)]
mod windows {
    use super::format_windows_run_command;
    use std::ffi::c_void;
    use std::io;
    use std::ptr::{null, null_mut};

    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize as Hkey;
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "HomeLook";
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: Hkey,
            subkey: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            access: u32,
            security: *const c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            key: Hkey,
            subkey: *const u16,
            options: u32,
            access: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegSetValueExW(
            key: Hkey,
            name: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            size: u32,
        ) -> i32;
        fn RegDeleteValueW(key: Hkey, name: *const u16) -> i32;
        fn RegQueryValueExW(
            key: Hkey,
            name: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            size: *mut u32,
        ) -> i32;
        fn RegCloseKey(key: Hkey) -> i32;
    }

    struct RunKey(Hkey);

    impl RunKey {
        fn open(access: u32) -> io::Result<Self> {
            let mut key = null_mut();
            let code = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    wide(RUN_KEY).as_ptr(),
                    0,
                    access,
                    &mut key,
                )
            };
            check(code)?;
            Ok(Self(key))
        }

        fn create() -> io::Result<Self> {
            let mut key = null_mut();
            let code = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    wide(RUN_KEY).as_ptr(),
                    0,
                    null_mut(),
                    0,
                    KEY_SET_VALUE,
                    null(),
                    &mut key,
                    null_mut(),
                )
            };
            check(code)?;
            Ok(Self(key))
        }
    }

    impl Drop for RunKey {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn check(code: i32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code))
        }
    }

    #[allow(dead_code)]
    pub fn is_autostart_enabled() -> bool {
        let Ok(key) = RunKey::open(KEY_QUERY_VALUE) else {
            return false;
        };
        let (mut kind, mut size) = (0, 0);
        let code = unsafe {
            RegQueryValueExW(
                key.0,
                wide(VALUE_NAME).as_ptr(),
                null_mut(),
                &mut kind,
                null_mut(),
                &mut size,
            )
        };
        code == 0 && kind == REG_SZ && size > 2
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
        let name = wide(VALUE_NAME);
        let code = if enabled {
            let exe = std::env::current_exe().map_err(|error| error.to_string())?;
            let exe = exe.to_str().ok_or("HomeLook 路径无法编码为文本")?;
            let command = wide(&format_windows_run_command(exe));
            let key = RunKey::create().map_err(|error| error.to_string())?;
            unsafe {
                RegSetValueExW(
                    key.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    std::mem::size_of_val(command.as_slice()) as u32,
                )
            }
        } else {
            let key = match RunKey::open(KEY_SET_VALUE) {
                Ok(key) => key,
                Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                    return Ok(false)
                }
                Err(error) => return Err(error.to_string()),
            };
            let code = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
            if code == ERROR_FILE_NOT_FOUND {
                return Ok(false);
            }
            code
        };
        check(code).map_err(|error| format!("更新 HomeLook 自启动失败: {error}"))?;
        Ok(enabled)
    }
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Result<std::path::PathBuf, String> {
    dirs::home_dir()
        .map(|home| home.join("Library/LaunchAgents/io.homelook.app.plist"))
        .ok_or_else(|| "无法确定用户主目录".into())
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn is_autostart_enabled() -> bool {
    launch_agent_path().is_ok_and(|path| path.is_file())
}

#[cfg(target_os = "macos")]
pub fn set_autostart_enabled(enabled: bool) -> Result<bool, String> {
    use std::fs;
    use std::io::ErrorKind;

    let path = launch_agent_path()?;
    if !enabled {
        return match fs::remove_file(path) {
            Ok(()) => Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("移除 HomeLook 自启动失败: {error}")),
        };
    }

    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let exe = exe.to_str().ok_or("HomeLook 路径无法编码为文本")?;
    fs::create_dir_all(path.parent().expect("LaunchAgent has a parent directory"))
        .map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("plist.{}.tmp", std::process::id()));
    if let Err(error) = fs::write(&temporary, render_macos_launch_agent_plist(exe))
        .and_then(|()| fs::rename(&temporary, &path))
    {
        let _ = fs::remove_file(temporary);
        return Err(format!("更新 HomeLook 自启动失败: {error}"));
    }
    Ok(true)
}

#[cfg(not(any(windows, target_os = "macos")))]
#[allow(dead_code)]
pub fn is_autostart_enabled() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_autostart_enabled(_enabled: bool) -> Result<bool, String> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_run_command_quotes_the_executable() {
        assert_eq!(
            format_windows_run_command(r"C:\Program Files\HomeLook\HomeLook.exe"),
            r#""C:\Program Files\HomeLook\HomeLook.exe" --autostart"#,
        );
    }

    #[test]
    fn launch_agent_escapes_the_path_and_passes_autostart_separately() {
        let xml = render_macos_launch_agent_plist("/Applications/A & B <\"'\r>.app/HomeLook");
        assert!(xml.contains("<key>Label</key>\n    <string>io.homelook.app</string>"));
        assert!(xml.contains(concat!(
            "<key>ProgramArguments</key>\n    <array>\n",
            "        <string>/Applications/A &amp; B &lt;&quot;&apos;&#13;&gt;.app/HomeLook</string>\n",
            "        <string>--autostart</string>\n    </array>",
        )));
        assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
    }

    #[test]
    fn prelogin_plist_limits_load_to_loginwindow_only() {
        let xml = render_macos_prelogin_plist(
            "/Applications/HomeLook.app/Contents/MacOS/homelook",
            "demo_user",
        );
        assert!(xml.contains("<string>io.homelook.prelogin</string>"));
        assert!(xml.contains("<key>LimitLoadToSessionType</key>"));
        assert!(xml.contains("<string>LoginWindow</string>"));
        assert!(!xml.contains("<string>Aqua</string>"));
        assert!(xml.contains("<string>--prelogin-host</string>"));
        assert!(xml.contains("<string>demo_user</string>"));
    }
}
