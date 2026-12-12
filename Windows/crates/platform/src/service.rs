//! The input service: starts the input helper ([`crate::helper`]) as the
//! system account, in the session of the app that asks for it.
//!
//! The installer installs it (`kvmbridge.exe --register-helper`, with admin
//! rights): a Windows service, "KVM Bridge input service", started with
//! Windows, running `kvmbridge.exe --service`. It waits on a pipe that the
//! signed-in users may open. The app sends the name of its own pipe; the
//! service checks that the app is the same exe as the service (KVM Bridge
//! as installed), and starts `kvmbridge.exe --input-helper <pipe> <app pid>`
//! in the app's session, on its desktop. The helper only talks to that app.
//!
//! The uninstaller stops and removes it (`--unregister-helpers`); stopping
//! it also stops the helpers it started, so the exe can be replaced.

use crate::helper::{peer_pid, process_exe, read_frame, same_file, secure_pipe, write_frame, PIPE_PREFIX};
use serde::{Deserialize, Serialize};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::sync::Notify;
use windows::core::{w, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID, WAIT_OBJECT_0};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LookupPrivilegeValueW, SecurityIdentification, SetTokenInformation,
    TokenPrimary, TokenSessionId, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ALL_ACCESS, TOKEN_PRIVILEGES,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_INFORMATION, STARTUPINFOW,
};

const NAME: PCWSTR = w!("KVMBridgeInput");
const DISPLAY: PCWSTR = w!("KVM Bridge input service");
const DESCRIPTION: &str = "Starts KVM Bridge's keyboard and mouse helper, so another computer can also use windows of programs running as administrator, the UAC prompt and the lock screen. Installed and removed with KVM Bridge.";
/// The service's pipe (not under the helper's pipe names).
const PIPE: &str = r"\\.\pipe\kvmbridge-service";
/// The system may do anything; signed-in users (also over Remote Desktop)
/// may read and write.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;IU)";
const ANSWER_WAIT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
struct Request {
    pipe: String,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    error: Option<String>,
}

// ---------------------------------------------------------------- the app

/// Asks the service for a helper that connects to `pipe`.
pub(crate) async fn ask(pipe: String) -> Result<(), String> {
    let mut tries = 0;
    let mut client = loop {
        match ClientOptions::new().open(PIPE) {
            Ok(c) => break c,
            // All instances busy (another app is asking right now).
            Err(e) if e.raw_os_error() == Some(231) && tries < 40 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) if e.raw_os_error() == Some(2) => {
                return Err("the input service is not installed (the installer sets it up)".into())
            }
            Err(e) => return Err(format!("cannot reach the input service: {e}")),
        }
    };
    write_frame(&mut client, &Request { pipe }).await.map_err(|e| format!("cannot reach the input service: {e}"))?;
    match tokio::time::timeout(ANSWER_WAIT, read_frame::<_, Reply>(&mut client)).await {
        Ok(Some(Reply { error: None })) => Ok(()),
        Ok(Some(Reply { error: Some(e) })) => Err(e),
        _ => Err("the input service did not answer".into()),
    }
}

// ---------------------------------------------------------------- install

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn is(e: &windows::core::Error, win32: u32) -> bool {
    e.code() == HRESULT::from_win32(win32)
}

const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Installs (or updates) the service for `exe`, and starts it.
pub fn install(exe: &Path) -> Result<(), String> {
    let bin = wide(&format!("\"{}\" --service", exe.display()));
    let bin = PCWSTR(bin.as_ptr());
    unsafe {
        let scm = Sc(OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS).map_err(|e| e.to_string())?);
        let service = match OpenServiceW(scm.0, NAME, SERVICE_ALL_ACCESS) {
            Ok(s) => {
                let s = Sc(s);
                stop(&s);
                ChangeServiceConfigW(
                    s.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    bin,
                    None,
                    None,
                    None,
                    None,
                    None,
                    DISPLAY,
                )
                .map_err(|e| e.to_string())?;
                s
            }
            Err(_) => Sc(CreateServiceW(
                scm.0,
                NAME,
                DISPLAY,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin,
                None,
                None,
                None,
                None, // the system account
                None,
            )
            .map_err(|e| e.to_string())?),
        };
        let mut text = wide(DESCRIPTION);
        let description = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(text.as_mut_ptr()) };
        let _ = ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&description as *const SERVICE_DESCRIPTIONW).cast()));
        // Started again if it ever stops by itself.
        let mut actions = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 2000 }; 3];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 3600,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let _ = ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&failure as *const SERVICE_FAILURE_ACTIONSW).cast()));
        match StartServiceW(service.0, None) {
            Ok(()) => Ok(()),
            Err(e) if is(&e, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Stops the service, waiting up to 10 seconds.
fn stop(service: &Sc) {
    unsafe {
        let mut status = SERVICE_STATUS::default();
        if let Err(e) = ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) {
            if is(&e, ERROR_SERVICE_NOT_ACTIVE) {
                return;
            }
        }
        for _ in 0..100 {
            if QueryServiceStatus(service.0, &mut status).is_err() || status.dwCurrentState == SERVICE_STOPPED {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Stops and removes the service (fine if it is not there).
pub fn uninstall() -> Result<(), String> {
    unsafe {
        let scm = Sc(OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS).map_err(|e| e.to_string())?);
        let service = match OpenServiceW(scm.0, NAME, SERVICE_ALL_ACCESS) {
            Ok(s) => Sc(s),
            Err(e) if is(&e, ERROR_SERVICE_DOES_NOT_EXIST) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        stop(&service);
        DeleteService(service.0).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------- the service

static STATUS: OnceLock<usize> = OnceLock::new();
static STOP: OnceLock<Notify> = OnceLock::new();
/// The helpers this service started (process handles).
static CHILDREN: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// `kvmbridge.exe --service`, started by Windows.
pub fn run() -> i32 {
    let mut name = wide("KVMBridgeInput");
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

fn set_state(state: SERVICE_STATUS_CURRENT_STATE) {
    let Some(&handle) = STATUS.get() else { return };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED { 0 } else { 5000 },
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(handle as *mut _), &status);
    }
}

unsafe extern "system" fn handler(control: u32, _kind: u32, _data: *mut core::ffi::c_void, _context: *mut core::ffi::c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            set_state(SERVICE_STOP_PENDING);
            STOP.get_or_init(Notify::new).notify_one();
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(handler), None) }) else { return };
    let _ = STATUS.set(handle.0 as usize);
    set_state(SERVICE_START_PENDING);
    if let Ok(rt) = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        set_state(SERVICE_RUNNING);
        rt.block_on(serve());
    }
    // The helpers go with the service (so the exe can be replaced); the app
    // takes its keyboard and mouse back.
    for h in CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        unsafe {
            let _ = TerminateProcess(HANDLE(h as *mut _), 0);
            let _ = CloseHandle(HANDLE(h as *mut _));
        }
    }
    set_state(SERVICE_STOPPED);
}

async fn serve() {
    let stop = STOP.get_or_init(Notify::new);
    let mut first = true;
    loop {
        let server = match secure_pipe(PIPE, PIPE_SDDL, first, None) {
            Ok(s) => s,
            Err(_) => {
                // Another program has the pipe, or Windows refused: try again.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                    _ = stop.notified() => return,
                }
            }
        };
        first = false;
        tokio::select! {
            r = server.connect() => {
                if r.is_ok() {
                    tokio::spawn(answer(server));
                }
            }
            _ = stop.notified() => return,
        }
    }
}

