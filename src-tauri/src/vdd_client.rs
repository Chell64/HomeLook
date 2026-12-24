// The host lifecycle uses these lease RPCs once a remote session requests a display.
#![allow(dead_code)]

pub fn is_supported() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
#[allow(unused_imports)]
pub use self::windows::{acquire, heartbeat, release, relocate_windows, set_physical_excluded, status};
#[cfg(windows)]
pub use self::windows::{
    ensure_moonlight_worker_started, ensure_service_started, stop_moonlight_worker_service,
    stop_service,
};

#[cfg(not(windows))]
use crate::vdd_protocol::VddStatus;

#[cfg(not(windows))]
pub fn ensure_service_started(_owner_pid: u32) -> Result<VddStatus, String> {
    Ok(VddStatus::default())
}

#[cfg(not(windows))]
pub fn stop_service() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn ensure_moonlight_worker_started() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn stop_moonlight_worker_service() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn status() -> Result<VddStatus, String> {
    Ok(VddStatus::default())
}

#[cfg(not(windows))]
pub fn acquire(
    _lease_id: String,
    _owner_pid: u32,
    _width: u32,
    _height: u32,
    _refresh_hz: u32,
    _ttl_secs: u64,
) -> Result<VddStatus, String> {
    Err("不支持虚拟显示器服务".into())
}

#[cfg(not(windows))]
pub fn heartbeat(_lease_id: String, _owner_pid: u32, _ttl_secs: u64) -> Result<VddStatus, String> {
    Err("不支持虚拟显示器服务".into())
}

#[cfg(not(windows))]
pub fn release(_lease_id: String) -> Result<VddStatus, String> {
    Ok(VddStatus::default())
}

#[cfg(not(windows))]
pub fn set_physical_excluded(_lease_id: String, _excluded: bool) -> Result<VddStatus, String> {
    Err("不支持虚拟显示器服务".into())
}

#[cfg(not(windows))]
pub fn relocate_windows(_lease_id: String) -> Result<VddStatus, String> {
    Err("不支持虚拟显示器服务".into())
}

#[cfg(windows)]
mod windows {
    use crate::vdd_protocol::{
        VddRequest, VddResponse, VddStatus, VDD_CLIENT_ACQUIRE_TIMEOUT_SECS,
        VDD_CLIENT_RELEASE_TIMEOUT_SECS, VDD_CLIENT_RPC_TIMEOUT_SECS, VDD_PIPE_NAME,
        VDD_SERVICE_NAME,
    };
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const MOONLIGHT_WORKER_SERVICE_NAME: &str = "MoonlightWeb Worker";
    static MOONLIGHT_WORKER_OWNED: AtomicBool = AtomicBool::new(false);
    const RPC_TIMEOUT: Duration = Duration::from_secs(VDD_CLIENT_RPC_TIMEOUT_SECS);
    const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(VDD_CLIENT_ACQUIRE_TIMEOUT_SECS);
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(VDD_CLIENT_RELEASE_TIMEOUT_SECS);
    // The pipe exists while the service cleans up orphaned leases before its first reply.
    const REGISTER_OWNER_TIMEOUT: Duration =
        Duration::from_secs(VDD_CLIENT_RELEASE_TIMEOUT_SECS + 2);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
    const START_TIMEOUT: Duration = Duration::from_secs(3);
    const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(50);
    const MAX_REQUEST: usize = 8192;
    const MAX_RESPONSE: usize = 64 * 1024;

    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const SC_MANAGER_CONNECT: u32 = 1;
    const SERVICE_QUERY_STATUS: u32 = 0x0004;
    const SERVICE_START: u32 = 0x0010;
    const SERVICE_STOP: u32 = 0x0020;
    const SERVICE_CONTROL_STOP: u32 = 1;
    const SERVICE_STOPPED: u32 = 1;
    const SERVICE_START_PENDING: u32 = 2;
    const SERVICE_STOP_PENDING: u32 = 3;
    const SERVICE_RUNNING: u32 = 4;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SEM_TIMEOUT: i32 = 121;
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_IO_PENDING: i32 = 997;
    const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: i32 = 1061;
    const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;

