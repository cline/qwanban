use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::windows_event_log;
use crate::windows_event_log::service_log;
use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{
    DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_CALL_NOT_IMPLEMENTED,
    ERROR_GEN_FAILURE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
    LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Security::{
    DuplicateTokenEx, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SecurityIdentification,
    SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeClientSessionId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Services::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
    GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken, PROCESS_DUP_HANDLE,
    PROCESS_INFORMATION, ResetEvent, STARTUPINFOW, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::core::{Owned, PCWSTR, PWSTR, w};

pub const SERVICE_NAME: PCWSTR = w!("Qbt");
const PIPE_NAME: &str = r"\\.\pipe\qbt-v1";
const PIPE_ACL: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GR;;;IU)");
const WORKER_PIPE_ACL: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;OW)");
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_REPORT_BYTES: u64 = 1024;
const VERSION: u32 = 1;

static NEXT_WORKER_PIPE_ID: AtomicU64 = AtomicU64::new(1);

// SCM can call the handler on another thread until the dispatcher returns.
static STOP: OnceLock<CancellationToken> = OnceLock::new();
static RESULT: OnceLock<anyhow::Result<()>> = OnceLock::new();

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Status {
    pub(crate) version: u32,
    pub(crate) service_pid: u32,
    pub(crate) system_uptime_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) worker_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) worker_pipe_handle: Option<usize>,
}

impl Status {
    fn sample(worker_pid: Option<u32>, worker_pipe_handle: Option<usize>) -> Self {
        Self {
            version: VERSION,
            service_pid: std::process::id(),
            system_uptime_ms: unsafe { GetTickCount64() },
            worker_pid,
            worker_pipe_handle,
        }
    }
}

pub(crate) fn dispatch() -> anyhow::Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(SERVICE_NAME.0.cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .context("qbt service must be started by the Windows Service Control Manager")?;
    match RESULT.get() {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => anyhow::bail!("{error:#}"),
        None => anyhow::bail!("service dispatcher exited without a service result"),
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    windows_event_log::install_panic_hook();
    service_log!(Info, "version {}", env!("CARGO_PKG_VERSION"));
    let _ = RESULT.set(run_service());
}

unsafe extern "system" fn control_handler(
    control: u32,
    _: u32,
    _: *mut c_void,
    _: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(stop) = STOP.get() {
                stop.cancel();
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

fn report_scm(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    exit_code: u32,
) -> anyhow::Result<()> {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: exit_code,
        dwCheckPoint: u32::from(pending),
        dwWaitHint: if pending {
            IO_TIMEOUT.as_millis() as u32
        } else {
            0
        },
        ..Default::default()
    };
    unsafe { SetServiceStatus(handle, &status) }.context("reporting status to SCM")
}

fn run_service() -> anyhow::Result<()> {
    let stop = STOP.get_or_init(CancellationToken::new);
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(SERVICE_NAME, Some(control_handler), None) }
            .context("registering the SCM control handler")
            .inspect_err(|error| service_log!(Error, "{error:#}"))?;
    // Keep unwinding inside Rust. The panic hook records the details before
    // the service reports failure to SCM.
    let run = std::panic::catch_unwind(|| {
        report_scm(handle, SERVICE_START_PENDING, 0)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let acl = PipeAcl::new(PIPE_ACL)?;
            let worker_acl = PipeAcl::new(WORKER_PIPE_ACL)?;
            let listener = bind_pipe(PIPE_NAME, &acl, true).context("binding status pipe")?;
            report_scm(handle, SERVICE_RUNNING, 0)?;
            service_log!(
                Ready,
                "Listening on {PIPE_NAME} (PID {})",
                std::process::id()
            );
            let serving = serve_with_spawner(
                PIPE_NAME,
                &acl,
                listener,
                stop,
                Some((&worker_acl, spawn_session_worker)),
            )
            .await;
            serving.and(report_scm(handle, SERVICE_STOP_PENDING, 0))
        })
    });
    let result = match run {
        Ok(Ok(())) => {
            service_log!(Stopped, "Status service stopped");
            Ok(())
        }
        Ok(Err(error)) => {
            service_log!(Error, "Status service failed: {error:#}");
            Err(error)
        }
        Err(_) => Err(anyhow::anyhow!(
            "status service panicked; see the Application log"
        )),
    };
    let exit_code = if result.is_ok() {
        0
    } else {
        ERROR_GEN_FAILURE.0
    };
    let stopped = report_scm(handle, SERVICE_STOPPED, exit_code);
    result.and(stopped)
}

