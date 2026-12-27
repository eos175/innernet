//! Embedded userspace WireGuard backend powered by BoringTun.
//!
//! Designed for rootless Android (`android.net.VpnService`) where Netlink and
//! `/var/run/wireguard/*.sock` are unavailable. Android's `VpnService` provides
//! a `TUN` file descriptor and `protect(socket_fd)` callback through
//! [`PlatformCallbacks`].

use crate::{AllowedIp, Backend, Device, DeviceUpdate, InterfaceName, Key, PeerConfig, PeerInfo, PeerStats};
use boringtun::{
    noise::{errors::WireGuardError, Packet, Tunn, TunnResult},
    x25519::{PublicKey, StaticSecret},
};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::unix::io::{AsRawFd, RawFd},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    thread,
    time::{Duration, SystemTime},
};

const MAX_PACKET_SIZE: usize = 65536;
const TIMER_INTERVAL: Duration = Duration::from_millis(250);

/// Platform-specific hooks implemented by Android's `VpnService` bridge (or mock in tests).
pub trait PlatformCallbacks: Send + Sync {
    /// Open and configure a TUN device for the given interface, returning its detached raw fd.
    fn open_tun(
        &self,
        interface: &str,
        address: &str,
        mtu: u32,
        routes: &[String],
    ) -> io::Result<RawFd>;

    /// Protect an outbound UDP socket fd so its packets bypass the VPN routing table.
    fn protect_socket(&self, fd: RawFd) -> io::Result<()>;

    /// Notify the platform that the interface has been torn down.
    fn close_tun(&self, interface: &str);
}

static PLATFORM_CALLBACKS: OnceLock<RwLock<Option<Arc<dyn PlatformCallbacks>>>> = OnceLock::new();
static TUNNELS: OnceLock<Mutex<HashMap<InterfaceName, Arc<EmbeddedTunnel>>>> = OnceLock::new();

fn callbacks_cell() -> &'static RwLock<Option<Arc<dyn PlatformCallbacks>>> {
    PLATFORM_CALLBACKS.get_or_init(|| RwLock::new(None))
}

fn tunnels_map() -> &'static Mutex<HashMap<InterfaceName, Arc<EmbeddedTunnel>>> {
    TUNNELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the platform callbacks (called once by the Android plugin on startup).
pub fn set_platform_callbacks(callbacks: Arc<dyn PlatformCallbacks>) {
    let mut guard = callbacks_cell().write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(callbacks);
}

