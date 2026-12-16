#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
#[path = "../vdd_protocol.rs"]
mod vdd_protocol;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(windows)]
mod windows {
    use self::ffi::*;
    use crate::vdd_protocol::{
        render_vdd_settings_xml, sanitize_dimensions, VddRequest, VddResponse, VddStatus,
        VDD_CLIENT_RPC_TIMEOUT_SECS, VDD_DISABLE_WAIT_SECS, VDD_ENABLE_WAIT_SECS, VDD_PIPE_NAME,
        VDD_SERVICE_NAME, VDD_SETTINGS_PATH,
    };
    use serde::{Deserialize, Serialize};
    use std::ffi::{c_void, OsStr};
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode, Stdio};
    use std::ptr::{null, null_mut};
    use std::sync::{Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    type ServiceResult<T> = Result<T, String>;
    type Mode = (u32, u32, u32);
    const WATCH_TICK: Duration = Duration::from_millis(500);
    const OWNER_GRACE: Duration = Duration::from_secs(20);
    const IO_TIMEOUT: Duration = Duration::from_secs(VDD_CLIENT_RPC_TIMEOUT_SECS);
    const VDD_LEASE_PATH: &str = r"C:\VirtualDisplayDriver\.homelook_vdd_lease";
    const VDD_SETTINGS_BACKUP_PATH: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml.hl_bak";
    const MAX_LINE: usize = 8192;
    const DISPLAY_ACTIVE: u32 = 1;
    const DISPLAY_INACTIVE: u32 = 0;
    const DISPLAY_ERROR: u32 = 2;
    const DISPLAY_TIMEOUT: u32 = 3;
    const DISPLAY_AMBIGUOUS: u32 = 4;

    pub fn main() -> ExitCode {
        let mut args = std::env::args().skip(1);
        let result = match args.next().as_deref() {
            Some("--display-helper") => return ExitCode::from(display_helper(args) as u8),
            Some("--console") => run_console(),
            None => run_dispatcher(),
            Some(_) => Err("expected --console or no arguments".into()),
        };
        if let Err(error) = result {
            eprintln!("{VDD_SERVICE_NAME}: {error}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
        value.as_ref().encode_wide().chain([0]).collect()
    }

    fn wide_string(value: &[u16]) -> String {
        String::from_utf16_lossy(value.split(|&ch| ch == 0).next().unwrap_or_default())
    }

    fn win_error(operation: &str) -> String {
        format!("{operation}: {}", io::Error::last_os_error())
    }

    fn owned(handle: Handle, operation: &str) -> ServiceResult<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(win_error(operation));
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn event() -> ServiceResult<OwnedHandle> {
        owned(
            unsafe { CreateEventW(null(), 1, 0, null()) },
            "CreateEventW",
        )
    }

    static STOP: OnceLock<OwnedHandle> = OnceLock::new();

    fn stop_event() -> Handle {
        STOP.get().expect("stop event initialized").as_raw_handle()
    }

    fn request_stop() {
        unsafe { SetEvent(stop_event()) };
    }

    fn stopping() -> bool {
        unsafe { WaitForSingleObject(stop_event(), 0) == WAIT_OBJECT_0 }
    }

    fn init_stop_event() -> ServiceResult<()> {
        STOP.set(event()?)
            .map_err(|_| "stop event already initialized".into())
    }

    fn run_console() -> ServiceResult<()> {
        init_stop_event()?;
        if unsafe { SetConsoleCtrlHandler(Some(console_control), 1) } == 0 {
            return Err(win_error("SetConsoleCtrlHandler"));
        }
        run_service(true, None)
    }

    unsafe extern "system" fn console_control(control: u32) -> i32 {
        if control <= 1 {
            // Ctrl+C or Ctrl+Break
            request_stop();
            return 1;
        }
        0
    }

    fn run_dispatcher() -> ServiceResult<()> {
        let mut name = wide(VDD_SERVICE_NAME);
        let table = [
            ServiceTableEntry {
                name: name.as_mut_ptr(),
                main: Some(service_main),
            },
            ServiceTableEntry {
                name: null_mut(),
                main: None,
            },
        ];
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
            return Err(win_error("StartServiceCtrlDispatcherW"));
        }
        Ok(())
    }

    unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
        if let Err(error) = init_stop_event() {
            eprintln!("{VDD_SERVICE_NAME}: {error}");
            return;
        }
        let name = wide(VDD_SERVICE_NAME);
        let handle =
            RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_control), null_mut());
        if handle.is_null() {
            return;
        }
        report_service(handle, SERVICE_START_PENDING, false);
        let result = run_service(false, Some(handle));
        if let Err(error) = &result {
            eprintln!("{VDD_SERVICE_NAME}: {error}");
        }
        report_service(handle, SERVICE_STOPPED, result.is_err());
    }

    unsafe extern "system" fn service_control(
        control: u32,
        _: u32,
        _: *mut c_void,
        _: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => request_stop(),
            SERVICE_CONTROL_INTERROGATE => (),
            _ => return ERROR_CALL_NOT_IMPLEMENTED,
        }
        0
    }

    fn report_service(handle: Handle, state: u32, failed: bool) {
        let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
        let status = ServiceStatus {
            service_type: SERVICE_WIN32_OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
            } else {
                0
            },
            win32_exit_code: if failed {
                ERROR_SERVICE_SPECIFIC_ERROR
            } else {
                0
            },
            service_specific_exit_code: u32::from(failed),
            checkpoint: u32::from(pending),
            wait_hint: if pending { 30_000 } else { 0 },
        };
        unsafe { SetServiceStatus(handle, &status) };
    }

    fn run_service(console: bool, scm: Option<Handle>) -> ServiceResult<()> {
        let service_started_at = Instant::now();
        // The first-instance flag excludes another SCM/console owner before the sweep.
        let pipe = Pipe::new(VDD_PIPE_NAME)?;
        let mut state = ServiceState::new(console);
        state.cleanup()?;
        let state = Mutex::new(state);
        thread::scope(|scope| {
            let watchdog = thread::Builder::new()
                .name("vdd-watchdog".into())
                .spawn_scoped(scope, || watchdog(&state, service_started_at))
                .map_err(|error| format!("start watchdog: {error}"))?;
            if let Some(handle) = scm {
                report_service(handle, SERVICE_RUNNING, false);
            }
            let serving = pipe.serve(&state);
            if let Some(handle) = scm {
                report_service(handle, SERVICE_STOP_PENDING, false);
            }
            request_stop();
            let watched = watchdog
                .join()
                .map_err(|_| "watchdog terminated unexpectedly".to_owned());
            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
            let cleaned = if state.cleanup_needed {
                state.cleanup()
            } else {
                Ok(())
            };
            merge(merge(serving, watched), cleaned)
        })
    }

    fn merge(first: ServiceResult<()>, second: ServiceResult<()>) -> ServiceResult<()> {
        match (first, second) {
            (Err(first), Err(second)) => Err(format!("{first}, {second}")),
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn watchdog(state: &Mutex<ServiceState>, service_started_at: Instant) {
        while unsafe { WaitForSingleObject(stop_event(), WATCH_TICK.as_millis() as u32) }
            == WAIT_TIMEOUT
        {
            let mut state = state.lock().unwrap();
            if stopping() {
                return;
            }
            if state.reap_dead_owner() || state.owner_grace_expired(service_started_at) {
                request_stop();
                return;
            }
            let needs_cleanup = match &state.lease {
                Lease::Idle => state.cleanup_needed,
                Lease::Active { expires_at, .. } => Instant::now() > *expires_at,
            };
            if needs_cleanup {
                state.status.last_error = state.cleanup().err();
            }
        }
    }

    enum Lease {
        Idle,
        Active {
            lease_id: String,
            owner_pid: u32,
            mode: Mode,
            expires_at: Instant,
        },
    }

    #[derive(Deserialize, Serialize)]
    struct LeaseMarker {
        instance_id: String,
        was_enabled: bool,
        xml_existed: bool,
    }

    struct Client {
        pid: u32,
        session: u32,
    }

    struct ServiceState {
        lease: Lease,
        registered_owner_pid: Option<u32>,
        owner_process: Option<OwnedHandle>,
        console: bool,
        session: u32,
        cleanup_needed: bool,
        status: VddStatus,
    }

    impl ServiceState {
        fn new(console: bool) -> Self {
            Self {
                lease: Lease::Idle,
                registered_owner_pid: None,
                owner_process: None,
                console,
                session: unsafe { WTSGetActiveConsoleSessionId() },
                cleanup_needed: true,
                status: VddStatus {
                    service_running: true,
                    ..VddStatus::default()
                },
            }
        }

        fn owner_pid(&self) -> Option<u32> {
            match &self.lease {
                Lease::Active { owner_pid, .. } => Some(*owner_pid),
                Lease::Idle => self.registered_owner_pid,
            }
        }

        fn owner_grace_expired(&self, service_started_at: Instant) -> bool {
            self.registered_owner_pid.is_none()
                && matches!(&self.lease, Lease::Idle)
                && service_started_at.elapsed() > OWNER_GRACE
        }

        fn check_owner(&self, client: &Client) -> ServiceResult<()> {
            if self.owner_pid().is_some_and(|pid| pid != client.pid) {
                return Err("MttVDD is owned by another process".into());
            }
            Ok(())
        }

        fn bind_owner(&mut self, client: &Client, owner_pid: u32) -> ServiceResult<()> {
            if owner_pid != client.pid {
                return Err("owner_pid must match the named pipe client".into());
            }
            if self.owner_process.is_none() {
                let process = owned(
                    unsafe {
                        OpenProcess(
                            SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                            0,
                            owner_pid,
                        )
                    },
                    "OpenProcess(owner)",
                )?;
                if !process_alive(&process) {
                    return Err("lease owner has exited".into());
                }
                self.owner_process = Some(process);
            }
            self.session = client.session;
            Ok(())
        }

        fn reap_dead_owner(&mut self) -> bool {
            if self
                .owner_process
                .as_ref()
                .is_some_and(|process| !process_alive(process))
            {
                self.status.last_error = self.cleanup().err();
                self.registered_owner_pid = None;
                self.owner_process = None;
                return true;
            }
            false
        }

        fn reply(&self, result: ServiceResult<()>, stop: bool) -> VddResponse {
            let mut status = self.status.clone();
            status.service_running = !stop && !stopping();
            status.owner_pid = self.owner_pid();
            if let Lease::Active { lease_id, mode, .. } = &self.lease {
                status.active_lease_id = Some(lease_id.clone());
                (status.width, status.height, status.refresh_hz) = *mode;
            }
            VddResponse {
                ok: result.is_ok(),
                status,
                error: result.err(),
            }
        }

        fn handle(&mut self, request: VddRequest, client: Client) -> (VddResponse, bool) {
            if self.reap_dead_owner() {
                let result = merge(
                    Err("VDD lease owner exited; service is stopping".into()),
                    self.status.last_error.clone().map_or(Ok(()), Err),
                );
                return (self.reply(result, true), true);
            }
            let stop = matches!(request, VddRequest::Shutdown) && self.check_owner(&client).is_ok();
            let is_status = matches!(request, VddRequest::Status);
            let result = self.execute(request, &client);
            if !is_status || result.is_err() {
                self.status.last_error = result.as_ref().err().cloned();
            }
            (self.reply(result, stop), stop)
        }

        fn execute(&mut self, request: VddRequest, client: &Client) -> ServiceResult<()> {
            if stopping() {
                return Err("service is stopping".into());
            }
            if matches!(request, VddRequest::Status) {
                self.status.mttvdd_installed = !devices()?.is_empty();
                let session = if self.owner_pid().is_some() {
                    self.session
                } else {
                    client.session
                };
                self.status.virtual_active = self.display(session, DisplayAction::Status)?;
                return Ok(());
            }
            self.check_owner(client)?;
            match request {
                VddRequest::Status => unreachable!(),
                VddRequest::RegisterOwner { owner_pid } => {
                    self.bind_owner(client, owner_pid)?;
                    self.registered_owner_pid = Some(owner_pid);
                    Ok(())
                }
                VddRequest::Acquire {
                    lease_id,
                    owner_pid,
                    width,
                    height,
                    refresh_hz,
                    ttl_secs,
                } => {
                    if lease_id.is_empty() {
                        return Err("lease_id must not be empty".into());
                    }
                    if matches!(&self.lease, Lease::Active { lease_id: id, .. } if *id != lease_id)
                    {
                        return Err("another VDD lease is active".into());
                    }
                    lease_deadline(ttl_secs)?;
                    if matches!(&self.lease, Lease::Idle) && self.cleanup_needed {
                        self.cleanup()?;
                    }
                    self.bind_owner(client, owner_pid)?;
                    let mode = sanitize_dimensions(width, height, refresh_hz);
                    self.acquire(lease_id, owner_pid, mode, ttl_secs)?;
                    self.registered_owner_pid.get_or_insert(owner_pid);
                    Ok(())
                }
                VddRequest::Heartbeat {
                    lease_id,
                    owner_pid,
                    ttl_secs,
                } => match &mut self.lease {
                    Lease::Active {
                        lease_id: id,
                        owner_pid: pid,
                        expires_at,
                        ..
                    } if *id == lease_id && *pid == owner_pid && Instant::now() <= *expires_at => {
                        *expires_at = lease_deadline(ttl_secs)?;
                        Ok(())
                    }
                    _ => Err("no matching unexpired VDD lease".into()),
                },
                VddRequest::Release { lease_id } => {
                    if matches!(&self.lease, Lease::Active { lease_id: id, .. } if *id != lease_id)
                    {
                        return Err("no matching VDD lease".into());
                    }
                    self.cleanup_for(client)
                }
                // A successful Release already restored the device and settings.
                VddRequest::Shutdown
                    if !self.cleanup_needed && matches!(self.lease, Lease::Idle) =>
                {
                    Ok(())
                }
                VddRequest::CleanupOrphaned | VddRequest::Shutdown => self.cleanup_for(client),
            }
        }

        fn cleanup_for(&mut self, client: &Client) -> ServiceResult<()> {
            if self.owner_pid().is_none() && !self.cleanup_needed {
                self.session = client.session;
            }
            self.cleanup()
        }

        fn acquire(
            &mut self,
            lease_id: String,
            owner_pid: u32,
            mode: Mode,
            ttl_secs: u64,
        ) -> ServiceResult<()> {
            let result = (|| {
                let devices = devices()?;
                self.status.mttvdd_installed = !devices.is_empty();
                let device = match devices.as_slice() {
                    [device] => device,
                    [] => return Err("MttVDD is not installed".into()),
                    _ => return Err("multiple MttVDD devices are present".into()),
                };
                let enabled = !device.disabled()?;
                self.cleanup_needed = true;
                write_lease_settings(&device.instance_id, enabled, mode)?;
                let same_mode = matches!(
                    &self.lease,
                    Lease::Active { mode: current, .. } if *current == mode
                );
                if enabled && !same_mode {
                    device.set_enabled(false)?;
                    self.verify_inactive()?;
                }
                if device.disabled()? {
                    device.set_enabled(true)?;
                }
                self.display(self.session, DisplayAction::Apply(mode))?;
                if stopping() {
                    return Err("service is stopping".into());
                }
                self.lease = Lease::Active {
                    lease_id,
                    owner_pid,
                    mode,
                    expires_at: lease_deadline(ttl_secs)?,
                };
                self.status.virtual_active = true;
                Ok(())
            })();
            if result.is_err() {
                return merge(result, self.cleanup());
            }
            result
        }

        fn cleanup(&mut self) -> ServiceResult<()> {
            let result = vdd_path_exists(settings_dir()).and_then(|_| self.restore_lease());
            self.lease = Lease::Idle;
            if self.registered_owner_pid.is_none() {
                self.owner_process = None;
            }
            self.cleanup_needed = result.is_err();
            result
        }

        fn restore_lease(&mut self) -> ServiceResult<()> {
            let path = Path::new(VDD_SETTINGS_PATH);
            let backup = Path::new(VDD_SETTINGS_BACKUP_PATH);
            let marker = Path::new(VDD_LEASE_PATH);
            let devices = devices().inspect(|devices| {
                self.status.mttvdd_installed = !devices.is_empty();
            });
            let Some(lease) = read_lease_marker(marker)? else {
                return merge(devices.map(|_| ()), restore_settings(path, backup));
            };
            let device = devices.map(|devices| {
                devices
                    .into_iter()
                    .find(|device| device.instance_id.eq_ignore_ascii_case(&lease.instance_id))
            });
            let disabled = device.as_ref().map_err(Clone::clone).and_then(|device| {
                let disabled = device.as_ref().map_or(Ok(()), Device::disable_if_needed);
                if lease.was_enabled {
                    disabled
                } else {
                    merge(disabled, self.verify_inactive())
                }
            });
            finish_lease_cleanup(disabled, path, backup, marker, &lease, || {
                let device = device?.ok_or_else(|| {
                    format!("MttVDD device {} is no longer present", lease.instance_id)
                })?;
                device.set_enabled(true)?;
                if let Ok(active) = self.display(self.session, DisplayAction::Status) {
                    self.status.virtual_active = active;
                }
                Ok(())
            })
        }

        fn verify_inactive(&mut self) -> ServiceResult<()> {
            self.status.virtual_active = self.display(self.session, DisplayAction::WaitInactive)?;
            if self.status.virtual_active {
                return Err(format!(
                    "MTT1337 is still active after {VDD_DISABLE_WAIT_SECS} seconds"
                ));
            }
            Ok(())
        }

        fn display(&self, session: u32, action: DisplayAction) -> ServiceResult<bool> {
            let code = if self.console {
                action.run()
            } else {
                action.run_in_session(session)?
            };
            match code {
                DISPLAY_INACTIVE => Ok(false),
                DISPLAY_ACTIVE => Ok(true),
                DISPLAY_TIMEOUT => Err(format!(
                    "MTT1337 did not become active within {VDD_ENABLE_WAIT_SECS} seconds"
                )),
                DISPLAY_AMBIGUOUS => {
                    Err("MTT1337 does not have an exclusive display source".into())
                }
                10 => Err("ChangeDisplaySettingsExW requires a restart".into()),
                12..=17 => Err(format!(
                    "ChangeDisplaySettingsExW failed ({})",
                    11 - code as i32
                )),
                _ => Err(format!("display helper failed ({code})")),
            }
        }
    }

    fn lease_deadline(ttl_secs: u64) -> ServiceResult<Instant> {
        Instant::now()
            .checked_add(Duration::from_secs(ttl_secs))
            .ok_or_else(|| "ttl_secs is too large".into())
    }

    fn process_alive(process: &OwnedHandle) -> bool {
        let mut code = 0;
        unsafe {
            GetExitCodeProcess(process.as_raw_handle(), &mut code) != 0
                && code == STILL_ACTIVE
                && WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT
        }
    }

    fn settings_dir() -> &'static Path {
        Path::new(VDD_SETTINGS_PATH)
            .parent()
            .expect("VDD settings have a parent directory")
    }

    fn vdd_path_exists(path: &Path) -> ServiceResult<bool> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                Err(format!("{} is a reparse point", path.display()))
            }
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("inspect {}: {error}", path.display())),
        }
    }

    fn write_lease_settings(
        instance_id: &str,
        was_enabled: bool,
        (width, height, refresh_hz): Mode,
    ) -> ServiceResult<()> {
        let dir = settings_dir();
        fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
        vdd_path_exists(dir)?;
        let path = Path::new(VDD_SETTINGS_PATH);
        prepare_lease_marker(
            path,
            Path::new(VDD_SETTINGS_BACKUP_PATH),
            Path::new(VDD_LEASE_PATH),
            instance_id,
            was_enabled,
        )?;
        vdd_path_exists(path)?;
        let xml = render_vdd_settings_xml(width, height, refresh_hz);
        replace_vdd_file(path, |file| file.write_all(xml.as_bytes()))
    }

    fn read_lease_marker(path: &Path) -> ServiceResult<Option<LeaseMarker>> {
        if !vdd_path_exists(path)? {
            return Ok(None);
        }
        let value = fs::read_to_string(path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        // Older markers stored only the device instance ID.
        if value.split_once('\\').is_some_and(|(enumerator, device)| {
            !enumerator.is_empty()
                && enumerator
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && !device.is_empty()
                && !value.chars().any(char::is_control)
        }) {
            return Ok(Some(LeaseMarker {
                instance_id: value,
                was_enabled: false,
                xml_existed: true,
            }));
        }
        serde_json::from_str(&value)
            .map(Some)
            .map_err(|error| format!("read {}: {error}", path.display()))
    }

    fn prepare_lease_marker(
        path: &Path,
        backup: &Path,
        marker: &Path,
        instance_id: &str,
        was_enabled: bool,
    ) -> ServiceResult<()> {
        if let Some(lease) = read_lease_marker(marker)? {
            if !lease.instance_id.eq_ignore_ascii_case(instance_id) {
                return Err("MttVDD device changed during the lease".into());
            }
            return Ok(());
        }
        let lease = LeaseMarker {
            instance_id: instance_id.into(),
            was_enabled,
            xml_existed: backup_settings(path, backup)?,
        };
        // Persist ownership before changing settings or device state so the sweep can recover.
        replace_vdd_file(marker, |file| {
            serde_json::to_writer(file, &lease).map_err(io::Error::from)
        })
    }

    fn backup_settings(path: &Path, backup: &Path) -> ServiceResult<bool> {
        let settings_exist = vdd_path_exists(path)?;
        if !vdd_path_exists(backup)? && settings_exist {
            replace_vdd_file(backup, |file| {
                io::copy(&mut fs::File::open(path)?, file)?;
                Ok(())
            })?;
        }
        Ok(settings_exist)
    }

    fn restore_settings(path: &Path, backup: &Path) -> ServiceResult<()> {
        if vdd_path_exists(backup)? {
            fs::rename(backup, path)
                .map_err(|error| format!("restore {}: {error}", path.display()))?;
        }
        Ok(())
    }

    fn finish_lease_cleanup(
        disabled: ServiceResult<()>,
        path: &Path,
        backup: &Path,
        marker: &Path,
        lease: &LeaseMarker,
        reenable: impl FnOnce() -> ServiceResult<()>,
    ) -> ServiceResult<()> {
        let restored = if lease.xml_existed {
            restore_settings(path, backup)
        } else {
            remove_vdd_file(path)
        };
        merge(disabled, restored)?;
        if lease.was_enabled {
            reenable()?;
        }
        remove_vdd_file(marker)
    }

    fn remove_vdd_file(path: &Path) -> ServiceResult<()> {
        if vdd_path_exists(path)? {
            fs::remove_file(path)
                .map_err(|error| format!("remove {}: {error}", path.display()))?;
        }
        Ok(())
    }

    fn replace_vdd_file(
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> ServiceResult<()> {
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let replace = || -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            let written = write(&mut file).and_then(|()| file.sync_all());
            drop(file);
            let replaced = written.and_then(|()| fs::rename(&temporary, path));
            if replaced.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            replaced
        };
        replace().map_err(|error| format!("write {}: {error}", path.display()))
    }

    struct Device {
        node: u32,
        instance_id: String,
    }

    impl Device {
        fn disabled(&self) -> ServiceResult<bool> {
            let mut flags = 0;
            let mut problem = 0;
            cm_result("CM_Get_DevNode_Status", unsafe {
                CM_Get_DevNode_Status(&mut flags, &mut problem, self.node, 0)
            })?;
            Ok(flags & DN_HAS_PROBLEM != 0 && problem == CM_PROB_DISABLED)
        }

        fn disable_if_needed(&self) -> ServiceResult<()> {
            match self.disabled() {
                Ok(true) => Ok(()),
                _ => self.set_enabled(false),
            }
        }

        fn set_enabled(&self, enabled: bool) -> ServiceResult<()> {
            let result = unsafe {
                if enabled {
                    CM_Enable_DevNode(self.node, 0)
                } else {
                    CM_Disable_DevNode(self.node, CM_DISABLE_UI_NOT_OK | CM_DISABLE_PERSIST)
                }
            };
            if result == CR_SUCCESS {
                return Ok(());
            }
            let action = if enabled {
                "/enable-device"
            } else {
                "/disable-device"
            };
            let system_dir = system_directory()?;
            let mut child = Command::new(system_dir.join("pnputil.exe"))
                .args([action, &self.instance_id])
                .current_dir(&system_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    format!("MttVDD PnP result 0x{result:X}, start pnputil: {error}")
                })?;
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "MttVDD PnP result 0x{result:X}, pnputil {action} did not complete"
                ));
            }
            let status = child
                .wait()
                .map_err(|error| format!("wait for pnputil: {error}"))?;
            if status.success() {
                Ok(())
            } else {
                Err(format!(
                    "MttVDD PnP result 0x{result:X}, pnputil {action}: {status}"
                ))
            }
        }
    }

    fn system_directory() -> ServiceResult<PathBuf> {
        let mut buffer = [0; 260];
        let size =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if size == 0 || size >= buffer.len() {
            return Err(win_error("GetSystemDirectoryW"));
        }
        Ok(PathBuf::from(wide_string(&buffer[..size])))
    }

    fn cm_result(operation: &str, code: u32) -> ServiceResult<()> {
        if code == CR_SUCCESS {
            Ok(())
        } else {
            Err(format!("{operation}: CONFIGRET 0x{code:X}"))
        }
    }

    fn is_mttvdd_id(id: &str) -> bool {
        id.eq_ignore_ascii_case(r"Root\MttVDD") || id.eq_ignore_ascii_case("MttVDD")
    }

    fn device_property(node: u32, property: u32) -> Vec<u16> {
        let (mut kind, mut size) = (0, 0);
        let code = unsafe {
            CM_Get_DevNode_Registry_PropertyW(node, property, &mut kind, null_mut(), &mut size, 0)
        };
        if code != CR_BUFFER_SMALL || size == 0 {
            return Vec::new();
        }
        let mut value = vec![0u16; (size as usize).div_ceil(2)];
        let code = unsafe {
            CM_Get_DevNode_Registry_PropertyW(
                node,
                property,
                &mut kind,
                value.as_mut_ptr().cast(),
                &mut size,
                0,
            )
        };
        if code == CR_SUCCESS && matches!(kind, REG_SZ | REG_MULTI_SZ) {
            value
        } else {
            Vec::new()
        }
    }

    fn devices() -> ServiceResult<Vec<Device>> {
        let mut ids = Vec::new();
        for retry in 0..3 {
            let mut count = 0;
            cm_result("CM_Get_Device_ID_List_SizeW", unsafe {
                CM_Get_Device_ID_List_SizeW(&mut count, null(), CM_GETIDLIST_FILTER_PRESENT)
            })?;
            ids.resize(count as usize, 0);
            let code = unsafe {
                CM_Get_Device_ID_ListW(null(), ids.as_mut_ptr(), count, CM_GETIDLIST_FILTER_PRESENT)
            };
            if code == CR_BUFFER_SMALL && retry < 2 {
                continue;
            }
            cm_result("CM_Get_Device_ID_ListW", code)?;
            break;
        }
        let mut found = Vec::new();
        for id in ids.split(|&ch| ch == 0).take_while(|id| !id.is_empty()) {
            let instance_id = wide_string(id);
            let (device_id, _) = instance_id.rsplit_once('\\').unwrap_or((&instance_id, ""));
            let mut instance = wide(&instance_id);
            let mut node = 0;
            if unsafe { CM_Locate_DevNodeW(&mut node, instance.as_mut_ptr(), 0) } != CR_SUCCESS {
                continue;
            }
            let hardware = device_property(node, CM_DRP_HARDWAREID);
            let matches_hardware = hardware
                .split(|&ch| ch == 0)
                .any(|id| is_mttvdd_id(&wide_string(id)));
            let root = instance_id
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ROOT\\"));
            let matches_desc = root
                && hardware.is_empty()
                && is_mttvdd_id(&wide_string(&device_property(node, CM_DRP_DEVICEDESC)));
            if is_mttvdd_id(device_id)
                || is_mttvdd_id(&instance_id)
                || matches_hardware
                || matches_desc
            {
                found.push(Device { node, instance_id });
            }
        }
        Ok(found)
    }

    fn is_mtt1337(id: &[u16]) -> bool {
        let id = wide_string(id);
        if id.eq_ignore_ascii_case("MTT1337") {
            return true;
        }
        let mut parts = id.trim_start_matches(r"\\?\").split(['\\', '#']);
        let kind = parts.next().unwrap_or_default();
        (kind.eq_ignore_ascii_case("DISPLAY") || kind.eq_ignore_ascii_case("MONITOR"))
            && parts
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case("MTT1337"))
    }

    fn display_devices(adapter: *const u16) -> impl Iterator<Item = DisplayDevice> {
        (0..).map_while(move |index| {
            let mut device: DisplayDevice = unsafe { zeroed() };
            device.size = size_of::<DisplayDevice>() as u32;
            let flags = if adapter.is_null() {
                0
            } else {
                EDD_GET_DEVICE_INTERFACE_NAME
            };
            (unsafe { EnumDisplayDevicesW(adapter, index, &mut device, flags) } != 0)
                .then_some(device)
        })
    }

    fn active_displays() -> (bool, Option<[u16; 32]>) {
        let mut active = false;
        let mut target = None;
        for adapter in
            display_devices(null()).filter(|device| device.flags & DISPLAY_DEVICE_ACTIVE != 0)
        {
            let mut virtual_monitor = false;
            let mut other_monitor = false;
            for monitor in display_devices(adapter.name.as_ptr())
                .filter(|device| device.flags & DISPLAY_DEVICE_ACTIVE != 0)
            {
                if is_mtt1337(&monitor.id) {
                    virtual_monitor = true;
                } else {
                    other_monitor = true;
                }
            }
            let is_virtual = virtual_monitor || is_mtt1337(&adapter.id);
            if is_virtual {
                // Shared sources can change a physical monitor too. Require a unique target.
                if active {
                    return (true, None);
                }
                active = true;
                if !other_monitor {
                    target = Some(adapter.name);
                }
            }
        }
        (active, target)
    }

    #[derive(Clone, Copy)]
    enum DisplayAction {
        Status,
        WaitInactive,
        Apply(Mode),
    }

    impl DisplayAction {
        fn run(self) -> u32 {
            let timeout = match self {
                Self::Status => return u32::from(active_displays().0),
                Self::WaitInactive => Duration::from_secs(VDD_DISABLE_WAIT_SECS),
                Self::Apply(_) => Duration::from_secs(VDD_ENABLE_WAIT_SECS),
            };
            let deadline = Instant::now() + timeout;
            loop {
                let (active, target) = active_displays();
                match self {
                    Self::WaitInactive if !active => return DISPLAY_INACTIVE,
                    Self::Apply(mode) if active => {
                        if let Some(name) = target {
                            return apply_mode(&name, mode);
                        }
                        if Instant::now() >= deadline {
                            return DISPLAY_AMBIGUOUS;
                        }
                    }
                    _ => (),
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return if matches!(self, Self::WaitInactive) {
                        DISPLAY_ACTIVE
                    } else {
                        DISPLAY_TIMEOUT
                    };
                }
                thread::sleep(remaining.min(Duration::from_millis(100)));
            }
        }

        fn run_in_session(self, session: u32) -> ServiceResult<u32> {
            // Allow each helper to start and exit while leaving time for device and XML updates.
            const HELPER_GRACE_SECS: u64 = 1;
            let (args, timeout_secs) = match self {
                Self::Status => ("status".into(), 3),
                Self::WaitInactive => (
                    "wait-inactive".into(),
                    VDD_DISABLE_WAIT_SECS + HELPER_GRACE_SECS,
                ),
                Self::Apply((w, h, hz)) => (
                    format!("apply {w} {h} {hz}"),
                    VDD_ENABLE_WAIT_SECS + HELPER_GRACE_SECS,
                ),
            };
            let timeout = Duration::from_secs(timeout_secs).as_millis() as u32;
            if session == u32::MAX {
                return self.without_session();
            }
            let mut token = null_mut();
            if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.raw_os_error(),
                    Some(ERROR_NO_TOKEN | ERROR_CTX_WINSTATION_NOT_FOUND)
                ) {
                    return self.without_session();
                }
                return Err(format!("WTSQueryUserToken({session}): {error}"));
            }
            let token = owned(token, "WTSQueryUserToken")?;
            let exe = std::env::current_exe()
                .map_err(|error| format!("find service executable: {error}"))?;
            let exe = wide(exe.as_os_str());
            let system_dir = system_directory()?;
            let windows_dir = system_dir
                .parent()
                .ok_or("system directory has no parent")?;
            let environment: Vec<_> = OsStr::new("SystemRoot=")
                .encode_wide()
                .chain(windows_dir.as_os_str().encode_wide())
                .chain([0, 0])
                .collect();
            let system_dir = wide(system_dir.as_os_str());
            let mut command = wide(format!("homelook-vdd-service --display-helper {args}"));
            let mut desktop = wide(r"winsta0\default");
            let mut startup: StartupInfo = unsafe { zeroed() };
            startup.size = size_of::<StartupInfo>() as u32;
            startup.desktop = desktop.as_mut_ptr();
            let mut proc_info: ProcessInformation = unsafe { zeroed() };
            // Display APIs are session-local. Only the short-lived display helper runs as the logged-on user.
            if unsafe {
                CreateProcessAsUserW(
                    token.as_raw_handle(),
                    exe.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                    environment.as_ptr().cast(),
                    system_dir.as_ptr(),
                    &startup,
                    &mut proc_info,
                )
            } == 0
            {
                return Err(win_error("CreateProcessAsUserW(display helper)"));
            }
            let process = owned(proc_info.process, "display helper process")?;
            let _thread = owned(proc_info.thread, "display helper thread")?;
            let result = unsafe {
                if matches!(self, Self::Apply(_)) {
                    let handles = [process.as_raw_handle(), stop_event()];
                    WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout)
                } else {
                    WaitForSingleObject(process.as_raw_handle(), timeout)
                }
            };
            if result != WAIT_OBJECT_0 {
                let error = if result == WAIT_FAILED {
                    win_error("wait for display helper")
                } else {
                    "display helper interrupted or timed out".into()
                };
                unsafe {
                    TerminateProcess(process.as_raw_handle(), DISPLAY_ERROR);
                    WaitForSingleObject(process.as_raw_handle(), INFINITE);
                }
                return Err(error);
            }
            let mut code = 0;
            if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
                return Err(win_error("GetExitCodeProcess(display helper)"));
            }
            Ok(code)
        }

        fn without_session(self) -> ServiceResult<u32> {
            if matches!(self, Self::Apply(_)) {
                return Err("lease owner has no interactive desktop session".into());
            }
            Ok(DISPLAY_INACTIVE)
        }
    }

    fn apply_mode(name: &[u16; 32], (width, height, refresh_hz): Mode) -> u32 {
        if !wide_string(name).starts_with(r"\\.\DISPLAY") {
            return DISPLAY_ERROR;
        }
        let mut mode: DevMode = unsafe { zeroed() };
        mode.size = size_of::<DevMode>() as u16;
        mode.fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        mode.width = width;
        mode.height = height;
        mode.frequency = refresh_hz;
        let code = unsafe {
            ChangeDisplaySettingsExW(
                name.as_ptr(),
                &mut mode,
                null_mut(),
                CDS_UPDATEREGISTRY,
                null_mut(),
            )
        };
        match code {
            0 => DISPLAY_ACTIVE,
            1 => 10,
            -6..=-1 => (11 - code) as u32,
            _ => DISPLAY_ERROR,
        }
    }

    fn display_helper(mut args: impl Iterator<Item = String>) -> u32 {
        let action = match args.next().as_deref() {
            Some("status") => DisplayAction::Status,
            Some("wait-inactive") => DisplayAction::WaitInactive,
            Some("apply") => {
                let mut numbers = args.by_ref().take(3).map(|arg| arg.parse::<u32>().ok());
                match (
                    numbers.next().flatten(),
                    numbers.next().flatten(),
                    numbers.next().flatten(),
                ) {
                    (Some(w), Some(h), Some(hz)) => {
                        DisplayAction::Apply(sanitize_dimensions(w, h, hz))
                    }
                    _ => return DISPLAY_ERROR,
                }
            }
            _ => return DISPLAY_ERROR,
        };
        if args.next().is_some() {
            DISPLAY_ERROR
        } else {
            action.run()
        }
    }

    struct Pipe {
        handle: OwnedHandle,
        io_event: OwnedHandle,
    }

    impl Pipe {
        fn new(name: &str) -> ServiceResult<Self> {
            let name = wide(name);
            let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)");
            let mut descriptor = null_mut();
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut descriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(win_error(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                ));
            }
            let attributes = SecurityAttributes {
                length: size_of::<SecurityAttributes>() as u32,
                descriptor,
                inherit: 0,
            };
            let handle = owned(
                unsafe {
                    CreateNamedPipeW(
                        name.as_ptr(),
                        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
                        1,
                        (2 * MAX_LINE) as u32,
                        MAX_LINE as u32,
                        0,
                        &attributes,
                    )
                },
                "CreateNamedPipeW",
            );
            unsafe { LocalFree(descriptor) };
            Ok(Self {
                handle: handle?,
                io_event: event()?,
            })
        }

        fn serve(&self, state: &Mutex<ServiceState>) -> ServiceResult<()> {
            let pipe = self.handle.as_raw_handle();
            while !stopping() {
                match self.connect(INFINITE) {
                    Ok(()) => (),
                    Err(_) if stopping() => break,
                    Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA as i32) => {
                        unsafe { DisconnectNamedPipe(pipe) };
                        continue;
                    }
                    Err(error) => return Err(format!("ConnectNamedPipe: {error}")),
                }
                let stop = self.serve_client(state);
                unsafe { DisconnectNamedPipe(pipe) };
                if stop {
                    request_stop();
                }
            }
            Ok(())
        }

        fn connect(&self, timeout: u32) -> io::Result<()> {
            match self.io(timeout, |op| unsafe {
                ConnectNamedPipe(self.handle.as_raw_handle(), op)
            }) {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
                result => result.map(|_| ()),
            }
        }

        fn serve_client(&self, state: &Mutex<ServiceState>) -> bool {
            let line = match self.read_line() {
                Ok(Some(line)) => line,
                Ok(None) | Err(_) if stopping() => return false,
                Ok(None) => return false,
                Err(error) => {
                    let response = state.lock().unwrap().reply(Err(error), false);
                    self.write_reply(&response);
                    return false;
                }
            };
            let request = serde_json::from_slice(&line)
                .map_err(|error| format!("invalid VDD request: {error}"));
            let (response, stop) = {
                let mut state = state.lock().unwrap();
                match request.and_then(|request| Ok((request, self.client()?))) {
                    Ok((request, client)) => state.handle(request, client),
                    Err(error) => (state.reply(Err(error), false), false),
                }
            };
            self.write_reply(&response);
            stop
        }

        fn client(&self) -> ServiceResult<Client> {
            let pipe = self.handle.as_raw_handle();
            let (mut pid, mut session) = (0, 0);
            if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
                return Err(win_error("GetNamedPipeClientProcessId"));
            }
            if unsafe { GetNamedPipeClientSessionId(pipe, &mut session) } == 0 {
                return Err(win_error("GetNamedPipeClientSessionId"));
            }
            Ok(Client { pid, session })
        }

        fn read_line(&self) -> ServiceResult<Option<Vec<u8>>> {
            let deadline = Instant::now() + IO_TIMEOUT;
            let mut line = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("VDD pipe request timed out".into());
                }
                let count = match self.read(&mut buffer, remaining.as_millis() as u32) {
                    Ok(0) => return Ok(None),
                    Ok(count) => count,
                    Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => {
                        return Ok(None)
                    }
                    Err(error) => return Err(format!("read VDD request: {error}")),
                };
                let chunk = &buffer[..count as usize];
                let newline = chunk.iter().position(|&byte| byte == b'\n');
                let length = newline.unwrap_or(chunk.len());
                if line.len() + length > MAX_LINE {
                    return Err("VDD request exceeds 8192 bytes".into());
                }
                line.extend_from_slice(&chunk[..length]);
                if newline.is_some() {
                    return Ok(Some(line));
                }
            }
        }

        fn read(&self, buffer: &mut [u8], timeout: u32) -> io::Result<u32> {
            self.io(timeout, |op| unsafe {
                ReadFile(
                    self.handle.as_raw_handle(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    null_mut(),
                    op,
                )
            })
        }

        fn write_reply(&self, response: &VddResponse) {
            let mut bytes = serde_json::to_vec(response).expect("VDD responses serialize");
            bytes.push(b'\n');
            let pipe = self.handle.as_raw_handle();
            if self
                .io(IO_TIMEOUT.as_millis() as u32, |op| unsafe {
                    WriteFile(
                        pipe,
                        bytes.as_ptr().cast(),
                        bytes.len() as u32,
                        null_mut(),
                        op,
                    )
                })
                .is_ok()
            {
                // DisconnectNamedPipe discards unread data. Give the one-request client time to read and close.
                let _ = self.read(&mut [0], IO_TIMEOUT.as_millis() as u32);
            }
        }

        fn io(&self, timeout: u32, start: impl FnOnce(*mut Overlapped) -> i32) -> io::Result<u32> {
            let pipe = self.handle.as_raw_handle();
            let event = self.io_event.as_raw_handle();
            let mut op = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: [0; 2],
                event,
            };
            unsafe { ResetEvent(event) };
            if start(&mut op) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(error);
                }
                let events = [event, stop_event()];
                let wait = unsafe {
                    WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, timeout)
                };
                if wait != WAIT_OBJECT_0 {
                    let error = match wait {
                        WAIT_TIMEOUT => io::ErrorKind::TimedOut.into(),
                        WAIT_FAILED => io::Error::last_os_error(),
                        _ => io::ErrorKind::Interrupted.into(),
                    };
                    // Cancellation is asynchronous. Keep the stack OVERLAPPED and buffer alive until completion.
                    let mut ignored = 0;
                    unsafe {
                        CancelIoEx(pipe, &mut op);
                        GetOverlappedResult(pipe, &mut op, &mut ignored, 1);
                    }
                    return Err(error);
                }
            }
            let mut count = 0;
            if unsafe { GetOverlappedResult(pipe, &mut op, &mut count, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(count)
        }
    }

    mod ffi {
        use std::ffi::c_void;

        pub type Handle = *mut c_void;
        pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
        pub const INFINITE: u32 = u32::MAX;
        pub const WAIT_OBJECT_0: u32 = 0;
        pub const WAIT_TIMEOUT: u32 = 258;
        pub const WAIT_FAILED: u32 = u32::MAX;
        pub const STILL_ACTIVE: u32 = 259;
        pub const SYNCHRONIZE: u32 = 0x0010_0000;
        pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        pub const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
        pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
        pub const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;
        pub const ERROR_NO_TOKEN: i32 = 1008;
        pub const ERROR_CTX_WINSTATION_NOT_FOUND: i32 = 7022;
        pub const ERROR_BROKEN_PIPE: u32 = 109;
        pub const ERROR_NO_DATA: u32 = 232;
        pub const ERROR_PIPE_CONNECTED: u32 = 535;
        pub const ERROR_IO_PENDING: u32 = 997;
        pub const SERVICE_WIN32_OWN_PROCESS: u32 = 0x10;
        pub const SERVICE_STOPPED: u32 = 1;
        pub const SERVICE_START_PENDING: u32 = 2;
        pub const SERVICE_STOP_PENDING: u32 = 3;
        pub const SERVICE_RUNNING: u32 = 4;
        pub const SERVICE_CONTROL_STOP: u32 = 1;
        pub const SERVICE_CONTROL_INTERROGATE: u32 = 4;
        pub const SERVICE_CONTROL_SHUTDOWN: u32 = 5;
        pub const SERVICE_ACCEPT_STOP: u32 = 1;
        pub const SERVICE_ACCEPT_SHUTDOWN: u32 = 4;
        pub const PIPE_ACCESS_DUPLEX: u32 = 3;
        pub const PIPE_TYPE_BYTE: u32 = 0;
        pub const PIPE_READMODE_BYTE: u32 = 0;
        pub const PIPE_WAIT: u32 = 0;
        pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
        pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
        pub const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        pub const CR_SUCCESS: u32 = 0;
        pub const CR_BUFFER_SMALL: u32 = 0x1A;
        pub const CM_GETIDLIST_FILTER_PRESENT: u32 = 0x100;
        pub const CM_DRP_DEVICEDESC: u32 = 1;
        pub const CM_DRP_HARDWAREID: u32 = 2;
        pub const CM_DISABLE_UI_NOT_OK: u32 = 4;
        pub const CM_DISABLE_PERSIST: u32 = 8;
        pub const CM_PROB_DISABLED: u32 = 22;
        pub const DN_HAS_PROBLEM: u32 = 0x400;
        pub const REG_SZ: u32 = 1;
        pub const REG_MULTI_SZ: u32 = 7;
        pub const DISPLAY_DEVICE_ACTIVE: u32 = 1;
        pub const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
        pub const CDS_UPDATEREGISTRY: u32 = 1;
        pub const DM_PELSWIDTH: u32 = 0x0008_0000;
        pub const DM_PELSHEIGHT: u32 = 0x0010_0000;
        pub const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;

        #[repr(C)]
        pub struct ServiceTableEntry {
            pub name: *mut u16,
            pub main: Option<unsafe extern "system" fn(u32, *mut *mut u16)>,
        }

        #[repr(C)]
        pub struct ServiceStatus {
            pub service_type: u32,
            pub current_state: u32,
            pub controls_accepted: u32,
            pub win32_exit_code: u32,
            pub service_specific_exit_code: u32,
            pub checkpoint: u32,
            pub wait_hint: u32,
        }

        #[repr(C)]
        pub struct SecurityAttributes {
            pub length: u32,
            pub descriptor: *mut c_void,
            pub inherit: i32,
        }

        #[repr(C)]
        pub struct Overlapped {
            pub internal: usize,
            pub internal_high: usize,
            pub offset: [u32; 2],
            pub event: Handle,
        }

        #[repr(C)]
        pub struct StartupInfo {
            pub size: u32,
            pub reserved: *mut u16,
            pub desktop: *mut u16,
            pub title: *mut u16,
            pub geometry_and_flags: [u32; 8],
            pub show_window: u16,
            pub reserved_byte_count: u16,
            pub reserved_bytes: *mut u8,
            pub stdin: Handle,
            pub stdout: Handle,
            pub stderr: Handle,
        }

        #[repr(C)]
        pub struct ProcessInformation {
            pub process: Handle,
            pub thread: Handle,
            pub process_id: u32,
            pub thread_id: u32,
        }

        #[repr(C)]
        pub struct DisplayDevice {
            pub size: u32,
            pub name: [u16; 32],
            pub description: [u16; 128],
            pub flags: u32,
            pub id: [u16; 128],
            pub key: [u16; 128],
        }

        #[repr(C)]
        pub struct DevMode {
            pub device_name: [u16; 32],
            pub spec_version: u16,
            pub driver_version: u16,
            pub size: u16,
            pub driver_extra: u16,
            pub fields: u32,
            pub mode_union: [u32; 4],
            pub printer_fields: [u16; 5],
            pub form_name: [u16; 32],
            pub log_pixels: u16,
            pub bits_per_pel: u32,
            pub width: u32,
            pub height: u32,
            pub flags: u32,
            pub frequency: u32,
            pub remaining_fields: [u32; 8],
        }

        #[link(name = "advapi32")]
        extern "system" {
            pub fn StartServiceCtrlDispatcherW(table: *const ServiceTableEntry) -> i32;
            pub fn RegisterServiceCtrlHandlerExW(
                name: *const u16,
                handler: Option<
                    unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32,
                >,
                context: *mut c_void,
            ) -> Handle;
            pub fn SetServiceStatus(service: Handle, status: *const ServiceStatus) -> i32;
            pub fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl: *const u16,
                revision: u32,
                descriptor: *mut *mut c_void,
                size: *mut u32,
            ) -> i32;
            pub fn CreateProcessAsUserW(
                token: Handle,
                application: *const u16,
                command: *mut u16,
                process_attributes: *const SecurityAttributes,
                thread_attributes: *const SecurityAttributes,
                inherit: i32,
                flags: u32,
                environment: *const c_void,
                dir: *const u16,
                startup: *const StartupInfo,
                process: *mut ProcessInformation,
            ) -> i32;
        }

        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreateEventW(
                attributes: *const SecurityAttributes,
                manual: i32,
                signaled: i32,
                name: *const u16,
            ) -> Handle;
            pub fn SetEvent(event: Handle) -> i32;
            pub fn ResetEvent(event: Handle) -> i32;
            pub fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
            pub fn WaitForMultipleObjects(
                count: u32,
                handles: *const Handle,
                all: i32,
                millis: u32,
            ) -> u32;
            pub fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
            pub fn CreateNamedPipeW(
                name: *const u16,
                access: u32,
                mode: u32,
                instances: u32,
                out_size: u32,
                in_size: u32,
                timeout: u32,
                attributes: *const SecurityAttributes,
            ) -> Handle;
            pub fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
            pub fn DisconnectNamedPipe(pipe: Handle) -> i32;
            pub fn GetNamedPipeClientProcessId(pipe: Handle, pid: *mut u32) -> i32;
            pub fn GetNamedPipeClientSessionId(pipe: Handle, session: *mut u32) -> i32;
            pub fn LocalFree(memory: *mut c_void) -> *mut c_void;
            pub fn ReadFile(
                handle: Handle,
                buffer: *mut c_void,
                len: u32,
                read: *mut u32,
                overlapped: *mut Overlapped,
            ) -> i32;
            pub fn WriteFile(
                handle: Handle,
                buffer: *const c_void,
                len: u32,
                written: *mut u32,
                overlapped: *mut Overlapped,
            ) -> i32;
            pub fn GetOverlappedResult(
                handle: Handle,
                overlapped: *mut Overlapped,
                count: *mut u32,
                wait: i32,
            ) -> i32;
            pub fn CancelIoEx(handle: Handle, overlapped: *mut Overlapped) -> i32;
            pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
            pub fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
            pub fn TerminateProcess(process: Handle, code: u32) -> i32;
            pub fn GetSystemDirectoryW(path: *mut u16, len: u32) -> u32;
            pub fn WTSGetActiveConsoleSessionId() -> u32;
        }

        #[link(name = "user32")]
        extern "system" {
            pub fn EnumDisplayDevicesW(
                adapter: *const u16,
                index: u32,
                device: *mut DisplayDevice,
                flags: u32,
            ) -> i32;
            pub fn ChangeDisplaySettingsExW(
                name: *const u16,
                mode: *mut DevMode,
                hwnd: Handle,
                flags: u32,
                reserved: *mut c_void,
            ) -> i32;
        }

        #[link(name = "cfgmgr32")]
        extern "system" {
            pub fn CM_Get_Device_ID_List_SizeW(
                count: *mut u32,
                filter: *const u16,
                flags: u32,
            ) -> u32;
            pub fn CM_Get_Device_ID_ListW(
                filter: *const u16,
                ids: *mut u16,
                count: u32,
                flags: u32,
            ) -> u32;
            pub fn CM_Locate_DevNodeW(node: *mut u32, instance_id: *mut u16, flags: u32) -> u32;
            pub fn CM_Get_DevNode_Registry_PropertyW(
                node: u32,
                property: u32,
                kind: *mut u32,
                buffer: *mut c_void,
                size: *mut u32,
                flags: u32,
            ) -> u32;
            pub fn CM_Get_DevNode_Status(
                status: *mut u32,
                problem: *mut u32,
                node: u32,
                flags: u32,
            ) -> u32;
            pub fn CM_Enable_DevNode(node: u32, flags: u32) -> u32;
            pub fn CM_Disable_DevNode(node: u32, flags: u32) -> u32;
        }

        #[link(name = "wtsapi32")]
        extern "system" {
            pub fn WTSQueryUserToken(session: u32, token: *mut Handle) -> i32;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{BufRead, BufReader};
        use std::sync::Once;

        fn test_stop_event() {
            static INIT: Once = Once::new();
            INIT.call_once(|| init_stop_event().unwrap());
        }

        #[test]
        fn cleanup_retains_the_marker_until_the_device_is_disabled_and_settings_are_restored() {
            let dir = std::env::temp_dir().join(format!("homelook-vdd-test-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let path = dir.join("vdd_settings.xml");
            let backup = dir.join("vdd_settings.xml.hl_bak");
            let marker = dir.join(".homelook_vdd_lease");

            let instance_id = r"ROOT\MTTVDD\0000";
            fs::write(&path, b"original settings").unwrap();
            let missing_backup = dir.join("missing").join("vdd_settings.xml.hl_bak");
            assert!(prepare_lease_marker(&path, &missing_backup, &marker, instance_id, false)
                .is_err());
            assert!(!vdd_path_exists(&marker).unwrap());
            prepare_lease_marker(&path, &backup, &marker, instance_id, false).unwrap();
            replace_vdd_file(&path, |file| file.write_all(b"first lease settings")).unwrap();
            prepare_lease_marker(&path, &backup, &marker, instance_id, true).unwrap();
            replace_vdd_file(&path, |file| file.write_all(b"second lease settings")).unwrap();
            let lease = read_lease_marker(&marker).unwrap().unwrap();
            assert_eq!(lease.instance_id, instance_id);
            assert!(!lease.was_enabled);
            assert!(lease.xml_existed);

            let reenable = || panic!("the originally disabled device must stay disabled");
            let missing_parent = dir.join("missing").join("vdd_settings.xml");
            assert!(
                finish_lease_cleanup(Ok(()), &missing_parent, &backup, &marker, &lease, reenable)
                    .is_err()
            );
            assert!(vdd_path_exists(&backup).unwrap());
            assert!(vdd_path_exists(&marker).unwrap());

            let disable_failed = Err("device disable failed".into());
            assert!(
                finish_lease_cleanup(disable_failed, &path, &backup, &marker, &lease, reenable)
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "original settings");
            assert!(!vdd_path_exists(&backup).unwrap());
            assert!(vdd_path_exists(&marker).unwrap());

            finish_lease_cleanup(Ok(()), &path, &backup, &marker, &lease, reenable).unwrap();
            assert!(!vdd_path_exists(&marker).unwrap());
            fs::remove_file(&path).unwrap();
            fs::remove_dir(&dir).unwrap();
        }

        #[test]
        fn cleanup_removes_generated_settings_before_reenabling_the_device() {
            let dir = std::env::temp_dir()
                .join(format!("homelook-vdd-no-xml-test-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let path = dir.join("vdd_settings.xml");
            let backup = dir.join("vdd_settings.xml.hl_bak");
            let marker = dir.join(".homelook_vdd_lease");
            let instance_id = r"ROOT\MTTVDD\0000";

            prepare_lease_marker(&path, &backup, &marker, instance_id, true).unwrap();
            fs::write(&path, b"generated settings").unwrap();
            prepare_lease_marker(&path, &backup, &marker, instance_id, false).unwrap();
            let lease = read_lease_marker(&marker).unwrap().unwrap();
            assert!(lease.was_enabled);
            assert!(!lease.xml_existed);
            assert!(!vdd_path_exists(&backup).unwrap());

            let failed = finish_lease_cleanup(Ok(()), &path, &backup, &marker, &lease, || {
                assert!(!vdd_path_exists(&path).unwrap());
                Err("device enable failed".into())
            });
            assert_eq!(failed.unwrap_err(), "device enable failed");
            assert!(vdd_path_exists(&marker).unwrap());

            let mut reenabled = false;
            finish_lease_cleanup(Ok(()), &path, &backup, &marker, &lease, || {
                reenabled = true;
                Ok(())
            })
            .unwrap();
            assert!(reenabled);
            assert!(!vdd_path_exists(&path).unwrap());
            assert!(!vdd_path_exists(&marker).unwrap());
            fs::remove_dir(&dir).unwrap();
        }

        #[test]
        fn device_identifiers_are_exact() {
            assert!(is_mttvdd_id(r"ROOT\MTTVDD"));
            assert!(is_mttvdd_id("MttVDD"));
            assert!(!is_mttvdd_id(r"ROOT\GAMEVIEWER"));
            assert!(!is_mttvdd_id(r"ROOT\IDDDESK"));
            assert!(!is_mttvdd_id(r"ROOT\HONOR"));
            assert!(!is_mttvdd_id(r"PCI\VEN_1234"));
            assert!(!is_mttvdd_id(r"ROOT\MTTVDD2"));
            assert!(is_mtt1337(&wide(r"\\?\DISPLAY#MTT1337#3&1234")));
            assert!(is_mtt1337(&wide(r"MONITOR\mtt1337\0001")));
            assert!(!is_mtt1337(&wide(r"MONITOR\MTT13370\0001")));
            assert!(!is_mtt1337(&wide(r"PCI\MTT1337\0001")));
        }

        #[test]
        fn display_layouts_match_win32() {
            assert_eq!(size_of::<DisplayDevice>(), 840);
            assert_eq!(size_of::<DevMode>(), 220);
            assert_eq!(std::mem::offset_of!(DevMode, width), 172);
            assert_eq!(std::mem::offset_of!(DevMode, frequency), 184);
            assert_eq!(
                size_of::<StartupInfo>(),
                if cfg!(target_pointer_width = "64") {
                    104
                } else {
                    68
                }
            );
        }

        #[test]
        fn only_the_matching_owner_can_renew_an_unexpired_lease() {
            test_stop_event();
            let mut state = ServiceState::new(true);
            let service_started_at = Instant::now() - OWNER_GRACE - WATCH_TICK;
            assert!(state.owner_grace_expired(service_started_at));
            let owner = Client {
                pid: 42,
                session: 1,
            };
            let other = Client {
                pid: 43,
                session: 1,
            };
            let initial_deadline = Instant::now() + Duration::from_secs(10);
            state.lease = Lease::Active {
                lease_id: "test".into(),
                owner_pid: owner.pid,
                mode: (1920, 1080, 60),
                expires_at: initial_deadline,
            };
            let heartbeat = |lease_id: &str, owner_pid| VddRequest::Heartbeat {
                lease_id: lease_id.into(),
                owner_pid,
                ttl_secs: 25,
            };
            assert!(state.execute(heartbeat("test", owner.pid), &other).is_err());
            assert!(state.execute(heartbeat("test", other.pid), &owner).is_err());
            assert!(state
                .execute(heartbeat("stale", owner.pid), &owner)
                .is_err());
            assert!(state.execute(heartbeat("test", owner.pid), &owner).is_ok());
            assert!(!state.owner_grace_expired(service_started_at));
            if let Lease::Active { expires_at, .. } = &mut state.lease {
                assert!(*expires_at > initial_deadline);
                *expires_at = Instant::now() - Duration::from_millis(1);
            }
            assert!(state.execute(heartbeat("test", owner.pid), &owner).is_err());
        }

        #[test]
        fn local_pipe_accepts_json_lines_and_reports_the_client_pid() {
            test_stop_event();
            let pid = std::process::id();
            let name = format!(r"{VDD_PIPE_NAME}-test-{pid}");
            let pipe = Pipe::new(&name).unwrap();
            let state = Mutex::new(ServiceState::new(true));
            let client = thread::spawn(move || -> io::Result<String> {
                let mut file = OpenOptions::new().read(true).write(true).open(name)?;
                writeln!(file, "{{\"op\":\"register_owner\",\"owner_pid\":{pid}}}")?;
                let mut line = String::new();
                BufReader::new(file).read_line(&mut line)?;
                Ok(line)
            });
            let serving = pipe.connect(5000).map(|()| pipe.serve_client(&state));
            drop(pipe);
            assert!(!serving.unwrap());
            let response: VddResponse =
                serde_json::from_str(&client.join().unwrap().unwrap()).unwrap();
            assert!(response.ok, "{:?}", response.error);
            assert_eq!(response.status.owner_pid, Some(pid));
        }
    }
}