struct PipeAcl(PSECURITY_DESCRIPTOR);

impl PipeAcl {
    fn new(sddl: PCWSTR) -> anyhow::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context("building the status pipe ACL")?;
        Ok(Self(descriptor))
    }
}

impl Drop for PipeAcl {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn bind_pipe(name: &str, acl: &PipeAcl, first: bool) -> io::Result<NamedPipeServer> {
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: acl.0.0,
        bInheritHandle: false.into(),
    };
    // The descriptor and attributes remain live for the synchronous create call.
    unsafe {
        ServerOptions::new()
            .access_inbound(false)
            .reject_remote_clients(true)
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(name, (&raw mut attrs).cast())
    }
}

struct EnvironmentBlock(*mut c_void);

impl EnvironmentBlock {
    unsafe fn create(token: HANDLE) -> anyhow::Result<Self> {
        let mut block: *mut c_void = std::ptr::null_mut();
        unsafe { CreateEnvironmentBlock(&mut block, Some(token), false) }
            .context("creating environment block")?;
        Ok(Self(block))
    }
}

impl Drop for EnvironmentBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

struct TrackedWorker {
    pid: u32,
    process: Owned<HANDLE>,
}

#[derive(Default)]
struct WorkerTracker {
    workers: Vec<TrackedWorker>,
}

impl WorkerTracker {
    fn track(&mut self, pid: u32, process: Owned<HANDLE>) {
        self.reap_exited();
        self.workers.push(TrackedWorker { pid, process });
    }

    fn reap_exited(&mut self) {
        self.workers
            .retain(|worker| unsafe { WaitForSingleObject(*worker.process, 0) != WAIT_OBJECT_0 });
    }

    fn shutdown_all(&mut self) {
        for worker in self.workers.drain(..) {
            terminate_worker(worker.pid, *worker.process);
        }
    }
}

impl Drop for WorkerTracker {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn terminate_worker(pid: u32, process: HANDLE) {
    unsafe {
        if WaitForSingleObject(process, 0) != WAIT_OBJECT_0 {
            service_log!(Info, "terminating worker process (pid={pid})");
            let _ = TerminateProcess(process, 1);
            let _ = WaitForSingleObject(process, 1000);
        }
    }
}

type WorkerSpawnFn = fn(u32, &str, &str) -> anyhow::Result<(u32, Owned<HANDLE>)>;

#[cfg(test)]
async fn serve(
    name: &str,
    acl: &PipeAcl,
    listener: NamedPipeServer,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    serve_with_spawner(name, acl, listener, stop, None).await
}

async fn serve_with_spawner(
    name: &str,
    acl: &PipeAcl,
    mut listener: NamedPipeServer,
    stop: &CancellationToken,
    worker_spawner: Option<(&PipeAcl, WorkerSpawnFn)>,
) -> anyhow::Result<()> {
    let mut tracker = WorkerTracker::default();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                tracker.shutdown_all();
                return Ok(());
            }
            connected = listener.connect() => connected.context("accepting a status client")?,
        }
        // Hold an instance of the pipe name throughout the service lifetime.
        let next = bind_pipe(name, acl, false).context("replacing the status listener")?;
        let mut client = std::mem::replace(&mut listener, next);

        let mut spawned_worker = None;
        if let Some((worker_acl, spawn_fn)) = worker_spawner {
            match establish_worker_channel(&client, worker_acl, spawn_fn) {
                Ok(handoff) => {
                    tracker.track(handoff.worker_pid, handoff.worker_process);
                    spawned_worker = Some((
                        handoff.worker_pid,
                        handoff.client_pipe_handle,
                        handoff.client_process,
                    ));
                }
                Err(error) => {
                    service_log!(Error, "failed to establish worker channel: {error:#}");
                }
            }
        }

        let (worker_pid, worker_pipe_handle) = match &spawned_worker {
            Some((pid, handle, _)) => (Some(*pid), Some(handle.0 as usize)),
            None => (None, None),
        };
        let mut report = serde_json::to_vec(&Status::sample(worker_pid, worker_pipe_handle))?;
        report.push(b'\n');

        let write_ok = tokio::select! {
            biased;
            _ = stop.cancelled() => false,
            res = tokio::time::timeout(IO_TIMEOUT, client.write_all(&report)) => {
                 matches!(res, Ok(Ok(())))
            }
        };

        if !write_ok && let Some((_, client_pipe_handle, client_process)) = spawned_worker {
            close_remote_handle(*client_process, client_pipe_handle);
        }

        if stop.is_cancelled() {
            tracker.shutdown_all();
            return Ok(());
        }
    }
}

