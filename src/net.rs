//! One TCP connection over a raw Ethernet link, in userspace.
//!
//! The stock P1 AIO's USB network is an RNDIS gadget with a fixed address
//! (`usb0` is set to 192.168.3.99 by stock's `usb_gadget_configfs.sh`) and no
//! DHCP server on it. Using the OS's network would mean giving the PC's
//! adapter a static 192.168.3.x address, which needs administrator rights on
//! every platform, and macOS has no RNDIS driver at all. So the companion
//! carries the TCP connection itself: `rndis::RndisLink` moves Ethernet
//! frames, smoltcp (here) runs ARP/IPv4/TCP on them with the PC's address,
//! and the connection is handed to the caller as one end of a local socket
//! pair. libssh2 needs a real socket to read and write (`ssh2` takes anything
//! with a raw socket), and a socket pair is one: a Unix socket pair on macOS
//! and Linux, a loopback TCP pair on Windows.
//!
//! A worker thread owns the link and the stack. Each turn it reads frames
//! from the link, steps smoltcp, moves bytes between the TCP socket and the
//! local socket, and steps smoltcp again so new data leaves at once.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant as StdInstant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};

/// The local socket the connection is handed out as.
#[cfg(unix)]
pub type LocalStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type LocalStream = std::net::TcpStream;

/// Two connected local sockets.
#[cfg(unix)]
fn local_pair() -> std::io::Result<(LocalStream, LocalStream)> {
    LocalStream::pair()
}

