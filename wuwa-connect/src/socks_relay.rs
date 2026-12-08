use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::local_gateway::{extract_http_host, extract_tls_sni};

const SCRATCH_SIZE: usize = 16 * 1024;
const UDP_HDR_RESERVE: usize = 22;
const HIGH_WATER: usize = 65_536;
const LOW_WATER: usize = 16_384;
const MAX_TCP_CONNS: usize = 256;
const MAX_UDP_SESSIONS: usize = 128;

const SNIFF_TIMEOUT: Duration = Duration::from_millis(2000);
const SNIFF_FRAG_GRACE: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(150);
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
enum RelayBackend {
    Socks5Upstream {
        addr: SocketAddr,
    },
    HttpProxyDirect {
        proxy_addr: SocketAddr,
        auth_hdr: Option<String>,
        bypass_private: bool,
    },
}

struct RelayHandle {
    stop: Arc<AtomicBool>,
    wake_fd: Arc<OwnedFd>,
    join: Option<JoinHandle<()>>,
}

static RELAY_HANDLE: OnceLock<Mutex<Option<RelayHandle>>> = OnceLock::new();

fn relay_slot() -> &'static Mutex<Option<RelayHandle>> {
    RELAY_HANDLE.get_or_init(|| Mutex::new(None))
}

pub fn stop_relay() {
    let mut guard = match relay_slot().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(mut handle) = guard.take() {
        handle.stop.store(true, Ordering::SeqCst);
        let one: [u8; 8] = 1u64.to_ne_bytes();
        unsafe {
            libc::write(handle.wake_fd.as_raw_fd(), one.as_ptr().cast(), one.len());
        }
        if let Some(j) = handle.join.take() {
            let _ = j.join();
        }
    }
}

pub fn start_socks_sni_relay(singbox_port: u16) -> Result<u16, String> {
    let backend = RelayBackend::Socks5Upstream {
        addr: SocketAddr::from(([127, 0, 0, 1], singbox_port)),
    };
    start_relay(backend)
}

pub fn start_direct_http_socks_proxy(
    host: &str,
    port: u16,
    username: Option<&str>,
    password: Option<&str>,
    bypass_private: bool,
) -> Result<u16, String> {
    let mut resolved = (host.trim(), port)
        .to_socket_addrs()
        .map_err(|e| format!("Resolve {host}:{port} failed: {e}"))?;
    let mut chosen: Option<SocketAddr> = None;
    for sa in &mut resolved {
        if sa.is_ipv4() {
            chosen = Some(sa);
            break;
        }
        if chosen.is_none() {
            chosen = Some(sa);
        }
    }
    let proxy_addr = chosen.ok_or_else(|| format!("No address for {host}:{port}"))?;

    let auth_hdr = match (username, password) {
        (Some(u), Some(p)) if !u.is_empty() => {
            Some(format!("Basic {}", STANDARD.encode(format!("{u}:{p}"))))
        }
        (Some(u), None) if !u.is_empty() => {
            Some(format!("Basic {}", STANDARD.encode(format!("{u}:"))))
        }
        _ => None,
    };

    start_relay(RelayBackend::HttpProxyDirect {
        proxy_addr,
        auth_hdr,
        bypass_private,
    })
}

fn start_relay(backend: RelayBackend) -> Result<u16, String> {
    stop_relay();

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("Bind SOCKS epoll relay failed: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Set listener nonblocking failed: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Listener local_addr failed: {e}"))?
        .port();

    let epfd_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd_raw < 0 {
        return Err(format!("epoll_create1 failed: {}", io::Error::last_os_error()));
    }
    let epfd = unsafe { OwnedFd::from_raw_fd(epfd_raw) };

    let efd_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if efd_raw < 0 {
        return Err(format!("eventfd failed: {}", io::Error::last_os_error()));
    }
    let wake_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(efd_raw) });

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let wake_bg = wake_fd.clone();

    let join = thread::Builder::new()
        .name("sonoro-socks-ep".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut reactor = Reactor::new(listener, epfd, wake_bg, stop_bg, backend);
            reactor.run();
        })
        .map_err(|e| format!("Spawn reactor failed: {e}"))?;

    let mut guard = match relay_slot().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *guard = Some(RelayHandle {
        stop,
        wake_fd,
        join: Some(join),
    });

    Ok(port)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FdOwner {
    Listener,
    WakeFd,
    TcpClient(u64),
    TcpUpstream(u64),
    UdpCtrl(u64),
    UdpClient(u64),
    UdpRemote4(u64),
    UdpRemote6(u64),
}

enum UpstreamKind {
    Socks5 {
        fwd_req: Vec<u8>,
    },
    HttpConnect {
        authority: String,
        auth_hdr: Option<String>,
    },
    Direct,
    Socks5UdpAssoc {
        orig_req: Vec<u8>,
    },
}

enum ConnectHsStage {
    TcpConnecting,
    SocksAwaitMethod,
    SocksAwaitReply,
    HttpAwait200,
}

enum TcpPhase {
    SocksGreeting,
    SocksRequest,
    Sniffing {
        orig_req: Vec<u8>,
        orig_host: String,
        orig_ip: Option<IpAddr>,
        dst_port: u16,
        deadline: Instant,
        first_byte_at: Option<Instant>,
    },
    Connecting {
        upstream_kind: UpstreamKind,
        client_acked: bool,
        hs_stage: ConnectHsStage,
    },
    Splicing,
}

struct TcpConn {
    c_fd: OwnedFd,
    c_in: Vec<u8>,
    c_out: Vec<u8>,
    c_eof: bool,
    c_wr_shut: bool,
    c_want_in: bool,
    c_want_out: bool,
    u_fd: Option<OwnedFd>,
    u_in: Vec<u8>,
    u_out: Vec<u8>,
    u_eof: bool,
    u_wr_shut: bool,
    u_want_in: bool,
    u_want_out: bool,
    is_udp_assoc: bool,
    phase: TcpPhase,
    last_active: Instant,
    phase_started: Instant,
}

impl TcpConn {
    fn new(c_fd: OwnedFd, now: Instant) -> Self {
        Self {
            c_fd,
            c_in: Vec::new(),
            c_out: Vec::new(),
            c_eof: false,
            c_wr_shut: false,
            c_want_in: true,
            c_want_out: false,
            u_fd: None,
            u_in: Vec::new(),
            u_out: Vec::new(),
            u_eof: false,
            u_wr_shut: false,
            u_want_in: false,
            u_want_out: false,
            is_udp_assoc: false,
            phase: TcpPhase::SocksGreeting,
            last_active: now,
            phase_started: now,
        }
    }
}

struct UdpSession {
    ctrl_fd: OwnedFd,
    ctrl_out: Vec<u8>,
    client_udp: OwnedFd,
    remote_udp4: OwnedFd,
    remote_udp6: Option<OwnedFd>,
    client_peer: Option<SocketAddr>,
    last_active: Instant,
}

struct Reactor {
    _listener: TcpListener,
    listener_fd: RawFd,
    epfd: OwnedFd,
    wake_fd: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    backend: RelayBackend,
    next_id: u64,
    fd_map: HashMap<RawFd, FdOwner>,
    tcp_conns: HashMap<u64, TcpConn>,
    udp_sessions: HashMap<u64, UdpSession>,
    scratch: Vec<u8>,
}

impl Reactor {
    fn new(
        listener: TcpListener,
        epfd: OwnedFd,
        wake_fd: Arc<OwnedFd>,
        stop: Arc<AtomicBool>,
        backend: RelayBackend,
    ) -> Self {
        let listener_fd = listener.as_raw_fd();
        let wake_raw = wake_fd.as_raw_fd();
        let mut fd_map = HashMap::new();
        let _ = epoll_add(epfd.as_raw_fd(), listener_fd, libc::EPOLLIN as u32);
        let _ = epoll_add(epfd.as_raw_fd(), wake_raw, libc::EPOLLIN as u32);
        fd_map.insert(listener_fd, FdOwner::Listener);
        fd_map.insert(wake_raw, FdOwner::WakeFd);

        Self {
            _listener: listener,
            listener_fd,
            epfd,
            wake_fd,
            stop,
            backend,
            next_id: 1,
            fd_map,
            tcp_conns: HashMap::new(),
            udp_sessions: HashMap::new(),
            scratch: vec![0u8; SCRATCH_SIZE],
        }
    }

    fn run(&mut self) {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 128];
        let mut last_sweep = Instant::now();

        while !self.stop.load(Ordering::Relaxed) {
            let nfds = unsafe {
                libc::epoll_wait(
                    self.epfd.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    1000,
                )
            };
            if nfds < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }

            let now = Instant::now();
            for i in 0..(nfds as usize) {
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
                let ev = events[i];
                let fd = ev.u64 as RawFd;
                let Some(&owner) = self.fd_map.get(&fd) else {
                    continue;
                };
                self.handle_event(owner, ev.events, now);
            }

            if self.stop.load(Ordering::Relaxed) {
                break;
            }