struct WorkerHandoff {
    worker_pid: u32,
    worker_process: Owned<HANDLE>,
    client_pipe_handle: HANDLE,
    client_process: Owned<HANDLE>,
}

fn establish_worker_channel(
    client: &NamedPipeServer,
    worker_acl: &PipeAcl,
    spawn_fn: WorkerSpawnFn,
) -> anyhow::Result<WorkerHandoff> {
    let client_raw = HANDLE(client.as_raw_handle());
    let mut client_session_id: u32 = 0;
    let mut client_pid: u32 = 0;
    unsafe {
        GetNamedPipeClientSessionId(client_raw, &mut client_session_id)
            .context("getting client session id")?;
        GetNamedPipeClientProcessId(client_raw, &mut client_pid)
            .context("getting client process id")?;
    }

    let pipe_name = next_worker_pipe_name();
    let nonce = generate_nonce()?;
    let worker_pipe = create_raw_worker_pipe(&pipe_name, worker_acl)?;

    let (worker_pid, worker_process) = spawn_fn(client_session_id, &pipe_name, &nonce)?;

    if let Err(error) = wait_for_worker_handshake(
        *worker_pipe,
        *worker_process,
        worker_pid,
        &nonce,
        IO_TIMEOUT,
    ) {
        terminate_worker(worker_pid, *worker_process);
        return Err(error);
    }

    let client_process = unsafe {
        Owned::new(
            OpenProcess(PROCESS_DUP_HANDLE, false, client_pid)
                .context("opening client process for DuplicateHandle")?,
        )
    };
    let mut client_pipe_handle = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            *worker_pipe,
            *client_process,
            &mut client_pipe_handle,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .context("duplicating worker pipe handle into client process")?;
    }
    // Drop the service's copy of the worker pipe handle so only the client and
    // worker hold handles to the pipe instance.
    drop(worker_pipe);

    Ok(WorkerHandoff {
        worker_pid,
        worker_process,
        client_pipe_handle,
        client_process,
    })
}

fn close_remote_handle(process: HANDLE, remote_handle: HANDLE) {
    unsafe {
        let _ = DuplicateHandle(
            process,
            remote_handle,
            HANDLE::default(),
            std::ptr::null_mut(),
            0,
            false,
            DUPLICATE_CLOSE_SOURCE,
        );
    }
}

fn next_worker_pipe_name() -> String {
    let id = NEXT_WORKER_PIPE_ID.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\qbt-worker-{}-{id}", std::process::id())
}

