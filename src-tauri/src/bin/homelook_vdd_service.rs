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
        VDD_CCD_BACKUP_PATH, VDD_CLIENT_RPC_TIMEOUT_SECS, VDD_DISABLE_WAIT_SECS,
        VDD_ENABLE_WAIT_SECS, VDD_PIPE_NAME, VDD_SERVICE_NAME, VDD_SETTINGS_PATH,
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
    const VDD_REG_SUBKEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
    const VDD_REG_VALUE_NAME: &str = "VDDPATH";
    const VDD_REG_DIR: &str = r"C:\VirtualDisplayDriver";
    const MAX_LINE: usize = 8192;
    const MAX_HELPER_STDOUT: usize = 4096;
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
        ccd_backup: Option<CcdBackup>,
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
                ccd_backup: None,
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
                    if matches!(
                        &self.lease,
                        Lease::Active {
                            lease_id: id,
                            owner_pid: active_pid,
                            ..
                        } if *id != lease_id && *active_pid != owner_pid
                    ) {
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
                VddRequest::SetPhysicalExcluded { lease_id, excluded } => {
                    self.set_physical_excluded(&lease_id, excluded)
                }
                VddRequest::RelocateWindows { lease_id } => self.relocate_windows(&lease_id),
                // A successful Release already restored the device and settings.
                VddRequest::Shutdown
                    if !self.cleanup_needed && matches!(self.lease, Lease::Idle) =>
                {
                    Ok(())
                }
                VddRequest::CleanupOrphaned | VddRequest::Shutdown => self.cleanup_for(client),
            }
        }

        fn relocate_windows(&mut self, lease_id: &str) -> ServiceResult<()> {
            match &self.lease {
                Lease::Active {
                    lease_id: id,
                    expires_at,
                    ..
                } if id == lease_id && Instant::now() <= *expires_at => {}
                _ => return Err("no matching unexpired VDD lease".into()),
            }
            self.display_raw(self.session, DisplayAction::RelocateWindows)
                .map(|_| ())
        }

        fn set_physical_excluded(&mut self, lease_id: &str, excluded: bool) -> ServiceResult<()> {
            match &self.lease {
                Lease::Active {
                    lease_id: id,
                    expires_at,
                    ..
                } if id == lease_id && Instant::now() <= *expires_at => {}
                _ => return Err("no matching unexpired VDD lease".into()),
            }
            if excluded {
                if self.status.physical_excluded {
                    // Re-verify live CCD topology instead of trusting cached state: external DP/USB-C
                    // monitors can bounce HPD after sleep and cause Windows CCD to re-attach them.
                    return self
                        .display_raw(
                            self.session,
                            DisplayAction::ExcludePhysical(self.ccd_backup.clone()),
                        )
                        .map(|_| ());
                }
                let (_, snapshot_json) =
                    self.display_raw(self.session, DisplayAction::SnapshotPhysical)?;
                let backup: CcdBackup = serde_json::from_str(&snapshot_json).map_err(|error| {
                    format!("invalid physical display snapshot from helper: {error}")
                })?;
                if backup.paths.is_empty() {
                    return Err("no active physical displays to exclude".into());
                }
                let dir = settings_dir();
                fs::create_dir_all(dir)
                    .map_err(|error| format!("create {}: {error}", dir.display()))?;
                vdd_path_exists(dir)?;
                // Persist CCD backup to disk BEFORE modifying any display topology.
                let backup_path = Path::new(VDD_CCD_BACKUP_PATH);
                vdd_path_exists(backup_path)?;
                replace_vdd_file(backup_path, |file| {
                    serde_json::to_writer(file, &backup).map_err(io::Error::from)
                })?;
                self.ccd_backup = Some(backup.clone());
                self.cleanup_needed = true;
                match self.display_raw(self.session, DisplayAction::ExcludePhysical(Some(backup))) {
                    Ok(_) => {
                        self.status.physical_excluded = true;
                        Ok(())
                    }
                    Err(error) => {
                        let restored = self.restore_physical_displays(true);
                        merge(Err(error), restored)
                    }
                }
            } else {
                self.restore_physical_displays(true)
            }
        }

        fn restore_physical_displays(&mut self, keep_virtual: bool) -> ServiceResult<()> {
            let backup_path = Path::new(VDD_CCD_BACKUP_PATH);
            let backup_exists = vdd_path_exists(backup_path)?;
            if !self.status.physical_excluded && self.ccd_backup.is_none() && !backup_exists {
                return Ok(());
            }
            if self.owner_pid().is_none() && self.session == u32::MAX {
                self.session = unsafe { WTSGetActiveConsoleSessionId() };
            }
            let backup = self.ccd_backup.clone().or_else(|| {
                if !backup_exists {
                    return None;
                }
                match fs::read_to_string(backup_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<CcdBackup>(&raw).ok())
                {
                    Some(parsed) => Some(parsed),
                    None => {
                        eprintln!(
                            "{VDD_SERVICE_NAME}: ignoring unreadable CCD backup {}; falling back to extend/internal topology",
                            backup_path.display()
                        );
                        None
                    }
                }
            });
            self.display_raw(
                self.session,
                DisplayAction::RestorePhysical {
                    backup,
                    keep_virtual,
                },
            )?;
            self.status.physical_excluded = false;
            self.ccd_backup = None;
            remove_vdd_file(backup_path)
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
                ensure_vdd_registry_path()?;
                let same_mode = matches!(
                    &self.lease,
                    Lease::Active { mode: current, .. } if *current == mode
                );
                if enabled && !same_mode {
                    // Never disable MTT1337 while physical displays are excluded.
                    self.restore_physical_displays(false)?;
                    device.set_enabled(false)?;
                    self.verify_inactive()?;
                }
                if device.disabled()? {
                    device.set_enabled(true)?;
                }
                self.display(self.session, DisplayAction::Apply(mode))
                    .map_err(|error| format!("{error} [{}]", device.status_summary()))?;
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
            // CRITICAL INVARIANT: ALWAYS restore excluded physical displays BEFORE disabling ROOT\DISPLAY\0002.
            self.restore_physical_displays(false)?;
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
            let (active, _) = self.display_raw(session, action)?;
            Ok(active)
        }

        fn display_raw(
            &self,
            session: u32,
            action: DisplayAction,
        ) -> ServiceResult<(bool, String)> {
            let (code, output) = if self.console {
                action.run()
            } else {
                action.run_in_session(session)?
            };
            let detail = |base: String| {
                if output.is_empty() {
                    base
                } else {
                    format!("{base} ({output})")
                }
            };
            match code {
                DISPLAY_INACTIVE => Ok((false, output)),
                DISPLAY_ACTIVE => Ok((true, output)),
                DISPLAY_TIMEOUT => Err(detail(format!(
                    "MTT1337 did not become active within {VDD_ENABLE_WAIT_SECS} seconds"
                ))),
                DISPLAY_AMBIGUOUS => Err(detail(
                    "MTT1337 does not have an exclusive display source".into(),
                )),
                10 => Err(detail("ChangeDisplaySettingsExW requires a restart".into())),
                12..=17 => Err(detail(format!(
                    "ChangeDisplaySettingsExW failed ({})",
                    11 - code as i32
                ))),
                _ => Err(detail(format!("display helper failed ({code})"))),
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

    struct RegKey(HKey);

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn ensure_vdd_registry_path() -> ServiceResult<()> {
        let subkey = wide(VDD_REG_SUBKEY);
        let mut key: HKey = null_mut();
        let mut disposition = 0u32;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                0,
                null(),
                0,
                KEY_WRITE,
                null(),
                &mut key,
                &mut disposition,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegCreateKeyExW({VDD_REG_SUBKEY}): {}",
                io::Error::from_raw_os_error(status)
            ));
        }
        let key = RegKey(key);
        let value_name = wide(VDD_REG_VALUE_NAME);
        let value_data = wide(VDD_REG_DIR);
        let byte_len = (value_data.len() * size_of::<u16>()) as u32;
        let status = unsafe {
            RegSetValueExW(
                key.0,
                value_name.as_ptr(),
                0,
                REG_SZ,
                value_data.as_ptr().cast(),
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW({VDD_REG_VALUE_NAME}): {}",
                io::Error::from_raw_os_error(status)
            ));
        }
        Ok(())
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
        fn status_summary(&self) -> String {
            let mut flags = 0;
            let mut problem = 0;
            let code = unsafe { CM_Get_DevNode_Status(&mut flags, &mut problem, self.node, 0) };
            if code == CR_SUCCESS {
                format!("devnode_flags=0x{flags:X}, problem={problem}")
            } else {
                format!("devnode_cm=0x{code:X}")
            }
        }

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
            if enabled {
                let instance = wide(&self.instance_id);
                // Clear CSCONFIGFLAG_DISABLED in the current hardware profile before
                // CM_Enable_DevNode; otherwise CM_Enable_DevNode returns CR_SUCCESS (0)
                // while leaving a pnputil/SetupDi-disabled device stuck at CM_PROB_DISABLED (22).
                let _ = unsafe {
                    CM_Set_HW_Prof_FlagsW(
                        instance.as_ptr(),
                        0,
                        0,
                        CM_SET_HW_PROF_FLAGS_UI_NOT_OK,
                    )
                };
            }
            let result = unsafe {
                if enabled {
                    CM_Enable_DevNode(self.node, 0)
                } else {
                    CM_Disable_DevNode(self.node, CM_DISABLE_UI_NOT_OK | CM_DISABLE_PERSIST)
                }
            };
            if result == CR_SUCCESS && self.disabled()? != enabled {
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
            if status.success() && self.disabled()? != enabled {
                Ok(())
            } else {
                Err(format!(
                    "MttVDD PnP result 0x{result:X}, pnputil {action}: {status} [{}]",
                    self.status_summary()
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

    #[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
    struct SavedCcdPath {
        adapter_low: u32,
        adapter_high: i32,
        source_id: u32,
        target_id: u32,
    }

    impl SavedCcdPath {
        fn from_path(path: &DisplayConfigPathInfo) -> Self {
            Self {
                adapter_low: path.source_info.adapter_id.low_part,
                adapter_high: path.source_info.adapter_id.high_part,
                source_id: path.source_info.id,
                target_id: path.target_info.id,
            }
        }

        fn matches_exact(&self, path: &DisplayConfigPathInfo) -> bool {
            path.source_info.adapter_id.low_part == self.adapter_low
                && path.source_info.adapter_id.high_part == self.adapter_high
                && path.source_info.id == self.source_id
                && path.target_info.id == self.target_id
        }

        fn matches_target(&self, path: &DisplayConfigPathInfo) -> bool {
            path.target_info.adapter_id.low_part == self.adapter_low
                && path.target_info.adapter_id.high_part == self.adapter_high
                && path.target_info.id == self.target_id
        }
    }

    #[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
    struct CcdBackup {
        paths: Vec<SavedCcdPath>,
    }

    impl CcdBackup {
        fn encode_cli(&self) -> String {
            if self.paths.is_empty() {
                return "-".to_string();
            }
            self.paths
                .iter()
                .map(|p| {
                    format!(
                        "{}:{}:{}:{}",
                        p.adapter_low, p.adapter_high, p.source_id, p.target_id
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        }

        fn decode_cli(spec: &str) -> ServiceResult<Option<Self>> {
            let trimmed = spec.trim();
            if trimmed.is_empty() || trimmed == "-" {
                return Ok(None);
            }
            let mut paths = Vec::new();
            for item in trimmed.split(',') {
                let mut parts = item.split(':');
                let adapter_low = parts
                    .next()
                    .ok_or("missing adapter_low")?
                    .parse::<u32>()
                    .map_err(|_| "invalid adapter_low")?;
                let adapter_high = parts
                    .next()
                    .ok_or("missing adapter_high")?
                    .parse::<i32>()
                    .map_err(|_| "invalid adapter_high")?;
                let source_id = parts
                    .next()
                    .ok_or("missing source_id")?
                    .parse::<u32>()
                    .map_err(|_| "invalid source_id")?;
                let target_id = parts
                    .next()
                    .ok_or("missing target_id")?
                    .parse::<u32>()
                    .map_err(|_| "invalid target_id")?;
                if parts.next().is_some() {
                    return Err("unexpected extra field in CCD path spec".into());
                }
                paths.push(SavedCcdPath {
                    adapter_low,
                    adapter_high,
                    source_id,
                    target_id,
                });
            }
            Ok(Some(Self { paths }))
        }
    }

    fn query_display_config(
        flags: u32,
    ) -> ServiceResult<(Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>)> {
        for _ in 0..5 {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            let status = unsafe {
                GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count)
            };
            if status != ERROR_SUCCESS {
                return Err(format!("GetDisplayConfigBufferSizes({flags}) failed ({status})"));
            }
            if path_count == 0 {
                return Ok((Vec::new(), Vec::new()));
            }
            let mut paths = vec![DisplayConfigPathInfo::default(); path_count as usize];
            let mut modes = vec![unsafe { zeroed::<DisplayConfigModeInfo>() }; mode_count as usize];
            let status = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    null_mut(),
                )
            };
            if status == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if status != ERROR_SUCCESS {
                return Err(format!("QueryDisplayConfig({flags}) failed ({status})"));
            }
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            return Ok((paths, modes));
        }
        Err("QueryDisplayConfig buffer size kept changing".into())
    }

    fn ccd_target_name(adapter_id: Luid, target_id: u32) -> Option<DisplayConfigTargetDeviceName> {
        let mut info: DisplayConfigTargetDeviceName = unsafe { zeroed() };
        info.header = DisplayConfigDeviceInfoHeader {
            kind: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DisplayConfigTargetDeviceName>() as u32,
            adapter_id,
            id: target_id,
        };
        let status = unsafe {
            DisplayConfigGetDeviceInfo((&mut info.header) as *mut DisplayConfigDeviceInfoHeader)
        };
        (status == ERROR_SUCCESS).then_some(info)
    }

    fn is_mtt1337_target_name(name: &DisplayConfigTargetDeviceName) -> bool {
        is_mtt1337(&name.monitor_device_path)
            || is_mtt1337(&name.monitor_friendly_device_name)
            || wide_string(&name.monitor_friendly_device_name)
                .to_ascii_uppercase()
                .contains("MTT1337")
    }

    fn is_mtt1337_ccd_path(path: &DisplayConfigPathInfo) -> bool {
        ccd_target_name(path.target_info.adapter_id, path.target_info.id)
            .is_some_and(|name| is_mtt1337_target_name(&name))
    }

    fn prepare_ccd_path_for_apply(
        mut path: DisplayConfigPathInfo,
        source_id: Option<u32>,
    ) -> DisplayConfigPathInfo {
        if let Some(id) = source_id {
            path.source_info.id = id;
        }
        path.source_info.mode_info_idx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.target_info.mode_info_idx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        path
    }

    fn pick_unused_source_id(
        adapter: Luid,
        preferred: u32,
        used_sources: &[(Luid, u32)],
        all_paths: &[DisplayConfigPathInfo],
    ) -> u32 {
        let is_used = |id: u32| used_sources.iter().any(|&(luid, src)| luid == adapter && src == id);
        if !is_used(preferred) {
            return preferred;
        }
        let mut adapter_sources: Vec<u32> = all_paths
            .iter()
            .filter(|p| p.source_info.adapter_id == adapter)
            .map(|p| p.source_info.id)
            .filter(|&id| !is_used(id))
            .collect();
        adapter_sources.sort_unstable();
        if let Some(&id) = adapter_sources.first() {
            return id;
        }
        (0..64).find(|&id| !is_used(id)).unwrap_or(preferred)
    }

    fn build_mtt_attach_paths(
        active_paths: &[DisplayConfigPathInfo],
        all_paths: &[DisplayConfigPathInfo],
        mtt_indices: &[usize],
    ) -> Option<Vec<DisplayConfigPathInfo>> {
        let used_sources: Vec<(Luid, u32)> = active_paths
            .iter()
            .map(|p| (p.source_info.adapter_id, p.source_info.id))
            .collect();
        let chosen = mtt_indices
            .iter()
            .copied()
            .filter_map(|idx| all_paths.get(idx))
            .filter(|p| p.target_info.target_available != 0)
            .find(|p| {
                !used_sources
                    .iter()
                    .any(|&(luid, src)| luid == p.source_info.adapter_id && src == p.source_info.id)
            })
            .or_else(|| {
                mtt_indices
                    .iter()
                    .copied()
                    .filter_map(|idx| all_paths.get(idx))
                    .find(|p| p.target_info.target_available != 0)
            })?;
        if active_paths.iter().any(|p| {
            p.target_info.adapter_id == chosen.target_info.adapter_id
                && p.target_info.id == chosen.target_info.id
        }) {
            return None;
        }
        let mut combined: Vec<DisplayConfigPathInfo> = active_paths
            .iter()
            .copied()
            .map(|p| prepare_ccd_path_for_apply(p, None))
            .collect();
        let source_id = pick_unused_source_id(
            chosen.source_info.adapter_id,
            chosen.source_info.id,
            &used_sources,
            all_paths,
        );
        combined.push(prepare_ccd_path_for_apply(*chosen, Some(source_id)));
        Some(combined)
    }

    fn try_attach_mtt1337_via_ccd() -> (usize, usize, Option<i32>) {
        let Ok((all_paths, _)) = query_display_config(QDC_ALL_PATHS) else {
            return (0, 0, None);
        };
        let mtt_indices: Vec<usize> = all_paths
            .iter()
            .enumerate()
            .filter_map(|(idx, path)| is_mtt1337_ccd_path(path).then_some(idx))
            .collect();
        let mtt_found = mtt_indices.len();
        let mtt_available = mtt_indices
            .iter()
            .filter(|&&idx| all_paths[idx].target_info.target_available != 0)
            .count();
        if mtt_available == 0 {
            return (mtt_found, mtt_available, None);
        }
        let Ok((active_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
            return (mtt_found, mtt_available, None);
        };
        let Some(paths) = build_mtt_attach_paths(&active_paths, &all_paths, &mtt_indices) else {
            return (mtt_found, mtt_available, None);
        };
        // Never pass SDC_SAVE_TO_DATABASE so we do not pollute Windows' permanent display cache.
        let code = unsafe {
            SetDisplayConfig(
                paths.len() as u32,
                paths.as_ptr(),
                0,
                null(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        (mtt_found, mtt_available, Some(code))
    }

    fn count_active_physical_ccd_paths() -> usize {
        query_display_config(QDC_ONLY_ACTIVE_PATHS)
            .map(|(paths, _)| paths.iter().filter(|p| !is_mtt1337_ccd_path(p)).count())
            .unwrap_or(0)
    }

    fn count_available_physical_ccd_targets(all_paths: &[DisplayConfigPathInfo]) -> usize {
        let mut targets: Vec<(Luid, u32)> = Vec::new();
        for path in all_paths {
            if path.target_info.target_available == 0 || is_mtt1337_ccd_path(path) {
                continue;
            }
            let key = (path.target_info.adapter_id, path.target_info.id);
            if !targets.contains(&key) {
                targets.push(key);
            }
        }
        targets.len()
    }

    fn build_restore_paths(
        backup: &CcdBackup,
        all_paths: &[DisplayConfigPathInfo],
        active_paths: &[DisplayConfigPathInfo],
        keep_virtual: bool,
        is_mtt: impl Fn(&DisplayConfigPathInfo) -> bool,
    ) -> Vec<DisplayConfigPathInfo> {
        let mut result = Vec::new();
        let mut used_sources: Vec<(Luid, u32)> = Vec::new();
        let mut added_targets: Vec<(Luid, u32)> = Vec::new();
        if keep_virtual {
            for path in active_paths.iter().filter(|p| is_mtt(p)) {
                let target_key = (path.target_info.adapter_id, path.target_info.id);
                if added_targets.contains(&target_key) {
                    continue;
                }
                let source_id = pick_unused_source_id(
                    path.source_info.adapter_id,
                    path.source_info.id,
                    &used_sources,
                    all_paths,
                );
                used_sources.push((path.source_info.adapter_id, source_id));
                added_targets.push(target_key);
                result.push(prepare_ccd_path_for_apply(*path, Some(source_id)));
            }
        }
        for saved in &backup.paths {
            let target_key = (
                Luid {
                    low_part: saved.adapter_low,
                    high_part: saved.adapter_high,
                },
                saved.target_id,
            );
            if added_targets.contains(&target_key) {
                continue;
            }
            let matched = all_paths
                .iter()
                .find(|p| {
                    p.target_info.target_available != 0
                        && !is_mtt(p)
                        && saved.matches_exact(p)
                        && !used_sources
                            .iter()
                            .any(|&(luid, src)| {
                                luid == p.source_info.adapter_id && src == p.source_info.id
                            })
                })
                .or_else(|| {
                    all_paths.iter().find(|p| {
                        p.target_info.target_available != 0 && !is_mtt(p) && saved.matches_target(p)
                    })
                });
            if let Some(path) = matched {
                let source_id = pick_unused_source_id(
                    path.source_info.adapter_id,
                    path.source_info.id,
                    &used_sources,
                    all_paths,
                );
                used_sources.push((path.source_info.adapter_id, source_id));
                added_targets.push(target_key);
                result.push(prepare_ccd_path_for_apply(*path, Some(source_id)));
            }
        }
        result
    }

    fn snapshot_physical_via_ccd() -> ServiceResult<CcdBackup> {
        let (active_paths, _) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
        let mut has_mtt = false;
        let mut physical = Vec::new();
        for path in &active_paths {
            if is_mtt1337_ccd_path(path) {
                has_mtt = true;
            } else {
                physical.push(SavedCcdPath::from_path(path));
            }
        }
        if !has_mtt {
            return Err("MTT1337 is not active in CCD".into());
        }
        if physical.is_empty() {
            return Err("no active physical displays to exclude".into());
        }
        Ok(CcdBackup { paths: physical })
    }

    fn exclude_physical_via_ccd(rollback: Option<&CcdBackup>) -> ServiceResult<()> {
        let (active_paths, _) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
        let mut mtt_paths = Vec::new();
        let mut physical_count = 0usize;
        for path in active_paths {
            if is_mtt1337_ccd_path(&path) {
                mtt_paths.push(prepare_ccd_path_for_apply(path, None));
            } else {
                physical_count += 1;
            }
        }
        if mtt_paths.is_empty() {
            return Err("MTT1337 is not active in CCD".into());
        }
        if physical_count == 0 {
            return Ok(());
        }
        // Apply ONLY the active MTT1337 path; NEVER pass SDC_SAVE_TO_DATABASE.
        let code = unsafe {
            SetDisplayConfig(
                mtt_paths.len() as u32,
                mtt_paths.as_ptr(),
                0,
                null(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if code != ERROR_SUCCESS {
            let _ = restore_physical_via_ccd(rollback, true);
            return Err(format!("SetDisplayConfig(exclude physical) failed ({code})"));
        }
        thread::sleep(Duration::from_millis(150));
        let (after_paths, _) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
        let mtt_active = after_paths.iter().any(is_mtt1337_ccd_path);
        let phys_remaining = after_paths.iter().filter(|p| !is_mtt1337_ccd_path(p)).count();
        if !mtt_active || phys_remaining != 0 {
            let _ = restore_physical_via_ccd(rollback, true);
            return Err(format!(
                "physical exclusion verification failed (mtt_active={mtt_active}, physical_active={phys_remaining})"
            ));
        }
        Ok(())
    }

    fn restore_physical_via_ccd(
        backup: Option<&CcdBackup>,
        keep_virtual: bool,
    ) -> ServiceResult<()> {
        let (all_paths, _) = query_display_config(QDC_ALL_PATHS)?;
        let (active_paths, _) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
        let available_physical = count_available_physical_ccd_targets(&all_paths);

        if let Some(backup) = backup.filter(|b| !b.paths.is_empty()) {
            let restore_paths = build_restore_paths(
                backup,
                &all_paths,
                &active_paths,
                keep_virtual,
                is_mtt1337_ccd_path,
            );
            let has_physical = restore_paths.iter().any(|p| !is_mtt1337_ccd_path(p));
            if has_physical {
                let code = unsafe {
                    SetDisplayConfig(
                        restore_paths.len() as u32,
                        restore_paths.as_ptr(),
                        0,
                        null(),
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if code == ERROR_SUCCESS {
                    thread::sleep(Duration::from_millis(150));
                    if count_active_physical_ccd_paths() > 0 {
                        return Ok(());
                    }
                }
            }
        }

        // Unconditional fallback #1: extend topology across all available displays.
        let extend_code = unsafe {
            SetDisplayConfig(0, null(), 0, null(), SDC_APPLY | SDC_TOPOLOGY_EXTEND)
        };
        if extend_code == ERROR_SUCCESS {
            thread::sleep(Duration::from_millis(150));
            if count_active_physical_ccd_paths() > 0 {
                return Ok(());
            }
        }

        // Unconditional fallback #2: internal display topology.
        let internal_code = unsafe {
            SetDisplayConfig(0, null(), 0, null(), SDC_APPLY | SDC_TOPOLOGY_INTERNAL)
        };
        if internal_code == ERROR_SUCCESS {
            thread::sleep(Duration::from_millis(150));
            if count_active_physical_ccd_paths() > 0 {
                return Ok(());
            }
        }

        let refreshed_available = query_display_config(QDC_ALL_PATHS)
            .map(|(paths, _)| count_available_physical_ccd_targets(&paths))
            .unwrap_or(available_physical);
        if refreshed_available == 0 {
            return Ok(());
        }
        Err(format!(
            "failed to restore physical displays (extend={extend_code}, internal={internal_code}, available_physical={refreshed_available})"
        ))
    }

    #[derive(Clone)]
    enum DisplayAction {
        Status,
        WaitInactive,
        Apply(Mode),
        SnapshotPhysical,
        ExcludePhysical(Option<CcdBackup>),
        RestorePhysical {
            backup: Option<CcdBackup>,
            keep_virtual: bool,
        },
        RelocateWindows,
    }

    impl DisplayAction {
        fn run(self) -> (u32, String) {
            match self {
                Self::Status => return (u32::from(active_displays().0), String::new()),
                Self::SnapshotPhysical => {
                    return match snapshot_physical_via_ccd() {
                        Ok(backup) => (
                            DISPLAY_ACTIVE,
                            serde_json::to_string(&backup).unwrap_or_default(),
                        ),
                        Err(error) => (DISPLAY_ERROR, error),
                    };
                }
                Self::ExcludePhysical(rollback) => {
                    return match exclude_physical_via_ccd(rollback.as_ref()) {
                        Ok(()) => (DISPLAY_ACTIVE, String::new()),
                        Err(error) => (DISPLAY_ERROR, error),
                    };
                }
                Self::RestorePhysical {
                    backup,
                    keep_virtual,
                } => {
                    return match restore_physical_via_ccd(backup.as_ref(), keep_virtual) {
                        Ok(()) => (DISPLAY_ACTIVE, String::new()),
                        Err(error) => (DISPLAY_ERROR, error),
                    };
                }
                Self::WaitInactive => {
                    let deadline = Instant::now() + Duration::from_secs(VDD_DISABLE_WAIT_SECS);
                    loop {
                        let (active, _) = active_displays();
                        if !active {
                            return (DISPLAY_INACTIVE, String::new());
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return (DISPLAY_ACTIVE, String::new());
                        }
                        thread::sleep(remaining.min(Duration::from_millis(100)));
                    }
                }
                Self::Apply(mode) => apply_display_action(mode),
                Self::RelocateWindows => relocate_windows_helper_action(),
            }
        }

        fn run_in_session(self, session: u32) -> ServiceResult<(u32, String)> {
            // Allow each helper to start and exit while leaving time for device and XML updates.
            const HELPER_GRACE_SECS: u64 = 1;
            let elevated = matches!(self, Self::RelocateWindows);
            let (args, timeout_secs) = match &self {
                Self::Status => ("status".into(), 3),
                Self::WaitInactive => (
                    "wait-inactive".into(),
                    VDD_DISABLE_WAIT_SECS + HELPER_GRACE_SECS,
                ),
                Self::Apply((w, h, hz)) => (
                    format!("apply {w} {h} {hz}"),
                    VDD_ENABLE_WAIT_SECS + HELPER_GRACE_SECS,
                ),
                Self::SnapshotPhysical => ("snapshot-physical".into(), 6),
                Self::ExcludePhysical(rollback) => {
                    let spec = rollback.as_ref().map(CcdBackup::encode_cli).unwrap_or_else(|| "-".into());
                    (format!("exclude-physical {spec}"), 8)
                }
                Self::RestorePhysical {
                    backup,
                    keep_virtual,
                } => {
                    let mode = if *keep_virtual { "keep" } else { "release" };
                    let spec = backup.as_ref().map(CcdBackup::encode_cli).unwrap_or_else(|| "-".into());
                    (format!("restore-physical {mode} {spec}"), 8)
                }
                Self::RelocateWindows => ("relocate-windows".into(), 5),
            };
            let timeout = Duration::from_secs(timeout_secs).as_millis() as u32;
            if session == u32::MAX {
                return self.without_session();
            }
            let token = if elevated {
                match create_system_session_token(session) {
                    Ok(system_token) => system_token,
                    Err(_) => match query_session_user_token(session)? {
                        Some(user_token) => user_token,
                        None => return self.without_session(),
                    },
                }
            } else {
                match query_session_user_token(session)? {
                    Some(user_token) => user_token,
                    None => return self.without_session(),
                }
            };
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

            let pipe_sa = SecurityAttributes {
                length: size_of::<SecurityAttributes>() as u32,
                descriptor: null_mut(),
                inherit: 1,
            };
            let (mut read_raw, mut write_raw) = (null_mut(), null_mut());
            if unsafe { CreatePipe(&mut read_raw, &mut write_raw, &pipe_sa, 4096) } == 0 {
                return Err(win_error("CreatePipe(display helper)"));
            }
            let stdout_read = owned(read_raw, "display helper stdout read")?;
            let stdout_write = owned(write_raw, "display helper stdout write")?;
            if unsafe {
                SetHandleInformation(stdout_read.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
            } == 0
            {
                return Err(win_error("SetHandleInformation(display helper)"));
            }

            let mut startup: StartupInfo = unsafe { zeroed() };
            startup.size = size_of::<StartupInfo>() as u32;
            startup.desktop = desktop.as_mut_ptr();
            startup.geometry_and_flags[7] = STARTF_USESTDHANDLES;
            startup.stdout = stdout_write.as_raw_handle();
            let mut proc_info: ProcessInformation = unsafe { zeroed() };
            // Display APIs are session-local. Only the short-lived display helper runs as the logged-on user.
            if unsafe {
                CreateProcessAsUserW(
                    token.as_raw_handle(),
                    exe.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    1,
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
            // Close the parent's copy of the write end so stdout_read hits EOF once the child exits.
            drop(stdout_write);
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
            let output = read_helper_stdout(&stdout_read);
            Ok((code, output))
        }

        fn without_session(self) -> ServiceResult<(u32, String)> {
            if matches!(
                self,
                Self::Apply(_)
                    | Self::SnapshotPhysical
                    | Self::ExcludePhysical(_)
                    | Self::RestorePhysical { .. }
                    | Self::RelocateWindows
            ) {
                return Err("lease owner has no interactive desktop session".into());
            }
            Ok((DISPLAY_INACTIVE, String::new()))
        }
    }

    fn query_session_user_token(session: u32) -> ServiceResult<Option<OwnedHandle>> {
        let mut token = null_mut();
        if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(ERROR_NO_TOKEN | ERROR_CTX_WINSTATION_NOT_FOUND)
            ) {
                return Ok(None);
            }
            return Err(format!("WTSQueryUserToken({session}): {error}"));
        }
        owned(token, "WTSQueryUserToken").map(Some)
    }

    fn create_system_session_token(session: u32) -> ServiceResult<OwnedHandle> {
        let mut proc_token = null_mut();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_QUERY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID,
                &mut proc_token,
            )
        } == 0
        {
            return Err(win_error("OpenProcessToken(current)"));
        }
        let proc_token = owned(proc_token, "OpenProcessToken(current)")?;
        let mut dup_token = null_mut();
        if unsafe {
            DuplicateTokenEx(
                proc_token.as_raw_handle(),
                MAXIMUM_ALLOWED,
                null(),
                SECURITY_IMPERSONATION,
                TOKEN_PRIMARY,
                &mut dup_token,
            )
        } == 0
        {
            return Err(win_error("DuplicateTokenEx(system)"));
        }
        let dup_token = owned(dup_token, "DuplicateTokenEx(system)")?;
        if unsafe {
            SetTokenInformation(
                dup_token.as_raw_handle(),
                TOKEN_SESSION_ID,
                (&session as *const u32).cast(),
                size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err(win_error("SetTokenInformation(TokenSessionId)"));
        }
        Ok(dup_token)
    }

    fn enable_per_monitor_dpi_awareness() {
        unsafe {
            let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
            if !user32.is_null() {
                let proc_name = b"SetProcessDpiAwarenessContext\0";
                let proc = GetProcAddress(user32, proc_name.as_ptr().cast());
                if !proc.is_null() {
                    let set_ctx: extern "system" fn(isize) -> i32 = std::mem::transmute(proc);
                    if set_ctx(-4) != 0 {
                        return;
                    }
                }
            }
            let _ = SetProcessDPIAware();
        }
    }

    #[derive(Clone, Debug)]
    struct HelperMonitorInfo {
        hmonitor: isize,
        rect: Rect,
        work: Rect,
        is_virtual: bool,
    }

    fn is_virtual_display_text_helper(id: &str, description: &str) -> bool {
        let id = id.to_ascii_uppercase();
        let desc = description.to_ascii_uppercase();
        id.split(['\\', '#']).any(|part| part == "MTT1337")
            || id.contains("MTTVDD")
            || id.contains("RDPIDD")
            || ["VDD BY MTT", "MOONLIGHTWEB VIRTUAL", "MTTVDD"]
                .iter()
                .any(|needle| desc.contains(needle))
    }

    fn is_virtual_monitor_device_helper(device_name: &[u16; 32]) -> bool {
        for index in 0..8u32 {
            let mut dev: DisplayDevice = unsafe { zeroed() };
            dev.size = size_of::<DisplayDevice>() as u32;
            let ok = unsafe {
                EnumDisplayDevicesW(
                    device_name.as_ptr(),
                    index,
                    &mut dev,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            };
            if ok == 0 {
                break;
            }
            if dev.flags & DISPLAY_DEVICE_ACTIVE == 0 {
                continue;
            }
            if is_virtual_display_text_helper(
                &wide_string(&dev.id),
                &wide_string(&dev.description),
            ) {
                return true;
            }
        }
        false
    }

    unsafe extern "system" fn helper_enum_monitor_proc(
        monitor: isize,
        _hdc: isize,
        _rect: *mut Rect,
        data: isize,
    ) -> i32 {
        let monitors = &mut *(data as *mut Vec<HelperMonitorInfo>);
        let mut info: MonitorInfoExW = zeroed();
        info.size = size_of::<MonitorInfoExW>() as u32;
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            monitors.push(HelperMonitorInfo {
                hmonitor: monitor,
                rect: info.monitor,
                work: info.work,
                is_virtual: is_virtual_monitor_device_helper(&info.device),
            });
        }
        1
    }

    fn helper_fit_rect_into_work_area(win_rect: Rect, src_work: Rect, dst_work: Rect) -> Rect {
        let dst_w = (dst_work.right - dst_work.left).max(1);
        let dst_h = (dst_work.bottom - dst_work.top).max(1);
        let min_w = 160.min(dst_w);
        let min_h = 120.min(dst_h);
        let win_w = (win_rect.right - win_rect.left).clamp(min_w, dst_w);
        let win_h = (win_rect.bottom - win_rect.top).clamp(min_h, dst_h);
        let rel_x = win_rect.left.saturating_sub(src_work.left);
        let rel_y = win_rect.top.saturating_sub(src_work.top);
        let max_left = (dst_work.right - win_w).max(dst_work.left);
        let max_top = (dst_work.bottom - win_h).max(dst_work.top);
        let left = dst_work
            .left
            .saturating_add(rel_x)
            .clamp(dst_work.left, max_left);
        let top = dst_work
            .top
            .saturating_add(rel_y)
            .clamp(dst_work.top, max_top);
        Rect {
            left,
            top,
            right: left + win_w,
            bottom: top + win_h,
        }
    }

    fn helper_rect_center_in(rect: Rect, bounds: Rect) -> bool {
        let cx = rect.left + (rect.right - rect.left) / 2;
        let cy = rect.top + (rect.bottom - rect.top) / 2;
        cx >= bounds.left && cx < bounds.right && cy >= bounds.top && cy < bounds.bottom
    }

    fn helper_should_skip_relocate_class(class_name: &str) -> bool {
        matches!(
            class_name,
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Progman"
                | "WorkerW"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "DV2ControlHost"
                | "HomeLookPrivacyCurtain"
                | "HomeLookPrivacyCmd"
                | "IME"
                | "MSCTFIME UI"
                | "MsgrIMEWindowClass"
                | "EdgeUiInputTopWndClass"
                | "Windows.UI.Core.CoreWindow"
        )
    }

    fn helper_dragged_hwnd() -> isize {
        let mut info: GuiThreadInfo = unsafe { zeroed() };
        info.cb_size = size_of::<GuiThreadInfo>() as u32;
        if unsafe { GetGUIThreadInfo(0, &mut info) } != 0 && (info.flags & GUI_INMOVESIZE) != 0 {
            if info.hwnd_move_size != 0 {
                return info.hwnd_move_size;
            }
            return info.hwnd_capture;
        }
        0
    }

    struct HelperRelocateCtx {
        monitors: Vec<HelperMonitorInfo>,
        vdd: HelperMonitorInfo,
        drag_hwnd: isize,
        moved: usize,
    }

    unsafe extern "system" fn helper_relocate_window_proc(hwnd: isize, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut HelperRelocateCtx);
        if ctx.drag_hwnd != 0 && hwnd == ctx.drag_hwnd {
            return 1;
        }
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0
        {
            return 1;
        }
        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if cls_len > 0 {
            let class_name = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if helper_should_skip_relocate_class(&class_name) {
                return 1;
            }
        }
        if IsIconic(hwnd) != 0 {
            let mut wp: WindowPlacement = zeroed();
            wp.length = size_of::<WindowPlacement>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0
                && wp.normal_position.right > wp.normal_position.left
                && wp.normal_position.bottom > wp.normal_position.top
                && !helper_rect_center_in(wp.normal_position, ctx.vdd.rect)
            {
                let src_work = ctx
                    .monitors
                    .iter()
                    .find(|m| !m.is_virtual && helper_rect_center_in(wp.normal_position, m.rect))
                    .map(|m| m.work)
                    .unwrap_or(wp.normal_position);
                wp.normal_position =
                    helper_fit_rect_into_work_area(wp.normal_position, src_work, ctx.vdd.work);
                wp.show_cmd = SW_SHOWMINIMIZED;
                if SetWindowPlacement(hwnd, &wp) != 0 {
                    ctx.moved += 1;
                }
            }
            return 1;
        }
        let mut rect = Rect::default();
        if GetWindowRect(hwnd, &mut rect) == 0
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return 1;
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon == ctx.vdd.hmonitor {
            return 1;
        }
        let src_work = ctx
            .monitors
            .iter()
            .find(|m| m.hmonitor == hmon)
            .map(|m| m.work)
            .unwrap_or(rect);
        if IsZoomed(hwnd) != 0 {
            let mut wp: WindowPlacement = zeroed();
            wp.length = size_of::<WindowPlacement>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0 {
                wp.normal_position =
                    helper_fit_rect_into_work_area(wp.normal_position, src_work, ctx.vdd.work);
                wp.show_cmd = SW_SHOWNOACTIVATE;
                if SetWindowPlacement(hwnd, &wp) != 0 {
                    wp.show_cmd = SW_SHOWMAXIMIZED;
                    let _ = SetWindowPlacement(hwnd, &wp);
                    ctx.moved += 1;
                }
            }
        } else {
            let target = helper_fit_rect_into_work_area(rect, src_work, ctx.vdd.work);
            if SetWindowPos(
                hwnd,
                0,
                target.left,
                target.top,
                target.right - target.left,
                target.bottom - target.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            ) != 0
            {
                ctx.moved += 1;
            }
        }
        1
    }

    fn relocate_windows_helper_action() -> (u32, String) {
        enable_per_monitor_dpi_awareness();
        let mut monitors: Vec<HelperMonitorInfo> = Vec::new();
        let ok = unsafe {
            EnumDisplayMonitors(
                0,
                null(),
                helper_enum_monitor_proc,
                (&mut monitors as *mut Vec<HelperMonitorInfo>) as isize,
            )
        };
        if ok == 0 {
            return (DISPLAY_ERROR, win_error("EnumDisplayMonitors"));
        }
        let Some(vdd) = monitors.iter().find(|m| m.is_virtual).cloned() else {
            return (DISPLAY_ACTIVE, "moved=0".into());
        };
        if monitors.iter().all(|m| m.is_virtual) {
            return (DISPLAY_ACTIVE, "moved=0".into());
        }
        let mut ctx = HelperRelocateCtx {
            monitors,
            vdd,
            drag_hwnd: helper_dragged_hwnd(),
            moved: 0,
        };
        unsafe {
            let _ = EnumWindows(
                helper_relocate_window_proc,
                (&mut ctx as *mut HelperRelocateCtx) as isize,
            );
        }
        (DISPLAY_ACTIVE, format!("moved={}", ctx.moved))
    }

    fn read_helper_stdout(pipe: &OwnedHandle) -> String {
        let mut out = Vec::new();
        let mut chunk = [0u8; 512];
        while out.len() < MAX_HELPER_STDOUT {
            let to_read = chunk.len().min(MAX_HELPER_STDOUT - out.len()) as u32;
            let mut read = 0u32;
            let ok = unsafe {
                ReadFile(
                    pipe.as_raw_handle(),
                    chunk.as_mut_ptr().cast(),
                    to_read,
                    &mut read,
                    null_mut(),
                )
            };
            if ok == 0 || read == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..read as usize]);
        }
        String::from_utf8_lossy(&out).trim().to_string()
    }

    fn apply_display_action(mode: Mode) -> (u32, String) {
        let deadline = Instant::now() + Duration::from_secs(VDD_ENABLE_WAIT_SECS);
        let mut last_attach_attempt: Option<Instant> = None;
        let mut last_mtt_found = 0usize;
        let mut last_mtt_avail = 0usize;
        let mut last_sdc_code: Option<i32> = None;
        loop {
            let (active, target) = active_displays();
            if active {
                if let Some(name) = target {
                    let result = apply_mode(&name, mode);
                    if result.0 == DISPLAY_ACTIVE {
                        // Brief settle check: Windows' async Event 4107 mode enumeration can
                        // detach a freshly attached MTT1337 path; re-attach if it dropped.
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            thread::sleep(remaining.min(Duration::from_millis(250)));
                            if !active_displays().0 {
                                last_attach_attempt = None;
                                continue;
                            }
                        }
                    }
                    return result;
                }
                if Instant::now() >= deadline {
                    return (
                        DISPLAY_AMBIGUOUS,
                        "MTT1337 shares an active display source".into(),
                    );
                }
            } else if last_attach_attempt
                .is_none_or(|prev| prev.elapsed() >= Duration::from_millis(1000))
            {
                last_attach_attempt = Some(Instant::now());
                let (found, avail, sdc) = try_attach_mtt1337_via_ccd();
                last_mtt_found = found;
                last_mtt_avail = avail;
                if sdc.is_some() {
                    last_sdc_code = sdc;
                }
                if sdc == Some(ERROR_SUCCESS) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        thread::sleep(remaining.min(Duration::from_millis(200)));
                        continue;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return (
                    DISPLAY_TIMEOUT,
                    format!(
                        "qdc_mtt_paths={last_mtt_found}, target_available={last_mtt_avail}, set_display_config={last_sdc_code:?}"
                    ),
                );
            }
            thread::sleep(remaining.min(Duration::from_millis(150)));
        }
    }

    fn apply_mode(name: &[u16; 32], (width, height, refresh_hz): Mode) -> (u32, String) {
        if !wide_string(name).starts_with(r"\\.\DISPLAY") {
            return (DISPLAY_ERROR, "invalid virtual display device name".into());
        }
        let mut mode: DevMode = unsafe { zeroed() };
        mode.size = size_of::<DevMode>() as u16;
        mode.fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        mode.width = width;
        mode.height = height;
        mode.frequency = refresh_hz;
        // Prefer dynamic mode change (flags=0) without writing permanent registry state,
        // and retry briefly if DWM is still completing MTT1337 arrival.
        let mut code = -1;
        for attempt in 0..3 {
            code = unsafe {
                ChangeDisplaySettingsExW(name.as_ptr(), &mut mode, null_mut(), 0, null_mut())
            };
            if code == 0 {
                return (DISPLAY_ACTIVE, String::new());
            }
            if attempt < 2 && code == -1 {
                thread::sleep(Duration::from_millis(250));
            } else {
                break;
            }
        }
        match code {
            0 => (DISPLAY_ACTIVE, String::new()),
            DISP_CHANGE_BADMODE | -1 => {
                // Pick the closest driver-supported mode if the exact request was rejected,
                // and verify the virtual display actually holds a live desktop mode.
                if let Some(mut fallback) = find_closest_supported_mode(name, width, height, refresh_hz) {
                    let fb_w = fallback.width;
                    let fb_h = fallback.height;
                    let fb_hz = fallback.frequency;
                    let fb_code = unsafe {
                        ChangeDisplaySettingsExW(name.as_ptr(), &mut fallback, null_mut(), 0, null_mut())
                    };
                    if fb_code == 0 {
                        return (
                            DISPLAY_ACTIVE,
                            format!(
                                "mode {width}x{height}@{refresh_hz} returned {code}, applied closest {fb_w}x{fb_h}@{fb_hz}"
                            ),
                        );
                    }
                }
                if has_live_desktop_mode(name) {
                    (
                        DISPLAY_ACTIVE,
                        format!("mode {width}x{height}@{refresh_hz} returned {code}, keeping active virtual display mode"),
                    )
                } else {
                    (
                        DISPLAY_ERROR,
                        format!("mode {width}x{height}@{refresh_hz} returned {code} and virtual display has no active mode"),
                    )
                }
            }
            1 => (10, String::new()),
            -6..=-1 => ((11 - code) as u32, String::new()),
            _ => (DISPLAY_ERROR, format!("ChangeDisplaySettingsExW returned {code}")),
        }
    }

    fn has_live_desktop_mode(name: &[u16; 32]) -> bool {
        let mut current: DevMode = unsafe { zeroed() };
        current.size = size_of::<DevMode>() as u16;
        let ok = unsafe { EnumDisplaySettingsExW(name.as_ptr(), ENUM_CURRENT_SETTINGS, &mut current, 0) };
        ok != 0 && current.width > 0 && current.height > 0
    }

    fn find_closest_supported_mode(
        name: &[u16; 32],
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Option<DevMode> {
        let mut best: Option<(u64, DevMode)> = None;
        for index in 0..512u32 {
            let mut candidate: DevMode = unsafe { zeroed() };
            candidate.size = size_of::<DevMode>() as u16;
            let ok = unsafe { EnumDisplaySettingsExW(name.as_ptr(), index, &mut candidate, 0) };
            if ok == 0 {
                break;
            }
            if candidate.width < 640 || candidate.height < 480 {
                continue;
            }
            let exact_res_penalty: u64 =
                if candidate.width == width && candidate.height == height { 0 } else { 1 };
            let dim_diff = (candidate.width as i64 - width as i64).unsigned_abs()
                + (candidate.height as i64 - height as i64).unsigned_abs();
            let hz_diff = (candidate.frequency as i64 - refresh_hz as i64).unsigned_abs();
            let score = (exact_res_penalty << 48) | (dim_diff << 16) | hz_diff.min(0xffff);
            if best.as_ref().is_none_or(|(best_score, _)| score < *best_score) {
                candidate.fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
                best = Some((score, candidate));
            }
        }
        best.map(|(_, m)| m)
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
            Some("snapshot-physical") => DisplayAction::SnapshotPhysical,
            Some("exclude-physical") => {
                let spec = args.next().unwrap_or_else(|| "-".into());
                match CcdBackup::decode_cli(&spec) {
                    Ok(rollback) => DisplayAction::ExcludePhysical(rollback),
                    Err(_) => return DISPLAY_ERROR,
                }
            }
            Some("restore-physical") => {
                let keep_virtual = match args.next().as_deref() {
                    Some("keep") => true,
                    Some("release") => false,
                    _ => return DISPLAY_ERROR,
                };
                let spec = args.next().unwrap_or_else(|| "-".into());
                match CcdBackup::decode_cli(&spec) {
                    Ok(backup) => DisplayAction::RestorePhysical {
                        backup,
                        keep_virtual,
                    },
                    Err(_) => return DISPLAY_ERROR,
                }
            }
            Some("relocate-windows") => DisplayAction::RelocateWindows,
            _ => return DISPLAY_ERROR,
        };
        if args.next().is_some() {
            return DISPLAY_ERROR;
        }
        let (code, output) = action.run();
        if !output.is_empty() {
            let mut line = output.replace(['\r', '\n'], " ");
            if line.len() > MAX_HELPER_STDOUT {
                let mut end = MAX_HELPER_STDOUT;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
            }
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.flush();
        }
        code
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
        pub type HKey = *mut c_void;
        pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
        pub const HKEY_LOCAL_MACHINE: HKey = 0x8000_0002usize as HKey;
        pub const KEY_WRITE: u32 = 0x20006;
        pub const ERROR_SUCCESS: i32 = 0;
        pub const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
        pub const DISP_CHANGE_BADMODE: i32 = -2;
        pub const ENUM_CURRENT_SETTINGS: u32 = u32::MAX;
        pub const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
        pub const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
        pub const QDC_ALL_PATHS: u32 = 0x0000_0001;
        pub const QDC_ONLY_ACTIVE_PATHS: u32 = 0x0000_0002;
        pub const SDC_TOPOLOGY_INTERNAL: u32 = 0x0000_0001;
        pub const SDC_TOPOLOGY_EXTEND: u32 = 0x0000_0004;
        pub const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x0000_0020;
        pub const SDC_APPLY: u32 = 0x0000_0080;
        pub const SDC_ALLOW_CHANGES: u32 = 0x0000_0400;
        pub const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
        pub const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;
        pub const DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME: i32 = 2;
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
        pub const CM_SET_HW_PROF_FLAGS_UI_NOT_OK: u32 = 1;
        pub const CM_PROB_DISABLED: u32 = 22;
        pub const DN_HAS_PROBLEM: u32 = 0x400;
        pub const REG_SZ: u32 = 1;
        pub const REG_MULTI_SZ: u32 = 7;
        pub const DISPLAY_DEVICE_ACTIVE: u32 = 1;
        pub const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
        pub const DM_PELSWIDTH: u32 = 0x0008_0000;
        pub const DM_PELSHEIGHT: u32 = 0x0010_0000;
        pub const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
        pub const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
        pub const TOKEN_DUPLICATE: u32 = 0x0002;
        pub const TOKEN_QUERY: u32 = 0x0008;
        pub const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;
        pub const TOKEN_ADJUST_SESSIONID: u32 = 0x0100;
        pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        pub const SECURITY_IMPERSONATION: u32 = 2;
        pub const TOKEN_PRIMARY: u32 = 1;
        pub const TOKEN_SESSION_ID: u32 = 12;
        pub const GWL_EXSTYLE: i32 = -20;
        pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
        pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
        pub const DWMWA_CLOAKED: u32 = 14;
        pub const MONITOR_DEFAULTTONEAREST: u32 = 2;
        pub const SW_SHOWMINIMIZED: u32 = 2;
        pub const SW_SHOWMAXIMIZED: u32 = 3;
        pub const SW_SHOWNOACTIVATE: u32 = 4;
        pub const SWP_NOZORDER: u32 = 0x0004;
        pub const SWP_NOACTIVATE: u32 = 0x0010;
        pub const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
        pub const GUI_INMOVESIZE: u32 = 0x0002;

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Rect {
            pub left: i32,
            pub top: i32,
            pub right: i32,
            pub bottom: i32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct Point {
            pub x: i32,
            pub y: i32,
        }

        #[repr(C)]
        pub struct MonitorInfoExW {
            pub size: u32,
            pub monitor: Rect,
            pub work: Rect,
            pub flags: u32,
            pub device: [u16; 32],
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct WindowPlacement {
            pub length: u32,
            pub flags: u32,
            pub show_cmd: u32,
            pub min_position: Point,
            pub max_position: Point,
            pub normal_position: Rect,
        }

        #[repr(C)]
        pub struct GuiThreadInfo {
            pub cb_size: u32,
            pub flags: u32,
            pub hwnd_active: isize,
            pub hwnd_focus: isize,
            pub hwnd_capture: isize,
            pub hwnd_menu_owner: isize,
            pub hwnd_move_size: isize,
            pub hwnd_caret: isize,
            pub rc_caret: Rect,
        }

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

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Luid {
            pub low_part: u32,
            pub high_part: i32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct DisplayConfigRational {
            pub numerator: u32,
            pub denominator: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct DisplayConfigPathSourceInfo {
            pub adapter_id: Luid,
            pub id: u32,
            pub mode_info_idx: u32,
            pub status_flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct DisplayConfigPathTargetInfo {
            pub adapter_id: Luid,
            pub id: u32,
            pub mode_info_idx: u32,
            pub output_technology: u32,
            pub rotation: u32,
            pub scaling: u32,
            pub refresh_rate: DisplayConfigRational,
            pub scan_line_ordering: u32,
            pub target_available: i32,
            pub status_flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct DisplayConfigPathInfo {
            pub source_info: DisplayConfigPathSourceInfo,
            pub target_info: DisplayConfigPathTargetInfo,
            pub flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct DisplayConfigModeInfo {
            pub info_type: u32,
            pub id: u32,
            pub adapter_id: Luid,
            pub payload: [u64; 6],
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct DisplayConfigDeviceInfoHeader {
            pub kind: i32,
            pub size: u32,
            pub adapter_id: Luid,
            pub id: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct DisplayConfigTargetDeviceName {
            pub header: DisplayConfigDeviceInfoHeader,
            pub flags: u32,
            pub output_technology: u32,
            pub edid_manufacture_id: u16,
            pub edid_product_code_id: u16,
            pub connector_instance: u32,
            pub monitor_friendly_device_name: [u16; 64],
            pub monitor_device_path: [u16; 128],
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
            pub fn RegCreateKeyExW(
                hkey: HKey,
                subkey: *const u16,
                reserved: u32,
                class: *const u16,
                options: u32,
                sam_desired: u32,
                security_attributes: *const SecurityAttributes,
                result: *mut HKey,
                disposition: *mut u32,
            ) -> i32;
            pub fn RegSetValueExW(
                hkey: HKey,
                value_name: *const u16,
                reserved: u32,
                kind: u32,
                data: *const u8,
                data_len: u32,
            ) -> i32;
            pub fn RegCloseKey(hkey: HKey) -> i32;
            pub fn OpenProcessToken(
                process: Handle,
                desired_access: u32,
                token: *mut Handle,
            ) -> i32;
            pub fn DuplicateTokenEx(
                existing_token: Handle,
                desired_access: u32,
                token_attributes: *const SecurityAttributes,
                impersonation_level: u32,
                token_type: u32,
                new_token: *mut Handle,
            ) -> i32;
            pub fn SetTokenInformation(
                token: Handle,
                token_info_class: u32,
                token_info: *const c_void,
                token_info_length: u32,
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
            pub fn CreatePipe(
                read_pipe: *mut Handle,
                write_pipe: *mut Handle,
                security_attributes: *const SecurityAttributes,
                size: u32,
            ) -> i32;
            pub fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
            pub fn GetCurrentProcess() -> Handle;
            pub fn GetModuleHandleW(module_name: *const u16) -> Handle;
            pub fn GetProcAddress(module: Handle, proc_name: *const i8) -> *const c_void;
        }

        #[link(name = "dwmapi")]
        extern "system" {
            pub fn DwmGetWindowAttribute(
                hwnd: isize,
                attr: u32,
                value: *mut c_void,
                size: u32,
            ) -> i32;
        }

        #[link(name = "user32")]
        extern "system" {
            pub fn EnumDisplayDevicesW(
                adapter: *const u16,
                index: u32,
                device: *mut DisplayDevice,
                flags: u32,
            ) -> i32;
            pub fn EnumDisplaySettingsExW(
                name: *const u16,
                mode_num: u32,
                mode: *mut DevMode,
                flags: u32,
            ) -> i32;
            pub fn ChangeDisplaySettingsExW(
                name: *const u16,
                mode: *mut DevMode,
                hwnd: Handle,
                flags: u32,
                reserved: *mut c_void,
            ) -> i32;
            pub fn GetDisplayConfigBufferSizes(
                flags: u32,
                num_path_array_elements: *mut u32,
                num_mode_info_array_elements: *mut u32,
            ) -> i32;
            pub fn QueryDisplayConfig(
                flags: u32,
                num_path_array_elements: *mut u32,
                path_array: *mut DisplayConfigPathInfo,
                num_mode_info_array_elements: *mut u32,
                mode_info_array: *mut DisplayConfigModeInfo,
                current_topology_id: *mut u32,
            ) -> i32;
            pub fn SetDisplayConfig(
                num_path_array_elements: u32,
                path_array: *const DisplayConfigPathInfo,
                num_mode_info_array_elements: u32,
                mode_info_array: *const DisplayConfigModeInfo,
                flags: u32,
            ) -> i32;
            pub fn DisplayConfigGetDeviceInfo(
                request_packet: *mut DisplayConfigDeviceInfoHeader,
            ) -> i32;
            pub fn SetProcessDPIAware() -> i32;
            pub fn EnumDisplayMonitors(
                hdc: isize,
                clip: *const Rect,
                callback: unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32,
                data: isize,
            ) -> i32;
            pub fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfoExW) -> i32;
            pub fn EnumWindows(
                callback: unsafe extern "system" fn(isize, isize) -> i32,
                lparam: isize,
            ) -> i32;
            pub fn IsWindowVisible(hwnd: isize) -> i32;
            pub fn IsIconic(hwnd: isize) -> i32;
            pub fn IsZoomed(hwnd: isize) -> i32;
            #[cfg_attr(target_pointer_width = "32", link_name = "GetWindowLongW")]
            pub fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
            pub fn GetClassNameW(hwnd: isize, class_name: *mut u16, max_count: i32) -> i32;
            pub fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
            pub fn GetWindowPlacement(hwnd: isize, placement: *mut WindowPlacement) -> i32;
            pub fn SetWindowPlacement(hwnd: isize, placement: *const WindowPlacement) -> i32;
            pub fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
            pub fn SetWindowPos(
                hwnd: isize,
                insert_after: isize,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                flags: u32,
            ) -> i32;
            pub fn GetGUIThreadInfo(id_thread: u32, info: *mut GuiThreadInfo) -> i32;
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
            pub fn CM_Set_HW_Prof_FlagsW(
                device_id: *const u16,
                config: u32,
                value: u32,
                flags: u32,
            ) -> u32;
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
            assert_eq!(size_of::<Luid>(), 8);
            assert_eq!(size_of::<DisplayConfigRational>(), 8);
            assert_eq!(size_of::<DisplayConfigPathSourceInfo>(), 20);
            assert_eq!(size_of::<DisplayConfigPathTargetInfo>(), 48);
            assert_eq!(
                std::mem::offset_of!(DisplayConfigPathTargetInfo, target_available),
                40
            );
            assert_eq!(size_of::<DisplayConfigPathInfo>(), 72);
            assert_eq!(size_of::<DisplayConfigModeInfo>(), 64);
            assert_eq!(std::mem::offset_of!(DisplayConfigModeInfo, payload), 16);
            assert_eq!(size_of::<DisplayConfigDeviceInfoHeader>(), 20);
            assert_eq!(size_of::<DisplayConfigTargetDeviceName>(), 420);
            assert_eq!(
                std::mem::offset_of!(DisplayConfigTargetDeviceName, monitor_friendly_device_name),
                36
            );
            assert_eq!(
                std::mem::offset_of!(DisplayConfigTargetDeviceName, monitor_device_path),
                164
            );
        }

        #[test]
        fn ccd_backup_cli_round_trips_and_rejects_malformed_specs() {
            assert_eq!(CcdBackup::decode_cli("-").unwrap(), None);
            assert_eq!(CcdBackup::decode_cli("").unwrap(), None);
            let backup = CcdBackup {
                paths: vec![
                    SavedCcdPath {
                        adapter_low: 12345,
                        adapter_high: 0,
                        source_id: 0,
                        target_id: 100,
                    },
                    SavedCcdPath {
                        adapter_low: 67890,
                        adapter_high: -1,
                        source_id: 2,
                        target_id: 200,
                    },
                ],
            };
            let encoded = backup.encode_cli();
            assert_eq!(encoded, "12345:0:0:100,67890:-1:2:200");
            assert_eq!(CcdBackup::decode_cli(&encoded).unwrap(), Some(backup));
            assert!(CcdBackup::decode_cli("1:2:3").is_err());
            assert!(CcdBackup::decode_cli("1:2:3:4:5").is_err());
            assert!(CcdBackup::decode_cli("bad:0:0:1").is_err());
        }

        #[test]
        fn mtt_attach_selects_available_target_and_unused_source_id() {
            let gpu = Luid {
                low_part: 10,
                high_part: 0,
            };
            let vdd = Luid {
                low_part: 20,
                high_part: 0,
            };
            let make_path = |adapter: Luid, src: u32, tgt: u32, avail: i32| {
                let mut p = DisplayConfigPathInfo::default();
                p.source_info.adapter_id = adapter;
                p.source_info.id = src;
                p.target_info.adapter_id = adapter;
                p.target_info.id = tgt;
                p.target_info.target_available = avail;
                p
            };
            let active = vec![make_path(gpu, 0, 100, 1)];
            let all = vec![
                make_path(gpu, 0, 100, 1),
                make_path(vdd, 0, 1, 0), // unavailable
                make_path(vdd, 0, 2, 1), // available
            ];
            let attached = build_mtt_attach_paths(&active, &all, &[1, 2]).unwrap();
            assert_eq!(attached.len(), 2);
            assert_eq!(attached[0].target_info.id, 100);
            assert_eq!(attached[1].target_info.adapter_id, vdd);
            assert_eq!(attached[1].target_info.id, 2);
            assert_eq!(attached[1].source_info.id, 0);
            assert_eq!(
                attached[1].source_info.mode_info_idx,
                DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            );
            assert_eq!(
                attached[1].target_info.mode_info_idx,
                DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            );
            assert_ne!(attached[1].flags & DISPLAYCONFIG_PATH_ACTIVE, 0);
        }

        #[test]
        fn restore_paths_match_saved_physical_paths_and_optionally_keep_virtual() {
            let gpu = Luid {
                low_part: 10,
                high_part: 0,
            };
            let vdd = Luid {
                low_part: 20,
                high_part: 0,
            };
            let make_path = |adapter: Luid, src: u32, tgt: u32, avail: i32| {
                let mut p = DisplayConfigPathInfo::default();
                p.source_info.adapter_id = adapter;
                p.source_info.id = src;
                p.target_info.adapter_id = adapter;
                p.target_info.id = tgt;
                p.target_info.target_available = avail;
                p
            };
            let all = vec![
                make_path(gpu, 0, 100, 1),
                make_path(gpu, 1, 200, 1),
                make_path(vdd, 0, 1, 1),
            ];
            let active = vec![make_path(vdd, 0, 1, 1)];
            let backup = CcdBackup {
                paths: vec![
                    SavedCcdPath {
                        adapter_low: 10,
                        adapter_high: 0,
                        source_id: 0,
                        target_id: 100,
                    },
                    SavedCcdPath {
                        adapter_low: 10,
                        adapter_high: 0,
                        source_id: 1,
                        target_id: 200,
                    },
                ],
            };
            let is_mtt = |p: &DisplayConfigPathInfo| p.target_info.adapter_id == vdd;

            let with_virtual = build_restore_paths(&backup, &all, &active, true, is_mtt);
            assert_eq!(with_virtual.len(), 3);
            assert!(with_virtual.iter().any(|p| p.target_info.adapter_id == vdd));
            assert!(with_virtual.iter().any(|p| p.target_info.id == 100));
            assert!(with_virtual.iter().any(|p| p.target_info.id == 200));

            let physical_only = build_restore_paths(&backup, &all, &active, false, is_mtt);
            assert_eq!(physical_only.len(), 2);
            assert!(!physical_only.iter().any(|p| p.target_info.adapter_id == vdd));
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
            // Foreign PID cannot acquire while another owner's lease is active.
            state.lease = Lease::Active {
                lease_id: "test".into(),
                owner_pid: owner.pid,
                mode: (1920, 1080, 60),
                expires_at: Instant::now() + Duration::from_secs(10),
            };
            let foreign_err = state
                .execute(
                    VddRequest::Acquire {
                        lease_id: "new-id".into(),
                        owner_pid: other.pid,
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                        ttl_secs: 25,
                    },
                    &other,
                )
                .unwrap_err();
            assert!(
                foreign_err == "MttVDD is owned by another process"
                    || foreign_err == "another VDD lease is active",
                "unexpected error: {foreign_err}"
            );
        }

        #[test]
        fn relocate_windows_requires_matching_unexpired_lease_and_has_exact_layouts() {
            test_stop_event();
            assert_eq!(size_of::<MonitorInfoExW>(), 104);
            assert_eq!(size_of::<WindowPlacement>(), 44);
            #[cfg(target_pointer_width = "64")]
            assert_eq!(size_of::<GuiThreadInfo>(), 72);

            let mut state = ServiceState::new(true);
            let owner = Client {
                pid: 42,
                session: 1,
            };
            let other = Client {
                pid: 43,
                session: 1,
            };
            assert!(state
                .execute(VddRequest::RelocateWindows { lease_id: "test".into() }, &owner)
                .is_err());
            state.lease = Lease::Active {
                lease_id: "test".into(),
                owner_pid: owner.pid,
                mode: (1920, 1080, 60),
                expires_at: Instant::now() + Duration::from_secs(10),
            };
            assert!(state
                .execute(VddRequest::RelocateWindows { lease_id: "test".into() }, &other)
                .is_err());
            assert!(state
                .execute(VddRequest::RelocateWindows { lease_id: "wrong".into() }, &owner)
                .is_err());
            assert!(state
                .execute(VddRequest::RelocateWindows { lease_id: "test".into() }, &owner)
                .is_ok());

            let src_work = Rect { left: -3840, top: 0, right: 0, bottom: 2112 };
            let dst_work = Rect { left: 0, top: 0, right: 3024, bottom: 1850 };
            assert_eq!(
                helper_fit_rect_into_work_area(
                    Rect { left: -3840, top: 0, right: -1920, bottom: 1213 },
                    src_work,
                    dst_work,
                ),
                Rect { left: 0, top: 0, right: 1920, bottom: 1213 }
            );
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