            if now.saturating_duration_since(last_sweep) >= Duration::from_secs(1) {
                self.sweep_timeouts(now);
                last_sweep = now;
            }
        }

        // Clean shutdown: deregister FDs before dropping OwnedFds
        let ep = self.epfd.as_raw_fd();
        for &fd in self.fd_map.keys() {
            epoll_del(ep, fd);
        }
        self.fd_map.clear();
        self.tcp_conns.clear();
        self.udp_sessions.clear();
    }

    fn handle_event(&mut self, owner: FdOwner, events: u32, now: Instant) {
        match owner {
            FdOwner::WakeFd => {
                let mut tmp = [0u8; 8];
                unsafe {
                    libc::read(self.wake_fd.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len());
                }
            }
            FdOwner::Listener => {
                self.accept_pending(now);
            }
            FdOwner::TcpClient(id) => {
                self.handle_tcp_client_event(id, events, now);
            }
            FdOwner::TcpUpstream(id) => {
                self.handle_tcp_upstream_event(id, events, now);
            }
            FdOwner::UdpCtrl(id) => {
                self.handle_udp_ctrl_event(id, events);
            }
            FdOwner::UdpClient(id) => {
                self.handle_udp_client_event(id, events, now);
            }
            FdOwner::UdpRemote4(id) => {
                self.handle_udp_remote_event(id, false, events, now);
            }
            FdOwner::UdpRemote6(id) => {
                self.handle_udp_remote_event(id, true, events, now);
            }
        }
    }

    fn accept_pending(&mut self, now: Instant) {
        for _ in 0..32 {
            let cfd = unsafe {
                libc::accept4(
                    self.listener_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            if cfd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            let owned = unsafe { OwnedFd::from_raw_fd(cfd) };
            set_tcp_sock_opts(owned.as_raw_fd());

            if self.tcp_conns.len() >= MAX_TCP_CONNS {
                self.evict_oldest_tcp();
            }

            let id = self.next_id;
            self.next_id += 1;
            let raw = owned.as_raw_fd();
            if epoll_add(
                self.epfd.as_raw_fd(),
                raw,
                (libc::EPOLLIN | libc::EPOLLRDHUP) as u32,
            ) < 0
            {
                continue;
            }
            self.fd_map.insert(raw, FdOwner::TcpClient(id));
            self.tcp_conns.insert(id, TcpConn::new(owned, now));
        }
    }

    fn evict_oldest_tcp(&mut self) {
        let victim = self
            .tcp_conns
            .iter()
            .filter(|(_, c)| !c.is_udp_assoc)
            .min_by_key(|(_, c)| c.last_active)
            .or_else(|| self.tcp_conns.iter().min_by_key(|(_, c)| c.last_active))
            .map(|(&id, _)| id);
        if let Some(id) = victim {
            self.close_tcp_conn(id);
        }
    }

    fn evict_oldest_udp(&mut self) {
        if let Some(id) = self
            .udp_sessions
            .iter()
            .min_by_key(|(_, s)| s.last_active)
            .map(|(&id, _)| id)
        {
            self.close_udp_session(id);
        }
    }

    fn close_tcp_conn(&mut self, id: u64) {
        if let Some(conn) = self.tcp_conns.remove(&id) {
            let ep = self.epfd.as_raw_fd();
            let cfd = conn.c_fd.as_raw_fd();
            epoll_del(ep, cfd);
            self.fd_map.remove(&cfd);
            if let Some(ufd) = conn.u_fd.as_ref().map(|f| f.as_raw_fd()) {
                epoll_del(ep, ufd);
                self.fd_map.remove(&ufd);
            }
        }
    }

    fn close_udp_session(&mut self, id: u64) {
        if let Some(sess) = self.udp_sessions.remove(&id) {
            let ep = self.epfd.as_raw_fd();
            for fd in [
                Some(sess.ctrl_fd.as_raw_fd()),
                Some(sess.client_udp.as_raw_fd()),
                Some(sess.remote_udp4.as_raw_fd()),
                sess.remote_udp6.as_ref().map(|f| f.as_raw_fd()),
            ]
            .into_iter()
            .flatten()
            {
                epoll_del(ep, fd);
                self.fd_map.remove(&fd);
            }
        }
    }

    fn sync_tcp_epoll(&self, id: u64) {
        let Some(conn) = self.tcp_conns.get(&id) else {
            return;
        };
        let ep = self.epfd.as_raw_fd();
        let mut cev = libc::EPOLLRDHUP as u32;
        if conn.c_want_in {
            cev |= libc::EPOLLIN as u32;
        }
        if conn.c_want_out {
            cev |= libc::EPOLLOUT as u32;
        }
        epoll_mod(ep, conn.c_fd.as_raw_fd(), cev);

        if let Some(u_fd) = conn.u_fd.as_ref() {
            let mut uev = libc::EPOLLRDHUP as u32;
            if conn.u_want_in {
                uev |= libc::EPOLLIN as u32;
            }
            if conn.u_want_out {
                uev |= libc::EPOLLOUT as u32;
            }
            epoll_mod(ep, u_fd.as_raw_fd(), uev);
        }
    }

    fn handle_tcp_client_event(&mut self, id: u64, events: u32, now: Instant) {
        let readable = (events & (libc::EPOLLIN | libc::EPOLLHUP | libc::EPOLLRDHUP | libc::EPOLLERR) as u32) != 0;
        let writable = (events & libc::EPOLLOUT as u32) != 0;

        if writable {
            let flush_res = {
                let Some(conn) = self.tcp_conns.get_mut(&id) else {
                    return;
                };
                flush_queue(conn.c_fd.as_raw_fd(), &mut conn.c_out)
            };
            match flush_res {
                Ok(()) => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return;
                    };
                    if conn.c_out.is_empty() {
                        conn.c_out.shrink_to(0);
                        conn.c_want_out = false;
                        if matches!(conn.phase, TcpPhase::Splicing) {
                            if conn.u_eof && !conn.c_wr_shut {
                                unsafe {
                                    libc::shutdown(conn.c_fd.as_raw_fd(), libc::SHUT_WR);
                                }
                                conn.c_wr_shut = true;
                            }
                            if !conn.u_eof {
                                conn.u_want_in = true;
                            }
                        }
                    }
                    conn.last_active = now;
                }
                Err(_) => {
                    self.close_tcp_conn(id);
                    return;
                }
            }
        }

        if readable {
            let is_splicing = self
                .tcp_conns
                .get(&id)
                .map(|c| matches!(c.phase, TcpPhase::Splicing))
                .unwrap_or(false);

            if is_splicing {
                if !self.splice_read_client(id, now) {
                    return;
                }
            } else {
                if !self.handshake_read_client(id, now) {
                    return;
                }
            }
        }

        // Check if splicing connection is completely finished
        let done = self
            .tcp_conns
            .get(&id)
            .map(|c| {
                matches!(c.phase, TcpPhase::Splicing)
                    && c.c_eof
                    && c.u_eof
                    && c.c_out.is_empty()
                    && c.u_out.is_empty()
            })
            .unwrap_or(false);
        if done {
            self.close_tcp_conn(id);
            return;
        }

        if (events & libc::EPOLLERR as u32) != 0 {
            let should_close = self
                .tcp_conns
                .get(&id)
                .map(|c| !matches!(c.phase, TcpPhase::Splicing) || c.c_eof || c.c_out.is_empty())
                .unwrap_or(false);
            if should_close && !writable {
                // Only keep open if socket wasn't actually dead
                if sock_has_error(
                    self.tcp_conns
                        .get(&id)
                        .map(|c| c.c_fd.as_raw_fd())
                        .unwrap_or(-1),
                ) {
                    self.close_tcp_conn(id);
                    return;
                }
            }
        }

        self.sync_tcp_epoll(id);
    }

    fn handle_tcp_upstream_event(&mut self, id: u64, events: u32, now: Instant) {
        let is_tcp_connecting = self
            .tcp_conns
            .get(&id)
            .map(|c| {
                matches!(
                    c.phase,
                    TcpPhase::Connecting {
                        hs_stage: ConnectHsStage::TcpConnecting,
                        ..
                    }
                )
            })
            .unwrap_or(false);

        if is_tcp_connecting {
            let Some(ufd) = self
                .tcp_conns
                .get(&id)
                .and_then(|c| c.u_fd.as_ref().map(|f| f.as_raw_fd()))
            else {
                self.close_tcp_conn(id);
                return;
            };
            if (events & (libc::EPOLLERR | libc::EPOLLHUP) as u32) != 0 && sock_has_error(ufd) {
                self.fail_connecting_with_socks_err(id);
                return;
            }
            if (events & libc::EPOLLOUT as u32) != 0 {
                if sock_has_error(ufd) {
                    self.fail_connecting_with_socks_err(id);
                    return;
                }
                self.on_upstream_connected(id, now);
            }
            self.sync_tcp_epoll(id);
            return;
        }

        let readable = (events & (libc::EPOLLIN | libc::EPOLLHUP | libc::EPOLLRDHUP | libc::EPOLLERR) as u32) != 0;
        let writable = (events & libc::EPOLLOUT as u32) != 0;

        if writable {
            let flush_res = {
                let Some(conn) = self.tcp_conns.get_mut(&id) else {
                    return;
                };
                let Some(ufd) = conn.u_fd.as_ref().map(|f| f.as_raw_fd()) else {
                    return;
                };
                flush_queue(ufd, &mut conn.u_out)
            };
            match flush_res {
                Ok(()) => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return;
                    };
                    if conn.u_out.is_empty() {
                        conn.u_out.shrink_to(0);
                        conn.u_want_out = false;
                        if matches!(conn.phase, TcpPhase::Splicing) {
                            if conn.c_eof && !conn.u_wr_shut {
                                if let Some(u_fd) = conn.u_fd.as_ref() {
                                    unsafe {
                                        libc::shutdown(u_fd.as_raw_fd(), libc::SHUT_WR);
                                    }
                                }
                                conn.u_wr_shut = true;
                            }
                            if !conn.c_eof {
                                conn.c_want_in = true;
                            }
                        }
                    }
                    conn.last_active = now;
                }
                Err(_) => {
                    self.close_tcp_conn(id);
                    return;
                }
            }
        }

        if readable {
            let is_splicing = self
                .tcp_conns
                .get(&id)
                .map(|c| matches!(c.phase, TcpPhase::Splicing))
                .unwrap_or(false);
            if is_splicing {
                if !self.splice_read_upstream(id, now) {
                    return;
                }
            } else {
                if !self.handshake_read_upstream(id, now) {
                    return;
                }
            }
        }

        let done = self
            .tcp_conns
            .get(&id)
            .map(|c| {
                matches!(c.phase, TcpPhase::Splicing)
                    && c.c_eof
                    && c.u_eof
                    && c.c_out.is_empty()
                    && c.u_out.is_empty()
            })
            .unwrap_or(false);
        if done {
            self.close_tcp_conn(id);
            return;
        }

        self.sync_tcp_epoll(id);
    }

    fn handshake_read_client(&mut self, id: u64, now: Instant) -> bool {
        let Some(cfd) = self.tcp_conns.get(&id).map(|c| c.c_fd.as_raw_fd()) else {
            return false;
        };
        let mut got_eof = false;
        for _ in 0..4 {
            let space_ok = self
                .tcp_conns
                .get(&id)
                .map(|c| c.c_in.len() < HIGH_WATER)
                .unwrap_or(false);
            if !space_ok {
                break;
            }
            match nb_read(cfd, &mut self.scratch) {
                NbRead::Data(n) => {
                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        conn.c_in.extend_from_slice(&self.scratch[..n]);
                        conn.last_active = now;
                    }
                }
                NbRead::Eof => {
                    got_eof = true;
                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        conn.c_eof = true;
                        conn.c_want_in = false;
                    }
                    break;
                }
                NbRead::WouldBlock => break,
                NbRead::Err => {
                    self.close_tcp_conn(id);
                    return false;
                }
            }
        }

        loop {
            let stage = match self.tcp_conns.get(&id).map(|c| &c.phase) {
                Some(TcpPhase::SocksGreeting) => 0,
                Some(TcpPhase::SocksRequest) => 1,
                Some(TcpPhase::Sniffing { .. }) => 2,
                _ => return true,
            };

            match stage {
                0 => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return false;
                    };
                    if conn.c_in.len() < 2 {
                        if got_eof {
                            self.close_tcp_conn(id);
                            return false;
                        }
                        break;
                    }
                    if conn.c_in[0] != 0x05 {
                        self.close_tcp_conn(id);
                        return false;
                    }
                    let nmethods = conn.c_in[1] as usize;
                    if conn.c_in.len() < 2 + nmethods {
                        if got_eof {
                            self.close_tcp_conn(id);
                            return false;
                        }
                        break;
                    }
                    conn.c_in.drain(..2 + nmethods);
                    conn.c_out.extend_from_slice(&[0x05, 0x00]);
                    if flush_queue(conn.c_fd.as_raw_fd(), &mut conn.c_out).is_err() {
                        self.close_tcp_conn(id);
                        return false;
                    }
                    if conn.c_out.is_empty() {
                        conn.c_out.shrink_to(0);
                        conn.c_want_out = false;
                    } else {
                        conn.c_want_out = true;
                    }
                    conn.phase = TcpPhase::SocksRequest;
                    conn.phase_started = now;
                }
                1 => {
                    let parsed = {
                        let Some(conn) = self.tcp_conns.get(&id) else {
                            return false;
                        };
                        match parse_socks5_request(&conn.c_in) {
                            ParseReq::Incomplete => {
                                if got_eof {
                                    self.close_tcp_conn(id);
                                    return false;
                                }
                                return true;
                            }
                            ParseReq::Invalid => {
                                self.close_tcp_conn(id);
                                return false;
                            }
                            ParseReq::Ok(p) => p,
                        }
                    };

                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        conn.c_in.drain(..parsed.req_len);
                    }

                    if parsed.cmd == 0x03 {
                        self.handle_udp_associate(id, parsed.raw_req, now);
                        return self.tcp_conns.contains_key(&id);
                    }
                    if parsed.cmd != 0x01 {
                        self.close_tcp_conn(id);
                        return false;
                    }

                    let should_sniff = (parsed.atyp == 0x01 || parsed.atyp == 0x04)
                        && (parsed.dst_port == 443 || parsed.dst_port == 80);

                    if should_sniff {
                        let Some(conn) = self.tcp_conns.get_mut(&id) else {
                            return false;
                        };
                        conn.c_out
                            .extend_from_slice(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]);
                        if flush_queue(conn.c_fd.as_raw_fd(), &mut conn.c_out).is_err() {
                            self.close_tcp_conn(id);
                            return false;
                        }
                        if conn.c_out.is_empty() {
                            conn.c_out.shrink_to(0);
                            conn.c_want_out = false;
                        } else {
                            conn.c_want_out = true;
                        }
                        let first_byte_at = if conn.c_in.is_empty() { None } else { Some(now) };
                        conn.phase = TcpPhase::Sniffing {
                            orig_req: parsed.raw_req,
                            orig_host: parsed.host,
                            orig_ip: parsed.ip,
                            dst_port: parsed.dst_port,
                            deadline: now + SNIFF_TIMEOUT,
                            first_byte_at,
                        };
                        conn.phase_started = now;
                    } else {
                        self.begin_tcp_connect(
                            id,
                            false,
                            parsed.raw_req,
                            parsed.host,
                            parsed.ip,
                            parsed.dst_port,
                            None,
                            now,
                        );
                        return self.tcp_conns.contains_key(&id);
                    }
                }
                2 => {
                    if !self.try_advance_sniff(id, now) {
                        return self.tcp_conns.contains_key(&id);
                    }
                    break;
                }
                _ => break,
            }
        }

        self.tcp_conns.contains_key(&id)
    }

    fn try_advance_sniff(&mut self, id: u64, now: Instant) -> bool {
        let decision = {
            let Some(conn) = self.tcp_conns.get_mut(&id) else {
                return false;
            };
            let TcpPhase::Sniffing {
                orig_req,
                orig_host,
                orig_ip,
                dst_port,
                deadline,
                first_byte_at,
            } = &mut conn.phase
            else {
                return false;
            };

            if first_byte_at.is_none() && !conn.c_in.is_empty() {
                *first_byte_at = Some(now);
            }

            let mut ready = conn.c_eof || now >= *deadline || conn.c_in.len() >= 4096;
            let mut sniffed = None;

            if !conn.c_in.is_empty() {
                if *dst_port == 443 {
                    if let Some(d) = extract_tls_sni(&conn.c_in) {
                        sniffed = Some(d);
                        ready = true;
                    } else if conn.c_in[0] != 0x16 {
                        ready = true;
                    } else if conn.c_in.len() >= 5 {
                        let rec_len = u16::from_be_bytes([conn.c_in[3], conn.c_in[4]]) as usize;
                        if conn.c_in.len() >= (5 + rec_len).min(4096) {
                            ready = true;
                        }
                    }
                    if !ready {
                        if let Some(t0) = *first_byte_at {
                            if now.saturating_duration_since(t0) >= SNIFF_FRAG_GRACE {
                                ready = true;
                            }
                        }
                    }
                } else {
                    if let Some(d) = extract_http_host(&conn.c_in) {
                        sniffed = Some(d);
                        ready = true;
                    } else if conn.c_in.windows(4).any(|w| w == b"\r\n\r\n")
                        || !conn.c_in[0].is_ascii_uppercase()
                    {
                        ready = true;
                    }
                }
            }

            if !ready {
                return true;
            }
            if conn.c_eof && conn.c_in.is_empty() {
                None
            } else {
                Some((
                    std::mem::take(orig_req),
                    std::mem::take(orig_host),
                    *orig_ip,
                    *dst_port,
                    sniffed,
                ))
            }
        };

        let Some((orig_req, orig_host, orig_ip, dst_port, sniffed)) = decision else {
            self.close_tcp_conn(id);
            return false;
        };

        self.begin_tcp_connect(
            id,
            true,
            orig_req,
            orig_host,
            orig_ip,
            dst_port,
            sniffed,
            now,
        );
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_tcp_connect(
        &mut self,
        id: u64,
        client_acked: bool,
        orig_req: Vec<u8>,
        orig_host: String,
        orig_ip: Option<IpAddr>,
        dst_port: u16,
        sniffed_domain: Option<String>,
        now: Instant,
    ) {
        let final_host = sniffed_domain.as_deref().unwrap_or(&orig_host);

        let (dial_addr, upstream_kind) = match &self.backend {
            RelayBackend::Socks5Upstream { addr } => {
                let mut fwd_req = orig_req;
                if let Some(d) = sniffed_domain {
                    let db = d.as_bytes();
                    if !db.is_empty() && db.len() <= 255 {
                        fwd_req.clear();
                        fwd_req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, db.len() as u8]);
                        fwd_req.extend_from_slice(db);
                        fwd_req.extend_from_slice(&dst_port.to_be_bytes());
                    }
                }
                (*addr, UpstreamKind::Socks5 { fwd_req })
            }
            RelayBackend::HttpProxyDirect {
                proxy_addr,
                auth_hdr,
                bypass_private,
            } => {
                let is_intercepted = final_host.contains("aki-config")
                    || final_host.contains("aki-gm-resources-back");
                if *bypass_private && !is_intercepted && orig_ip.map(is_private_ip).unwrap_or(false)
                {
                    (SocketAddr::new(orig_ip.unwrap(), dst_port), UpstreamKind::Direct)
                } else {
                    let authority = if final_host.contains(':') {
                        format!("[{final_host}]:{dst_port}")
                    } else {
                        format!("{final_host}:{dst_port}")
                    };
                    (
                        *proxy_addr,
                        UpstreamKind::HttpConnect {
                            authority,
                            auth_hdr: auth_hdr.clone(),
                        },
                    )
                }
            }
        };

        let Ok((u_fd, connected_now)) = nb_tcp_connect(dial_addr) else {
            self.fail_connecting_with_socks_err(id);
            return;
        };

        let u_raw = u_fd.as_raw_fd();
        let init_events = if connected_now {
            (libc::EPOLLIN | libc::EPOLLRDHUP) as u32
        } else {
            (libc::EPOLLOUT | libc::EPOLLRDHUP) as u32
        };
        if epoll_add(self.epfd.as_raw_fd(), u_raw, init_events) < 0 {
            self.fail_connecting_with_socks_err(id);
            return;
        }
        self.fd_map.insert(u_raw, FdOwner::TcpUpstream(id));

        if let Some(conn) = self.tcp_conns.get_mut(&id) {
            conn.u_fd = Some(u_fd);
            conn.c_want_in = false;
            conn.u_want_in = false;
            conn.u_want_out = !connected_now;
            conn.phase = TcpPhase::Connecting {
                upstream_kind,
                client_acked,
                hs_stage: ConnectHsStage::TcpConnecting,
            };
            conn.phase_started = now;
        }

        if connected_now {
            self.on_upstream_connected(id, now);
        }
    }

    fn handle_udp_associate(&mut self, id: u64, orig_req: Vec<u8>, now: Instant) {
        match &self.backend {
            RelayBackend::Socks5Upstream { addr } => {
                let dial_addr = *addr;
                let Ok((u_fd, connected_now)) = nb_tcp_connect(dial_addr) else {
                    self.fail_connecting_with_socks_err(id);
                    return;
                };
                let u_raw = u_fd.as_raw_fd();
                let init_events = if connected_now {
                    (libc::EPOLLIN | libc::EPOLLRDHUP) as u32
                } else {
                    (libc::EPOLLOUT | libc::EPOLLRDHUP) as u32
                };
                if epoll_add(self.epfd.as_raw_fd(), u_raw, init_events) < 0 {
                    self.fail_connecting_with_socks_err(id);
                    return;
                }
                self.fd_map.insert(u_raw, FdOwner::TcpUpstream(id));
                if let Some(conn) = self.tcp_conns.get_mut(&id) {
                    conn.u_fd = Some(u_fd);
                    conn.is_udp_assoc = true;
                    conn.c_want_in = false;
                    conn.u_want_in = false;
                    conn.u_want_out = !connected_now;
                    conn.phase = TcpPhase::Connecting {
                        upstream_kind: UpstreamKind::Socks5UdpAssoc { orig_req },
                        client_acked: false,
                        hs_stage: ConnectHsStage::TcpConnecting,
                    };
                    conn.phase_started = now;
                }
                if connected_now {
                    self.on_upstream_connected(id, now);
                }
            }
            RelayBackend::HttpProxyDirect { .. } => {
                let Ok((client_udp, udp_port)) =
                    bind_nb_udp(SocketAddr::from(([127, 0, 0, 1], 0)), 65_536)
                else {
                    self.fail_connecting_with_socks_err(id);
                    return;
                };
                let Ok((remote_udp4, _)) =
                    bind_nb_udp(SocketAddr::from(([0, 0, 0, 0], 0)), 131_072)
                else {
                    self.fail_connecting_with_socks_err(id);
                    return;
                };

                if self.udp_sessions.len() >= MAX_UDP_SESSIONS {
                    self.evict_oldest_udp();
                }

                let Some(mut conn) = self.tcp_conns.remove(&id) else {
                    return;
                };
                let ep = self.epfd.as_raw_fd();
                let ctrl_raw = conn.c_fd.as_raw_fd();
                let c_udp_raw = client_udp.as_raw_fd();
                let r_udp4_raw = remote_udp4.as_raw_fd();

                conn.c_out.extend_from_slice(&[
                    0x05,
                    0x00,
                    0x00,
                    0x01,
                    127,
                    0,
                    0,
                    1,
                    (udp_port >> 8) as u8,
                    (udp_port & 0xff) as u8,
                ]);
                let _ = flush_queue(ctrl_raw, &mut conn.c_out);
                let mut ctrl_ev = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
                if !conn.c_out.is_empty() {
                    ctrl_ev |= libc::EPOLLOUT as u32;
                } else {
                    conn.c_out.shrink_to(0);
                }

                if epoll_mod(ep, ctrl_raw, ctrl_ev) < 0
                    || epoll_add(ep, c_udp_raw, libc::EPOLLIN as u32) < 0
                    || epoll_add(ep, r_udp4_raw, libc::EPOLLIN as u32) < 0
                {
                    epoll_del(ep, ctrl_raw);
                    epoll_del(ep, c_udp_raw);
                    epoll_del(ep, r_udp4_raw);
                    self.fd_map.remove(&ctrl_raw);
                    return;
                }

                self.fd_map.insert(ctrl_raw, FdOwner::UdpCtrl(id));
                self.fd_map.insert(c_udp_raw, FdOwner::UdpClient(id));
                self.fd_map.insert(r_udp4_raw, FdOwner::UdpRemote4(id));

                self.udp_sessions.insert(
                    id,
                    UdpSession {
                        ctrl_fd: conn.c_fd,
                        ctrl_out: conn.c_out,
                        client_udp,
                        remote_udp4,
                        remote_udp6: None,
                        client_peer: None,
                        last_active: now,
                    },
                );
            }
        }
    }

    fn fail_connecting_with_socks_err(&mut self, id: u64) {
        if let Some(conn) = self.tcp_conns.get(&id) {
            let need_err_rep = matches!(
                conn.phase,
                TcpPhase::SocksRequest
                    | TcpPhase::Connecting {
                        client_acked: false,
                        ..
                    }
            );
            if need_err_rep {
                let rep = [0x05u8, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
                let _ = nb_write(conn.c_fd.as_raw_fd(), &rep);
            }
        }
        self.close_tcp_conn(id);
    }

    fn on_upstream_connected(&mut self, id: u64, now: Instant) {
        enum NextAction {
            EnterSplicing,
            WriteUpstream,
        }
        let action = {
            let Some(conn) = self.tcp_conns.get_mut(&id) else {
                return;
            };
            let TcpPhase::Connecting {
                upstream_kind,
                client_acked,
                hs_stage,
            } = &mut conn.phase
            else {
                return;
            };
            conn.phase_started = now;
            conn.last_active = now;

            match upstream_kind {
                UpstreamKind::Direct => {
                    if !*client_acked {
                        conn.c_out
                            .extend_from_slice(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]);
                    }
                    NextAction::EnterSplicing
                }
                UpstreamKind::Socks5 { .. } | UpstreamKind::Socks5UdpAssoc { .. } => {
                    conn.u_out.extend_from_slice(&[0x05, 0x01, 0x00]);
                    *hs_stage = ConnectHsStage::SocksAwaitMethod;
                    conn.u_want_in = true;
                    conn.u_want_out = true;
                    NextAction::WriteUpstream
                }
                UpstreamKind::HttpConnect {
                    authority,
                    auth_hdr,
                } => {
                    let mut creq = format!(
                        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
                    );
                    if let Some(auth) = auth_hdr {
                        creq.push_str("Proxy-Authorization: ");
                        creq.push_str(auth);
                        creq.push_str("\r\n");
                    }
                    creq.push_str("\r\n");
                    conn.u_out.extend_from_slice(creq.as_bytes());
                    *hs_stage = ConnectHsStage::HttpAwait200;
                    conn.u_want_in = true;
                    conn.u_want_out = true;
                    NextAction::WriteUpstream
                }
            }
        };

        match action {
            NextAction::EnterSplicing => self.enter_splicing(id, now),
            NextAction::WriteUpstream => {
                let flush_res = {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return;
                    };
                    let Some(ufd) = conn.u_fd.as_ref().map(|f| f.as_raw_fd()) else {
                        return;
                    };
                    flush_queue(ufd, &mut conn.u_out)
                };
                if flush_res.is_err() {
                    self.close_tcp_conn(id);
                    return;
                }
                if let Some(conn) = self.tcp_conns.get_mut(&id) {
                    if conn.u_out.is_empty() {
                        conn.u_out.shrink_to(0);
                        conn.u_want_out = false;
                    }
                }
            }
        }
    }

    fn handshake_read_upstream(&mut self, id: u64, now: Instant) -> bool {
        let Some(ufd) = self
            .tcp_conns
            .get(&id)
            .and_then(|c| c.u_fd.as_ref().map(|f| f.as_raw_fd()))
        else {
            return false;
        };

        let mut got_eof = false;
        for _ in 0..4 {
            let space_ok = self
                .tcp_conns
                .get(&id)
                .map(|c| c.u_in.len() < HIGH_WATER)
                .unwrap_or(false);
            if !space_ok {
                break;
            }
            match nb_read(ufd, &mut self.scratch) {
                NbRead::Data(n) => {
                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        conn.u_in.extend_from_slice(&self.scratch[..n]);
                        conn.last_active = now;
                    }
                }
                NbRead::Eof => {
                    got_eof = true;
                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        conn.u_eof = true;
                        conn.u_want_in = false;
                    }
                    break;
                }
                NbRead::WouldBlock => break,
                NbRead::Err => {
                    self.close_tcp_conn(id);
                    return false;
                }
            }
        }

        loop {
            enum Step {
                Wait,
                Fail,
                FlushUpstream,
                DoneSplicing,
            }
            let step = {
                let Some(conn) = self.tcp_conns.get_mut(&id) else {
                    return false;
                };
                let TcpPhase::Connecting {
                    upstream_kind,
                    client_acked,
                    hs_stage,
                } = &mut conn.phase
                else {
                    return true;
                };

                match hs_stage {
                    ConnectHsStage::TcpConnecting => Step::Wait,
                    ConnectHsStage::SocksAwaitMethod => {
                        if conn.u_in.len() < 2 {
                            if got_eof {
                                Step::Fail
                            } else {
                                Step::Wait
                            }
                        } else if conn.u_in[0] != 0x05 || conn.u_in[1] != 0x00 {
                            Step::Fail
                        } else {
                            conn.u_in.drain(..2);
                            let req_bytes = match upstream_kind {
                                UpstreamKind::Socks5 { fwd_req } => fwd_req.as_slice(),
                                UpstreamKind::Socks5UdpAssoc { orig_req } => orig_req.as_slice(),
                                _ => &[],
                            };
                            conn.u_out.extend_from_slice(req_bytes);
                            *hs_stage = ConnectHsStage::SocksAwaitReply;
                            conn.u_want_out = true;
                            Step::FlushUpstream
                        }
                    }
                    ConnectHsStage::SocksAwaitReply => {
                        match parse_socks5_reply_len(&conn.u_in) {
                            ParseRep::Incomplete => {
                                if got_eof {
                                    Step::Fail
                                } else {
                                    Step::Wait
                                }
                            }
                            ParseRep::Invalid => Step::Fail,
                            ParseRep::Ok(rep_len) => {
                                let ok = conn.u_in[0] == 0x05 && conn.u_in[1] == 0x00;
                                if !*client_acked {
                                    conn.c_out.extend_from_slice(&conn.u_in[..rep_len]);
                                }
                                conn.u_in.drain(..rep_len);
                                if !ok {
                                    if !*client_acked {
                                        let _ = flush_queue(conn.c_fd.as_raw_fd(), &mut conn.c_out);
                                    }
                                    Step::Fail
                                } else {
                                    Step::DoneSplicing
                                }
                            }
                        }
                    }
                    ConnectHsStage::HttpAwait200 => {
                        if let Some(rend) = conn.u_in.windows(4).position(|w| w == b"\r\n\r\n") {
                            let ok = {
                                let hdr_slice = &conn.u_in[..rend];
                                let first_line_end = hdr_slice
                                    .windows(2)
                                    .position(|w| w == b"\r\n")
                                    .unwrap_or(hdr_slice.len());
                                let status_line =
                                    String::from_utf8_lossy(&hdr_slice[..first_line_end]);
                                status_line.contains(" 200")
                            };
                            if !ok {
                                Step::Fail
                            } else {
                                conn.u_in.drain(..rend + 4);
                                if !*client_acked {
                                    conn.c_out.extend_from_slice(&[
                                        0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0,
                                    ]);
                                }
                                Step::DoneSplicing
                            }
                        } else if conn.u_in.len() > 8192 || got_eof {
                            Step::Fail
                        } else {
                            Step::Wait
                        }
                    }
                }
            };

            match step {
                Step::Wait => break,
                Step::Fail => {
                    self.close_tcp_conn(id);
                    return false;
                }
                Step::FlushUpstream => {
                    let flush_res = {
                        let Some(conn) = self.tcp_conns.get_mut(&id) else {
                            return false;
                        };
                        let Some(ufd) = conn.u_fd.as_ref().map(|f| f.as_raw_fd()) else {
                            return false;
                        };
                        flush_queue(ufd, &mut conn.u_out)
                    };
                    if flush_res.is_err() {
                        self.close_tcp_conn(id);
                        return false;
                    }
                    if let Some(conn) = self.tcp_conns.get_mut(&id) {
                        if conn.u_out.is_empty() {
                            conn.u_out.shrink_to(0);
                            conn.u_want_out = false;
                        }
                    }
                }
                Step::DoneSplicing => {
                    self.enter_splicing(id, now);
                    break;
                }
            }
        }

        self.tcp_conns.contains_key(&id)
    }

    fn enter_splicing(&mut self, id: u64, now: Instant) {
        let ok = {
            let Some(conn) = self.tcp_conns.get_mut(&id) else {
                return;
            };
            conn.phase = TcpPhase::Splicing;
            conn.last_active = now;
            conn.phase_started = now;

            if !conn.c_in.is_empty() {
                if conn.u_out.is_empty() {
                    conn.u_out = std::mem::take(&mut conn.c_in);
                } else {
                    conn.u_out.extend_from_slice(&conn.c_in);
                    conn.c_in.clear();
                }
                conn.c_in.shrink_to(0);
            }
            if !conn.u_in.is_empty() {
                if conn.c_out.is_empty() {
                    conn.c_out = std::mem::take(&mut conn.u_in);
                } else {
                    conn.c_out.extend_from_slice(&conn.u_in);
                    conn.u_in.clear();
                }
                conn.u_in.shrink_to(0);
            }

            if !conn.u_out.is_empty() {
                if let Some(ufd) = conn.u_fd.as_ref().map(|f| f.as_raw_fd()) {
                    if flush_queue(ufd, &mut conn.u_out).is_err() {
                        false
                    } else {
                        if conn.u_out.is_empty() {
                            conn.u_out.shrink_to(0);
                        }
                        true
                    }
                } else {
                    false
                }
            } else {
                true
            }
        };
        if !ok {
            self.close_tcp_conn(id);
            return;
        }

        let ok2 = {
            let Some(conn) = self.tcp_conns.get_mut(&id) else {
                return;
            };
            if !conn.c_out.is_empty() {
                if flush_queue(conn.c_fd.as_raw_fd(), &mut conn.c_out).is_err() {
                    false
                } else {
                    if conn.c_out.is_empty() {
                        conn.c_out.shrink_to(0);
                    }
                    true
                }
            } else {
                true
            }
        };
        if !ok2 {
            self.close_tcp_conn(id);
            return;
        }

        let Some(conn) = self.tcp_conns.get_mut(&id) else {
            return;
        };
        if conn.c_eof && conn.u_out.is_empty() && !conn.u_wr_shut {
            if let Some(ufd) = conn.u_fd.as_ref() {
                unsafe {
                    libc::shutdown(ufd.as_raw_fd(), libc::SHUT_WR);
                }
            }
            conn.u_wr_shut = true;
        }
        if conn.u_eof && conn.c_out.is_empty() && !conn.c_wr_shut {
            unsafe {
                libc::shutdown(conn.c_fd.as_raw_fd(), libc::SHUT_WR);
            }
            conn.c_wr_shut = true;
        }
        conn.c_want_out = !conn.c_out.is_empty();
        conn.u_want_out = !conn.u_out.is_empty();
        conn.c_want_in = !conn.c_eof && conn.u_out.len() < HIGH_WATER;
        conn.u_want_in = !conn.u_eof && conn.c_out.len() < HIGH_WATER;
    }

    fn splice_read_client(&mut self, id: u64, now: Instant) -> bool {
        let Some((cfd, ufd)) = self
            .tcp_conns
            .get(&id)
            .and_then(|c| c.u_fd.as_ref().map(|u| (c.c_fd.as_raw_fd(), u.as_raw_fd())))
        else {
            self.close_tcp_conn(id);
            return false;
        };

        for _ in 0..4 {
            let (c_eof, u_out_len) = match self.tcp_conns.get(&id) {
                Some(c) => (c.c_eof, c.u_out.len()),
                None => return false,
            };
            if c_eof || u_out_len >= HIGH_WATER {
                break;
            }
            match nb_read(cfd, &mut self.scratch) {
                NbRead::Data(n) => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return false;
                    };
                    conn.last_active = now;
                    if conn.u_out.is_empty() {
                        match nb_write(ufd, &self.scratch[..n]) {
                            NbWrite::Ok(w) => {
                                if w < n {
                                    conn.u_out.extend_from_slice(&self.scratch[w..n]);
                                    conn.u_want_out = true;
                                    break;
                                }
                            }
                            NbWrite::WouldBlock => {
                                conn.u_out.extend_from_slice(&self.scratch[..n]);
                                conn.u_want_out = true;
                                break;
                            }
                            NbWrite::Err => {
                                self.close_tcp_conn(id);
                                return false;
                            }
                        }
                    } else {
                        conn.u_out.extend_from_slice(&self.scratch[..n]);
                        conn.u_want_out = true;
                    }
                }
                NbRead::Eof => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return false;
                    };
                    conn.c_eof = true;
                    conn.c_want_in = false;
                    if conn.u_out.is_empty() && !conn.u_wr_shut {
                        unsafe {
                            libc::shutdown(ufd, libc::SHUT_WR);
                        }
                        conn.u_wr_shut = true;
                    }
                    break;
                }
                NbRead::WouldBlock => break,
                NbRead::Err => {
                    self.close_tcp_conn(id);
                    return false;
                }
            }
        }

        if let Some(conn) = self.tcp_conns.get_mut(&id) {
            if conn.u_out.len() >= HIGH_WATER {
                conn.c_want_in = false;
            } else if !conn.c_eof && conn.u_out.len() <= LOW_WATER {
                conn.c_want_in = true;
            }
        }
        true
    }

    fn splice_read_upstream(&mut self, id: u64, now: Instant) -> bool {
        let Some((cfd, ufd)) = self
            .tcp_conns
            .get(&id)
            .and_then(|c| c.u_fd.as_ref().map(|u| (c.c_fd.as_raw_fd(), u.as_raw_fd())))
        else {
            self.close_tcp_conn(id);
            return false;
        };

        for _ in 0..4 {
            let (u_eof, c_out_len) = match self.tcp_conns.get(&id) {
                Some(c) => (c.u_eof, c.c_out.len()),
                None => return false,
            };
            if u_eof || c_out_len >= HIGH_WATER {
                break;
            }
            match nb_read(ufd, &mut self.scratch) {
                NbRead::Data(n) => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return false;
                    };
                    conn.last_active = now;
                    if conn.c_out.is_empty() {
                        match nb_write(cfd, &self.scratch[..n]) {
                            NbWrite::Ok(w) => {
                                if w < n {
                                    conn.c_out.extend_from_slice(&self.scratch[w..n]);
                                    conn.c_want_out = true;
                                    break;
                                }
                            }
                            NbWrite::WouldBlock => {
                                conn.c_out.extend_from_slice(&self.scratch[..n]);
                                conn.c_want_out = true;
                                break;
                            }
                            NbWrite::Err => {
                                self.close_tcp_conn(id);
                                return false;
                            }
                        }
                    } else {
                        conn.c_out.extend_from_slice(&self.scratch[..n]);
                        conn.c_want_out = true;
                    }
                }
                NbRead::Eof => {
                    let Some(conn) = self.tcp_conns.get_mut(&id) else {
                        return false;
                    };
                    conn.u_eof = true;
                    conn.u_want_in = false;
                    if conn.c_out.is_empty() && !conn.c_wr_shut {
                        unsafe {
                            libc::shutdown(cfd, libc::SHUT_WR);
                        }
                        conn.c_wr_shut = true;
                    }
                    break;
                }
                NbRead::WouldBlock => break,
                NbRead::Err => {
                    self.close_tcp_conn(id);
                    return false;
                }
            }
        }

        if let Some(conn) = self.tcp_conns.get_mut(&id) {
            if conn.c_out.len() >= HIGH_WATER {
                conn.u_want_in = false;
            } else if !conn.u_eof && conn.c_out.len() <= LOW_WATER {
                conn.u_want_in = true;
            }
        }
        true
    }

    fn handle_udp_ctrl_event(&mut self, id: u64, events: u32) {
        if (events & libc::EPOLLOUT as u32) != 0 {
            let flush_ok = {
                let Some(sess) = self.udp_sessions.get_mut(&id) else {
                    return;
                };
                flush_queue(sess.ctrl_fd.as_raw_fd(), &mut sess.ctrl_out).is_ok()
            };
            if !flush_ok {
                self.close_udp_session(id);
                return;
            }
            if let Some(sess) = self.udp_sessions.get_mut(&id) {
                if sess.ctrl_out.is_empty() {
                    sess.ctrl_out.shrink_to(0);
                    epoll_mod(
                        self.epfd.as_raw_fd(),
                        sess.ctrl_fd.as_raw_fd(),
                        (libc::EPOLLIN | libc::EPOLLRDHUP) as u32,
                    );
                }
            }
        }
        if (events & (libc::EPOLLIN | libc::EPOLLHUP | libc::EPOLLRDHUP | libc::EPOLLERR) as u32)
            != 0
        {
            let Some(cfd) = self.udp_sessions.get(&id).map(|s| s.ctrl_fd.as_raw_fd()) else {
                return;
            };
            match nb_read(cfd, &mut self.scratch) {
                NbRead::Data(_) => {}
                NbRead::WouldBlock => {
                    if (events & (libc::EPOLLHUP | libc::EPOLLRDHUP | libc::EPOLLERR) as u32) != 0
                    {
                        self.close_udp_session(id);
                    }
                }
                NbRead::Eof | NbRead::Err => {
                    self.close_udp_session(id);
                }
            }
        }
    }

    fn handle_udp_client_event(&mut self, id: u64, events: u32, now: Instant) {
        if (events & libc::EPOLLIN as u32) == 0 {
            return;
        }
        for _ in 0..16 {
            let c_udp_fd = match self.udp_sessions.get(&id) {
                Some(s) => s.client_udp.as_raw_fd(),
                None => return,
            };
            let Some((n, peer)) = nb_recvfrom(c_udp_fd, &mut self.scratch) else {
                break;
            };
            if n < 10 {
                continue;
            }
            if self.scratch[0] != 0 || self.scratch[1] != 0 || self.scratch[2] != 0 {
                continue;
            }
            let (dst, hdr_len) = match self.scratch[3] {
                0x01 => {
                    let ip = Ipv4Addr::new(
                        self.scratch[4],
                        self.scratch[5],
                        self.scratch[6],
                        self.scratch[7],
                    );
                    let port = u16::from_be_bytes([self.scratch[8], self.scratch[9]]);
                    (SocketAddr::V4(SocketAddrV4::new(ip, port)), 10)
                }
                0x04 => {
                    if n < 22 {
                        continue;
                    }
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&self.scratch[4..20]);
                    let ip = Ipv6Addr::from(octets);
                    let port = u16::from_be_bytes([self.scratch[20], self.scratch[21]]);
                    (SocketAddr::V6(SocketAddrV6::new(ip, port, 0, 0)), 22)
                }
                _ => continue,
            };

            let rfd = {
                let Some(sess) = self.udp_sessions.get_mut(&id) else {
                    return;
                };
                sess.client_peer = Some(peer);
                sess.last_active = now;
                if dst.is_ipv4() {
                    sess.remote_udp4.as_raw_fd()
                } else {
                    if sess.remote_udp6.is_none() {
                        let Ok((u6, _)) = bind_nb_udp(
                            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
                            131_072,
                        ) else {
                            continue;
                        };
                        let raw6 = u6.as_raw_fd();
                        if epoll_add(self.epfd.as_raw_fd(), raw6, libc::EPOLLIN as u32) < 0 {
                            continue;
                        }
                        self.fd_map.insert(raw6, FdOwner::UdpRemote6(id));
                        sess.remote_udp6 = Some(u6);
                    }
                    sess.remote_udp6.as_ref().unwrap().as_raw_fd()
                }
            };

            nb_sendto(rfd, &self.scratch[hdr_len..n], dst);
        }
    }

    fn handle_udp_remote_event(&mut self, id: u64, is_v6: bool, events: u32, now: Instant) {
        if (events & libc::EPOLLIN as u32) == 0 {
            return;
        }
        for _ in 0..16 {
            let (rfd, c_udp_fd, peer_opt) = match self.udp_sessions.get(&id) {
                Some(s) => {
                    let r = if is_v6 {
                        match s.remote_udp6.as_ref() {
                            Some(f) => f.as_raw_fd(),
                            None => return,
                        }
                    } else {
                        s.remote_udp4.as_raw_fd()
                    };
                    (r, s.client_udp.as_raw_fd(), s.client_peer)
                }
                None => return,
            };

            let Some((n, src)) = nb_recvfrom(rfd, &mut self.scratch[UDP_HDR_RESERVE..]) else {
                break;
            };
            let Some(peer) = peer_opt else {
                continue;
            };
            if let Some(sess) = self.udp_sessions.get_mut(&id) {
                sess.last_active = now;
            }

            let start = match src {
                SocketAddr::V4(v4) => {
                    let s = UDP_HDR_RESERVE - 10;
                    self.scratch[s..s + 4].copy_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    self.scratch[s + 4..s + 8].copy_from_slice(&v4.ip().octets());
                    self.scratch[s + 8..s + 10].copy_from_slice(&v4.port().to_be_bytes());
                    s
                }
                SocketAddr::V6(v6) => {
                    let s = 0;
                    self.scratch[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x04]);
                    self.scratch[4..20].copy_from_slice(&v6.ip().octets());
                    self.scratch[20..22].copy_from_slice(&v6.port().to_be_bytes());
                    s
                }
            };
            nb_sendto(c_udp_fd, &self.scratch[start..UDP_HDR_RESERVE + n], peer);
        }
    }

    fn sweep_timeouts(&mut self, now: Instant) {
        let mut advance_sniff = Vec::new();
        let mut close_tcp = Vec::new();

        for (&id, conn) in &self.tcp_conns {
            match conn.phase {
                TcpPhase::Sniffing { deadline, .. } => {
                    if now >= deadline {
                        advance_sniff.push(id);
                    }
                }
                TcpPhase::SocksGreeting | TcpPhase::SocksRequest | TcpPhase::Connecting { .. } => {
                    if now.saturating_duration_since(conn.phase_started) >= CONNECT_TIMEOUT {
                        close_tcp.push(id);
                    }
                }
                TcpPhase::Splicing => {
                    if !conn.is_udp_assoc
                        && now.saturating_duration_since(conn.last_active) >= TCP_IDLE_TIMEOUT
                    {
                        close_tcp.push(id);
                    }
                }
            }
        }

        for id in advance_sniff {
            self.try_advance_sniff(id, now);
            self.sync_tcp_epoll(id);
        }
        for id in close_tcp {
            self.close_tcp_conn(id);
        }

        let close_udp: Vec<u64> = self
            .udp_sessions
            .iter()
            .filter(|(_, s)| now.saturating_duration_since(s.last_active) >= UDP_IDLE_TIMEOUT)
            .map(|(&id, _)| id)
            .collect();
        for id in close_udp {
            self.close_udp_session(id);
        }
    }
}