fn generate_nonce() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    unsafe {
        BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
            .ok()
            .context("generating worker nonce")?;
    }
    let mut nonce = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut nonce, "{byte:02x}");
    }
    Ok(nonce)
}

fn create_raw_worker_pipe(name: &str, acl: &PipeAcl) -> anyhow::Result<Owned<HANDLE>> {
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: acl.0.0,
        bInheritHandle: false.into(),
    };
    let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 * 1024,
            64 * 1024,
            0,
            Some(&raw const attrs),
        )
    };
    if handle.is_invalid() {
        return Err(windows::core::Error::from_thread()).context("creating worker named pipe");
    }
    Ok(unsafe { Owned::new(handle) })
}

fn spawn_session_worker(
    client_session_id: u32,
    pipe_name: &str,
    nonce: &str,
) -> anyhow::Result<(u32, Owned<HANDLE>)> {
    unsafe {
        let mut self_token = Owned::new(HANDLE::default());
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut *self_token,
        )
        .context("opening service process token")?;

        let mut session_adjusted_token = Owned::new(HANDLE::default());
        DuplicateTokenEx(
            *self_token,
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_SESSIONID
                | TOKEN_ADJUST_DEFAULT,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut *session_adjusted_token,
        )
        .context("duplicating service process token")?;

        SetTokenInformation(
            *session_adjusted_token,
            TokenSessionId,
            (&raw const client_session_id).cast(),
            size_of::<u32>() as u32,
        )
        .context("setting token session")?;

        let env_block = EnvironmentBlock::create(*session_adjusted_token)?;

        let mut desktop: Vec<u16> = w!("winsta0\\winlogon").as_wide().to_vec();
        desktop.push(0);

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };

        let binary_path = std::env::current_exe().context("getting current executable path")?;
        let binary_path = binary_path
            .to_str()
            .context("executable path is not valid UTF-8")?;
        let app_wide: Vec<u16> = binary_path
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut cmd_wide: Vec<u16> =
            format!("\"{binary_path}\" worker \"{pipe_name}\" \"{nonce}\"\0")
                .encode_utf16()
                .collect();
        let mut process_info = PROCESS_INFORMATION::default();

        service_log!(Info, "creating process: {binary_path}");
        let spawn_res = CreateProcessAsUserW(
            Some(*session_adjusted_token),
            PCWSTR(app_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
            Some(env_block.0),
            None,
            &si,
            &mut process_info,
        );
        service_log!(
            Info,
            "created process: {:?} (pid={})",
            spawn_res,
            process_info.dwProcessId
        );
        spawn_res.context("spawning worker process via CreateProcessAsUserW")?;

        let proc_handle = Owned::new(process_info.hProcess);
        let _thread_handle = Owned::new(process_info.hThread);
        Ok((process_info.dwProcessId, proc_handle))
    }
}

fn wait_for_worker_handshake(
    pipe: HANDLE,
    worker_process: HANDLE,
    worker_pid: u32,
    expected_nonce: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    unsafe {
        let event = Owned::new(
            CreateEventW(None, true, false, None).context("creating handshake overlapped event")?,
        );

        let mut connect_ov = OVERLAPPED {
            hEvent: *event,
            ..Default::default()
        };
        match ConnectNamedPipe(pipe, Some(&mut connect_ov)) {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                wait_overlapped(
                    pipe,
                    &connect_ov,
                    *event,
                    worker_process,
                    worker_pid,
                    deadline,
                    "connecting worker named pipe",
                )?;
            }
            Err(error) => return Err(error).context("connecting worker named pipe"),
        }

        let expected = format!("{expected_nonce}\n");
        let mut received = vec![0u8; expected.len()];
        let mut offset = 0usize;
        while offset < received.len() {
            ResetEvent(*event).context("resetting handshake event")?;
            let mut read_ov = OVERLAPPED {
                hEvent: *event,
                ..Default::default()
            };
            let mut bytes_read = 0u32;
            match ReadFile(
                pipe,
                Some(&mut received[offset..]),
                Some(&mut bytes_read),
                Some(&mut read_ov),
            ) {
                Ok(()) => {}
                Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                    bytes_read = wait_overlapped(
                        pipe,
                        &read_ov,
                        *event,
                        worker_process,
                        worker_pid,
                        deadline,
                        "reading worker nonce",
                    )?;
                }
                Err(error) => return Err(error).context("reading worker nonce"),
            }
            ensure!(
                bytes_read > 0,
                "worker closed pipe before completing nonce handshake"
            );
            offset += bytes_read as usize;
        }

        ensure!(
            constant_time_eq(&received, expected.as_bytes()),
            "worker pipe authentication failed: nonce mismatch"
        );
        Ok(())
    }
}

