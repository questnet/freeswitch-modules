//! Controllable WebSocket server that hands each TCP connection to the test before the
//! handshake so the test can accept, delay, refuse, stall, unstall, or drop it.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::select;
use tokio::sync::mpsc;
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// Loopback WebSocket server for scenario tests that must decide, per connection, when and whether
/// the handshake completes.
#[derive(Debug)]
pub struct Server {
    addr: SocketAddr,
    pending: mpsc::UnboundedReceiver<Pending>,
}

impl Server {
    pub async fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, pending) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if tx.send(Pending { stream }).is_err() {
                    break;
                }
            }
        });
        Server { addr, pending }
    }

    pub fn url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.addr)
    }

    /// Waits for the next TCP connection before completing the WebSocket handshake.
    pub async fn pending(&mut self) -> Pending {
        within(self.pending.recv()).await.expect("listener ended")
    }

    pub async fn accept(&mut self) -> Conn {
        self.pending().await.accept().await
    }

    /// Reports whether a TCP connection arrives within `wait`.
    pub async fn connects_within(&mut self, wait: Duration) -> bool {
        time::timeout(wait, self.pending.recv()).await.is_ok()
    }
}

/// An accepted TCP connection that has not yet completed the WebSocket handshake. The test
/// decides whether to accept, delay, or refuse it.
#[derive(Debug)]
pub struct Pending {
    stream: TcpStream,
}

impl Pending {
    /// Completes the handshake, echoing the subprotocol requested by the client.
    // The handshake callback's error type is fixed by tungstenite.
    #[allow(clippy::result_large_err)]
    pub async fn accept(self) -> Conn {
        let mut protocol = None;
        let mut path = String::new();
        // Large enough for the oversized messages sent by the receive-limit tests.
        let config = WebSocketConfig::default()
            .max_message_size(Some(16 << 20))
            .max_frame_size(Some(16 << 20));
        let ws = tokio_tungstenite::accept_hdr_async_with_config(
            self.stream,
            |request: &Request, response: Response| {
                negotiate_handshake(request, response, &mut path, &mut protocol)
            },
            Some(config),
        )
        .await
        .expect("websocket handshake");
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        tokio::spawn(serve(ws, frames_tx, commands_rx));
        Conn {
            protocol,
            path,
            frames,
            commands,
        }
    }

    /// Like [`Pending::accept`], returning `None` when the client aborted during the handshake.
    // The callback error type is fixed by tungstenite.
    #[allow(clippy::result_large_err)]
    pub async fn try_accept(self) -> Option<Conn> {
        let callback = |_: &Request, response: Response| Ok(response);
        let ws = tokio_tungstenite::accept_hdr_async(self.stream, callback)
            .await
            .ok()?;
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        tokio::spawn(serve(ws, frames_tx, commands_rx));
        Some(Conn {
            protocol: None,
            path: String::new(),
            frames,
            commands,
        })
    }

    /// Closes the TCP connection without performing a WebSocket handshake.
    pub fn refuse(self) {}
}

/// One WebSocket frame received from the client, in the order it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

/// Server side of one upgraded connection. Tests read the client's frames from it and tell it to
/// send, close, drop, or stall.
#[derive(Debug)]
pub struct Conn {
    /// Selected `Sec-WebSocket-Protocol` header, or `None` if the client did not send one.
    pub protocol: Option<String>,
    pub path: String,
    frames: mpsc::UnboundedReceiver<Frame>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Conn {
    /// Returns the next frame sent by the client, or `None` once the connection ends.
    pub async fn next(&mut self) -> Option<Frame> {
        within(self.frames.recv()).await
    }

    /// Returns the next text frame from the client, skipping binary frames.
    pub async fn next_text(&mut self) -> Option<String> {
        loop {
            match self.next().await? {
                Frame::Text(t) => return Some(t),
                Frame::Binary(_) => {}
                Frame::Close => return None,
            }
        }
    }

    /// Collects at least `bytes` of binary audio from the client, skipping text frames.
    pub async fn audio(&mut self, bytes: usize) -> Vec<u8> {
        let mut audio = Vec::new();
        while audio.len() < bytes {
            match self.next().await {
                Some(Frame::Binary(b)) => audio.extend(b),
                Some(Frame::Text(_)) => {}
                other => panic!(
                    "connection ended after {} audio bytes: {other:?}",
                    audio.len()
                ),
            }
        }
        audio
    }

    pub fn send_text(&self, text: impl Into<String>) {
        self.command(Command::Send(Message::text(text.into())));
    }

    pub fn send_binary(&self, bytes: Vec<u8>) {
        self.command(Command::Send(Message::binary(bytes)));
    }

    /// Initiates a WebSocket close handshake while keeping the socket alive to read peer frames.
    pub fn close(&self) {
        self.command(Command::Close);
    }

    /// Drops the TCP connection immediately without sending a close frame.
    pub fn drop_tcp(&self) {
        self.command(Command::Drop);
    }

    /// Stops reading from the socket so the client's writes eventually experience backpressure.
    pub fn stall(&self) {
        self.command(Command::Stall);
    }

    /// Resumes reading from a stalled socket so buffered client writes can drain.
    pub fn unstall(&self) {
        self.command(Command::Unstall);
    }

    fn command(&self, command: Command) {
        // The task exits once the client disconnects, which the test observes on `next()`.
        let _ = self.commands.send(command);
    }
}

#[derive(Debug)]
enum Command {
    Send(Message),
    Close,
    Drop,
    Stall,
    Unstall,
}

// The callback error type is fixed by tungstenite.
#[allow(clippy::result_large_err)]
fn negotiate_handshake(
    request: &Request,
    mut response: Response,
    path: &mut String,
    protocol: &mut Option<String>,
) -> Result<Response, ErrorResponse> {
    *path = request.uri().path().to_string();
    *protocol = request
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|p| p.to_str().ok())
        .map(str::to_string);
    if let Some(p) = protocol {
        response
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", HeaderValue::from_str(p).unwrap());
    }
    Ok(response)
}

async fn serve(
    mut ws: tokio_tungstenite::WebSocketStream<TcpStream>,
    frames: mpsc::UnboundedSender<Frame>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut stalled = false;
    loop {
        select! {
            command = commands.recv() => match command {
                Some(Command::Send(m)) => {
                    if ws.send(m).await.is_err() {
                        return;
                    }
                }
                Some(Command::Close) => {
                    let _ = ws.close(None).await;
                }
                Some(Command::Drop) | None => return,
                Some(Command::Stall) => stalled = true,
                Some(Command::Unstall) => stalled = false,
            },
            message = ws.next(), if !stalled => {
                let frame = match message {
                    Some(Ok(Message::Text(t))) => Frame::Text(t.to_string()),
                    Some(Ok(Message::Binary(b))) => Frame::Binary(b.to_vec()),
                    Some(Ok(Message::Close(_))) => Frame::Close,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => return,
                };
                let _ = frames.send(frame);
            }
        }
    }
}

/// Bounds every test wait so a missing frame fails promptly instead of hanging the suite.
async fn within<T>(f: impl Future<Output = T>) -> T {
    time::timeout(Duration::from_secs(10), f)
        .await
        .expect("timed out waiting for the client")
}
