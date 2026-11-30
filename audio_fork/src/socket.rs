//! Socket task for one fork: connects, sends metadata, queued texts, and capture audio, dispatches
//! inbound server messages, and flushes final texts on the bug's CLOSE.

use std::fmt;
use std::future::poll_fn;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::{Sink, SinkExt, StreamExt};
use rtrb::Consumer;
use rustls::{ClientConfig, RootCertStore};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::select;
use tokio::sync::OnceCell;
use tokio::time;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

use crate::api::WsUrl;
use crate::fork::{Config, Event, Host, MAX_TEXT_LEN, Phase, Resample, Shared};
use crate::playout::Prebuffer;

const SUBPROTOCOL: &str = "audio.drachtio.org";
/// Detects half-open connections (including playback forks that never write) after 55 s without
/// traffic and 4 unanswered probes 5 s apart.
const KEEPALIVE: TcpKeepalive = TcpKeepalive::new()
    .with_time(Duration::from_secs(55))
    .with_interval(Duration::from_secs(5))
    .with_retries(4);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Reason an open WebSocket loop terminated.
#[derive(Debug)]
enum End {
    /// The bug's CLOSE ran and the client should close the WebSocket.
    BugClosed,
    /// The server closed or the connection broke.
    Dropped(String),
}

/// Task-local playout pipeline that collects, resamples, and hands inbound audio to `Shared`.
pub struct Inbound {
    pub prebuffer: Prebuffer,
    pub resampler: Option<Box<dyn Resample>>,
}

impl fmt::Debug for Inbound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inbound")
            .field("prebuffer", &self.prebuffer)
            .field("resampler", &self.resampler.is_some())
            .finish()
    }
}

/// Runs the full connection lifecycle for one fork until CLOSE or connection loss.
pub async fn run(
    config: Config,
    shared: Arc<Shared>,
    host: Arc<dyn Host>,
    mut capture: Option<Consumer<i16>>,
    mut inbound: Option<Inbound>,
) {
    let id = &shared.id;
    let connected = select! {
        biased;
        _ = shared.bug_closed.cancelled() => {
            // Hung up or stopped while connecting: drop the attempt and send nothing.
            debug!(session = %id.session, "{id}: closed while connecting");
            shared.state.lock().phase = Phase::Ended;
            return;
        }
        connected = time::timeout(config.timeouts.connect, connect(&config.url)) => connected,
    };
    let mut socket = match connected {
        Ok(Ok(socket)) => socket,
        Ok(Err(e)) => return connect_failed(&shared, e.to_string()).await,
        Err(_) => return connect_failed(&shared, "connect timed out".to_string()).await,
    };
    if shared.bug_closed.is_cancelled() || !shared.state.lock().open() {
        // Stopped or closed during the handshake: send nothing, not even metadata.
        debug!(session = %id.session, "{id}: stopped while connecting");
        shared.state.lock().phase = Phase::Ended;
        let _ = time::timeout(config.timeouts.close, socket.close(None)).await;
        return;
    }
    info!(session = %id.session, "{id}: connected to {}", config.url);
    shared.fire(Event::Connect).await;

    let end = stream(&mut socket, &shared, &*host, &mut capture, &mut inbound).await;
    match end {
        End::BugClosed => {
            let flushed = time::timeout(config.timeouts.close, close(&mut socket, &shared)).await;
            shared.state.lock().phase = Phase::Ended;
            match flushed {
                Ok(Ok(())) => debug!(session = %id.session, "{id}: closed"),
                Ok(Err(e)) => {
                    info!(session = %id.session, "{id}: error while closing: {e}")
                }
                Err(_) => info!(session = %id.session, "{id}: close timed out"),
            }
        }
        End::Dropped(reason) => {
            shared.state.lock().phase = Phase::Ended;
            info!(session = %id.session, "{id}: connection dropped: {reason}");
            shared.fire(Event::Disconnect(None)).await;
        }
    }
}