    pub fn ensure_service_started(owner_pid: u32) -> Result<VddStatus, String> {
        let pipe = match Pipe::open() {
            Ok(pipe) => pipe,
            Err(error) => {
                match error.raw_os_error() {
                    Some(ERROR_FILE_NOT_FOUND) => start_service()?,
                    Some(ERROR_PIPE_BUSY) => (),
                    _ => return Err(format!("连接 {VDD_PIPE_NAME} 失败: {error}")),
                }
                Pipe::connect(Instant::now() + CONNECT_TIMEOUT, true)
                    .map_err(|error| format!("等待 {VDD_PIPE_NAME} 失败: {error}"))?
            }
        };
        pipe.request(
            VddRequest::RegisterOwner { owner_pid },
            Instant::now() + REGISTER_OWNER_TIMEOUT,
        )?;
        rpc(VddRequest::CleanupOrphaned, RELEASE_TIMEOUT)
    }

    fn start_service() -> Result<(), String> {
        let manager = ScHandle::manager()?;
        // A service started by SCM may still be creating its pipe.
        let (service, start_denied) = manager
            .open_with_query_fallback(VDD_SERVICE_NAME, SERVICE_START)
            .map_err(|error| open_service_error(VDD_SERVICE_NAME, error))?;
        if service.status(VDD_SERVICE_NAME)?.status.current_state == SERVICE_STOPPED {
            service.request_start(VDD_SERVICE_NAME, start_denied)?;
        }
        Ok(())
    }

    pub fn ensure_moonlight_worker_started() -> Result<(), String> {
        let service_name = MOONLIGHT_WORKER_SERVICE_NAME;
        let manager = ScHandle::manager()?;
        let (service, mut start_denied) =
            match manager.open_with_query_fallback(service_name, SERVICE_START) {
                Ok(opened) => opened,
                Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                    return Ok(());
                }
                Err(error) => return Err(open_service_error(service_name, error)),
            };