fn get_platform_callbacks() -> Option<Arc<dyn PlatformCallbacks>> {
    callbacks_cell()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

struct EmbeddedPeer {
    index: u32,
    config: PeerConfig,
    tunn: Mutex<Tunn>,
}

struct TunnelState {
    private_key: Key,
    public_key: Key,
    listen_port: u16,
    address: Option<String>,
    mtu: u32,
    routes: Vec<String>,
    peers: HashMap<Key, Arc<EmbeddedPeer>>,
    peers_by_index: HashMap<u32, Arc<EmbeddedPeer>>,
    next_peer_index: u32,
}

pub struct EmbeddedTunnel {
    name: InterfaceName,
    state: RwLock<TunnelState>,
    udp_socket: RwLock<Arc<UdpSocket>>,
    tun_fd: AtomicI32,
    running: Arc<AtomicBool>,
    tun_started: AtomicBool,
    active_workers: AtomicU32,
}

impl EmbeddedTunnel {
    fn new(name: InterfaceName, private_key: Key, requested_port: Option<u16>) -> io::Result<Arc<Self>> {
        let bind_port = requested_port.unwrap_or(0);
        let socket = Self::bind_protected_udp(bind_port)?;
        let actual_port = socket.local_addr()?.port();
        let public_key = private_key.get_public();

        let tunnel = Arc::new(Self {
            name,
            state: RwLock::new(TunnelState {
                private_key,
                public_key,
                listen_port: actual_port,
                address: None,
                mtu: 1280,
                routes: Vec::new(),
                peers: HashMap::new(),
                peers_by_index: HashMap::new(),
                next_peer_index: 1,
            }),
            udp_socket: RwLock::new(Arc::new(socket)),
            tun_fd: AtomicI32::new(-1),
            running: Arc::new(AtomicBool::new(true)),
            tun_started: AtomicBool::new(false),
            active_workers: AtomicU32::new(0),
        });

        tunnel.spawn_udp_loop();
        tunnel.spawn_timer_loop();

        Ok(tunnel)
    }

    fn bind_protected_udp(port: u16) -> io::Result<UdpSocket> {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        if let Some(cb) = get_platform_callbacks() {
            cb.protect_socket(socket.as_raw_fd())?;
        }
        Ok(socket)
    }

    fn current_udp(&self) -> Arc<UdpSocket> {
        self.udp_socket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Re-bind and re-protect the UDP socket (useful on Android network changes WiFi <-> Cellular).
    pub fn rebind_udp(&self) -> io::Result<()> {
        let port = self.state.read().unwrap_or_else(|e| e.into_inner()).listen_port;
        let new_sock = Self::bind_protected_udp(port).or_else(|_| Self::bind_protected_udp(0))?;
        let actual_port = new_sock.local_addr()?.port();
        {
            let mut sock_guard = self.udp_socket.write().unwrap_or_else(|e| e.into_inner());
            *sock_guard = Arc::new(new_sock);
        }
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.listen_port = actual_port;
        }
        Ok(())
    }

    fn build_tunn(
        private_key: &Key,
        peer_public_key: &Key,
        preshared_key: Option<&Key>,
        keepalive: Option<u16>,
        index: u32,
    ) -> io::Result<Tunn> {
        let secret = StaticSecret::from(private_key.0);
        let public = PublicKey::from(peer_public_key.0);
        let psk = preshared_key.filter(|k| *k != &Key::zero()).map(|k| k.0);
        let ka = keepalive.filter(|&k| k > 0);
        Ok(Tunn::new(secret, public, psk, ka, index, None))
    }

    fn apply_update(&self, update: &DeviceUpdate) -> io::Result<()> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());

        let mut key_changed = false;
        if let Some(ref new_priv) = update.private_key {
            if *new_priv != st.private_key {
                st.private_key = new_priv.clone();
                st.public_key = new_priv.get_public();
                key_changed = true;
            }
        }

        if let Some(new_port) = update.listen_port {
            if new_port != 0 && new_port != st.listen_port {
                let new_sock = Self::bind_protected_udp(new_port)?;
                let actual = new_sock.local_addr()?.port();
                *self.udp_socket.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(new_sock);
                st.listen_port = actual;
            }
        }

        if update.replace_peers {
            st.peers.clear();
            st.peers_by_index.clear();
        }

        // If our own private key changed (e.g. during redeem_invite), rebuild existing peer tunnels.
        if key_changed {
            let priv_key = st.private_key.clone();
            let existing: Vec<(Key, PeerConfig, u32)> = st
                .peers
                .values()
                .map(|p| (p.config.public_key.clone(), p.config.clone(), p.index))
                .collect();
            st.peers.clear();
            st.peers_by_index.clear();
            for (pubkey, cfg, idx) in existing {
                let tunn = Self::build_tunn(
                    &priv_key,
                    &pubkey,
                    cfg.preshared_key.as_ref(),
                    cfg.persistent_keepalive_interval,
                    idx,
                )?;
                let peer = Arc::new(EmbeddedPeer {
                    index: idx,
                    config: cfg,
                    tunn: Mutex::new(tunn),
                });
                st.peers.insert(pubkey, Arc::clone(&peer));
                st.peers_by_index.insert(idx, peer);
            }
        }

        for peer_upd in &update.peers {
            let pubkey = peer_upd.public_key.clone();
            if peer_upd.remove_me {
                if let Some(removed) = st.peers.remove(&pubkey) {
                    st.peers_by_index.remove(&removed.index);
                }
                continue;
            }

            if let Some(existing) = st.peers.get(&pubkey).cloned() {
                // Merge updated fields while preserving the existing Noise session when possible.
                let mut new_cfg = existing.config.clone();
                let mut needs_rebuild = false;

                if let Some(ref psk) = peer_upd.preshared_key {
                    let normalized = if *psk == Key::zero() { None } else { Some(psk.clone()) };
                    if new_cfg.preshared_key != normalized {
                        new_cfg.preshared_key = normalized;
                        needs_rebuild = true;
                    }
                }
                if let Some(ep) = peer_upd.endpoint {
                    new_cfg.endpoint = Some(ep);
                }
                if let Some(ka) = peer_upd.persistent_keepalive_interval {
                    let normalized = if ka == 0 { None } else { Some(ka) };
                    if new_cfg.persistent_keepalive_interval != normalized {
                        new_cfg.persistent_keepalive_interval = normalized;
                        needs_rebuild = true;
                    }
                }
                if peer_upd.replace_allowed_ips {
                    new_cfg.allowed_ips = peer_upd.allowed_ips.clone();
                } else if !peer_upd.allowed_ips.is_empty() {
                    for ip in &peer_upd.allowed_ips {
                        if !new_cfg.allowed_ips.contains(ip) {
                            new_cfg.allowed_ips.push(ip.clone());
                        }
                    }
                }

                let idx = existing.index;
                if needs_rebuild {
                    let tunn = Self::build_tunn(
                        &st.private_key,
                        &pubkey,
                        new_cfg.preshared_key.as_ref(),
                        new_cfg.persistent_keepalive_interval,
                        idx,
                    )?;
                    let updated = Arc::new(EmbeddedPeer {
                        index: idx,
                        config: new_cfg,
                        tunn: Mutex::new(tunn),
                    });
                    st.peers.insert(pubkey, Arc::clone(&updated));
                    st.peers_by_index.insert(idx, updated);
                } else {
                    // Replace PeerConfig wrapper while keeping the exact Tunn session state.
                    // We swap the inner Tunn out via a temporary placeholder only if needed;
                    // since EmbeddedPeer stores config outside the Tunn mutex, rebuild a new Arc
                    // only if config actually changed — keeping the same Tunn by swapping it.
                    let dummy = Self::build_tunn(&st.private_key, &pubkey, None, None, idx)?;
                    let live_tunn = {
                        let mut guard = existing.tunn.lock().unwrap_or_else(|e| e.into_inner());
                        std::mem::replace(&mut *guard, dummy)
                    };
                    let updated = Arc::new(EmbeddedPeer {
                        index: idx,
                        config: new_cfg,
                        tunn: Mutex::new(live_tunn),
                    });
                    st.peers.insert(pubkey, Arc::clone(&updated));
                    st.peers_by_index.insert(idx, updated);
                }
            } else {
                let idx = st.next_peer_index;
                st.next_peer_index = st.next_peer_index.wrapping_add(1).max(1);

                let cfg = PeerConfig {
                    public_key: pubkey.clone(),
                    preshared_key: peer_upd
                        .preshared_key
                        .clone()
                        .filter(|k| *k != Key::zero()),
                    endpoint: peer_upd.endpoint,
                    persistent_keepalive_interval: peer_upd
                        .persistent_keepalive_interval
                        .filter(|&k| k > 0),
                    allowed_ips: peer_upd.allowed_ips.clone(),
                };
                let tunn = Self::build_tunn(
                    &st.private_key,
                    &pubkey,
                    cfg.preshared_key.as_ref(),
                    cfg.persistent_keepalive_interval,
                    idx,
                )?;
                let peer = Arc::new(EmbeddedPeer {
                    index: idx,
                    config: cfg,
                    tunn: Mutex::new(tunn),
                });
                st.peers.insert(pubkey, Arc::clone(&peer));
                st.peers_by_index.insert(idx, peer);
            }
        }

        Ok(())
    }

    fn set_address(&self, addr: &str) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.address = Some(addr.to_string());
        if !st.routes.iter().any(|r| r == addr) {
            st.routes.push(addr.to_string());
        }
    }

    fn add_route(&self, cidr: &str) -> bool {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if st.routes.iter().any(|r| r == cidr) {
            false
        } else {
            st.routes.push(cidr.to_string());
            true
        }
    }

    fn bring_up(self: &Arc<Self>, mtu: u32) -> io::Result<()> {
        let (address, routes) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.mtu = mtu;
            let addr = st.address.clone().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "interface address must be set before bringing up tunnel",
                )
            })?;
            (addr, st.routes.clone())
        };

        if self.tun_started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        if let Some(cb) = get_platform_callbacks() {
            let fd = cb.open_tun(&self.name.as_str_lossy(), &address, mtu, &routes)?;
            if fd < 0 {
                self.tun_started.store(false, Ordering::SeqCst);
                return Err(io::Error::other("platform open_tun returned invalid fd"));
            }
            self.tun_fd.store(fd, Ordering::SeqCst);
            self.spawn_tun_loop(fd);
        } else {
            log::warn!(
                "No PlatformCallbacks registered for embedded interface {}; running in socket-only mode",
                self.name
            );
        }

        Ok(())
    }

    /// Directly inject an outbound IP packet into the tunnel (used by TUN loop and tests).
    pub fn send_ip_packet(&self, packet: &[u8]) -> io::Result<()> {
        let dst_ip = match extract_dst_ip(packet) {
            Some(ip) => ip,
            None => return Ok(()),
        };

        let peer = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            find_peer_for_ip(&st.peers, dst_ip)
        };

        let Some(peer) = peer else {
            return Ok(());
        };
        let Some(endpoint) = peer.config.endpoint else {
            return Ok(());
        };

        let mut out_buf = vec![0u8; packet.len() + 148];
        let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
        match tunn.encapsulate(packet, &mut out_buf) {
            TunnResult::WriteToNetwork(data) => {
                let _ = self.current_udp().send_to(data, endpoint);
            }
            TunnResult::Done => {}
            TunnResult::Err(e) => {
                log::debug!("boringtun encapsulate error for {}: {:?}", self.name, e);
            }
            _ => {}
        }
        Ok(())
    }

    fn spawn_tun_loop(self: &Arc<Self>, fd: RawFd) {
        let tunnel = Arc::clone(self);
        self.active_workers.fetch_add(1, Ordering::Relaxed);
        thread::Builder::new()
            .name(format!("wg-tun-{}", self.name))
            .spawn(move || {
                let mut buf = vec![0u8; MAX_PACKET_SIZE];
                while tunnel.running.load(Ordering::Relaxed) {
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                    if n <= 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        if err.kind() == io::ErrorKind::WouldBlock {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        if tunnel.running.load(Ordering::Relaxed) {
                            log::warn!("TUN read error on {}: {}", tunnel.name, err);
                        }
                        break;
                    }
                    let _ = tunnel.send_ip_packet(&buf[..n as usize]);
                }
                tunnel.active_workers.fetch_sub(1, Ordering::Relaxed);
            })
            .ok();
    }

    fn spawn_udp_loop(self: &Arc<Self>) {
        let tunnel = Arc::clone(self);
        self.active_workers.fetch_add(1, Ordering::Relaxed);
        thread::Builder::new()
            .name(format!("wg-udp-{}", self.name))
            .spawn(move || {
                let mut in_buf = vec![0u8; MAX_PACKET_SIZE];
                let mut out_buf = vec![0u8; MAX_PACKET_SIZE];

                while tunnel.running.load(Ordering::Relaxed) {
                    let sock = tunnel.current_udp();
                    let (n, src_addr) = match sock.recv_from(&mut in_buf) {
                        Ok(res) => res,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            continue;
                        }
                        Err(e) => {
                            if tunnel.running.load(Ordering::Relaxed) {
                                log::warn!("UDP recv error on {}: {}", tunnel.name, e);
                                thread::sleep(Duration::from_millis(50));
                            }
                            continue;
                        }
                    };

                    tunnel.handle_incoming_udp(&in_buf[..n], src_addr, &mut out_buf);
                }
                tunnel.active_workers.fetch_sub(1, Ordering::Relaxed);
            })
            .ok();
    }

    fn handle_incoming_udp(&self, packet: &[u8], src_addr: SocketAddr, out_buf: &mut [u8]) {
        // Fast path: index lookup for Data / HandshakeResponse packets.
        let candidate_peers: Vec<Arc<EmbeddedPeer>> = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut list = Vec::new();
            if let Ok(parsed) = Tunn::parse_incoming_packet(packet) {
                let maybe_idx = match parsed {
                    Packet::PacketData(d) => Some(d.receiver_idx >> 8),
                    Packet::HandshakeResponse(r) => Some(r.receiver_idx >> 8),
                    _ => None,
                };
                if let Some(idx) = maybe_idx {
                    if let Some(peer) = st.peers_by_index.get(&idx) {
                        list.push(Arc::clone(peer));
                    }
                }
            }
            if list.is_empty() {
                list.extend(st.peers.values().cloned());
            }
            list
        };

        let sock = self.current_udp();
        let tun_fd = self.tun_fd.load(Ordering::Relaxed);

        for peer in candidate_peers {
            let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
            let result = tunn.decapsulate(Some(src_addr.ip()), packet, out_buf);
            match result {
                TunnResult::Done => {
                    return;
                }
                TunnResult::WriteToNetwork(data) => {
                    let _ = sock.send_to(data, src_addr);
                    // Drain any queued packets generated after handshake completion.
                    while let TunnResult::WriteToNetwork(more) =
                        tunn.decapsulate(None, &[], out_buf)
                    {
                        let _ = sock.send_to(more, src_addr);
                    }
                    return;
                }
                TunnResult::WriteToTunnelV4(data, src_ip) => {
                    if is_ip_allowed(&peer.config.allowed_ips, IpAddr::V4(src_ip)) && tun_fd >= 0 {
                        unsafe {
                            libc::write(tun_fd, data.as_ptr() as *const libc::c_void, data.len());
                        }
                    }
                    return;
                }
                TunnResult::WriteToTunnelV6(data, src_ip) => {
                    if is_ip_allowed(&peer.config.allowed_ips, IpAddr::V6(src_ip)) && tun_fd >= 0 {
                        unsafe {
                            libc::write(tun_fd, data.as_ptr() as *const libc::c_void, data.len());
                        }
                    }
                    return;
                }
                TunnResult::Err(
                    WireGuardError::WrongKey
                    | WireGuardError::InvalidMac
                    | WireGuardError::UnexpectedPacket
                    | WireGuardError::WrongIndex,
                ) => {
                    // Try next peer candidate.
                    continue;
                }
                TunnResult::Err(e) => {
                    log::debug!("boringtun decapsulate error from {}: {:?}", src_addr, e);
                    return;
                }
            }
        }
    }

    fn spawn_timer_loop(self: &Arc<Self>) {
        let tunnel = Arc::clone(self);
        self.active_workers.fetch_add(1, Ordering::Relaxed);
        thread::Builder::new()
            .name(format!("wg-timer-{}", self.name))
            .spawn(move || {
                let mut out_buf = vec![0u8; 2048];
                while tunnel.running.load(Ordering::Relaxed) {
                    thread::sleep(TIMER_INTERVAL);
                    if !tunnel.running.load(Ordering::Relaxed) {
                        break;
                    }
                    let peers: Vec<Arc<EmbeddedPeer>> = {
                        let st = tunnel.state.read().unwrap_or_else(|e| e.into_inner());
                        st.peers.values().cloned().collect()
                    };
                    let sock = tunnel.current_udp();
                    for peer in peers {
                        let Some(endpoint) = peer.config.endpoint else {
                            continue;
                        };
                        let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
                        if let TunnResult::WriteToNetwork(data) = tunn.update_timers(&mut out_buf) {
                            let _ = sock.send_to(data, endpoint);
                        }
                    }
                }
                tunnel.active_workers.fetch_sub(1, Ordering::Relaxed);
            })
            .ok();
    }

    fn snapshot_device(&self) -> Device {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let now = SystemTime::now();

        let peers = st
            .peers
            .values()
            .map(|p| {
                let tunn = p.tunn.lock().unwrap_or_else(|e| e.into_inner());
                let (time_since_handshake, tx_bytes, rx_bytes, _, _) = tunn.stats();
                let last_handshake_time =
                    time_since_handshake.and_then(|elapsed| now.checked_sub(elapsed));
                PeerInfo {
                    config: p.config.clone(),
                    stats: PeerStats {
                        last_handshake_time,
                        rx_bytes: rx_bytes as u64,
                        tx_bytes: tx_bytes as u64,
                    },
                }
            })
            .collect();

        Device {
            name: self.name,
            public_key: Some(st.public_key.clone()),
            private_key: Some(st.private_key.clone()),
            fwmark: None,
            listen_port: Some(st.listen_port),
            peers,
            linked_name: None,
            backend: Backend::Embedded,
        }
    }

    fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
        let fd = self.tun_fd.swap(-1, Ordering::SeqCst);
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
        if let Some(cb) = get_platform_callbacks() {
            cb.close_tun(&self.name.as_str_lossy());
        }
    }
}