async fn connect(url: &WsUrl) -> Result<Socket, tungstenite::Error> {
    let mut request = url.uri().clone().into_client_request()?;
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_TEXT_LEN))
        .max_frame_size(Some(MAX_TEXT_LEN));
    // connected here rather than by tokio-tungstenite, which offers no way to set the keepalive
    let tcp = TcpStream::connect(url.address()).await?;
    tcp.set_nodelay(true)?;
    SockRef::from(&tcp).set_tcp_keepalive(&KEEPALIVE)?;
    // Load the system roots only for the first wss:// fork, never for ws://.
    let tls = if url.tls() { Some(tls().await?) } else { None };
    let (socket, _) =
        tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(config), tls).await?;
    Ok(socket)
}

/// One TLS configuration for all `wss://` forks: the system's roots are read once, at the first
/// connect, instead of from disk on a runtime thread for every one.
async fn tls() -> Result<Connector, tungstenite::Error> {
    static CONFIG: OnceCell<Arc<ClientConfig>> = OnceCell::const_new();
    let config = CONFIG
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(load_tls_config)
                .await
                .map_err(|e| io::Error::other(format!("loading root certificates failed: {e}")))?
        })
        .await
        .map_err(tungstenite::Error::Io)?;
    Ok(Connector::Rustls(config.clone()))
}

fn load_tls_config() -> io::Result<Arc<ClientConfig>> {
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        warn!("loading the system's root certificates: {e}");
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(native.certs);
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no native root CA certificates found",
        ));
    }
    Ok(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

async fn connect_failed(shared: &Shared, reason: String) {
    let id = &shared.id;
    let was_closing = mem::replace(&mut shared.state.lock().phase, Phase::Ended) == Phase::Closing;
    if was_closing {
        debug!(session = %id.session, "{id}: connect failed after stop: {reason}");
        return;
    }
    info!(session = %id.session, "{id}: connection failed: {reason}");
    shared.fire(Event::ConnectFailed { reason }).await;
}

/// Sends queued texts and capture audio while open, and dispatches inbound messages until CLOSE
/// or connection loss.
async fn stream(
    socket: &mut Socket,
    shared: &Shared,
    host: &dyn Host,
    capture: &mut Option<Consumer<i16>>,
    inbound: &mut Option<Inbound>,
) -> End {
    loop {
        if let Err(end) = drain_texts(socket, shared).await {
            return end;
        }
        if let Some(capture) = capture
            && shared.state.lock().phase == Phase::Open
        {
            let available = capture.slots();
            if available > 0 {
                let chunk = capture.read_chunk(available).unwrap();
                let (a, b) = chunk.as_slices();
                let bytes: Vec<u8> = a.iter().chain(b).flat_map(|s| s.to_le_bytes()).collect();
                chunk.commit_all();
                if let Err(end) = send_message(socket, shared, Message::binary(bytes)).await {
                    return end;
                }
            }
        }
        select! {
            biased;
            _ = shared.bug_closed.cancelled() => return End::BugClosed,
            _ = shared.wake.notified() => {
                #[cfg(feature = "test-hooks")]
                if shared.inject.task.swap(false, Ordering::AcqRel) {
                    panic!("injected in the socket task");
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Close(frame))) => return End::Dropped(format!("closed by the server: {frame:?}")),
                Some(Ok(message)) => receive(shared, host, inbound, message).await,
                Some(Err(e)) => return End::Dropped(e.to_string()),
                None => return End::Dropped("connection closed".to_string()),
            },
        }
    }
}

/// Drains queued texts without losing any text if CLOSE arrives while the sink is not ready.
async fn drain_texts(socket: &mut Socket, shared: &Shared) -> Result<(), End> {
    while !shared.state.lock().texts.is_empty() {
        // Wait until the sink is ready before popping so cancelling cannot drop a popped text.
        wait_ready(socket, shared).await?;
        let Some(text) = shared.state.lock().pop() else {
            break;
        };
        // `start_send` is synchronous and buffers the frame inside tungstenite, so `close()` will
        // finish flushing it even if the flush below is interrupted by CLOSE.
        Pin::new(&mut *socket)
            .start_send(Message::text(text))
            .map_err(|e| End::Dropped(e.to_string()))?;
        flush(socket, shared).await?;
    }
    Ok(())
}

