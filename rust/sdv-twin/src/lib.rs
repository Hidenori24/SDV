//! Read-only relay that streams SDV vehicle state to browsers over WebSocket (digital twin,
//! stage A, issue #193).
//!
//! The relay runs on the Pi as its own process, so the control process never touches the
//! network. A state source publishes frames into a [`Hub`] that keeps only the newest one; each
//! connected browser has its own thread that sends the newest frame it has not seen yet. A slow or
//! stalled browser therefore misses frames instead of slowing the source down.
//!
//! Without a control key the relay never acts on what a browser sends: text and binary messages
//! are ignored. With one ([`Server::start_with_control`]), an authenticated browser can request
//! driver input for the state source; see [`control`] and ADR-0006. Wire format: [`protocol`].

pub mod control;
pub mod protocol;
pub mod sim_source;
pub mod vehicle_source;

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use control::{Control, ControlKey, Holder, Rejected, Request, Session};

use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::{Message, WebSocket};

/// Upper bound on simultaneously connected browsers; later connections are closed politely.
pub const MAX_CLIENTS: usize = 8;

/// How long a client thread waits for a new frame before it checks the socket and the stop flag.
const CLIENT_POLL: Duration = Duration::from_millis(100);
/// The same with control enabled: driving requests are read at least this often.
const CONTROL_POLL: Duration = Duration::from_millis(5);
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

/// What the relay needs to accept driving requests.
pub struct ControlSetup {
    pub key: ControlKey,
    pub control: Arc<Control>,
}

/// Shared by the accept loop and the client threads.
struct Shared {
    hub: Arc<Hub>,
    hello: Arc<str>,
    clients: AtomicUsize,
    next_client: AtomicU64,
    stop: AtomicBool,
    control: Option<ControlSetup>,
}

/// A running relay: the accept loop and its client threads.
pub struct Server {
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept: Option<thread::JoinHandle<()>>,
}

impl Server {
    /// Start a read-only relay on `listener`. `hello` is sent first on every connection;
    /// afterwards each client receives the newest frame published to `hub`.
    pub fn start(listener: TcpListener, hub: Arc<Hub>, hello: String) -> io::Result<Self> {
        Self::start_inner(listener, hub, hello, None)
    }

    /// Like [`Server::start`], and also accept authenticated driving requests (ADR-0006). Each
    /// connection's `hello` then carries its own nonce, and `read_only` is false.
    pub fn start_with_control(
        listener: TcpListener,
        hub: Arc<Hub>,
        hello: String,
        setup: ControlSetup,
    ) -> io::Result<Self> {
        Self::start_inner(listener, hub, hello, Some(setup))
    }

    fn start_inner(
        listener: TcpListener,
        hub: Arc<Hub>,
        hello: String,
        control: Option<ControlSetup>,
    ) -> io::Result<Self> {
        let addr = listener.local_addr()?;
        // Non-blocking accept so the loop can notice `stop`.
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            hub,
            hello: hello.into(),
            clients: AtomicUsize::new(0),
            next_client: AtomicU64::new(1),
            stop: AtomicBool::new(false),
            control,
        });
        let accept = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("sdv-twin-accept".into())
                .spawn(move || accept_loop(listener, shared))?
        };
        Ok(Self {
            addr,
            shared,
            accept: Some(accept),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Number of browsers connected right now.
    pub fn client_count(&self) -> usize {
        self.shared.clients.load(Ordering::SeqCst)
    }

    /// Stop accepting, close every client, and wait for the accept loop to end.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.hub.close();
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

fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut workers = Vec::new();
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let shared = shared.clone();
                let spawned = thread::Builder::new()
                    .name(format!("sdv-twin-{peer}"))
                    .spawn(move || serve_client(stream, peer, &shared));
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
struct ClientSlot<'a>(&'a AtomicUsize);

impl Drop for ClientSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Releases control when the connection that holds it ends, however it ends.
struct ControlRelease<'a> {
    control: &'a Control,
    client: u64,
}

impl Drop for ControlRelease<'_> {
    fn drop(&mut self) {
        self.control.release(self.client);
    }
}

/// One connection's view of control.
struct ClientControl<'a> {
    setup: &'a ControlSetup,
    session: Session,
    client: u64,
    announced: Option<Holder>,
}

