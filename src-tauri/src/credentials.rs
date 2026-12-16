//! Recent peer credentials belong to the current OS user.

pub use platform::{delete_peer_passcode, load_peer_passcode, store_peer_passcode};

#[cfg(any(windows, target_os = "macos"))]
fn account(device_id: &str) -> Result<String, String> {
    let id = crate::protocol::clean_device_id(device_id);
    if id.len() != 9 {
        return Err("设备码必须为 9 位数字".into());
    }
    Ok(id)
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;

    // CREDENTIALW. FILETIME consists of two DWORDs with 4-byte alignment.
    #[repr(C)]
    struct Credential {
        flags: u32,
        kind: u32,
        target_name: *const u16,
        comment: *const u16,
        last_written: [u32; 2],
        blob_size: u32,
        blob: *const u8,
        persist: u32,
        attribute_count: u32,
        attributes: *const c_void,
        target_alias: *const u16,
        user_name: *const u16,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn CredWriteW(credential: *const Credential, flags: u32) -> i32;
        fn CredReadW(target: *const u16, kind: u32, flags: u32, out: *mut *mut Credential) -> i32;
        fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    fn target(device_id: &str) -> Result<Vec<u16>, String> {
        Ok(format!("HomeLook:peer:{}\0", super::account(device_id)?)
            .encode_utf16()
            .collect())
    }

    pub fn store_peer_passcode(device_id: &str, passcode: &str) -> Result<(), String> {
        let target = target(device_id)?;
        let blob: Vec<u16> = passcode.encode_utf16().collect();
        let credential = Credential {
            flags: 0,
            kind: CRED_TYPE_GENERIC,
            target_name: target.as_ptr(),
            comment: null(),
            last_written: [0; 2],
            blob_size: u32::try_from(std::mem::size_of_val(blob.as_slice()))
                .map_err(|_| "验证码过长")?,
            blob: blob.as_ptr().cast(),
            persist: CRED_PERSIST_LOCAL_MACHINE,
            attribute_count: 0,
            attributes: null(),
            target_alias: null(),
            user_name: null(),
        };
        // Both buffers outlive this synchronous call.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    pub fn load_peer_passcode(device_id: &str) -> Option<String> {
        let target = target(device_id).ok()?;
        let mut raw = null_mut();
        // CredReadW owns the returned buffer, including its byte-aligned blob.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) == 0 {
                return None;
            }
            let credential = raw.as_ref()?;
            let size = credential.blob_size as usize;
            let result = if credential.blob.is_null() || size == 0 || size % 2 != 0 {
                None
            } else {
                let units: Vec<u16> = std::slice::from_raw_parts(credential.blob, size)
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                String::from_utf16(&units).ok()
            };
            CredFree(raw.cast());
            result
        }
    }

    pub fn delete_peer_passcode(device_id: &str) {
        if let Ok(target) = target(device_id) {
            unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    fn security(operation: &str, device_id: &str) -> Result<Command, String> {
        let mut command = Command::new("/usr/bin/security");
        command.arg(operation);
        if operation == "add-generic-password" {
            command.arg("-U");
        }
        command.args(["-s", "HomeLook", "-a", &super::account(device_id)?]);
        Ok(command)
    }

    pub fn store_peer_passcode(device_id: &str, passcode: &str) -> Result<(), String> {
        let output = security("add-generic-password", device_id)?
            .args(["-w", passcode])
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!("写入钥匙串失败 ({})", output.status));
        }
        Ok(())
    }

    pub fn load_peer_passcode(device_id: &str) -> Option<String> {
        let output = security("find-generic-password", device_id)
            .ok()?
            .arg("-w")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let mut passcode = String::from_utf8(output.stdout).ok()?;
        if passcode.ends_with('\n') {
            passcode.pop();
        }
        Some(passcode)
    }

    pub fn delete_peer_passcode(device_id: &str) {
        if let Ok(mut command) = security("delete-generic-password", device_id) {
            let _ = command.output();
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    pub fn store_peer_passcode(_device_id: &str, _passcode: &str) -> Result<(), String> {
        Err("unsupported".into())
    }

    pub fn load_peer_passcode(_device_id: &str) -> Option<String> {
        None
    }

    pub fn delete_peer_passcode(_device_id: &str) {}
}