/// Sends a non-queued message (capture audio), giving up at CLOSE if the peer stalls.
async fn send_message(socket: &mut Socket, shared: &Shared, message: Message) -> Result<(), End> {
    wait_ready(socket, shared).await?;
    Pin::new(&mut *socket)
        .start_send(message)
        .map_err(|e| End::Dropped(e.to_string()))?;
    flush(socket, shared).await
}

async fn wait_ready(socket: &mut Socket, shared: &Shared) -> Result<(), End> {
    select! {
        biased;
        ready = poll_fn(|cx| Pin::new(&mut *socket).poll_ready(cx)) => {
            ready.map_err(|e| End::Dropped(e.to_string()))
        }
        _ = shared.bug_closed.cancelled() => Err(End::BugClosed),
    }
}

async fn flush(socket: &mut Socket, shared: &Shared) -> Result<(), End> {
    select! {
        biased;
        flushed = socket.flush() => flushed.map_err(|e| End::Dropped(e.to_string())),
        _ = shared.bug_closed.cancelled() => Err(End::BugClosed),
    }
}

async fn receive(
    shared: &Shared,
    host: &dyn Host,
    inbound: &mut Option<Inbound>,
    message: Message,
) {
    let id = &shared.id;
    match message {
        Message::Text(text) => match parse(&text) {
            Request::Fire(event) => shared.fire(event).await,
            Request::KillAudio => {
                if shared.bug_closed.is_cancelled() {
                    return;
                }
                if let (Some(inbound), Some(playout)) = (inbound, &shared.playout) {
                    inbound.prebuffer.reset();
                    playout.clear();
                }
                host.break_playback(&id.session);
                shared.fire(Event::KillAudio).await;
            }
            Request::Ignored(why) => {
                info!(session = %id.session, "{id}: ignoring message: {why}")
            }
        },
        Message::Binary(bytes) => match (inbound, &shared.playout) {
            (Some(inbound), Some(playout)) => {
                if let Some(samples) = inbound.prebuffer.push(&bytes) {
                    match &mut inbound.resampler {
                        Some(resampler) => {
                            let mut resampled = Vec::with_capacity(samples.len());
                            resampler.process(&samples, &mut resampled);
                            playout.append(&resampled);
                        }
                        None => playout.append(&samples),
                    }
                }
            }
            _ => {
                debug!(session = %id.session, "{id}: ignoring {} bytes of audio without playout", bytes.len())
            }
        },
        // Pings are answered by tungstenite; close frames terminate the loop before reaching here.
        _ => {}
    }
}

/// Action requested by an inbound server text message.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Fire(Event),
    KillAudio,
    Ignored(String),
}

/// Parses a server text message as JSON with a `type` field. Messages without `type` count as `json`.
fn parse(text: &str) -> Request {
    let Ok(message) = serde_json::from_str::<serde_json::Value>(text) else {
        return Request::Ignored("not JSON".to_string());
    };
    let data = || message.get("data").map(|d| d.to_string());
    match message
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("json")
    {
        "killAudio" => Request::KillAudio,
        "disconnect" => Request::Fire(Event::Disconnect(data())),
        "error" => Request::Fire(Event::Error(data())),
        "json" => Request::Fire(Event::Json(message.to_string())),
        other => Request::Ignored(format!("unsupported type {other}")),
    }
}

/// After the bug's CLOSE: flushes any buffered frame, remaining queued texts, the optional final
/// `stop` text, and then the WebSocket close frame.
async fn close(socket: &mut Socket, shared: &Shared) -> Result<(), tungstenite::Error> {
    socket.flush().await?;
    loop {
        let Some(text) = shared.state.lock().pop() else {
            break;
        };
        socket.send(Message::text(text)).await?;
    }
    let final_text = shared.state.lock().take_final_text();
    if let Some(final_text) = final_text {
        socket.send(Message::text(final_text)).await?;
    }
    socket.close(None).await
}