unsafe fn wait_overlapped(
    pipe: HANDLE,
    ov: &OVERLAPPED,
    event: HANDLE,
    worker_process: HANDLE,
    worker_pid: u32,
    deadline: Instant,
    context_msg: &'static str,
) -> anyhow::Result<u32> {
    let remaining_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u32::MAX as u128) as u32;
    let handles = [event, worker_process];
    let wait_res = unsafe { WaitForMultipleObjects(&handles, false, remaining_ms) };
    if wait_res == WAIT_OBJECT_0 {
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(pipe, ov, &mut transferred, false) }.context(context_msg)?;
        return Ok(transferred);
    }

    // Cancel pending overlapped I/O and wait for the kernel to release `ov`
    // before the stack frame returns.
    unsafe {
        let _ = CancelIoEx(pipe, Some(ov));
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(pipe, ov, &mut transferred, true);
    }

    if wait_res.0 == WAIT_OBJECT_0.0 + 1 {
        let mut exit_code = 0u32;
        let _ = unsafe { GetExitCodeProcess(worker_process, &mut exit_code) };
        service_log!(
            Error,
            "worker process (pid={worker_pid}) exited during handshake with code 0x{exit_code:08X}"
        );
        bail!(
            "worker process (pid={worker_pid}) exited during handshake with code 0x{exit_code:08X}"
        );
    }
    if wait_res == WAIT_TIMEOUT {
        bail!("timed out while {context_msg}");
    }
    Err(windows::core::Error::from_thread()).context(context_msg)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) async fn connect_default_service() -> anyhow::Result<(Status, Option<Owned<HANDLE>>)> {
    connect_service(PIPE_NAME).await
}

async fn connect_service(name: &str) -> anyhow::Result<(Status, Option<Owned<HANDLE>>)> {
    // A busy open and the eventual report read share one timeout.
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut options = ClientOptions::new();
        options.write(false);
        let pipe = loop {
            match options.open(name) {
                Ok(pipe) => break pipe,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                    tokio::time::sleep(BUSY_RETRY_DELAY).await;
                }
                Err(error) => return Err(error.into()),
            }
        };
        let mut line = String::new();
        BufReader::new(pipe.take(MAX_REPORT_BYTES))
            .read_line(&mut line)
            .await?;
        ensure!(line.ends_with('\n'), "incomplete status report");
        let status: Status = serde_json::from_str(&line)?;
        ensure!(
            status.version == VERSION,
            "unsupported status report version"
        );
        // Return the raw duplicated HANDLE without binding it to the caller's
        // Tokio IOCP so WorkerClient can bind it to its own dedicated runtime.
        let worker_pipe = status
            .worker_pipe_handle
            .map(|raw| unsafe { Owned::new(HANDLE(raw as *mut c_void)) });
        Ok((status, worker_pipe))
    })
    .await
    .context("timed out reading the status pipe")?
}

#[cfg(test)]
async fn read_status(name: &str) -> anyhow::Result<Status> {
    let (status, _worker_pipe) = connect_service(name).await?;
    Ok(status)
}