fn serve_client(stream: TcpStream, peer: SocketAddr, shared: &Shared) {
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
    let _slot = ClientSlot(&shared.clients);
    if shared.clients.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
        let _ = ws.close(Some(CloseFrame {
            code: CloseCode::Again,
            reason: "too many viewers".into(),
        }));
        let _ = ws.flush();
        return;
    }
    // From here on, reads only poll between frames.
    if let Err(error) = ws
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(1)))
    {
        eprintln!("sdv-twin: {peer}: socket setup failed: {error}");
        return;
    }
    let client = shared.next_client.fetch_add(1, Ordering::SeqCst);
    let (hello, mut control) = match &shared.control {
        None => (shared.hello.to_string(), None),
        Some(setup) => {
            let nonce = match control::random_nonce() {
                Ok(nonce) => nonce,
                Err(error) => {
                    eprintln!("sdv-twin: {peer}: no random nonce: {error}");
                    return;
                }
            };
            let hello =
                protocol::hello_with_control(&shared.hello, &nonce, setup.control.deadman());
            let state = ClientControl {
                setup,
                session: Session::new(&setup.key, &nonce),
                client,
                announced: None,
            };
            (hello, Some(state))
        }
    };
    let _release = control.as_ref().map(|c| ControlRelease {
        control: &c.setup.control,
        client,
    });
    if ws.send(Message::text(hello)).is_err() {
        return;
    }
    // Say who holds control right away, so the browser knows before it sends anything.
    if let Some(control) = control.as_mut() {
        if !announce_holder(&mut ws, control, None) {
            return;
        }
    }
    let poll = if control.is_some() {
        CONTROL_POLL
    } else {
        CLIENT_POLL
    };
    let mut seen = 0;
    while !shared.stop.load(Ordering::SeqCst) {
        if let Some((seq, frame)) = shared.hub.wait_newer(seen, poll) {
            seen = seq;
            if ws.send(Message::text(&*frame)).is_err() {
                return;
            }
        }
        if !drain_incoming(&mut ws, control.as_mut()) {
            return;
        }
        if let Some(control) = control.as_mut() {
            if !announce_holder(&mut ws, control, None) {
                return;
            }
        }
    }
    let _ = ws.close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "relay stopping".into(),
    }));
    let _ = ws.flush();
}

/// Tell the browser who holds control whenever that changes for it (claim, release, another
/// browser, deadman). `reason` forces a message, e.g. to answer a refused claim.
fn announce_holder(
    ws: &mut WebSocket<TcpStream>,
    control: &mut ClientControl<'_>,
    reason: Option<&str>,
) -> bool {
    let holder = control.setup.control.holder_for(control.client);
    if reason.is_none() && control.announced == Some(holder) {
        return true;
    }
    control.announced = Some(holder);
    ws.send(Message::text(protocol::control_status(holder, reason)))
        .is_ok()
}

/// Read whatever the browser sent. Returns false once the connection ends. tungstenite answers
/// pings and close frames itself. Without control, nothing a browser sends changes anything.
fn drain_incoming(
    ws: &mut WebSocket<TcpStream>,
    mut control: Option<&mut ClientControl<'_>>,
) -> bool {
    loop {
        match ws.read() {
            Ok(Message::Close(_)) => {
                let _ = ws.flush();
                return false;
            }
            Ok(Message::Text(text)) => {
                if let Some(control) = control.as_deref_mut() {
                    if !handle_request(ws, control, text.as_str()) {
                        return false;
                    }
                }
            }
            // Binary, ping, and pong messages change nothing.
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

/// Act on one message from a browser that may drive. Returns false to close the connection.
fn handle_request(
    ws: &mut WebSocket<TcpStream>,
    control: &mut ClientControl<'_>,
    text: &str,
) -> bool {
    let shared = &control.setup.control;
    let now = Instant::now();
    match control.session.verify(text) {
        Ok((_, Request::Claim)) => {
            let reason = if shared.claim(control.client, now) {
                "claimed"
            } else {
                "busy"
            };
            announce_holder(ws, control, Some(reason))
        }
        Ok((seq, Request::Drive(command))) => {
            // A drive from a browser that lost control (deadman, released) is ignored; the next
            // status message tells it.
            shared.drive(control.client, command, seq, now);
            true
        }
        Ok((_, Request::Release)) => {
            shared.release(control.client);
            announce_holder(ws, control, Some("released"))
        }
        Err(Rejected::NotControl) => true,
        Err(rejected) => {
            let reason = match rejected {
                Rejected::BadTag => "bad_tag",
                Rejected::Stale => "stale",
                _ => "invalid",
            };
            if ws
                .send(Message::text(protocol::control_error(reason)))
                .is_err()
            {
                return false;
            }
            if control.session.bad_in_a_row() >= control::MAX_BAD_MESSAGES {
                let _ = ws.close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "authentication failed (wrong control key?)".into(),
                }));
                let _ = ws.flush();
                return false;
            }
            true
        }
    }
}