/// Two connected local sockets: a loopback TCP pair. The listener takes only
/// the connection made from our own socket, so no other local program can
/// slip in between.
#[cfg(windows)]
fn local_pair() -> std::io::Result<(LocalStream, LocalStream)> {
    use std::net::{Ipv4Addr, TcpListener};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ours = LocalStream::connect(listener.local_addr()?)?;
    let want = ours.local_addr()?;
    listener.set_nonblocking(true)?;
    let deadline = StdInstant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((theirs, from)) if from == want => {
                theirs.set_nonblocking(false)?;
                ours.set_nodelay(true)?;
                theirs.set_nodelay(true)?;
                return Ok((ours, theirs));
            }
            Ok(_) => {} // someone else: drop it
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if StdInstant::now() >= deadline {
                    return Err(std::io::Error::new(ErrorKind::TimedOut, "loopback socket pair"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Something that sends and receives whole Ethernet frames: the RNDIS gadget,
/// or, in tests, an in-memory peer.
pub trait FrameLink: Send {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), String>;
    /// Frames received within `timeout_ms`; empty when none arrived.
    fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<Vec<u8>>, String>;
    /// The Ethernet address this end uses.
    fn mac(&self) -> [u8; 6];
    /// The largest Ethernet frame (header included) the link carries.
    fn max_frame(&self) -> usize;
}

/// Where to connect, and as whom.
#[derive(Debug, Clone, Copy)]
pub struct TunnelConfig {
    pub local: Ipv4Address,
    pub prefix_len: u8,
    pub remote: Ipv4Address,
    pub port: u16,
    pub connect_timeout: Duration,
}

impl TunnelConfig {
    /// The stock P1 AIO: it is 192.168.3.99 on its USB network, SSH on 22;
    /// the PC takes 192.168.3.50, the address stock's own instructions use.
    pub fn stock_aio() -> TunnelConfig {
        TunnelConfig {
            local: Ipv4Address::new(192, 168, 3, 50),
            prefix_len: 24,
            remote: Ipv4Address::new(192, 168, 3, 99),
            port: 22,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// The address some stock units take instead (the install's README names
    /// it as the one to try when .99 does not answer).
    pub fn stock_aio_other() -> TunnelConfig {
        TunnelConfig { remote: Ipv4Address::new(192, 168, 3, 100), ..TunnelConfig::stock_aio() }
    }
}

/// A connected tunnel: read and write `stream` as the TCP connection.
pub struct Tunnel {
    pub stream: LocalStream,
    worker: Option<JoinHandle<Result<(), String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// How long the worker gets to close the connection once the caller is done,
/// before it is told to stop: a unit that no longer answers never closes it.
const FINISH_GRACE: Duration = Duration::from_secs(8);

impl Tunnel {
    /// Wait for the worker after the caller has closed its end; returns the
    /// worker's error, if it stopped on one. Never waits for ever: past
    /// FINISH_GRACE the worker is stopped (and says so).
    pub fn finish(mut self) -> Result<(), String> {
        let _ = self.stream.shutdown(Shutdown::Both);
        let Some(h) = self.worker.take() else { return Ok(()) };
        let until = StdInstant::now() + FINISH_GRACE;
        while !h.is_finished() && StdInstant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        h.join().unwrap_or_else(|_| Err("network worker panicked".into()))
    }
}

/// Connect over `link` and return the connection as a local socket.
pub fn open<L: FrameLink + 'static>(link: L, cfg: TunnelConfig) -> Result<Tunnel, String> {
    let (ours, theirs) = local_pair().map_err(|e| format!("local socket pair: {e}"))?;
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let worker = std::thread::Builder::new()
        .name("aio-net".into())
        .spawn(move || run(link, cfg, theirs, ready_tx, &stopped))
        .map_err(|e| format!("network worker: {e}"))?;
    match ready_rx.recv_timeout(cfg.connect_timeout + Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(Tunnel { stream: ours, worker: Some(worker), stop }),
        Ok(Err(e)) => {
            let _ = worker.join();
            Err(e)
        }
        Err(_) => {
            drop(ours);
            let _ = worker.join();
            Err(format!("no connection to {}:{} (timed out)", cfg.remote, cfg.port))
        }
    }
}

// ---- smoltcp device over a FrameLink ---------------------------------------

struct LinkDevice<L> {
    link: L,
    rx: VecDeque<Vec<u8>>,
    error: Option<String>,
    mtu: usize,
}

struct Rx(Vec<u8>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct Tx<'a, L> {
    link: &'a mut L,
    error: &'a mut Option<String>,
}

impl<L: FrameLink> TxToken for Tx<'_, L> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0u8; len];
        let r = f(&mut frame);
        if let Err(e) = self.link.send_frame(&frame) {
            self.error.get_or_insert(e);
        }
        r
    }
}

impl<L: FrameLink> Device for LinkDevice<L> {
    type RxToken<'a>
        = Rx
    where
        Self: 'a;
    type TxToken<'a>
        = Tx<'a, L>
    where
        Self: 'a;

    fn receive(&mut self, _now: Instant) -> Option<(Rx, Tx<'_, L>)> {
        let frame = self.rx.pop_front()?;
        Some((Rx(frame), Tx { link: &mut self.link, error: &mut self.error }))
    }

    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_, L>> {
        Some(Tx { link: &mut self.link, error: &mut self.error })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

// ---- the worker ------------------------------------------------------------

const TCP_BUFFER: usize = 64 * 1024;
const CHUNK: usize = 16 * 1024;
/// How long one turn waits for frames when nothing is moving.
const IDLE_WAIT_MS: u32 = 2;
/// After both sides are done, how long to keep stepping so our FIN and the
/// last ACKs leave before the worker returns.
const LINGER: Duration = Duration::from_secs(3);

fn run<L: FrameLink>(
    link: L,
    cfg: TunnelConfig,
    mut app: LocalStream,
    ready: mpsc::Sender<Result<(), String>>,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    let start = StdInstant::now();
    let now = || Instant::from_millis(start.elapsed().as_millis() as i64);

    let mtu = link.max_frame().min(1514);
    let mac = link.mac();
    let mut dev = LinkDevice { link, rx: VecDeque::new(), error: None, mtu };

    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    config.random_seed = start.elapsed().as_nanos() as u64 ^ 0x9e37_79b9_7f4a_7c15;
    let mut iface = Interface::new(config, &mut dev, now());
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(cfg.local), cfg.prefix_len));
    });

    let socket = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
        tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
    );
    let mut sockets = SocketSet::new(Vec::new());
    let handle: SocketHandle = sockets.add(socket);
    // A fresh local port each run, so a connection the unit still holds in
    // TIME-WAIT from an earlier attempt is not hit again.
    let local_port = 49152 + (start.elapsed().as_nanos() as u16 % 16000);
    {
        let sock = sockets.get_mut::<tcp::Socket>(handle);
        sock.connect(iface.context(), (IpAddress::Ipv4(cfg.remote), cfg.port), local_port)
            .map_err(|e| format!("connect: {e:?}"))?;
    }

    // Connect.
    let deadline = StdInstant::now() + cfg.connect_timeout;
    loop {
        if let Err(e) = step(&mut iface, &mut dev, &mut sockets, now()) {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
        let sock = sockets.get_mut::<tcp::Socket>(handle);
        match sock.state() {
            tcp::State::Established => break,
            tcp::State::Closed => {
                let e = format!("{}:{} refused the connection", cfg.remote, cfg.port);
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
            _ => {}
        }
        if StdInstant::now() >= deadline {
            let e = format!("no answer from {}:{} (is the unit on stock and plugged in?)", cfg.remote, cfg.port);
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    }
    let _ = ready.send(Ok(()));

    app.set_nonblocking(true).map_err(|e| format!("local socket: {e}"))?;
    let mut to_app: Vec<u8> = Vec::new(); // received over TCP, not yet given to the app
    let mut app_done = false; // the app closed its sending side
    let mut tcp_done = false; // the unit closed its sending side and all of it reached the app
    let mut buf = vec![0u8; CHUNK];
    let mut linger_until: Option<StdInstant> = None;

    loop {
        step(&mut iface, &mut dev, &mut sockets, now())?;
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(format!("{}:{} stopped answering: the connection was dropped unclosed", cfg.remote, cfg.port));
        }
        let sock = sockets.get_mut::<tcp::Socket>(handle);

        // App -> TCP.
        if !app_done && sock.can_send() {
            let room = sock.send_capacity() - sock.send_queue();
            if room > 0 {
                match app.read(&mut buf[..room.min(CHUNK)]) {
                    Ok(0) => {
                        app_done = true;
                        sock.close();
                    }
                    Ok(n) => {
                        let sent = sock.send_slice(&buf[..n]).map_err(|e| format!("tcp send: {e:?}"))?;
                        debug_assert_eq!(sent, n);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if gone(&e) => {
                        app_done = true;
                        sock.close();
                    }
                    Err(e) => return Err(format!("local socket read: {e}")),
                }
            }
        }

        // TCP -> app.
        if to_app.is_empty() && sock.can_recv() {
            let n = sock.recv_slice(&mut buf).map_err(|e| format!("tcp recv: {e:?}"))?;
            to_app.extend_from_slice(&buf[..n]);
        }
        if !to_app.is_empty() {
            match app.write(&to_app) {
                Ok(n) => {
                    to_app.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if gone(&e) => {
                    // The app is gone: drop what the unit still sends.
                    to_app.clear();
                    tcp_done = true;
                    if !app_done {
                        app_done = true;
                        sock.close();
                    }
                }
                Err(e) => return Err(format!("local socket write: {e}")),
            }
        }
        if !tcp_done && !sock.may_recv() && !sock.can_recv() && to_app.is_empty() {
            tcp_done = true;
            let _ = app.shutdown(Shutdown::Write); // the app reads end-of-stream
        }

        // Both directions finished, or the connection is gone.
        let state = sock.state();
        if matches!(state, tcp::State::Closed | tcp::State::TimeWait) && to_app.is_empty() {
            if !tcp_done {
                let _ = app.shutdown(Shutdown::Write);
            }
            if state == tcp::State::Closed && !app_done {
                return Err(format!("{}:{} closed the connection", cfg.remote, cfg.port));
            }
            return Ok(());
        }
        if app_done && tcp_done {
            let until = *linger_until.get_or_insert_with(|| StdInstant::now() + LINGER);
            if StdInstant::now() >= until {
                return Ok(());
            }
        }

        step(&mut iface, &mut dev, &mut sockets, now())?;
    }
}

/// The local peer went away (its socket closed under us).
fn gone(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)
}

/// Read what the link has, then let smoltcp process it and send.
fn step<L: FrameLink>(
    iface: &mut Interface,
    dev: &mut LinkDevice<L>,
    sockets: &mut SocketSet<'_>,
    now: Instant,
) -> Result<(), String> {
    let wait = if dev.rx.is_empty() { IDLE_WAIT_MS } else { 0 };
    for frame in dev.link.poll_frames(wait)? {
        dev.rx.push_back(frame);
    }
    iface.poll(now, dev, sockets);
    match dev.error.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---- test kit --------------------------------------------------------------
//
// An in-memory Ethernet cable and stand-ins for the unit, used here and by
// `aio`'s end-to-end test.

#[cfg(test)]
pub(crate) mod testkit {
    use super::*;
    use std::net::TcpStream;
    use std::sync::{Arc, Condvar, Mutex};

    pub const PC_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x50];
    pub const UNIT_MAC: [u8; 6] = [0xDA, 0xAB, 0xC2, 0xD0, 0x2F, 0xF5];
    pub const UNIT_IP: Ipv4Address = Ipv4Address::new(192, 168, 3, 99);

    /// One direction of the cable.
    #[derive(Default)]
    struct Wire {
        frames: Mutex<VecDeque<Vec<u8>>>,
        ready: Condvar,
    }

    /// One end of the cable.
    pub struct End {
        tx: Arc<Wire>,
        rx: Arc<Wire>,
        mac: [u8; 6],
    }

    pub fn cable() -> (End, End) {
        let ab = Arc::new(Wire::default());
        let ba = Arc::new(Wire::default());
        (End { tx: ab.clone(), rx: ba.clone(), mac: PC_MAC }, End { tx: ba, rx: ab, mac: UNIT_MAC })
    }

    impl FrameLink for End {
        fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
            self.tx.frames.lock().unwrap().push_back(frame.to_vec());
            self.tx.ready.notify_all();
            Ok(())
        }
        fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<Vec<u8>>, String> {
            let mut q = self.rx.frames.lock().unwrap();
            if q.is_empty() && timeout_ms > 0 {
                q = self.rx.ready.wait_timeout(q, Duration::from_millis(timeout_ms as u64)).unwrap().0;
            }
            Ok(q.drain(..).collect())
        }
        fn mac(&self) -> [u8; 6] {
            self.mac
        }
        fn max_frame(&self) -> usize {
            1514
        }
    }

    /// The unit's network stack: smoltcp at 192.168.3.99 with one TCP socket
    /// listening on `port`. `serve` is called each turn with the socket and
    /// says whether it is done.
    fn unit(
        link: End,
        port: u16,
        mut serve: impl FnMut(&mut tcp::Socket, bool) -> bool + Send + 'static,
    ) -> JoinHandle<()> {
        std::thread::spawn(move || {
            let start = StdInstant::now();
            let now = || Instant::from_millis(start.elapsed().as_millis() as i64);
            let mac = link.mac;
            let mut dev = LinkDevice { link, rx: VecDeque::new(), error: None, mtu: 1514 };
            let mut iface =
                Interface::new(Config::new(HardwareAddress::Ethernet(EthernetAddress(mac))), &mut dev, now());
            iface.update_ip_addrs(|a| {
                let _ = a.push(IpCidr::new(IpAddress::Ipv4(UNIT_IP), 24));
            });
            let mut sockets = SocketSet::new(Vec::new());
            let h = sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
            ));
            sockets.get_mut::<tcp::Socket>(h).listen(port).unwrap();
            // Established at least once. Before that (SYN-RECEIVED) smoltcp
            // reports may_recv() false, which must not read as "finished".
            let mut opened = false;
            let deadline = StdInstant::now() + Duration::from_secs(120);
            while StdInstant::now() < deadline {
                step(&mut iface, &mut dev, &mut sockets, now()).unwrap();
                let s = sockets.get_mut::<tcp::Socket>(h);
                if s.state() == tcp::State::Established {
                    opened = true;
                }
                if serve(s, opened) || (opened && s.state() == tcp::State::Closed) {
                    break;
                }
            }
            // A few more turns so the last FIN/ACKs leave.
            for _ in 0..50 {
                let _ = step(&mut iface, &mut dev, &mut sockets, now());
            }
        })
    }

    /// A unit that answers each byte with `f(byte)` and closes after the PC.
    pub fn echo_unit(link: End, port: u16, f: fn(u8) -> u8) -> JoinHandle<()> {
        let mut buf = vec![0u8; CHUNK];
        unit(link, port, move |s, opened| {
            if s.can_recv() && s.can_send() {
                let room = s.send_capacity() - s.send_queue();
                let n = s.recv_slice(&mut buf[..room.min(CHUNK)]).unwrap();
                let out: Vec<u8> = buf[..n].iter().map(|&b| f(b)).collect();
                s.send_slice(&out).unwrap();
            }
            if opened && !s.may_recv() && s.send_queue() == 0 {
                s.close();
            }
            false
        })
    }

    /// A unit whose `port` is relayed to a real TCP server (a dropbear).
    pub fn relay_unit(link: End, port: u16, upstream: String) -> JoinHandle<()> {
        let mut up: Option<TcpStream> = None;
        let mut to_up: Vec<u8> = Vec::new();
        let (mut pc_done, mut up_done) = (false, false);
        let mut buf = vec![0u8; CHUNK];
        unit(link, port, move |s, opened| {
            if !opened {
                return false;
            }
            let u = up.get_or_insert_with(|| {
                let t = TcpStream::connect(&upstream).expect("upstream");
                t.set_nonblocking(true).unwrap();
                t
            });
            // PC -> server.
            if to_up.is_empty() && s.can_recv() {
                let n = s.recv_slice(&mut buf).unwrap();
                to_up.extend_from_slice(&buf[..n]);
            }
            if !to_up.is_empty() {
                match u.write(&to_up) {
                    Ok(n) => {
                        to_up.drain(..n);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => to_up.clear(),
                }
            }
            if !pc_done && !s.may_recv() && !s.can_recv() && to_up.is_empty() {
                pc_done = true;
                let _ = u.shutdown(Shutdown::Write);
            }
            // Server -> PC.
            if !up_done && s.can_send() {
                let room = s.send_capacity() - s.send_queue();
                if room > 0 {
                    match u.read(&mut buf[..room.min(CHUNK)]) {
                        Ok(0) => {
                            up_done = true;
                            s.close();
                        }
                        Ok(n) => {
                            s.send_slice(&buf[..n]).unwrap();
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(_) => {
                            up_done = true;
                            s.close();
                        }
                    }
                }
            }
            false
        })
    }
}

#[cfg(test)]
pub(crate) fn test_cable() -> (testkit::End, testkit::End) {
    testkit::cable()
}

#[cfg(test)]
pub(crate) fn test_relay_unit(unit: testkit::End, port: u16, upstream: String) -> JoinHandle<()> {
    testkit::relay_unit(unit, port, upstream)
}

// ---- tests -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    #[test]
    fn tunnel_carries_bytes_both_ways_and_ends_cleanly() {
        let (pc, unit) = cable();
        let server = echo_unit(unit, 22, |b| b ^ 0x5a);

        let mut t = open(pc, TunnelConfig::stock_aio()).expect("connect");
        // More than the TCP buffers, so flow control and many turns are used.
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + 3) as u8).collect();
        let mut writer = t.stream.try_clone().unwrap();
        let send = data.clone();
        let w = std::thread::spawn(move || {
            writer.write_all(&send).unwrap();
            writer.shutdown(Shutdown::Write).unwrap();
        });
        let mut got = Vec::new();
        t.stream.read_to_end(&mut got).unwrap();
        w.join().unwrap();
        let expect: Vec<u8> = data.iter().map(|b| b ^ 0x5a).collect();
        assert_eq!(got.len(), expect.len());
        assert!(got == expect, "echoed bytes differ");
        t.finish().expect("worker");
        server.join().unwrap();
    }

    #[test]
    fn nothing_listening_is_reported() {
        let (pc, unit) = cable();
        // The unit answers ARP and resets the SYN: nothing on port 23 only.
        let server = echo_unit(unit, 23, |b| b);
        let cfg = TunnelConfig { connect_timeout: Duration::from_secs(3), ..TunnelConfig::stock_aio() };
        let err = open(pc, cfg).err().expect("must fail");
        assert!(err.contains("refused") || err.contains("no answer"), "{err}");
        drop(server); // the peer thread ends on its own deadline
    }

    #[test]
    fn a_silent_link_times_out() {
        let (pc, _unit) = cable();
        let cfg = TunnelConfig { connect_timeout: Duration::from_millis(500), ..TunnelConfig::stock_aio() };
        let err = open(pc, cfg).err().expect("must fail");
        assert!(err.contains("no answer"), "{err}");
    }
}