pub(crate) async fn print_status() -> anyhow::Result<()> {
    let (status, worker_pipe) = connect_service(PIPE_NAME)
        .await
        .context("reading qbt service status")?;
    println!("{}", serde_json::to_string(&status)?);
    if let Some(worker_pipe) = worker_pipe {
        let raw = std::mem::ManuallyDrop::new(worker_pipe).0;
        let server = unsafe { NamedPipeServer::from_raw_handle(raw) }
            .context("wrapping duplicated worker pipe handle in Tokio")?;
        let mut reader = BufReader::new(server);
        let mut line = String::new();
        loop {
            line.clear();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                read_res = reader.read_line(&mut line) => {
                    match read_res {
                        Ok(0) => break,
                        Ok(_) => print!("{line}"),
                        Err(error) => return Err(error).context("reading worker notification"),
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The test account owns its pipe instead of SYSTEM.
    const TEST_ACL: PCWSTR = w!("D:P(A;;GA;;;OW)(A;;GR;;;IU)");

    #[tokio::test]
    async fn retries_a_busy_pipe_until_an_instance_is_available() -> anyhow::Result<()> {
        let name = format!(r"\\.\pipe\qbt-status-busy-{}", std::process::id());
        let acl = PipeAcl::new(TEST_ACL)?;
        let first = bind_pipe(&name, &acl, true)?;
        let _occupant = ClientOptions::new().write(false).open(&name)?;
        assert_eq!(
            ClientOptions::new()
                .write(false)
                .open(&name)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_PIPE_BUSY.0 as i32),
        );

        let mut report = std::pin::pin!(read_status(&name));
        assert!(futures::poll!(report.as_mut()).is_pending());

        let next = bind_pipe(&name, &acl, false)?;
        drop(first);
        let stop = CancellationToken::new();
        let (server, report) = tokio::join!(serve(&name, &acl, next, &stop), async {
            let result = report.await;
            stop.cancel();
            result
        });
        server?;
        assert_eq!(report?.service_pid, std::process::id());
        Ok(())
    }

    #[tokio::test]
    async fn times_out_if_the_pipe_stays_busy() -> anyhow::Result<()> {
        let name = format!(r"\\.\pipe\qbt-status-timeout-{}", std::process::id());
        let acl = PipeAcl::new(TEST_ACL)?;
        let _listener = bind_pipe(&name, &acl, true)?;
        let _occupant = ClientOptions::new().write(false).open(&name)?;
        let error = read_status(&name).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<tokio::time::error::Elapsed>()
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn reports_status_over_a_read_only_pipe_and_closes_on_stop() -> anyhow::Result<()> {
        let name = format!(r"\\.\pipe\qwanban-status-test-{}", std::process::id());
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        };
        runtime()?.block_on(check_status_pipe(&name))?;
        // Windows can finish cancelling an overlapped connect after the server
        // future returns. As with SCM stop, drop its runtime before checking.
        runtime()?.block_on(async {
            assert!(ClientOptions::new().write(false).open(name).is_err());
        });
        Ok(())
    }

    async fn check_status_pipe(name: &str) -> anyhow::Result<()> {
        let acl = PipeAcl::new(TEST_ACL)?;
        let listener = bind_pipe(name, &acl, true)?;
        assert!(bind_pipe(name, &acl, true).is_err());
        assert!(ClientOptions::new().open(name).is_err());

        let stop = CancellationToken::new();
        let clients = async {
            let first = read_status(name).await?;
            let second = read_status(name).await?;
            assert_eq!(first.service_pid, std::process::id());
            assert!(second.system_uptime_ms >= first.system_uptime_ms);
            Ok::<_, anyhow::Error>(())
        };
        let (server, clients) = tokio::join!(serve(name, &acl, listener, &stop), async {
            let result = clients.await;
            stop.cancel();
            result
        });
        server?;
        clients
    }

    fn spawn_dummy_sleeper_process() -> anyhow::Result<(u32, Owned<HANDLE>)> {
        use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CreateProcessW};
        unsafe {
            let si = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            let mut cmd: Vec<u16> = "C:\\Windows\\System32\\ping.exe -n 60 127.0.0.1\0"
                .encode_utf16()
                .collect();
            let mut pi = PROCESS_INFORMATION::default();
            CreateProcessW(
                None,
                Some(PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                None,
                &si,
                &mut pi,
            )
            .context("spawning dummy sleeper process")?;
            let proc_handle = Owned::new(pi.hProcess);
            let _thread_handle = Owned::new(pi.hThread);
            Ok((pi.dwProcessId, proc_handle))
        }
    }

    static TEST_DESKTOP_ACTIVE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static TEST_SWITCH_TX: std::sync::OnceLock<
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    > = std::sync::OnceLock::new();

    #[tokio::test]
    async fn establishes_authenticated_worker_pipe_duplicates_handle_and_terminates_worker_on_stop()
    -> anyhow::Result<()> {
        use crate::windows_worker::{
            WorkerClient, WorkerMessage, WorkerRequest, decode_worker_screenshot, serve_worker_pipe,
        };
        use std::sync::atomic::Ordering;

        TEST_DESKTOP_ACTIVE.store(false, Ordering::SeqCst);

        fn spawn_valid_test_worker(
            _session_id: u32,
            pipe_name: &str,
            nonce: &str,
        ) -> anyhow::Result<(u32, Owned<HANDLE>)> {
            let (pid, proc_handle) = spawn_dummy_sleeper_process()?;
            let pipe_name = pipe_name.to_owned();
            let nonce = nonce.to_owned();
            let (switch_tx, switch_rx) = tokio::sync::mpsc::unbounded_channel();
            *TEST_SWITCH_TX
                .get_or_init(|| std::sync::Mutex::new(None))
                .lock()
                .unwrap() = Some(switch_tx);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let mut client = ClientOptions::new().open(&pipe_name).unwrap();
                    client
                        .write_all(format!("{nonce}\n").as_bytes())
                        .await
                        .unwrap();
                    client.flush().await.unwrap();
                    let _ = serve_worker_pipe(&mut client, switch_rx, || {
                        Ok(TEST_DESKTOP_ACTIVE.load(Ordering::SeqCst))
                    })
                    .await;
                });
            });
            Ok((pid, proc_handle))
        }

        let name = format!(r"\\.\pipe\qbt-worker-handoff-test-{}", std::process::id());
        let acl = PipeAcl::new(TEST_ACL)?;
        let worker_acl = PipeAcl::new(WORKER_PIPE_ACL)?;
        let listener = bind_pipe(&name, &acl, true)?;
        let stop = CancellationToken::new();

        let (server, client_res) = tokio::join!(
            serve_with_spawner(
                &name,
                &acl,
                listener,
                &stop,
                Some((&worker_acl, spawn_valid_test_worker)),
            ),
            async {
                let (status, worker_pipe) = connect_service(&name).await?;
                let worker_pid = status.worker_pid.expect("expected worker_pid");
                let worker_pipe = worker_pipe.expect("expected duplicated worker_pipe");
                let (worker_client, mut notif_rx) = WorkerClient::from_raw_pipe(worker_pipe)?;

                TEST_DESKTOP_ACTIVE.store(true, Ordering::SeqCst);
                if let Some(tx) = TEST_SWITCH_TX.get().unwrap().lock().unwrap().as_ref() {
                    tx.send(())?;
                }
                // Issue a synchronous Screenshot RPC concurrently while the proactive
                // DesktopSwitched screenshot is streaming over the pipe.
                let rpc_resp = worker_client.request_sync(|id| WorkerRequest::Screenshot { id })?;
                match rpc_resp {
                    WorkerMessage::Response {
                        image: Some(img),
                        foreground_window,
                        ..
                    } => {
                        let (shot, _) = decode_worker_screenshot(&img, foreground_window)?;
                        assert!(shot.image.width() > 0 && shot.image.height() > 0);
                    }
                    other => anyhow::bail!("unexpected screenshot RPC response: {other:?}"),
                }

                let event = notif_rx
                    .recv()
                    .await
                    .expect("expected desktop switch event");
                assert!(event.active);
                let image = event
                    .image
                    .as_ref()
                    .expect("expected proactive screenshot on active=true");
                let (captured, _) = decode_worker_screenshot(image, event.foreground_window)?;
                assert!(captured.image.width() > 0 && captured.image.height() > 0);

                TEST_DESKTOP_ACTIVE.store(false, Ordering::SeqCst);
                if let Some(tx) = TEST_SWITCH_TX.get().unwrap().lock().unwrap().as_ref() {
                    tx.send(())?;
                }
                let event = notif_rx
                    .recv()
                    .await
                    .expect("expected desktop switch event");
                assert!(!event.active);
                assert!(event.image.is_none());

                let query_proc = unsafe {
                    Owned::new(OpenProcess(
                        windows::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                        false,
                        worker_pid,
                    )?)
                };
                assert_ne!(
                    unsafe { WaitForSingleObject(*query_proc, 0) },
                    WAIT_OBJECT_0,
                    "worker should still be running before service stop"
                );

                stop.cancel();
                Ok::<Owned<HANDLE>, anyhow::Error>(query_proc)
            }
        );
        server?;
        let query_proc = client_res?;
        assert_eq!(
            unsafe { WaitForSingleObject(*query_proc, 2000) },
            WAIT_OBJECT_0,
            "service stop must terminate tracked worker processes"
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_worker_with_wrong_nonce_and_terminates_it() -> anyhow::Result<()> {
        static BAD_WORKER_PID: AtomicU64 = AtomicU64::new(0);

        fn spawn_bad_nonce_worker(
            _session_id: u32,
            pipe_name: &str,
            _nonce: &str,
        ) -> anyhow::Result<(u32, Owned<HANDLE>)> {
            let (pid, proc_handle) = spawn_dummy_sleeper_process()?;
            BAD_WORKER_PID.store(pid as u64, Ordering::SeqCst);
            let pipe_name = pipe_name.to_owned();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let mut client = ClientOptions::new().open(&pipe_name).unwrap();
                    let wrong = format!("{}\n", "0".repeat(32));
                    let _ = client.write_all(wrong.as_bytes()).await;
                    let _ = client.flush().await;
                });
            });
            Ok((pid, proc_handle))
        }

        let name = format!(r"\\.\pipe\qbt-worker-bad-nonce-{}", std::process::id());
        let acl = PipeAcl::new(TEST_ACL)?;
        let worker_acl = PipeAcl::new(WORKER_PIPE_ACL)?;
        let listener = bind_pipe(&name, &acl, true)?;
        let stop = CancellationToken::new();

        let (server, client_res) = tokio::join!(
            serve_with_spawner(
                &name,
                &acl,
                listener,
                &stop,
                Some((&worker_acl, spawn_bad_nonce_worker)),
            ),
            async {
                let (status, worker_pipe) = connect_service(&name).await?;
                stop.cancel();
                Ok::<_, anyhow::Error>((status, worker_pipe))
            }
        );
        server?;
        let (status, worker_pipe) = client_res?;
        assert!(status.worker_pid.is_none());
        assert!(worker_pipe.is_none());

        let bad_pid = BAD_WORKER_PID.load(Ordering::SeqCst) as u32;
        assert_ne!(bad_pid, 0);
        if let Ok(proc_handle) = unsafe {
            OpenProcess(
                windows::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                false,
                bad_pid,
            )
        } {
            let proc_handle = unsafe { Owned::new(proc_handle) };
            assert_eq!(
                unsafe { WaitForSingleObject(*proc_handle, 2000) },
                WAIT_OBJECT_0,
                "unauthenticated worker process must be terminated immediately"
            );
        }
        Ok(())
    }
}
