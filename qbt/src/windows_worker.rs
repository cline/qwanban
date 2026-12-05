use std::io::Cursor;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, anyhow, bail, ensure};
use base64::Engine;
use image::ImageFormat;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::sync::mpsc;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, GetMessageW, MSG, PostThreadMessageW,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WM_QUIT,
};
use windows::core::{BOOL, Owned};

use crate::computer_use::ScrollDirection;
use crate::input::Key;
use crate::pal::{self, CapturedScreenshot, ForegroundWindow, MouseButton};
use crate::windows_event_log::service_log;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerImage {
    pub(crate) data: String,
    pub(crate) media_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum WorkerRequest {
    Screenshot {
        id: u64,
    },
    CursorPosition {
        id: u64,
    },
    MouseMove {
        id: u64,
        coordinate: (i32, i32),
    },
    MouseDown {
        id: u64,
        button: MouseButton,
    },
    MouseUp {
        id: u64,
        button: MouseButton,
    },
    MouseScroll {
        id: u64,
        clicks: f64,
        direction: ScrollDirection,
    },
    KeyDown {
        id: u64,
        key: Key,
    },
    KeyUp {
        id: u64,
        key: Key,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WorkerMessage {
    DesktopSwitched {
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        image: Option<WorkerImage>,
        #[serde(rename = "foregroundWindow", skip_serializing_if = "Option::is_none")]
        foreground_window: Option<ForegroundWindow>,
    },
    Response {
        id: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        image: Option<WorkerImage>,
        #[serde(rename = "foregroundWindow", skip_serializing_if = "Option::is_none")]
        foreground_window: Option<ForegroundWindow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cursor: Option<(usize, usize)>,
    },
}

pub(crate) async fn run(named_pipe_path: &Path, nonce: &str) -> anyhow::Result<()> {
    service_log!(Info, "worker started, PID={}", std::process::id());
    let mut pipe = ClientOptions::new()
        .open(named_pipe_path)
        .with_context(|| format!("opening worker pipe {}", named_pipe_path.display()))?;

    let handshake = format!("{nonce}\n");
    pipe.write_all(handshake.as_bytes())
        .await
        .context("writing worker nonce")?;
    pipe.flush().await.context("flushing worker nonce")?;

    let (switch_rx, hook_guard) = spawn_desktop_switch_hook_thread()?;
    let res = serve_worker_pipe(&mut pipe, switch_rx, thread_desktop_receives_input).await;
    drop(hook_guard);
    res
}

struct DesktopHookThread {
    thread_id: u32,
}

impl Drop for DesktopHookThread {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

thread_local! {
    static HOOK_TX: std::cell::RefCell<Option<mpsc::UnboundedSender<()>>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn desktop_switch_hook_proc(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    HOOK_TX.with_borrow(|tx| {
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    });
}

fn spawn_desktop_switch_hook_thread()
-> anyhow::Result<(mpsc::UnboundedReceiver<()>, DesktopHookThread)> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<u32>>();

    std::thread::Builder::new()
        .name("qbt-desktop-switch-hook".into())
        .spawn(move || unsafe {
            let thread_id = GetCurrentThreadId();
            HOOK_TX.with_borrow_mut(|slot| *slot = Some(event_tx));
            let hook = SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                None,
                Some(desktop_switch_hook_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if hook.is_invalid() {
                let _ = ready_tx.send(Err(anyhow!(
                    "SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH) failed"
                )));
                return;
            }
            let _ = ready_tx.send(Ok(thread_id));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWinEvent(hook);
            HOOK_TX.with_borrow_mut(|slot| *slot = None);
        })
        .context("spawning desktop switch hook thread")?;

    let thread_id = ready_rx
        .recv()
        .context("desktop switch hook thread exited before reporting readiness")??;
    Ok((event_rx, DesktopHookThread { thread_id }))
}

pub(crate) async fn serve_worker_pipe<S, F>(
    pipe: &mut S,
    mut switch_rx: mpsc::UnboundedReceiver<()>,
    is_desktop_active: F,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnMut() -> anyhow::Result<bool>,
{
    let is_desktop_active = std::cell::RefCell::new(is_desktop_active);
    let mut was_active = (is_desktop_active.borrow_mut())().unwrap_or(false);
    if was_active {
        let msg = build_desktop_notification(true);
        write_worker_message(pipe, &msg).await?;
    }

    let (reader, mut writer) = tokio::io::split(pipe);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<WorkerMessage>();

    let reader_task = async {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => {
                    service_log!(
                        Info,
                        "worker pipe closed, exiting (PID={})",
                        std::process::id()
                    );
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let response = match serde_json::from_str::<WorkerRequest>(trimmed) {
                        Ok(req) => execute_worker_request(req).await,
                        Err(error) => WorkerMessage::Response {
                            id: 0,
                            ok: false,
                            error: Some(format!("invalid worker request: {error}")),
                            image: None,
                            foreground_window: None,
                            cursor: None,
                        },
                    };
                    if out_tx.send(response).is_err() {
                        break;
                    }
                }
            }
        }
    };

    let switch_task = async {
        while let Some(()) = switch_rx.recv().await {
            while switch_rx.try_recv().is_ok() {}
            let active = match (is_desktop_active.borrow_mut())() {
                Ok(active) => active,
                Err(error) => {
                    service_log!(
                        Error,
                        "failed to query worker desktop input state: {error:#}"
                    );
                    continue;
                }
            };
            if active != was_active {
                was_active = active;
                let notification = build_desktop_notification(active);
                if out_tx.send(notification).is_err() {
                    break;
                }
            }
        }
    };

    let writer_task = async {
        while let Some(msg) = out_rx.recv().await {
            if write_worker_message(&mut writer, &msg).await.is_err() {
                service_log!(
                    Info,
                    "worker pipe write ended, exiting (PID={})",
                    std::process::id()
                );
                break;
            }
        }
    };

    tokio::select! {
        _ = reader_task => {}
        _ = switch_task => {}
        _ = writer_task => {}
    }
    Ok(())
}

async fn write_worker_message<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &WorkerMessage,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn execute_worker_request(request: WorkerRequest) -> WorkerMessage {
    match request {
        WorkerRequest::Screenshot { id } => match capture_png_local() {
            Ok((data, foreground_window)) => ok_response(
                id,
                Some(WorkerImage {
                    data,
                    media_type: "image/png".into(),
                }),
                foreground_window,
                None,
            ),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::CursorPosition { id } => match pal::cursor_position_local() {
            Ok(pos) => ok_response(id, None, None, Some(pos)),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::MouseMove { id, coordinate } => {
            match pal::mouse_move_to_local(coordinate).await {
                Ok(()) => ok_response(id, None, None, None),
                Err(error) => err_response(id, error),
            }
        }
        WorkerRequest::MouseDown { id, button } => match pal::mouse_down_local(button) {
            Ok(()) => ok_response(id, None, None, None),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::MouseUp { id, button } => match pal::mouse_up_local(button) {
            Ok(()) => ok_response(id, None, None, None),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::MouseScroll {
            id,
            clicks,
            direction,
        } => match pal::mouse_scroll_local(&clicks, &direction) {
            Ok(()) => ok_response(id, None, None, None),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::KeyDown { id, key } => match pal::send_key_down_local(key) {
            Ok(()) => ok_response(id, None, None, None),
            Err(error) => err_response(id, error),
        },
        WorkerRequest::KeyUp { id, key } => match pal::send_key_up_local(key) {
            Ok(()) => ok_response(id, None, None, None),
            Err(error) => err_response(id, error),
        },
    }
}

fn ok_response(
    id: u64,
    image: Option<WorkerImage>,
    foreground_window: Option<ForegroundWindow>,
    cursor: Option<(usize, usize)>,
) -> WorkerMessage {
    WorkerMessage::Response {
        id,
        ok: true,
        error: None,
        image,
        foreground_window,
        cursor,
    }
}

fn err_response(id: u64, error: anyhow::Error) -> WorkerMessage {
    WorkerMessage::Response {
        id,
        ok: false,
        error: Some(format!("{error:#}")),
        image: None,
        foreground_window: None,
        cursor: None,
    }
}

fn build_desktop_notification(active: bool) -> WorkerMessage {
    if !active {
        return WorkerMessage::DesktopSwitched {
            active: false,
            image: None,
            foreground_window: None,
        };
    }
    match capture_png_local() {
        Ok((png_base64, foreground_window)) => WorkerMessage::DesktopSwitched {
            active: true,
            image: Some(WorkerImage {
                data: png_base64,
                media_type: "image/png".into(),
            }),
            foreground_window,
        },
        Err(error) => {
            service_log!(
                Error,
                "failed to capture proactive secure desktop screenshot: {error:#}"
            );
            WorkerMessage::DesktopSwitched {
                active: true,
                image: None,
                foreground_window: None,
            }
        }
    }
}

fn capture_png_local() -> anyhow::Result<(String, Option<ForegroundWindow>)> {
    let captured = pal::screenshot_local()?;
    let mut png_bytes = Vec::new();
    captured
        .image
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    Ok((encoded, captured.foreground_window))
}

pub(crate) fn thread_desktop_receives_input() -> anyhow::Result<bool> {
    unsafe {
        let desktop =
            GetThreadDesktop(GetCurrentThreadId()).context("getting current thread desktop")?;
        let mut active = BOOL(0);
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some((&raw mut active).cast()),
            size_of::<BOOL>() as u32,
            None,
        )
        .context("querying UOI_IO on current thread desktop")?;
        Ok(active.as_bool())
    }
}

const WORKER_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) struct WorkerClient {
    cmd_tx: mpsc::UnboundedSender<(
        Box<dyn FnOnce(u64) -> WorkerRequest + Send>,
        std::sync::mpsc::SyncSender<anyhow::Result<WorkerMessage>>,
    )>,
}

#[derive(Clone, Debug)]
pub(crate) struct DesktopSwitchEvent {
    pub(crate) active: bool,
    pub(crate) image: Option<WorkerImage>,
    pub(crate) foreground_window: Option<ForegroundWindow>,
}

impl WorkerClient {
    pub(crate) async fn connect()
    -> anyhow::Result<(Self, mpsc::UnboundedReceiver<DesktopSwitchEvent>)> {
        let (_status, worker_pipe) = crate::windows_service::connect_default_service()
            .await
            .context("connecting to qbt service for worker channel")?;
        let worker_pipe = worker_pipe.context("qbt service did not return a worker pipe handle")?;
        Self::from_raw_pipe(worker_pipe)
    }

    pub(crate) fn from_raw_pipe(
        worker_pipe: Owned<HANDLE>,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<DesktopSwitchEvent>)> {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<(
            Box<dyn FnOnce(u64) -> WorkerRequest + Send>,
            std::sync::mpsc::SyncSender<anyhow::Result<WorkerMessage>>,
        )>();
        let (notif_tx, notif_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let raw_handle = std::mem::ManuallyDrop::new(worker_pipe).0 as usize;

        std::thread::Builder::new()
            .name("qbt-worker-client".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = unsafe { Owned::new(HANDLE(raw_handle as *mut core::ffi::c_void)) };
                        let _ = ready_tx.send(Err(error.into()));
                        return;
                    }
                };
                rt.block_on(async move {
                    // Bind the raw pipe HANDLE to THIS thread's Tokio runtime IOCP,
                    // not the caller's runtime IOCP, so synchronous PAL calls on the
                    // main runtime can never starve the pipe's IOCP driver.
                    let stream = match unsafe {
                        NamedPipeServer::from_raw_handle(raw_handle as *mut core::ffi::c_void)
                    } {
                        Ok(stream) => {
                            let _ = ready_tx.send(Ok(()));
                            stream
                        }
                        Err(error) => {
                            let _ =
                                ready_tx
                                    .send(Err(error).context(
                                        "wrapping duplicated worker pipe handle in Tokio",
                                    ));
                            return;
                        }
                    };

                    let (reader, mut writer) = tokio::io::split(stream);
                    let pending: std::cell::RefCell<
                        std::collections::HashMap<
                            u64,
                            std::sync::mpsc::SyncSender<anyhow::Result<WorkerMessage>>,
                        >,
                    > = std::cell::RefCell::new(std::collections::HashMap::new());

                    let reader_task = async {
                        let mut reader = BufReader::new(reader);
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    if let Ok(msg) =
                                        serde_json::from_str::<WorkerMessage>(line.trim())
                                    {
                                        match msg {
                                            WorkerMessage::DesktopSwitched {
                                                active,
                                                image,
                                                foreground_window,
                                            } => {
                                                let _ = notif_tx.send(DesktopSwitchEvent {
                                                    active,
                                                    image,
                                                    foreground_window,
                                                });
                                            }
                                            resp @ WorkerMessage::Response { id, .. } => {
                                                if let Some(reply_tx) =
                                                    pending.borrow_mut().remove(&id)
                                                {
                                                    let _ = reply_tx.send(Ok(resp));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    };

                    let writer_task = async {
                        let mut next_id = 1u64;
                        while let Some((make_req, reply_tx)) = cmd_rx.recv().await {
                            let id = next_id;
                            next_id += 1;
                            let req = make_req(id);
                            let Ok(mut bytes) = serde_json::to_vec(&req) else {
                                let _ = reply_tx
                                    .send(Err(anyhow!("failed to serialize worker request")));
                                continue;
                            };
                            bytes.push(b'\n');
                            pending.borrow_mut().insert(id, reply_tx);
                            if writer.write_all(&bytes).await.is_err()
                                || writer.flush().await.is_err()
                            {
                                if let Some(reply_tx) = pending.borrow_mut().remove(&id) {
                                    let _ = reply_tx.send(Err(anyhow!("worker pipe closed")));
                                }
                                break;
                            }
                        }
                    };

                    tokio::select! {
                        _ = reader_task => {}
                        _ = writer_task => {}
                    }
                    for (_, reply_tx) in pending.into_inner() {
                        let _ = reply_tx.send(Err(anyhow!("worker pipe disconnected")));
                    }
                });
            })
            .context("spawning qbt-worker-client thread")?;

        ready_rx
            .recv()
            .context("qbt-worker-client exited before initializing pipe")??;
        Ok((Self { cmd_tx }, notif_rx))
    }

    pub(crate) fn request_sync(
        &self,
        make_req: impl FnOnce(u64) -> WorkerRequest + Send + 'static,
    ) -> anyhow::Result<WorkerMessage> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.cmd_tx
            .send((Box::new(make_req), reply_tx))
            .map_err(|_| anyhow!("worker client channel is closed"))?;
        let msg = reply_rx
            .recv_timeout(WORKER_RPC_TIMEOUT)
            .context("waiting for worker response")??;
        if let WorkerMessage::Response {
            ok: false, error, ..
        } = &msg
        {
            bail!(
                "{}",
                error
                    .as_deref()
                    .unwrap_or("worker returned an unspecified error")
            );
        }
        Ok(msg)
    }
}

pub(crate) fn is_secure_desktop_active() -> anyhow::Result<bool> {
    if !thread_desktop_receives_input().unwrap_or(true) {
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn decode_worker_screenshot(
    image: &WorkerImage,
    foreground_window: Option<ForegroundWindow>,
) -> anyhow::Result<(CapturedScreenshot, Vec<u8>)> {
    ensure!(
        image.media_type == "image/png",
        "unsupported worker image media_type: {}",
        image.media_type
    );
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .context("decoding base64 worker screenshot")?;
    let rgba = image::load_from_memory(&png_bytes)
        .context("decoding PNG worker screenshot")?
        .to_rgba8();
    Ok((
        CapturedScreenshot {
            image: rgba,
            foreground_window,
        },
        png_bytes,
    ))
}

static SHARED_WORKER: OnceLock<Mutex<Option<WorkerClient>>> = OnceLock::new();

pub(crate) fn set_shared_worker(client: Option<WorkerClient>) {
    let slot = SHARED_WORKER.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap() = client;
}

fn with_worker<T>(f: impl FnMut(&WorkerClient) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let mut f = f;
    let slot = SHARED_WORKER.get_or_init(|| Mutex::new(None));
    {
        let guard = slot.lock().unwrap();
        if let Some(client) = guard.as_ref()
            && let Ok(res) = f(client)
        {
            return Ok(res);
        }
    }
    let connected = std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let (client, _notif_rx) = WorkerClient::connect().await?;
            Ok::<WorkerClient, anyhow::Error>(client)
        })
    })
    .join()
    .map_err(|_| anyhow!("worker connection thread panicked"))??;

    let res = f(&connected);
    *slot.lock().unwrap() = Some(connected);
    res
}

pub(crate) fn client_screenshot() -> anyhow::Result<CapturedScreenshot> {
    with_worker(|client| {
        let resp = client.request_sync(|id| WorkerRequest::Screenshot { id })?;
        match resp {
            WorkerMessage::Response {
                image: Some(image),
                foreground_window,
                ..
            } => {
                let (captured, _) = decode_worker_screenshot(&image, foreground_window)?;
                Ok(captured)
            }
            _ => bail!("worker did not return a screenshot image"),
        }
    })
}

pub(crate) fn client_cursor_position() -> anyhow::Result<(usize, usize)> {
    with_worker(|client| {
        let resp = client.request_sync(|id| WorkerRequest::CursorPosition { id })?;
        match resp {
            WorkerMessage::Response {
                cursor: Some(pos), ..
            } => Ok(pos),
            _ => bail!("worker did not return a cursor position"),
        }
    })
}

pub(crate) fn client_mouse_move_to(coordinate: (i32, i32)) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::MouseMove { id, coordinate })?;
        Ok(())
    })
}

pub(crate) fn client_mouse_down(button: MouseButton) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::MouseDown { id, button })?;
        Ok(())
    })
}

