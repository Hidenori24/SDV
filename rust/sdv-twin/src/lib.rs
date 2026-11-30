//! Read-only relay that streams SDV vehicle state to browsers over WebSocket (digital twin,
//! stage A, issue #193).
//!
//! The relay runs on the Pi as its own process, so the control process never touches the
//! network. A state source publishes frames into a [`Hub`] that keeps only the newest one; each
//! connected browser has its own thread that sends the newest frame it has not seen yet. A slow or
//! stalled browser therefore misses frames instead of slowing the source down.
//!
//! The relay never acts on what a browser sends: text and binary messages are ignored. Wire
//! format: [`protocol`].

pub mod protocol;
pub mod sim_source;
pub mod vehicle_source;

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::{Message, WebSocket};

/// Upper bound on simultaneously connected browsers; later connections are closed politely.
pub const MAX_CLIENTS: usize = 8;

/// How long a client thread waits for a new frame before it checks the socket and the stop flag.
const CLIENT_POLL: Duration = Duration::from_millis(100);
/// A browser that cannot take a frame within this time is disconnected.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Latest-value broadcaster between one state source and many client threads.
#[derive(Default)]
pub struct Hub {
    latest: Mutex<Latest>,
    changed: Condvar,
}

#[derive(Default)]
struct Latest {
    seq: u64,
    frame: Option<Arc<str>>,
    closed: bool,
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Replace the newest frame. Never blocks on clients.
    pub fn publish(&self, frame: String) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.seq += 1;
        latest.frame = Some(frame.into());
        drop(latest);
        self.changed.notify_all();
    }

    /// Wake every client thread so it can exit; later waits return `None` at once.
    pub fn close(&self) {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.changed.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// The newest frame with a sequence number above `seen`, waiting up to `timeout`.
    pub fn wait_newer(&self, seen: u64, timeout: Duration) -> Option<(u64, Arc<str>)> {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let (latest, _) = self
            .changed
            .wait_timeout_while(latest, timeout, |l| !l.closed && l.seq <= seen)
            .unwrap_or_else(|e| e.into_inner());
        if latest.closed || latest.seq <= seen {
            return None;
        }
        latest.frame.clone().map(|frame| (latest.seq, frame))
    }
}

/// A running relay: the accept loop and its client threads.
pub struct Server {
    addr: SocketAddr,
    hub: Arc<Hub>,
    clients: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl Server {
    /// Start accepting WebSocket connections on `listener`. `hello` is sent first on every
    /// connection; afterwards each client receives the newest frame published to `hub`.
    pub fn start(listener: TcpListener, hub: Arc<Hub>, hello: String) -> io::Result<Self> {
        let addr = listener.local_addr()?;
        // Non-blocking accept so the loop can notice `stop`.
        listener.set_nonblocking(true)?;
        let clients = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (hub, clients, stop) = (hub.clone(), clients.clone(), stop.clone());
            let hello: Arc<str> = hello.into();
            thread::Builder::new()
                .name("sdv-twin-accept".into())
                .spawn(move || accept_loop(listener, hub, hello, clients, stop))?
        };
        Ok(Self {
            addr,
            hub,
            clients,
            stop,
            accept: Some(accept),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Number of browsers connected right now.
    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::SeqCst)
    }

    /// Stop accepting, close every client, and wait for the accept loop to end.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.hub.close();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn accept_loop(
    listener: TcpListener,
    hub: Arc<Hub>,
    hello: Arc<str>,
    clients: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let mut workers = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let (hub, hello, clients, stop) =
                    (hub.clone(), hello.clone(), clients.clone(), stop.clone());
                let spawned = thread::Builder::new()
                    .name(format!("sdv-twin-{peer}"))
                    .spawn(move || serve_client(stream, peer, hub, hello, clients, stop));
                match spawned {
                    Ok(worker) => workers.push(worker),
                    Err(error) => eprintln!("sdv-twin: cannot start a client thread: {error}"),
                }
                workers.retain(|w: &thread::JoinHandle<()>| !w.is_finished());
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                eprintln!("sdv-twin: accept failed: {error}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
}

/// Decrements the client count when a client thread ends, however it ends.
struct ClientSlot(Arc<AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve_client(
    stream: TcpStream,
    peer: SocketAddr,
    hub: Arc<Hub>,
    hello: Arc<str>,
    clients: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    // The listener is non-blocking; the handshake and writes are simpler on a blocking socket.
    let prepared = stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_nodelay(true))
        .and_then(|()| stream.set_write_timeout(Some(WRITE_TIMEOUT)))
        // Bounded handshake: a client that connects and says nothing cannot hold a thread.
        .and_then(|()| stream.set_read_timeout(Some(WRITE_TIMEOUT)));
    if let Err(error) = prepared {
        eprintln!("sdv-twin: {peer}: socket setup failed: {error}");
        return;
    }
    let mut ws = match tungstenite::accept(stream) {
        Ok(ws) => ws,
        Err(error) => {
            eprintln!("sdv-twin: {peer}: not a WebSocket handshake: {error}");
            return;
        }
    };
    let _slot = ClientSlot(clients.clone());
    if clients.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
        let _ = ws.close(Some(CloseFrame {
            code: CloseCode::Again,
            reason: "too many viewers".into(),
        }));
        let _ = ws.flush();
        return;
    }
    // From here on, reads only poll for close/ping between frames.
    if let Err(error) = ws
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(1)))
    {
        eprintln!("sdv-twin: {peer}: socket setup failed: {error}");
        return;
    }
    if ws.send(Message::text(&*hello)).is_err() {
        return;
    }
    let mut seen = 0;
    while !stop.load(Ordering::SeqCst) {
        if let Some((seq, frame)) = hub.wait_newer(seen, CLIENT_POLL) {
            seen = seq;
            if ws.send(Message::text(&*frame)).is_err() {
                return;
            }
        }
        if !drain_incoming(&mut ws) {
            return;
        }
    }
    let _ = ws.close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "relay stopping".into(),
    }));
    let _ = ws.flush();
}

/// Read whatever the browser sent, without acting on it. Returns false once the connection ends.
/// tungstenite answers pings and close frames itself.
fn drain_incoming(ws: &mut WebSocket<TcpStream>) -> bool {
    loop {
        match ws.read() {
            Ok(Message::Close(_)) => {
                let _ = ws.flush();
                return false;
            }
            // Read-only relay: text, binary, ping, and pong messages change nothing.
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return true;
            }
            Err(_) => return false,
        }
    }
}