async fn answer(mut pipe: NamedPipeServer) {
    let result = match tokio::time::timeout(ANSWER_WAIT, read_frame::<_, Request>(&mut pipe)).await {
        Ok(Some(r)) => start_helper(HANDLE(pipe.as_raw_handle()), &r.pipe),
        _ => Err("the input service got no request".into()),
    };
    if write_frame(&mut pipe, &Reply { error: result.err() }).await.is_ok() {
        // Until the app has read the answer and closed its end.
        let mut rest = [0u8; 1];
        let _ = tokio::time::timeout(ANSWER_WAIT, tokio::io::AsyncReadExt::read(&mut pipe, &mut rest)).await;
    }
}

fn valid_pipe(p: &str) -> bool {
    p.strip_prefix(PIPE_PREFIX)
        .is_some_and(|rest| !rest.is_empty() && rest.len() <= 64 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

fn start_helper(client: HANDLE, pipe: &str) -> Result<(), String> {
    if !valid_pipe(pipe) {
        return Err("the input service got a bad pipe name".into());
    }
    let pid = peer_pid(client, false).ok_or("the input service cannot tell which program asked")?;
    let me = std::env::current_exe().map_err(|e| format!("the input service cannot find itself: {e}"))?;
    match process_exe(pid) {
        Some(app) if same_file(&app, &me) => {}
        Some(app) => {
            return Err(format!(
                "the input service only starts the helper for KVM Bridge as installed ({}), not {}",
                me.display(),
                app.display()
            ))
        }
        None => return Err("the input service cannot tell which program asked".into()),
    }
    let mut session = 0u32;
    unsafe { ProcessIdToSessionId(pid, &mut session) }.map_err(|e| format!("the input service cannot find the app's session: {e}"))?;
    let child = launch(&me, &format!("\"{}\" --input-helper {pipe} {pid}", me.display()), session)
        .map_err(|e| format!("the input service cannot start the helper: {e}"))?;
    let mut children = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    children.retain(|&h| unsafe {
        let done = WaitForSingleObject(HANDLE(h as *mut _), 0) == WAIT_OBJECT_0;
        if done {
            let _ = CloseHandle(HANDLE(h as *mut _));
        }
        !done
    });
    children.push(child.0 as usize);
    Ok(())
}

fn enable_privilege(token: HANDLE, name: PCWSTR) {
    unsafe {
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, name, &mut luid).is_err() {
            return;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
    }
}

/// Starts `command` as the system account in `session`, on its desktop.
fn launch(exe: &Path, command: &str, session: u32) -> windows::core::Result<HANDLE> {
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
        enable_privilege(own, w!("SeTcbPrivilege"));
        enable_privilege(own, w!("SeAssignPrimaryTokenPrivilege"));
        enable_privilege(own, w!("SeIncreaseQuotaPrivilege"));
        let mut token = HANDLE::default();
        let dup = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut token);
        let _ = CloseHandle(own);
        dup?;
        let result = (|| {
            SetTokenInformation(token, TokenSessionId, (&session as *const u32).cast(), 4)?;
            let mut desktop = wide(r"winsta0\default");
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let app = wide(&exe.to_string_lossy());
            let mut line = wide(command);
            CreateProcessAsUserW(
                Some(token),
                PCWSTR(app.as_ptr()),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                None,
                &si,
                &mut pi,
            )?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        })();
        let _ = CloseHandle(token);
        result
    }
}