fn extract_dst_ip(packet: &[u8]) -> Option<IpAddr> {
    if packet.is_empty() {
        return None;
    }
    match packet[0] >> 4 {
        4 if packet.len() >= 20 => Some(IpAddr::V4(Ipv4Addr::new(
            packet[16], packet[17], packet[18], packet[19],
        ))),
        6 if packet.len() >= 40 => {
            let bytes: [u8; 16] = packet[24..40].try_into().ok()?;
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
    }
}

fn ip_matches_allowed(allowed: &AllowedIp, ip: IpAddr) -> bool {
    match (allowed.address, ip) {
        (IpAddr::V4(net), IpAddr::V4(target)) => {
            if allowed.cidr == 0 {
                return true;
            }
            if allowed.cidr > 32 {
                return false;
            }
            let mask = u32::MAX.checked_shl(32 - u32::from(allowed.cidr)).unwrap_or(0);
            (u32::from(net) & mask) == (u32::from(target) & mask)
        }
        (IpAddr::V6(net), IpAddr::V6(target)) => {
            if allowed.cidr == 0 {
                return true;
            }
            if allowed.cidr > 128 {
                return false;
            }
            let mask = u128::MAX.checked_shl(128 - u32::from(allowed.cidr)).unwrap_or(0);
            (u128::from(net) & mask) == (u128::from(target) & mask)
        }
        _ => false,
    }
}

fn is_ip_allowed(allowed_ips: &[AllowedIp], ip: IpAddr) -> bool {
    allowed_ips.iter().any(|a| ip_matches_allowed(a, ip))
}

fn find_peer_for_ip(peers: &HashMap<Key, Arc<EmbeddedPeer>>, ip: IpAddr) -> Option<Arc<EmbeddedPeer>> {
    let mut best: Option<(u8, Arc<EmbeddedPeer>)> = None;
    for peer in peers.values() {
        for allowed in &peer.config.allowed_ips {
            if ip_matches_allowed(allowed, ip) {
                let replace = match &best {
                    None => true,
                    Some((best_cidr, _)) => allowed.cidr >= *best_cidr,
                };
                if replace {
                    best = Some((allowed.cidr, Arc::clone(peer)));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

pub fn enumerate() -> io::Result<Vec<InterfaceName>> {
    let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
    Ok(map.keys().copied().collect())
}

pub fn get_by_name(name: &InterfaceName) -> io::Result<Device> {
    let tunnel = {
        let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned()
    };
    let tunnel = tunnel.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("embedded WireGuard interface '{}' not found", name),
        )
    })?;
    Ok(tunnel.snapshot_device())
}

pub fn apply(update: &DeviceUpdate, iface: &InterfaceName) -> io::Result<()> {
    let tunnel = {
        let mut map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(iface) {
            Arc::clone(existing)
        } else {
            let priv_key = update
                .private_key
                .clone()
                .unwrap_or_else(Key::generate_private);
            let created = EmbeddedTunnel::new(*iface, priv_key, update.listen_port)?;
            map.insert(*iface, Arc::clone(&created));
            created
        }
    };
    tunnel.apply_update(update)
}

pub fn delete_interface(name: &InterfaceName) -> io::Result<()> {
    let tunnel = {
        let mut map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(name)
    };
    if let Some(tunnel) = tunnel {
        tunnel.shutdown();
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("embedded WireGuard interface '{}' not found", name),
        ))
    }
}

/// Set the interface IP/CIDR address (e.g. `"10.60.64.10/16"`).
pub fn set_addr(name: &InterfaceName, addr: &str) -> io::Result<()> {
    let tunnel = {
        let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned()
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("interface '{name}' not found")))?;
    tunnel.set_address(addr);
    Ok(())
}

