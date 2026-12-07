//! The MyDesk Windows service.
//!
//! It runs as LocalSystem in session 0, which cannot see user desktops. Its jobs are:
//! * keep a `mydesk.exe agent` process running as SYSTEM inside the active console
//!   session (restarting it on session switches), so the agent can capture the login
//!   screen and UAC prompts;
//! * generate Ctrl+Alt+Del on request of the agent (`SendSAS` requires a service);
//! * keep a `mydesk.exe tray` process (notification area icon) running as the user
//!   logged on to the active console session.
//!
//! Installation copies the executable to `%ProgramFiles%\MyDesk`, so the service does
//! not depend on where the downloaded exe was started from. Program Files (not a user
//! profile folder) is used because the service runs as SYSTEM: a file that the user can
//! replace would let any program of that user gain SYSTEM rights.

use std::ffi::{OsStr, OsString};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tracing::{error, info, warn};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS,
};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenMutexW, OpenProcessToken, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
    STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::pipe::{create_server, SDDL_SYSTEM_ONLY};
use crate::sas::{check_request, send_sas_direct, SERVICE_PIPE};
use crate::wide;

pub const SERVICE_NAME: &str = "MyDesk";
const DISPLAY_NAME: &str = "MyDesk Remote Desktop";
const DESCRIPTION: &str =
    "Неконтролируемый доступ MyDesk: запускает агент удалённого рабочего стола в активном сеансе.";
const FIREWALL_RULE: &str = "MyDesk";
const SAS_POLICY_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const NO_SESSION: u32 = 0xFFFF_FFFF;
const EXE_NAME: &str = "mydesk.exe";

/// Name of the mutex held by the tray process of a session (it lives in the global
/// namespace so the service in session 0 can see it).
pub fn tray_mutex_name(session: u32) -> String {
    format!("Global\\MyDeskTray-{session}")
}

/// `%ProgramFiles%\MyDesk`.
pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
    PathBuf::from(base).join("MyDesk")
}

/// Where `install` puts the executable the service runs.
pub fn installed_exe() -> PathBuf {
    install_dir().join(EXE_NAME)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Deletes a file now or, if it is in use, at the next reboot.
fn remove_or_schedule(path: &Path) {
    if std::fs::remove_file(path).is_ok() || !path.exists() {
        return;
    }
    let p = wide(&path.display().to_string());
    let r = unsafe {
        MoveFileExW(
            PCWSTR(p.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
    if let Err(e) = r {
        warn!("cannot remove {}: {e}", path.display());
    }
}

/// Copies `source` to [`installed_exe`] (unless it already is that file). A running copy
/// (tray, open window) cannot be overwritten but can be renamed, so it is moved aside.
fn deploy_exe(source: &Path) -> Result<PathBuf> {
    let dir = install_dir();
    let target = installed_exe();
    if same_file(source, &target) {
        return Ok(target);
    }
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("не удалось создать {}", dir.display()))?;
    // Leftovers of previous updates.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().ends_with(".old") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    if target.exists() && std::fs::remove_file(&target).is_err() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let aside = dir.join(format!("{EXE_NAME}.{stamp}.old"));
        std::fs::rename(&target, &aside)
            .with_context(|| format!("файл {} занят", target.display()))?;
        remove_or_schedule(&aside);
    }
    std::fs::copy(source, &target)
        .with_context(|| format!("не удалось скопировать программу в {}", target.display()))?;
    info!("installed {}", target.display());
    Ok(target)
}

fn wait_stopped(service: &windows_service::service::Service) -> Result<()> {
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    Ok(())
}

fn quiet_command(program: &str, args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .status()
}

/// Copies `source` to Program Files, then installs (or updates) and starts the service
/// (requires administrator rights). Returns the path of the installed executable.
pub fn install(source: &Path) -> Result<PathBuf> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("нет доступа к диспетчеру служб (нужны права администратора)")?;
    let access = ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::STOP
        | ServiceAccess::QUERY_STATUS;
    let existing = manager.open_service(SERVICE_NAME, access).ok();
    // The running service and its agent keep the installed exe busy.
    if let Some(s) = &existing {
        wait_stopped(s)?;
    }
    let exe = match deploy_exe(source) {
        Ok(exe) => exe,
        Err(e) => {
            // Keep the previous installation working.
            if let Some(s) = &existing {
                let _ = s.start(&[] as &[&OsStr]);
            }
            return Err(e);
        }
    };
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec![OsString::from("service"), OsString::from("run")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let service = match existing {
        Some(s) => {
            s.change_config(&info)?;
            s
        }
        None => manager.create_service(&info, access)?,
    };
    let _ = service.set_description(DESCRIPTION);

    // Allow direct LAN connections to the agent.
    let exe_s = exe.display().to_string();
    let _ = quiet_command(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={FIREWALL_RULE}"),
        ],
    );
    let _ = quiet_command(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={FIREWALL_RULE}"),
            "dir=in",
            "action=allow",
            &format!("program={exe_s}"),
            "enable=yes",
        ],
    );
    // Allow services to generate Ctrl+Alt+Del (keep an existing setting).
    let has_policy = quiet_command(
        "reg",
        &["query", SAS_POLICY_KEY, "/v", "SoftwareSASGeneration"],
    )
    .is_ok_and(|s| s.success());
    if !has_policy {
        let _ = quiet_command(
            "reg",
            &[
                "add",
                SAS_POLICY_KEY,
                "/v",
                "SoftwareSASGeneration",
                "/t",
                "REG_DWORD",
                "/d",
                "1",
                "/f",
            ],
        );
    }

    let status = service.query_status()?;
    if status.current_state != ServiceState::Running {
        service.start(&[] as &[&OsStr])?;
    }
    info!("service installed");
    Ok(exe)
}