struct ParsedSocksReq {
    req_len: usize,
    raw_req: Vec<u8>,
    cmd: u8,
    atyp: u8,
    host: String,
    ip: Option<IpAddr>,
    dst_port: u16,
}

enum ParseReq {
    Incomplete,
    Invalid,
    Ok(ParsedSocksReq),
}

fn parse_socks5_request(buf: &[u8]) -> ParseReq {
    if buf.len() < 4 {
        return ParseReq::Incomplete;
    }
    if buf[0] != 0x05 {
        return ParseReq::Invalid;
    }
    let cmd = buf[1];
    let atyp = buf[3];
    let (host, ip, dst_port, req_len) = match atyp {
        0x01 => {
            if buf.len() < 10 {
                return ParseReq::Incomplete;
            }
            let ip4 = Ipv4Addr::new(buf[4], buf[5], buf[6], buf[7]);
            let port = u16::from_be_bytes([buf[8], buf[9]]);
            (ip4.to_string(), Some(IpAddr::V4(ip4)), port, 10)
        }
        0x03 => {
            if buf.len() < 5 {
                return ParseReq::Incomplete;
            }
            let dlen = buf[4] as usize;
            if dlen == 0 || buf.len() < 5 + dlen + 2 {
                return if dlen == 0 {
                    ParseReq::Invalid
                } else {
                    ParseReq::Incomplete
                };
            }
            let Ok(s) = std::str::from_utf8(&buf[5..5 + dlen]) else {
                return ParseReq::Invalid;
            };
            let host = s.to_string();
            let ip = host.parse::<IpAddr>().ok();
            let port = u16::from_be_bytes([buf[5 + dlen], buf[6 + dlen]]);
            (host, ip, port, 5 + dlen + 2)
        }
        0x04 => {
            if buf.len() < 22 {
                return ParseReq::Incomplete;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[4..20]);
            let ip6 = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([buf[20], buf[21]]);
            (ip6.to_string(), Some(IpAddr::V6(ip6)), port, 22)
        }
        _ => return ParseReq::Invalid,
    };

    ParseReq::Ok(ParsedSocksReq {
        req_len,
        raw_req: buf[..req_len].to_vec(),
        cmd,
        atyp,
        host,
        ip,
        dst_port,
    })
}