        let deadline = Instant::now() + START_TIMEOUT;
        let mut start_requested = false;
        loop {
            match service.status(service_name)?.status.current_state {
                SERVICE_RUNNING => return Ok(()),
                SERVICE_STOPPED if !start_requested => {
                    if service.request_start(service_name, start_denied.take())? {
                        MOONLIGHT_WORKER_OWNED.store(true, Ordering::SeqCst);
                    }
                    start_requested = true;
                }
                _ => {}
            }
            let remaining =
                remaining_time(deadline).map_err(|_| format!("等待 {service_name} 启动超时"))?;
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    pub fn stop_moonlight_worker_service() -> Result<(), String> {
        if !MOONLIGHT_WORKER_OWNED.load(Ordering::SeqCst) {
            return Ok(());
        }

        stop_owned_moonlight_worker()?;
        MOONLIGHT_WORKER_OWNED.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn stop_owned_moonlight_worker() -> Result<(), String> {
        let service_name = MOONLIGHT_WORKER_SERVICE_NAME;
        let manager = ScHandle::manager()?;
        let service = match manager.open(service_name, SERVICE_STOP | SERVICE_QUERY_STATUS) {
            Ok(service) => service,
            Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                return Ok(());
            }
            Err(error) => return Err(open_service_error(service_name, error)),
        };

        let mut status = service.status(service_name)?.status;
        let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
        let mut stop_requested = false;
        while status.current_state != SERVICE_STOPPED {
            let remaining =
                remaining_time(deadline).map_err(|_| format!("等待 {service_name} 停止超时"))?;
            if !stop_requested
                && !matches!(
                    status.current_state,
                    SERVICE_START_PENDING | SERVICE_STOP_PENDING
                )
            {
                stop_requested = service.request_stop(service_name)?;
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
            status = service.status(service_name)?.status;
        }
        if status.win32_exit_code != 0 {
            return Err(format!(
                "{service_name} 停止时返回错误: {} ({})",
                io::Error::from_raw_os_error(status.win32_exit_code as i32),
                status.service_specific_exit_code,
            ));
        }
        Ok(())
    }

    pub fn stop_service() -> Result<(), String> {
        let pipe = Pipe::connect(Instant::now() + CONNECT_TIMEOUT, false);
        let mut was_running = pipe.is_ok();
        let shutdown = pipe
            .map_err(|error| format!("连接 {VDD_PIPE_NAME} 失败: {error}"))
            .and_then(|pipe| pipe.request(VddRequest::Shutdown, Instant::now() + RELEASE_TIMEOUT));
        let manager = ScHandle::manager()?;
        let (service, stop_denied) =
            match manager.open_with_query_fallback(VDD_SERVICE_NAME, SERVICE_STOP) {
                Ok(opened) => opened,
                Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                    return Ok(());
                }
                Err(error) => return Err(open_service_error(VDD_SERVICE_NAME, error)),
            };

        let deadline = Instant::now() + RELEASE_TIMEOUT;
        let mut stop_requested = shutdown.is_ok();
        loop {
            let status = service.status(VDD_SERVICE_NAME)?.status;
            if status.current_state == SERVICE_STOPPED {
                if was_running && status.win32_exit_code != 0 {
                    return Err(format!(
                        "{VDD_SERVICE_NAME} 清理失败: {} ({})",
                        io::Error::from_raw_os_error(status.win32_exit_code as i32),
                        status.service_specific_exit_code,
                    ));
                }
                return Ok(());
            }
            was_running = true;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let message = format!("等待 {VDD_SERVICE_NAME} 停止超时");
                return Err(match shutdown {
                    Ok(_) => message,
                    Err(error) => format!("{message}；{error}"),
                });
            }
            if stop_denied.is_none()
                && !stop_requested
                && !matches!(
                    status.current_state,
                    SERVICE_START_PENDING | SERVICE_STOP_PENDING
                )
            {
                stop_requested = service.request_stop(VDD_SERVICE_NAME)?;
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    pub fn status() -> Result<VddStatus, String> {
        rpc(VddRequest::Status, RPC_TIMEOUT)
    }

    pub fn acquire(
        lease_id: String,
        owner_pid: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
        ttl_secs: u64,
    ) -> Result<VddStatus, String> {
        rpc(
            VddRequest::Acquire {
                lease_id,
                owner_pid,
                width,
                height,
                refresh_hz,
                ttl_secs,
            },
            ACQUIRE_TIMEOUT,
        )
    }

    pub fn heartbeat(lease_id: String, owner_pid: u32, ttl_secs: u64) -> Result<VddStatus, String> {
        rpc(
            VddRequest::Heartbeat {
                lease_id,
                owner_pid,
                ttl_secs,
            },
            RPC_TIMEOUT,
        )
    }

    pub fn release(lease_id: String) -> Result<VddStatus, String> {
        rpc(VddRequest::Release { lease_id }, RELEASE_TIMEOUT)
    }

    pub fn set_physical_excluded(lease_id: String, excluded: bool) -> Result<VddStatus, String> {
        rpc(
            VddRequest::SetPhysicalExcluded { lease_id, excluded },
            RELEASE_TIMEOUT,
        )
    }

    pub fn relocate_windows(lease_id: String) -> Result<VddStatus, String> {
        rpc(VddRequest::RelocateWindows { lease_id }, RPC_TIMEOUT)
    }

    fn rpc(request: VddRequest, timeout: Duration) -> Result<VddStatus, String> {
        let deadline = Instant::now() + timeout;
        Pipe::connect(deadline, false)
            .map_err(|error| format!("连接 {VDD_PIPE_NAME} 失败: {error}"))?
            .request(request, deadline)
    }

    struct Pipe {
        file: File,
        event: OwnedHandle,
    }

    impl Pipe {
        fn open() -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(VDD_PIPE_NAME)?;
            let event = unsafe { CreateEventW(null(), 1, 0, null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                file,
                event: unsafe { OwnedHandle::from_raw_handle(event) },
            })
        }

        fn connect(deadline: Instant, wait_for_creation: bool) -> io::Result<Self> {
            let name = wide(VDD_PIPE_NAME);
            loop {
                let remaining = remaining_time(deadline)?;
                match Self::open() {
                    Ok(pipe) => return Ok(pipe),
                    Err(error) => match error.raw_os_error() {
                        Some(ERROR_PIPE_BUSY) => {
                            if unsafe { WaitNamedPipeW(name.as_ptr(), millis(remaining)) } == 0 {
                                let error = io::Error::last_os_error();
                                match error.raw_os_error() {
                                    Some(ERROR_FILE_NOT_FOUND) if wait_for_creation => (),
                                    Some(ERROR_SEM_TIMEOUT) => {
                                        return Err(io::ErrorKind::TimedOut.into())
                                    }
                                    _ => return Err(error),
                                }
                            } else {
                                continue;
                            }
                        }
                        Some(ERROR_FILE_NOT_FOUND) if wait_for_creation => (),
                        _ => return Err(error),
                    },
                }
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
        }

        fn request(self, request: VddRequest, deadline: Instant) -> Result<VddStatus, String> {
            let mut bytes = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
            if bytes.len() > MAX_REQUEST {
                return Err("虚拟显示器请求过长".into());
            }
            bytes.push(b'\n');
            let handle = self.file.as_raw_handle();
            let written = self
                .io(deadline, |op| unsafe {
                    WriteFile(handle, bytes.as_ptr(), bytes.len() as u32, null_mut(), op)
                })
                .map_err(|error| format!("发送虚拟显示器请求失败: {error}"))?;
            if written as usize != bytes.len() {
                return Err("虚拟显示器请求写入不完整".into());
            }

            let mut response = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let count = self
                    .io(deadline, |op| unsafe {
                        ReadFile(
                            handle,
                            buffer.as_mut_ptr(),
                            buffer.len() as u32,
                            null_mut(),
                            op,
                        )
                    })
                    .map_err(|error| format!("读取虚拟显示器响应失败: {error}"))?;
                if count == 0 {
                    return Err("虚拟显示器响应提前结束".into());
                }
                let chunk = &buffer[..count as usize];
                let newline = chunk.iter().position(|&byte| byte == b'\n');
                let length = newline.unwrap_or(chunk.len());
                if response.len() + length > MAX_RESPONSE {
                    return Err("虚拟显示器响应过长".into());
                }
                response.extend_from_slice(&chunk[..length]);
                if newline.is_some() {
                    break;
                }
            }
            let response: VddResponse = serde_json::from_slice(&response)
                .map_err(|error| format!("虚拟显示器响应无效: {error}"))?;
            if response.ok {
                Ok(response.status)
            } else {
                Err(response
                    .error
                    .or(response.status.last_error)
                    .unwrap_or_else(|| "虚拟显示器服务请求失败".into()))
            }
        }

        fn io(
            &self,
            deadline: Instant,
            start: impl FnOnce(*mut Overlapped) -> i32,
        ) -> io::Result<u32> {
            remaining_time(deadline)?;
            let mut op = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: [0; 2],
                event: self.event.as_raw_handle(),
            };
            if start(&mut op) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING) {
                    return Err(error);
                }
            }
            let handle = self.file.as_raw_handle();
            let mut count = 0;
            let timeout = millis(deadline.saturating_duration_since(Instant::now()));
            if unsafe { GetOverlappedResultEx(handle, &mut op, &mut count, timeout, 0) } != 0 {
                return Ok(count);
            }
            let error = io::Error::last_os_error();
            // Cancellation is asynchronous. Retain the OVERLAPPED and buffer until I/O completes.
            unsafe {
                CancelIoEx(handle, &mut op);
                GetOverlappedResult(handle, &mut op, &mut count, 1);
            }
            Err(error)
        }
    }

    fn remaining_time(deadline: Instant) -> io::Result<Duration> {
        match deadline.saturating_duration_since(Instant::now()) {
            remaining if remaining.is_zero() => Err(io::ErrorKind::TimedOut.into()),
            remaining => Ok(remaining),
        }
    }

    fn millis(duration: Duration) -> u32 {
        (duration.as_millis() as u32).max(1)
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn open_service_error(service_name: &str, error: io::Error) -> String {
        format!("打开 {service_name} 失败: {error}")
    }

    struct ScHandle(RawHandle);

    impl ScHandle {
        fn manager() -> Result<Self, String> {
            Self::from_raw(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) })
                .map_err(|error| format!("打开服务控制管理器失败: {error}"))
        }

        fn open(&self, service_name: &str, access: u32) -> io::Result<Self> {
            Self::from_raw(unsafe { OpenServiceW(self.0, wide(service_name).as_ptr(), access) })
        }

        fn open_with_query_fallback(
            &self,
            service_name: &str,
            access: u32,
        ) -> io::Result<(Self, Option<io::Error>)> {
            match self.open(service_name, access | SERVICE_QUERY_STATUS) {
                Ok(service) => Ok((service, None)),
                Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                    Ok((self.open(service_name, SERVICE_QUERY_STATUS)?, Some(error)))
                }
                Err(error) => Err(error),
            }
        }

        fn from_raw(raw: RawHandle) -> io::Result<Self> {
            if raw.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(raw))
            }
        }

        fn status(&self, service_name: &str) -> Result<ServiceStatusProcess, String> {
            let mut status = ServiceStatusProcess::default();
            let mut needed = 0;
            if unsafe {
                QueryServiceStatusEx(
                    self.0,
                    0,
                    (&mut status as *mut ServiceStatusProcess).cast(),
                    std::mem::size_of::<ServiceStatusProcess>() as u32,
                    &mut needed,
                )
            } == 0
            {
                return Err(format!(
                    "查询 {service_name} 失败: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(status)
        }

        fn request_start(
            &self,
            service_name: &str,
            start_denied: Option<io::Error>,
        ) -> Result<bool, String> {
            if let Some(error) = start_denied {
                return Err(open_service_error(service_name, error));
            }
            if unsafe { StartServiceW(self.0, 0, null()) } != 0 {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(ERROR_SERVICE_ALREADY_RUNNING) => Ok(false),
                _ => Err(format!("启动 {service_name} 失败: {error}")),
            }
        }

        fn request_stop(&self, service_name: &str) -> Result<bool, String> {
            let mut status = ServiceStatus::default();
            if unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } != 0 {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(ERROR_SERVICE_NOT_ACTIVE | ERROR_SERVICE_CANNOT_ACCEPT_CTRL) => Ok(false),
                _ => Err(format!("停止 {service_name} 失败: {error}")),
            }
        }
    }

    impl Drop for ScHandle {
        fn drop(&mut self) {
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: [u32; 2],
        event: RawHandle,
    }

    #[derive(Default)]
    #[repr(C)]
    struct ServiceStatus {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_specific_exit_code: u32,
        checkpoint: u32,
        wait_hint: u32,
    }

    #[derive(Default)]
    #[repr(C)]
    struct ServiceStatusProcess {
        status: ServiceStatus,
        process_id: u32,
        service_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
        fn CreateEventW(
            security: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> RawHandle;
        fn ReadFile(
            handle: RawHandle,
            buffer: *mut u8,
            size: u32,
            read: *mut u32,
            op: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            handle: RawHandle,
            buffer: *const u8,
            size: u32,
            written: *mut u32,
            op: *mut Overlapped,
        ) -> i32;
        fn GetOverlappedResultEx(
            handle: RawHandle,
            op: *mut Overlapped,
            count: *mut u32,
            timeout: u32,
            alertable: i32,
        ) -> i32;
        fn GetOverlappedResult(
            handle: RawHandle,
            op: *mut Overlapped,
            count: *mut u32,
            wait: i32,
        ) -> i32;
        fn CancelIoEx(handle: RawHandle, op: *mut Overlapped) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> RawHandle;
        fn OpenServiceW(manager: RawHandle, name: *const u16, access: u32) -> RawHandle;
        fn StartServiceW(service: RawHandle, count: u32, args: *const *const u16) -> i32;
        fn QueryServiceStatusEx(
            service: RawHandle,
            level: u32,
            buffer: *mut u8,
            size: u32,
            needed: *mut u32,
        ) -> i32;
        fn ControlService(service: RawHandle, control: u32, status: *mut ServiceStatus) -> i32;
        fn CloseServiceHandle(service: RawHandle) -> i32;
    }
}