/// Stops and removes the service (requires administrator rights).
pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("нет доступа к диспетчеру служб")?;
    let service = manager.open_service(
        SERVICE_NAME,
        ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS,
    )?;
    wait_stopped(&service)?;
    service.delete()?;
    drop(service);
    let _ = quiet_command(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={FIREWALL_RULE}"),
        ],
    );
    remove_installed_files();
    info!("service removed");
    Ok(())
}

/// Removes `%ProgramFiles%\MyDesk`. Tray icons notice the stopped service and exit
/// within seconds; files still in use (e.g. an open window) go at the next reboot.
fn remove_installed_files() {
    let dir = install_dir();
    if !dir.exists() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let _ = std::fs::remove_file(installed_exe());
        if !installed_exe().exists() || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            remove_or_schedule(&e.path());
        }
    }
    if std::fs::remove_dir(&dir).is_err() {
        let p = wide(&dir.display().to_string());
        let _ = unsafe {
            MoveFileExW(
                PCWSTR(p.as_ptr()),
                PCWSTR::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        };
    }
}

pub fn is_installed() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS))
        .is_ok()
}

/// Whether the service is installed and running (works without administrator rights).
pub fn is_running() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS))
        .and_then(|s| s.query_status())
        .is_ok_and(|st| {
            matches!(
                st.current_state,
                ServiceState::Running | ServiceState::StartPending
            )
        })
}

/// Entry point for `mydesk.exe service run` (called by the SCM).
pub fn run_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)?;
    Ok(())
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service() {
        error!("service failed: {e:#}");
    }
}

fn run_service() -> Result<()> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let handler = move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    let set_state = |state: ServiceState| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        })
    };
    set_state(ServiceState::Running)?;
    info!("service started");

    std::thread::Builder::new()
        .name("mydesk-sas-pipe".into())
        .spawn(sas_pipe_server)?;

    supervise_agent(&stop_rx);

    set_state(ServiceState::Stopped)?;
    info!("service stopped");
    Ok(())
}