enum ParseRep {
    Incomplete,
    Invalid,
    Ok(usize),
}

fn parse_socks5_reply_len(buf: &[u8]) -> ParseRep {
    if buf.len() < 4 {
        return ParseRep::Incomplete;
    }
    if buf[0] != 0x05 {
        return ParseRep::Invalid;
    }
    match buf[3] {
        0x01 => {
            if buf.len() < 10 {
                ParseRep::Incomplete
            } else {
                ParseRep::Ok(10)
            }
        }
        0x03 => {
            if buf.len() < 5 {
                ParseRep::Incomplete
            } else {
                let total = 5 + buf[4] as usize + 2;
                if buf.len() < total {
                    ParseRep::Incomplete
                } else {
                    ParseRep::Ok(total)
                }
            }
        }
        0x04 => {
            if buf.len() < 22 {
                ParseRep::Incomplete
            } else {
                ParseRep::Ok(22)
            }
        }
        _ => ParseRep::Invalid,
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

enum NbRead {
    Data(usize),
    Eof,
    WouldBlock,
    Err,
}

enum NbWrite {
    Ok(usize),
    WouldBlock,
    Err,
}

fn nb_read(fd: RawFd, buf: &mut [u8]) -> NbRead {
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n > 0 {
            return NbRead::Data(n as usize);
        }
        if n == 0 {
            return NbRead::Eof;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => return NbRead::WouldBlock,
            _ => return NbRead::Err,
        }
    }
}

fn nb_write(fd: RawFd, buf: &[u8]) -> NbWrite {
    if buf.is_empty() {
        return NbWrite::Ok(0);
    }
    loop {
        let n = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return NbWrite::Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => return NbWrite::WouldBlock,
            _ => return NbWrite::Err,
        }
    }
}