pub(crate) fn client_mouse_up(button: MouseButton) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::MouseUp { id, button })?;
        Ok(())
    })
}

pub(crate) fn client_mouse_scroll(clicks: f64, direction: ScrollDirection) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::MouseScroll {
            id,
            clicks,
            direction,
        })?;
        Ok(())
    })
}

pub(crate) fn client_send_key_down(key: Key) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::KeyDown { id, key })?;
        Ok(())
    })
}

pub(crate) fn client_send_key_up(key: Key) -> anyhow::Result<()> {
    with_worker(|client| {
        client.request_sync(move |id| WorkerRequest::KeyUp { id, key })?;
        Ok(())
    })
}

pub(crate) fn spawn_journal_worker_bridge(
    journal: std::sync::Arc<crate::journal::Journal>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        match WorkerClient::connect().await {
            Ok((client, mut notif_rx)) => {
                set_shared_worker(Some(client));
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        event = notif_rx.recv() => {
                            let Some(event) = event else { break };
                            let png = event
                                .image
                                .as_ref()
                                .and_then(|img| {
                                    decode_worker_screenshot(img, event.foreground_window.clone())
                                        .ok()
                                        .map(|(_, bytes)| bytes)
                                });
                            journal.append(
                                "desktop.switched",
                                serde_json::json!({
                                    "secureDesktop": event.active,
                                    "foregroundWindow": event.foreground_window,
                                }),
                                png,
                            );
                        }
                    }
                }
                set_shared_worker(None);
            }
            Err(error) => {
                eprintln!(
                    "secure desktop worker unavailable (Qbt service not running or unreachable: {error})"
                );
            }
        }
    });
}