fn sas_pipe_server() {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!("sas pipe runtime: {e}");
            return;
        }
    };
    rt.block_on(async {
        let mut first = true;
        loop {
            let mut server = match create_server(SERVICE_PIPE, SDDL_SYSTEM_ONLY, first) {
                Ok(s) => s,
                Err(e) => {
                    error!("cannot create service pipe: {e}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            first = false;
            if server.connect().await.is_err() {
                continue;
            }
            let mut buf = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut buf))
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(0);
            if check_request(&buf[..n]).is_ok() {
                match send_sas_direct() {
                    Ok(()) => info!("Ctrl+Alt+Del sent"),
                    Err(e) => warn!("SendSAS failed: {e:#}"),
                }
            }
        }
    });
}

struct Agent {
    process: HANDLE,
    session: u32,
}

impl Agent {
    fn running(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
    }

    fn kill(self) {
        unsafe {
            let _ = TerminateProcess(self.process, 0);
            let _ = CloseHandle(self.process);
        }
    }
}

fn supervise_agent(stop: &mpsc::Receiver<()>) {
    let mut agent: Option<Agent> = None;
    let mut next_attempt = Instant::now();
    let mut next_tray_check = Instant::now();
    loop {
        if stop.recv_timeout(Duration::from_secs(1)).is_ok() {
            break;
        }
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session != NO_SESSION && Instant::now() >= next_tray_check {
            next_tray_check = Instant::now() + Duration::from_secs(10);
            ensure_tray(session);
        }
        if let Some(a) = &agent {
            if a.session == session && a.running() {
                continue;
            }
            info!(old = a.session, new = session, "restarting agent");
        }
        if let Some(a) = agent.take() {
            a.kill();
        }
        if session == NO_SESSION || Instant::now() < next_attempt {
            continue;
        }
        match spawn_agent(session) {
            Ok(process) => {
                info!(session, "agent started");
                agent = Some(Agent { process, session });
            }
            Err(e) => {
                warn!(session, "cannot start agent: {e:#}");
                next_attempt = Instant::now() + Duration::from_secs(5);
            }
        }
    }
    if let Some(a) = agent.take() {
        a.kill();
    }
}

fn tray_running(session: u32) -> bool {
    let name = wide(&tray_mutex_name(session));
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

/// Starts the tray icon process for the user of `session` unless it is running or nobody
/// is logged on (login screen).
fn ensure_tray(session: u32) {
    if tray_running(session) {
        return;
    }
    let mut token = HANDLE::default();
    if unsafe { WTSQueryUserToken(session, &mut token) }.is_err() {
        return;
    }
    match spawn_as_user(token) {
        Ok(()) => info!(session, "tray started"),
        Err(e) => warn!(session, "cannot start tray: {e:#}"),
    }
    unsafe {
        let _ = CloseHandle(token);
    }
}

/// Starts `mydesk.exe tray` with the user's token and environment.
fn spawn_as_user(token: HANDLE) -> Result<()> {
    let exe = std::env::current_exe()?;
    unsafe {
        let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, token, false)?;
        let mut desktop = wide("winsta0\\default");
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let mut cmd = wide(&format!("\"{}\" tray", exe.display()));
        let r = CreateProcessAsUserW(
            token,
            PCWSTR::null(),
            PWSTR(cmd.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            Some(env),
            PCWSTR::null(),
            &si,
            &mut pi,
        );
        let _ = DestroyEnvironmentBlock(env);
        r?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

/// Starts `mydesk.exe agent` as SYSTEM in `session`.
fn spawn_agent(session: u32) -> Result<HANDLE> {
    let exe = std::env::current_exe()?;
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token)?;
        let mut primary = HANDLE::default();
        let dup = DuplicateTokenEx(
            token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut primary,
        );
        let _ = CloseHandle(token);
        dup?;
        let result = (|| -> Result<HANDLE> {
            SetTokenInformation(
                primary,
                TokenSessionId,
                &session as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            )?;
            let mut desktop = wide("winsta0\\default");
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let mut cmd = wide(&format!("\"{}\" agent", exe.display()));
            CreateProcessAsUserW(
                primary,
                PCWSTR::null(),
                PWSTR(cmd.as_mut_ptr()),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        })();
        let _ = CloseHandle(primary);
        result
    }
}