fn flush_queue(fd: RawFd, queue: &mut Vec<u8>) -> Result<(), ()> {
    let mut off = 0;
    while off < queue.len() {
        match nb_write(fd, &queue[off..]) {
            NbWrite::Ok(0) | NbWrite::WouldBlock => break,
            NbWrite::Ok(n) => off += n,
            NbWrite::Err => return Err(()),
        }
    }
    if off > 0 {
        queue.drain(..off);
    }
    Ok(())
}

fn nb_tcp_connect(addr: SocketAddr) -> io::Result<(OwnedFd, bool)> {
    let domain = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let raw = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_tcp_sock_opts(fd.as_raw_fd());

    let rc = match addr {
        SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sin as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sin6 as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };

    if rc == 0 {
        return Ok((fd, true));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EINPROGRESS) {
        return Ok((fd, false));
    }
    Err(err)
}

fn bind_nb_udp(addr: SocketAddr, buf_sz: libc::c_int) -> io::Result<(OwnedFd, u16)> {
    let domain = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let raw = unsafe { libc::socket(domain, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if addr.is_ipv6() {
        let one: libc::c_int = 1;
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&buf_sz as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&buf_sz as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }

    let std_sock = unsafe { UdpSocket::from_raw_fd(fd.as_raw_fd()) };
    // Forget fd only after confirming we reconstruct OwnedFd safely
    let bind_res = match addr {
        SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::bind(
                    std_sock.as_raw_fd(),
                    (&sin as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            unsafe {
                libc::bind(
                    std_sock.as_raw_fd(),
                    (&sin6 as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if bind_res < 0 {
        let err = io::Error::last_os_error();
        std::mem::forget(std_sock);
        return Err(err);
    }
    let port = std_sock.local_addr().map(|a| a.port());
    std::mem::forget(std_sock);
    let port = port?;
    Ok((fd, port))
}

fn nb_recvfrom(fd: RawFd, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut slen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    loop {
        let n = unsafe {
            libc::recvfrom(
                fd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                &mut slen,
            )
        };
        if n >= 0 {
            let addr = sockaddr_storage_to_addr(&storage)?;
            return Some((n as usize, addr));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return None;
    }
}

fn nb_sendto(fd: RawFd, buf: &[u8], dst: SocketAddr) {
    match dst {
        SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::sendto(
                    fd,
                    buf.as_ptr().cast(),
                    buf.len(),
                    libc::MSG_NOSIGNAL,
                    (&sin as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                );
            }
        }
        SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            unsafe {
                libc::sendto(
                    fd,
                    buf.as_ptr().cast(),
                    buf.len(),
                    libc::MSG_NOSIGNAL,
                    (&sin6 as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                );
            }
        }
    }
}

fn sockaddr_storage_to_addr(st: &libc::sockaddr_storage) -> Option<SocketAddr> {
    match st.ss_family as libc::c_int {
        libc::AF_INET => {
            let sin: libc::sockaddr_in =
                unsafe { std::ptr::read_unaligned((st as *const libc::sockaddr_storage).cast()) };
            let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
            let port = u16::from_be(sin.sin_port);
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        libc::AF_INET6 => {
            let sin6: libc::sockaddr_in6 =
                unsafe { std::ptr::read_unaligned((st as *const libc::sockaddr_storage).cast()) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let port = u16::from_be(sin6.sin6_port);
            Some(SocketAddr::V6(SocketAddrV6::new(
                ip,
                port,
                sin6.sin6_flowinfo,
                sin6.sin6_scope_id,
            )))
        }
        _ => None,
    }
}

fn set_tcp_sock_opts(fd: RawFd) {
    let one: libc::c_int = 1;
    let buf: libc::c_int = 65_536;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&buf as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&buf as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

fn sock_has_error(fd: RawFd) -> bool {
    if fd < 0 {
        return true;
    }
    let mut err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut err as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    rc < 0 || err != 0
}

fn epoll_add(epfd: RawFd, fd: RawFd, events: u32) -> libc::c_int {
    let mut ev = libc::epoll_event {
        events,
        u64: fd as u64,
    };
    unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) }
}

fn epoll_mod(epfd: RawFd, fd: RawFd, events: u32) -> libc::c_int {
    let mut ev = libc::epoll_event {
        events,
        u64: fd as u64,
    };
    unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_MOD, fd, &mut ev) }
}

fn epoll_del(epfd: RawFd, fd: RawFd) {
    unsafe {
        libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
    }
}

#[cfg(test)]
pub(crate) static RELAY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn make_tls_client_hello(host: &str) -> Vec<u8> {
        let hb = host.as_bytes();
        let sni_entry_len = 1 + 2 + hb.len();
        let sni_ext_data_len = 2 + sni_entry_len;
        let ext_len = 4 + sni_ext_data_len;
        let mut hs = vec![0x01, 0, 0, 0, 0x03, 0x03];
        hs.extend_from_slice(&[0u8; 32]);
        hs.push(0x00);
        hs.extend_from_slice(&[0x00, 0x02, 0x13, 0x01, 0x01, 0x00]);
        hs.extend_from_slice(&(ext_len as u16).to_be_bytes());
        hs.extend_from_slice(&0x0000u16.to_be_bytes());
        hs.extend_from_slice(&(sni_ext_data_len as u16).to_be_bytes());
        hs.extend_from_slice(&(sni_entry_len as u16).to_be_bytes());
        hs.push(0x00);
        hs.extend_from_slice(&(hb.len() as u16).to_be_bytes());
        hs.extend_from_slice(hb);
        let bl = hs.len() - 4;
        hs[1] = ((bl >> 16) & 0xff) as u8;
        hs[2] = ((bl >> 8) & 0xff) as u8;
        hs[3] = (bl & 0xff) as u8;
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    fn socks_handshake_and_connect(c: &mut TcpStream, req: &[u8]) {
        c.write_all(&[0x05, 0x01, 0x00]).unwrap();
        let mut m = [0u8; 2];
        c.read_exact(&mut m).unwrap();
        assert_eq!(m, [0x05, 0x00]);
        c.write_all(req).unwrap();
        let mut rep = [0u8; 10];
        c.read_exact(&mut rep).unwrap();
        assert_eq!(rep[1], 0x00);
    }

    #[test]
    fn socks5_upstream_rewrites_split_tls_sni_http_host_passthrough_and_udp_ctrl() {
        let _guard = RELAY_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mock_up = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let up_port = mock_up.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();

        let srv = thread::spawn(move || {
            for idx in 0..4 {
                let (mut s, _) = mock_up.accept().unwrap();
                let mut g = [0u8; 3];
                s.read_exact(&mut g).unwrap();
                assert_eq!(g, [0x05, 0x01, 0x00]);
                s.write_all(&[0x05, 0x00]).unwrap();

                let mut hdr = [0u8; 4];
                s.read_exact(&mut hdr).unwrap();
                let cmd = hdr[1];
                let atyp = hdr[3];
                let target = match atyp {
                    0x01 => {
                        let mut b = [0u8; 6];
                        s.read_exact(&mut b).unwrap();
                        let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
                        let port = u16::from_be_bytes([b[4], b[5]]);
                        format!("{cmd}:{ip}:{port}")
                    }
                    0x03 => {
                        let mut l = [0u8; 1];
                        s.read_exact(&mut l).unwrap();
                        let mut b = vec![0u8; l[0] as usize + 2];
                        s.read_exact(&mut b).unwrap();
                        let d = String::from_utf8(b[..l[0] as usize].to_vec()).unwrap();
                        let port = u16::from_be_bytes([b[b.len() - 2], b[b.len() - 1]]);
                        format!("{cmd}:{d}:{port}")
                    }
                    _ => panic!("unexpected atyp {atyp}"),
                };
                tx.send(target).unwrap();
                s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x22, 0x33])
                    .unwrap();

                let mut buf = [0u8; 256];
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "case {idx} expected payload");
                s.write_all(match idx {
                    0 => b"TLS_OK",
                    1 => b"HTTP_OK",
                    2 => b"PASS_OK",
                    _ => b"UDP_CTRL_OK",
                })
                .unwrap();
            }
        });

        let relay_port = start_socks_sni_relay(up_port).unwrap();

        // 1. Split 2-chunk TLS ClientHello -> SNI rewritten
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            socks_handshake_and_connect(&mut c, &[0x05, 0x01, 0x00, 0x01, 1, 2, 3, 4, 0x01, 0xBB]);
            let ch = make_tls_client_hello("aki-config-global.kurogame.net");
            c.write_all(&ch[..12]).unwrap();
            thread::sleep(Duration::from_millis(20));
            c.write_all(&ch[12..]).unwrap();
            let mut back = [0u8; 6];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"TLS_OK");
            assert_eq!(rx.recv().unwrap(), "1:aki-config-global.kurogame.net:443");
        }

        // 2. Port 80 HTTP Host -> Host rewritten
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            socks_handshake_and_connect(&mut c, &[0x05, 0x01, 0x00, 0x01, 5, 6, 7, 8, 0x00, 0x50]);
            c.write_all(b"GET /index.json HTTP/1.1\r\nHost: cdn.kurogame.net:80\r\n\r\n")
                .unwrap();
            let mut back = [0u8; 7];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"HTTP_OK");
            assert_eq!(rx.recv().unwrap(), "1:cdn.kurogame.net:80");
        }

        // 3. Non-443/80 TCP passthrough
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            let port_bytes = 5500u16.to_be_bytes();
            socks_handshake_and_connect(
                &mut c,
                &[0x05, 0x01, 0x00, 0x01, 9, 9, 9, 9, port_bytes[0], port_bytes[1]],
            );
            c.write_all(b"RAW").unwrap();
            let mut back = [0u8; 7];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"PASS_OK");
            assert_eq!(rx.recv().unwrap(), "1:9.9.9.9:5500");
        }

        // 4. UDP ASSOCIATE control passthrough
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            c.write_all(&[0x05, 0x01, 0x00]).unwrap();
            let mut m = [0u8; 2];
            c.read_exact(&mut m).unwrap();
            c.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .unwrap();
            let mut rep = [0u8; 10];
            c.read_exact(&mut rep).unwrap();
            assert_eq!(&rep, &[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x22, 0x33]);
            c.write_all(b"PING").unwrap();
            let mut back = [0u8; 11];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"UDP_CTRL_OK");
            assert_eq!(rx.recv().unwrap(), "3:0.0.0.0:0");
        }

        srv.join().unwrap();
        stop_relay();
        assert!(TcpStream::connect(("127.0.0.1", relay_port)).is_err());
    }

    #[test]
    fn http_proxy_direct_handles_sni_auth_http_private_bypass_and_udp_echo() {
        let _guard = RELAY_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mock_http_proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy_port = mock_http_proxy.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();

        let proxy_srv = thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = mock_http_proxy.accept().unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = s.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&tmp[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let hdr = String::from_utf8_lossy(&raw).into_owned();
                let first = hdr.lines().next().unwrap().to_string();
                assert!(hdr.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
                tx.send(first).unwrap();
                s.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .unwrap();
                let mut pay = [0u8; 256];
                let n = s.read(&mut pay).unwrap();
                assert!(n > 0);
                s.write_all(if idx == 0 { b"MITM_OK" } else { b"WEB_OK" })
                    .unwrap();
            }
        });

        let local_target = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let local_port = local_target.local_addr().unwrap().port();
        let local_srv = thread::spawn(move || {
            let (mut s, _) = local_target.accept().unwrap();
            let mut buf = [0u8; 16];
            let n = s.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"LOCAL_PING");
            s.write_all(b"LOCAL_PONG").unwrap();
        });

        let udp_echo = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let udp_echo_port = udp_echo.local_addr().unwrap().port();
        let udp_srv = thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, peer) = udp_echo.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"KCP_DATA");
            udp_echo.send_to(b"KCP_ACK", peer).unwrap();
        });

        let relay_port = start_direct_http_socks_proxy(
            "127.0.0.1",
            proxy_port,
            Some("user"),
            Some("pass"),
            true,
        )
        .unwrap();

        // 1. TLS SNI -> CONNECT aki-config-global.kurogame.net:443 with Basic auth
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            socks_handshake_and_connect(&mut c, &[0x05, 0x01, 0x00, 0x01, 8, 8, 8, 8, 0x01, 0xBB]);
            let ch = make_tls_client_hello("aki-config-global.kurogame.net");
            c.write_all(&ch).unwrap();
            let mut back = [0u8; 7];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"MITM_OK");
            assert_eq!(
                rx.recv().unwrap(),
                "CONNECT aki-config-global.kurogame.net:443 HTTP/1.1"
            );
        }

        // 2. HTTP Host -> CONNECT host:80
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            socks_handshake_and_connect(&mut c, &[0x05, 0x01, 0x00, 0x01, 1, 1, 1, 1, 0x00, 0x50]);
            c.write_all(b"GET /test HTTP/1.1\r\nHost: cdn.example.com\r\n\r\n")
                .unwrap();
            let mut back = [0u8; 6];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"WEB_OK");
            assert_eq!(rx.recv().unwrap(), "CONNECT cdn.example.com:80 HTTP/1.1");
        }

        // 3. Private IP bypass -> goes directly to local_target, skipping mock_http_proxy
        {
            let mut c = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            let pb = local_port.to_be_bytes();
            socks_handshake_and_connect(
                &mut c,
                &[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, pb[0], pb[1]],
            );
            c.write_all(b"LOCAL_PING").unwrap();
            let mut back = [0u8; 10];
            c.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"LOCAL_PONG");
        }

        // 4. Direct UDP ASSOCIATE round-trip
        {
            let mut ctrl = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            ctrl.write_all(&[0x05, 0x01, 0x00]).unwrap();
            let mut m = [0u8; 2];
            ctrl.read_exact(&mut m).unwrap();
            ctrl.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .unwrap();
            let mut rep = [0u8; 10];
            ctrl.read_exact(&mut rep).unwrap();
            assert_eq!(rep[1], 0x00);
            let relay_udp_port = u16::from_be_bytes([rep[8], rep[9]]);

            let uc = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let upb = udp_echo_port.to_be_bytes();
            let mut pkt = vec![0x00, 0x00, 0x00, 0x01, 127, 0, 0, 1, upb[0], upb[1]];
            pkt.extend_from_slice(b"KCP_DATA");
            uc.send_to(&pkt, ("127.0.0.1", relay_udp_port)).unwrap();

            let mut rbuf = [0u8; 64];
            let (n, _) = uc.recv_from(&mut rbuf).unwrap();
            assert_eq!(&rbuf[..4], &[0x00, 0x00, 0x00, 0x01]);
            assert_eq!(&rbuf[10..n], b"KCP_ACK");
        }

        proxy_srv.join().unwrap();
        local_srv.join().unwrap();
        udp_srv.join().unwrap();
        stop_relay();
    }
}
