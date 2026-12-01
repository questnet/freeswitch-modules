//! Servers for race and load tests that accept every connection without per-connection control,
//! unlike [`crate::Server`].

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

/// Server for start, stop, and unload race tests. It accepts every connection after an optional
/// delay, discards all frames, and counts connections so a test can check that none leak.
#[derive(Debug, Clone)]
pub struct Sink {
    addr: SocketAddr,
    open: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
}

impl Sink {
    pub async fn start(handshake_delay: Duration) -> Sink {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink = Sink {
            addr: listener.local_addr().unwrap(),
            open: Arc::default(),
            accepted: Arc::default(),
        };
        let counters = sink.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(counters.clone().drain(stream, handshake_delay));
            }
        });
        sink
    }

    pub fn url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.addr)
    }

    /// Counts connections whose handshake completed and that the client has not closed yet.
    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    // The callback error type is fixed by tungstenite.
    #[allow(clippy::result_large_err)]
    async fn drain(self, stream: TcpStream, handshake_delay: Duration) {
        time::sleep(handshake_delay).await;
        let callback = |request: &Request, mut response: Response| {
            if let Some(p) = request.headers().get("Sec-WebSocket-Protocol") {
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", p.clone());
            }
            Ok(response)
        };
        // The client may have cancelled during `handshake_delay`.
        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
            return;
        };
        self.accepted.fetch_add(1, Ordering::SeqCst);
        self.open.fetch_add(1, Ordering::SeqCst);
        while let Some(Ok(_)) = ws.next().await {}
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Server for playout load tests. It streams a real-time 16-bit sample counter starting at 1 in
/// 20 ms frames, so a test can check playout for gaps, and records when each path started
/// streaming to measure latency.
#[derive(Debug, Clone)]
pub struct Streamer {
    addr: SocketAddr,
    started: Arc<Mutex<HashMap<String, Instant>>>,
}

impl Streamer {
    pub async fn start(rate: u32) -> Streamer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let streamer = Streamer {
            addr: listener.local_addr().unwrap(),
            started: Arc::default(),
        };
        let started = streamer.started.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(stream_counter(stream, rate, started.clone()));
            }
        });
        streamer
    }

    pub fn url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.addr)
    }

    /// Returns when the connection to `path` started streaming, or `None` if it never connected.
    pub fn started(&self, path: &str) -> Option<Instant> {
        self.started.lock().unwrap().get(path).copied()
    }
}

// The callback error type is fixed by tungstenite.
#[allow(clippy::result_large_err)]
async fn stream_counter(
    stream: TcpStream,
    rate: u32,
    started: Arc<Mutex<HashMap<String, Instant>>>,
) {
    let mut path = String::new();
    let callback = |request: &Request, mut response: Response| {
        path = request.uri().path().to_string();
        if let Some(p) = request.headers().get("Sec-WebSocket-Protocol") {
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", p.clone());
        }
        Ok(response)
    };
    let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
        return;
    };
    let (mut tx, mut rx) = ws.split();
    tokio::spawn(async move { while let Some(Ok(_)) = rx.next().await {} });
    let per_frame = rate as usize / 50;
    let mut next: u16 = 1;
    let mut tick = time::interval(Duration::from_millis(20));
    started.lock().unwrap().insert(path, Instant::now());
    loop {
        tick.tick().await;
        let frame: Vec<u8> = (0..per_frame)
            .flat_map(|_| {
                let s = next;
                next = next.wrapping_add(1);
                s.to_le_bytes()
            })
            .collect();
        if tx.send(Message::binary(frame)).await.is_err() {
            return;
        }
    }
}