/// Finalize and bring up the interface TUN device via registered [`PlatformCallbacks`].
pub fn set_up(name: &InterfaceName, mtu: u32) -> io::Result<()> {
    let tunnel = {
        let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned()
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("interface '{name}' not found")))?;
    tunnel.bring_up(mtu)
}

/// Record an additional CIDR route on the interface.
pub fn add_route(name: &InterfaceName, cidr: &str) -> io::Result<bool> {
    let tunnel = {
        let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned()
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("interface '{name}' not found")))?;
    Ok(tunnel.add_route(cidr))
}

/// Rebind all active embedded tunnels' UDP sockets (call on Android network switch).
pub fn rebind_all_sockets() {
    let tunnels: Vec<Arc<EmbeddedTunnel>> = {
        let map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.values().cloned().collect()
    };
    for t in tunnels {
        if let Err(e) = t.rebind_udp() {
            log::warn!("Failed to rebind UDP socket for {}: {}", t.name, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KeyPair, PeerConfigBuilder};

    #[test]
    fn test_embedded_boringtun_handshake_and_stats() {
        let kp_a = KeyPair::generate();
        let kp_b = KeyPair::generate();
        let iface_a: InterfaceName = "emb-a".parse().unwrap();
        let iface_b: InterfaceName = "emb-b".parse().unwrap();

        // Create interface A and B with ephemeral UDP ports.
        DeviceUpdate::new()
            .set_private_key(kp_a.private.clone())
            .apply(&iface_a, Backend::Embedded)
            .unwrap();
        DeviceUpdate::new()
            .set_private_key(kp_b.private.clone())
            .apply(&iface_b, Backend::Embedded)
            .unwrap();

        let dev_a = Device::get(&iface_a, Backend::Embedded).unwrap();
        let dev_b = Device::get(&iface_b, Backend::Embedded).unwrap();
        let port_a = dev_a.listen_port.unwrap();
        let port_b = dev_b.listen_port.unwrap();

        // Wire them to each other on localhost.
        DeviceUpdate::new()
            .add_peer(
                PeerConfigBuilder::new(&kp_b.public)
                    .set_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, port_b)))
                    .add_allowed_ip(IpAddr::V4(Ipv4Addr::new(10, 60, 0, 2)), 32)
                    .set_persistent_keepalive_interval(1),
            )
            .apply(&iface_a, Backend::Embedded)
            .unwrap();

        DeviceUpdate::new()
            .add_peer(
                PeerConfigBuilder::new(&kp_a.public)
                    .set_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, port_a)))
                    .add_allowed_ip(IpAddr::V4(Ipv4Addr::new(10, 60, 0, 1)), 32)
                    .set_persistent_keepalive_interval(1),
            )
            .apply(&iface_b, Backend::Embedded)
            .unwrap();

        // Inject a dummy IPv4 packet from A (10.60.0.1) -> B (10.60.0.2) to trigger handshake.
        let mut dummy_ipv4 = [0u8; 28];
        dummy_ipv4[0] = 0x45; // IPv4, IHL=5
        dummy_ipv4[3] = 28; // Total len
        dummy_ipv4[12..16].copy_from_slice(&[10, 60, 0, 1]);
        dummy_ipv4[16..20].copy_from_slice(&[10, 60, 0, 2]);

        let tunnel_a = tunnels_map().lock().unwrap().get(&iface_a).cloned().unwrap();
        tunnel_a.send_ip_packet(&dummy_ipv4).unwrap();

        // Wait up to 3s for Noise handshake to complete.
        let mut handshake_ok = false;
        for _ in 0..30 {
            thread::sleep(Duration::from_millis(100));
            let snapshot = Device::get(&iface_a, Backend::Embedded).unwrap();
            if snapshot
                .peers
                .first()
                .and_then(|p| p.stats.last_handshake_time)
                .is_some()
            {
                handshake_ok = true;
                break;
            }
        }

        // Clean up both interfaces before asserting.
        let _ = delete_interface(&iface_a);
        let _ = delete_interface(&iface_b);

        assert!(handshake_ok, "Embedded BoringTun peers should complete WireGuard handshake");
    }
}
