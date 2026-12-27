//! Embedded userspace WireGuard backend powered by BoringTun.
//!
//! Designed for rootless Android (`android.net.VpnService`) where Netlink and
//! `/var/run/wireguard/*.sock` are unavailable. Android's `VpnService` provides
//! a `TUN` file descriptor and `protect(socket_fd)` callback through
//! [`PlatformCallbacks`].

use crate::{
    backends::embedded_dns,
    AllowedIp, Backend, Device, DeviceUpdate, InterfaceName, Key, PeerConfig, PeerInfo, PeerStats,
};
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
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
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
static LAST_DIAGNOSTICS: OnceLock<Mutex<String>> = OnceLock::new();
static DNS_RECORDS: OnceLock<RwLock<HashMap<String, IpAddr>>> = OnceLock::new();

fn dns_records_cell() -> &'static RwLock<HashMap<String, IpAddr>> {
    DNS_RECORDS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Replace the in-process local DNS table (e.g. `peer.<iface>.wg` -> IP) used by Android's
/// virtual DNS server (`100.100.100.53`).
pub fn set_dns_records(records: HashMap<String, IpAddr>) {
    let mut guard = dns_records_cell().write().unwrap_or_else(|e| e.into_inner());
    *guard = records;
}

fn last_diagnostics_cell() -> &'static Mutex<String> {
    LAST_DIAGNOSTICS.get_or_init(|| Mutex::new(String::new()))
}

/// Returns the last recorded embedded tunnel packet/handshake diagnostics string.
pub fn last_diagnostics() -> String {
    last_diagnostics_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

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
    local_ipv4: Option<Ipv4Addr>,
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
    udp6_socket: RwLock<Option<Arc<UdpSocket>>>,
    tun_fd: AtomicI32,
    running: Arc<AtomicBool>,
    tun_started: AtomicBool,
    active_workers: AtomicU32,
    // If Android split-tunnel VpnService injects packets with a WiFi/Cellular source IP
    // instead of the TUN IP, transparently SNAT outbound and reverse-DNAT inbound replies.
    nat_orig_src_v4: Mutex<Option<Ipv4Addr>>,
    // Diagnostic counters
    tun_in_pkts: AtomicU64,
    tun_out_pkts: AtomicU64,
    udp_out_pkts: AtomicU64,
    udp_in_pkts: AtomicU64,
    decap_done_pkts: AtomicU64,
    decap_v4_pkts: AtomicU64,
    decap_err_pkts: AtomicU64,
    protect_ok: AtomicBool,
    first_tun_flow: Mutex<Option<String>>,
    last_error: Mutex<Option<String>>,
}

impl EmbeddedTunnel {
    fn new(name: InterfaceName, private_key: Key, requested_port: Option<u16>) -> io::Result<Arc<Self>> {
        let bind_port = requested_port.unwrap_or(0);
        let socket = Self::bind_protected_udp(bind_port)?;
        let actual_port = socket.local_addr()?.port();
        let socket6 = Self::bind_protected_udp6(0).ok().map(Arc::new);
        let public_key = private_key.get_public();

        let tunnel = Arc::new(Self {
            name,
            state: RwLock::new(TunnelState {
                private_key,
                public_key,
                listen_port: actual_port,
                address: None,
                local_ipv4: None,
                mtu: 1280,
                routes: Vec::new(),
                peers: HashMap::new(),
                peers_by_index: HashMap::new(),
                next_peer_index: 1,
            }),
            udp_socket: RwLock::new(Arc::new(socket)),
            udp6_socket: RwLock::new(socket6),
            tun_fd: AtomicI32::new(-1),
            running: Arc::new(AtomicBool::new(true)),
            tun_started: AtomicBool::new(false),
            active_workers: AtomicU32::new(0),
            nat_orig_src_v4: Mutex::new(None),
            tun_in_pkts: AtomicU64::new(0),
            tun_out_pkts: AtomicU64::new(0),
            udp_out_pkts: AtomicU64::new(0),
            udp_in_pkts: AtomicU64::new(0),
            decap_done_pkts: AtomicU64::new(0),
            decap_v4_pkts: AtomicU64::new(0),
            decap_err_pkts: AtomicU64::new(0),
            protect_ok: AtomicBool::new(false),
            first_tun_flow: Mutex::new(None),
            last_error: Mutex::new(None),
        });

        tunnel.spawn_udp_loop();
        tunnel.spawn_udp6_loop();
        tunnel.spawn_timer_loop();

        Ok(tunnel)
    }

    fn bind_protected_udp(port: u16) -> io::Result<UdpSocket> {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        if let Some(cb) = get_platform_callbacks() {
            let _ = cb.protect_socket(socket.as_raw_fd());
        }
        Ok(socket)
    }

    fn bind_protected_udp6(port: u16) -> io::Result<UdpSocket> {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        if let Some(cb) = get_platform_callbacks() {
            let _ = cb.protect_socket(socket.as_raw_fd());
        }
        Ok(socket)
    }

    fn current_udp(&self) -> Arc<UdpSocket> {
        self.udp_socket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn current_udp6(&self) -> Option<Arc<UdpSocket>> {
        self.udp6_socket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_error(&self, msg: String) {
        log::warn!("[{}] {}", self.name, msg);
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = Some(msg);
        }
    }

    fn send_udp(&self, data: &[u8], endpoint: SocketAddr) {
        let res = match endpoint {
            SocketAddr::V4(_) => self.current_udp().send_to(data, endpoint),
            SocketAddr::V6(_) => match self.current_udp6() {
                Some(s6) => s6.send_to(data, endpoint),
                None => Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "IPv6 UDP socket unavailable",
                )),
            },
        };
        match res {
            Ok(_) => {
                self.udp_out_pkts.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                self.record_error(format!("udp send_to({endpoint}) err: {e}"));
            }
        }
    }

    fn format_diagnostics(&self) -> String {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let endpoints: Vec<String> = st
            .peers
            .values()
            .filter_map(|p| p.config.endpoint.map(|e| e.to_string()))
            .collect();
        let any_handshake = st.peers.values().any(|p| {
            let t = p.tunn.lock().unwrap_or_else(|e| e.into_inner());
            t.stats().0.is_some()
        });
        let flow = self
            .first_tun_flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "none".to_string());
        let err = self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "none".to_string());
        format!(
            "diag[protect={}, tun_fd={}, ep={}, tun_in={}, udp_out={}, udp_in={}, tun_out={}, hs={}, d_done={}, d_v4={}, d_err={}, first_tun={}, err={}]",
            self.protect_ok.load(Ordering::Relaxed),
            self.tun_fd.load(Ordering::Relaxed),
            endpoints.join(","),
            self.tun_in_pkts.load(Ordering::Relaxed),
            self.udp_out_pkts.load(Ordering::Relaxed),
            self.udp_in_pkts.load(Ordering::Relaxed),
            self.tun_out_pkts.load(Ordering::Relaxed),
            any_handshake,
            self.decap_done_pkts.load(Ordering::Relaxed),
            self.decap_v4_pkts.load(Ordering::Relaxed),
            self.decap_err_pkts.load(Ordering::Relaxed),
            flow,
            err
        )
    }

    /// Re-bind and re-protect the UDP sockets (useful on Android network changes WiFi <-> Cellular).
    pub fn rebind_udp(&self) -> io::Result<()> {
        let port = self.state.read().unwrap_or_else(|e| e.into_inner()).listen_port;
        let new_sock = Self::bind_protected_udp(port).or_else(|_| Self::bind_protected_udp(0))?;
        let actual_port = new_sock.local_addr()?.port();
        {
            let mut sock_guard = self.udp_socket.write().unwrap_or_else(|e| e.into_inner());
            *sock_guard = Arc::new(new_sock);
        }
        if let Ok(new_sock6) = Self::bind_protected_udp6(0) {
            let mut sock6_guard = self.udp6_socket.write().unwrap_or_else(|e| e.into_inner());
            *sock6_guard = Some(Arc::new(new_sock6));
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
        if let Some(ip_str) = addr.split('/').next() {
            if let Ok(v4) = ip_str.parse::<Ipv4Addr>() {
                st.local_ipv4 = Some(v4);
            }
        }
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

            // CRITICAL: EmbeddedTunnel::new() ran before InnernetVpnService existed,
            // so the UDP socket could not be protected yet. Protect it now that
            // VpnService is active so WireGuard UDP packets bypass the TUN route.
            let udp_fd = self.current_udp().as_raw_fd();
            if let Err(e) = cb.protect_socket(udp_fd) {
                self.record_error(format!("protect_socket(v4={udp_fd}) failed: {e}"));
            } else {
                self.protect_ok.store(true, Ordering::Relaxed);
                log::info!(
                    "Protected UDP socket fd={} for interface {} after open_tun",
                    udp_fd,
                    self.name
                );
            }
            if let Some(s6) = self.current_udp6() {
                let _ = cb.protect_socket(s6.as_raw_fd());
            }

            self.tun_fd.store(fd, Ordering::SeqCst);
            self.spawn_tun_loop(fd);

            // Proactively send a WireGuard handshake initiation to configured peers
            // so the tunnel is ready before innernet-client-core sends HTTP requests.
            self.initiate_handshakes();

            // Give Android netd a brief moment to finish installing the VPN routing rules
            // and allow the initial WireGuard handshake to complete.
            thread::sleep(Duration::from_millis(300));
        } else {
            log::warn!(
                "No PlatformCallbacks registered for embedded interface {}; running in socket-only mode",
                self.name
            );
        }

        Ok(())
    }

    fn initiate_handshakes(&self) {
        let peers: Vec<Arc<EmbeddedPeer>> = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            st.peers.values().cloned().collect()
        };
        let mut out_buf = vec![0u8; 256];
        for peer in peers {
            let Some(endpoint) = peer.config.endpoint else {
                continue;
            };
            let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
            if let TunnResult::WriteToNetwork(data) = tunn.format_handshake_initiation(&mut out_buf, false) {
                self.send_udp(data, endpoint);
            }
        }
    }

    /// Directly inject an outbound IP packet into the tunnel (used by TUN loop and tests).
    pub fn send_ip_packet(&self, packet: &[u8]) -> io::Result<()> {
        let dst_ip = match extract_dst_ip(packet) {
            Some(ip) => ip,
            None => return Ok(()),
        };

        let (peer, local_ipv4) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            (find_peer_for_ip(&st.peers, dst_ip), st.local_ipv4)
        };

        let Some(peer) = peer else {
            return Ok(());
        };

        let src_ip = extract_src_ip(packet);
        if let Ok(mut guard) = self.first_tun_flow.lock() {
            if guard.is_none() {
                if let Some(src) = src_ip {
                    *guard = Some(format!("{src}->{dst_ip}"));
                }
            }
        }

        let Some(endpoint) = peer.config.endpoint else {
            return Ok(());
        };

        // If Android's split-tunnel VpnService stamped a non-VPN local source IP
        // (e.g., WiFi 192.168.x.x) on the packet, transparently SNAT it to our
        // WireGuard TUN IP so the remote WireGuard peer accepts it via AllowedIPs.
        let mut rewritten_buf: Option<Vec<u8>> = None;
        if let (Some(IpAddr::V4(src_v4)), Some(local_v4)) = (src_ip, local_ipv4) {
            if src_v4 != local_v4 {
                if let Ok(mut guard) = self.nat_orig_src_v4.lock() {
                    *guard = Some(src_v4);
                }
                let mut buf = packet.to_vec();
                rewrite_ipv4_addr(&mut buf, 12, src_v4, local_v4);
                rewritten_buf = Some(buf);
            }
        }
        let effective_pkt: &[u8] = rewritten_buf.as_deref().unwrap_or(packet);

        let mut out_buf = vec![0u8; effective_pkt.len().max(256) + 148];
        let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
        match tunn.encapsulate(effective_pkt, &mut out_buf) {
            TunnResult::WriteToNetwork(data) => {
                self.send_udp(data, endpoint);
            }
            TunnResult::Done => {}
            TunnResult::Err(e) => {
                self.record_error(format!("encapsulate err: {e:?}"));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_dns_query(self: &Arc<Self>, query: embedded_dns::ParsedDnsPacket) {
        let tun_fd = self.tun_fd.load(Ordering::Relaxed);
        if tun_fd < 0 {
            return;
        }
        let local_resp = {
            let records = dns_records_cell().read().unwrap_or_else(|e| e.into_inner());
            embedded_dns::try_answer_local(&query.dns_payload, &records)
        };
        if let Some(dns_resp) = local_resp {
            let pkt = embedded_dns::build_ipv4_udp_response(
                query.client_ip,
                query.client_port,
                &dns_resp,
            );
            self.write_tun(tun_fd, &pkt);
            return;
        }

        // Forward non-local queries upstream on a short-lived worker thread so TUN reading never stalls.
        let tunnel = Arc::clone(self);
        thread::spawn(move || {
            if let Some(dns_resp) = embedded_dns::forward_upstream(&query.dns_payload, |fd| {
                if let Some(cb) = get_platform_callbacks() {
                    let _ = cb.protect_socket(fd);
                }
            }) {
                let active_fd = tunnel.tun_fd.load(Ordering::Relaxed);
                if active_fd >= 0 && tunnel.running.load(Ordering::Relaxed) {
                    let pkt = embedded_dns::build_ipv4_udp_response(
                        query.client_ip,
                        query.client_port,
                        &dns_resp,
                    );
                    tunnel.write_tun(active_fd, &pkt);
                }
            }
        });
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
                            tunnel.record_error(format!("tun read err: {err}"));
                        }
                        break;
                    }
                    let pkt = &buf[..n as usize];
                    if let Some(dns_query) = embedded_dns::parse_virtual_dns_query(pkt) {
                        tunnel.handle_dns_query(dns_query);
                        continue;
                    }
                    tunnel.tun_in_pkts.fetch_add(1, Ordering::Relaxed);
                    let _ = tunnel.send_ip_packet(pkt);
                }
                tunnel.active_workers.fetch_sub(1, Ordering::Relaxed);
            })
            .ok();
    }

    fn spawn_udp6_loop(self: &Arc<Self>) {
        let tunnel = Arc::clone(self);
        self.active_workers.fetch_add(1, Ordering::Relaxed);
        thread::Builder::new()
            .name(format!("wg-udp6-{}", self.name))
            .spawn(move || {
                let mut in_buf = vec![0u8; MAX_PACKET_SIZE];
                let mut out_buf = vec![0u8; MAX_PACKET_SIZE];

                while tunnel.running.load(Ordering::Relaxed) {
                    let Some(sock) = tunnel.current_udp6() else {
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    };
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
                                tunnel.record_error(format!("udp6 recv err: {e}"));
                                thread::sleep(Duration::from_millis(50));
                            }
                            continue;
                        }
                    };

                    tunnel.udp_in_pkts.fetch_add(1, Ordering::Relaxed);
                    tunnel.handle_incoming_udp(&in_buf[..n], src_addr, &mut out_buf);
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

                    tunnel.udp_in_pkts.fetch_add(1, Ordering::Relaxed);
                    tunnel.handle_incoming_udp(&in_buf[..n], src_addr, &mut out_buf);
                }
                tunnel.active_workers.fetch_sub(1, Ordering::Relaxed);
            })
            .ok();
    }

    fn write_tun(&self, tun_fd: RawFd, data: &[u8]) {
        if tun_fd < 0 {
            return;
        }
        for _ in 0..5 {
            let written = unsafe {
                libc::write(tun_fd, data.as_ptr() as *const libc::c_void, data.len())
            };
            if written > 0 {
                self.tun_out_pkts.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            self.record_error(format!("tun write err: {err}"));
            return;
        }
        self.record_error("tun write EAGAIN timeout".to_string());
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

        let tun_fd = self.tun_fd.load(Ordering::Relaxed);
        let mut last_decap_err: Option<WireGuardError> = None;

        for peer in candidate_peers {
            let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
            let result = tunn.decapsulate(Some(src_addr.ip()), packet, out_buf);
            match result {
                TunnResult::Done => {
                    self.decap_done_pkts.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                TunnResult::WriteToNetwork(data) => {
                    self.send_udp(data, src_addr);
                    // Drain any queued packets generated after handshake completion.
                    while let TunnResult::WriteToNetwork(more) =
                        tunn.decapsulate(None, &[], out_buf)
                    {
                        self.send_udp(more, src_addr);
                    }
                    return;
                }
                TunnResult::WriteToTunnelV4(data, src_ip) => {
                    self.decap_v4_pkts.fetch_add(1, Ordering::Relaxed);
                    if is_ip_allowed(&peer.config.allowed_ips, IpAddr::V4(src_ip)) {
                        // Reverse-DNAT if outbound traffic was SNAT'd from a WiFi/Cellular source IP.
                        let orig_src = self
                            .nat_orig_src_v4
                            .lock()
                            .ok()
                            .and_then(|g| *g);
                        let local_v4 = self
                            .state
                            .read()
                            .ok()
                            .and_then(|s| s.local_ipv4);
                        if let (Some(orig), Some(local)) = (orig_src, local_v4) {
                            if orig != local && extract_dst_ip(data) == Some(IpAddr::V4(local)) {
                                rewrite_ipv4_addr(data, 16, local, orig);
                            }
                        }
                        self.write_tun(tun_fd, data);
                    } else {
                        self.record_error(format!(
                            "denied_src={src_ip} allowed={:?}",
                            peer.config.allowed_ips
                        ));
                    }
                    return;
                }
                TunnResult::WriteToTunnelV6(data, src_ip) => {
                    if is_ip_allowed(&peer.config.allowed_ips, IpAddr::V6(src_ip)) {
                        self.write_tun(tun_fd, data);
                    } else {
                        self.record_error(format!(
                            "denied_src={src_ip} allowed={:?}",
                            peer.config.allowed_ips
                        ));
                    }
                    return;
                }
                TunnResult::Err(
                    e @ (WireGuardError::WrongKey
                    | WireGuardError::InvalidMac
                    | WireGuardError::UnexpectedPacket
                    | WireGuardError::WrongIndex),
                ) => {
                    last_decap_err = Some(e);
                    // Try next peer candidate.
                    continue;
                }
                TunnResult::Err(e) => {
                    self.decap_err_pkts.fetch_add(1, Ordering::Relaxed);
                    self.record_error(format!("decap err from {src_addr}: {e:?}"));
                    return;
                }
            }
        }

        if let Some(e) = last_decap_err {
            self.decap_err_pkts.fetch_add(1, Ordering::Relaxed);
            self.record_error(format!("decap unmatched from {src_addr}: {e:?}"));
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
                    for peer in peers {
                        let Some(endpoint) = peer.config.endpoint else {
                            continue;
                        };
                        let mut tunn = peer.tunn.lock().unwrap_or_else(|e| e.into_inner());
                        if let TunnResult::WriteToNetwork(data) = tunn.update_timers(&mut out_buf) {
                            tunnel.send_udp(data, endpoint);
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
        let diag = self.format_diagnostics();
        log::info!("Shutting down embedded tunnel {}: {}", self.name, diag);
        if let Ok(mut guard) = last_diagnostics_cell().lock() {
            *guard = diag;
        }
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

fn update_checksum_16(old_cksum: u16, old_val: u16, new_val: u16) -> u16 {
    let mut sum: u32 = u32::from(!old_cksum) + u32::from(!old_val) + u32::from(new_val);
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn recompute_ipv4_header_checksum(pkt: &mut [u8], ihl: usize) {
    pkt[10] = 0;
    pkt[11] = 0;
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < ihl {
        sum += u32::from(u16::from_be_bytes([pkt[i], pkt[i + 1]]));
        i += 2;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let cksum = !(sum as u16);
    pkt[10..12].copy_from_slice(&cksum.to_be_bytes());
}

/// Rewrite an IPv4 address at `ip_offset` (12 = src, 16 = dst) and update both
/// the IPv4 header checksum and TCP/UDP pseudo-header checksum (RFC 1624).
fn rewrite_ipv4_addr(pkt: &mut [u8], ip_offset: usize, old_ip: Ipv4Addr, new_ip: Ipv4Addr) {
    if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
        return;
    }
    let ihl = ((pkt[0] & 0x0F) as usize) * 4;
    if ihl < 20 || pkt.len() < ihl || ip_offset + 4 > ihl {
        return;
    }

    let old_b = old_ip.octets();
    let new_b = new_ip.octets();
    pkt[ip_offset..ip_offset + 4].copy_from_slice(&new_b);
    recompute_ipv4_header_checksum(pkt, ihl);

    let proto = pkt[9];
    let old_hi = u16::from_be_bytes([old_b[0], old_b[1]]);
    let old_lo = u16::from_be_bytes([old_b[2], old_b[3]]);
    let new_hi = u16::from_be_bytes([new_b[0], new_b[1]]);
    let new_lo = u16::from_be_bytes([new_b[2], new_b[3]]);

    match proto {
        // TCP
        6 if pkt.len() >= ihl + 18 => {
            let cksum_off = ihl + 16;
            let old_ck = u16::from_be_bytes([pkt[cksum_off], pkt[cksum_off + 1]]);
            let ck = update_checksum_16(old_ck, old_hi, new_hi);
            let ck = update_checksum_16(ck, old_lo, new_lo);
            pkt[cksum_off..cksum_off + 2].copy_from_slice(&ck.to_be_bytes());
        }
        // UDP
        17 if pkt.len() >= ihl + 8 => {
            let cksum_off = ihl + 6;
            let old_ck = u16::from_be_bytes([pkt[cksum_off], pkt[cksum_off + 1]]);
            if old_ck != 0 {
                let ck = update_checksum_16(old_ck, old_hi, new_hi);
                let mut ck = update_checksum_16(ck, old_lo, new_lo);
                if ck == 0 {
                    ck = 0xFFFF;
                }
                pkt[cksum_off..cksum_off + 2].copy_from_slice(&ck.to_be_bytes());
            }
        }
        _ => {}
    }
}

fn extract_src_ip(packet: &[u8]) -> Option<IpAddr> {
    if packet.is_empty() {
        return None;
    }
    match packet[0] >> 4 {
        4 if packet.len() >= 20 => Some(IpAddr::V4(Ipv4Addr::new(
            packet[12], packet[13], packet[14], packet[15],
        ))),
        6 if packet.len() >= 40 => {
            let bytes: [u8; 16] = packet[8..24].try_into().ok()?;
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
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

/// Shut down all active embedded tunnels (e.g. when user taps Disconnect in Android notification).
pub fn shutdown_all() {
    let tunnels: Vec<Arc<EmbeddedTunnel>> = {
        let mut map = tunnels_map().lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, t)| t).collect()
    };
    for t in tunnels {
        t.shutdown();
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

    #[test]
    fn test_embedded_boringtun_data_roundtrip() {
        let kp_a = KeyPair::generate();
        let kp_b = KeyPair::generate();
        let iface_a: InterfaceName = "emb-rt-a".parse().unwrap();
        let iface_b: InterfaceName = "emb-rt-b".parse().unwrap();

        DeviceUpdate::new()
            .set_private_key(kp_a.private.clone())
            .apply(&iface_a, Backend::Embedded)
            .unwrap();
        DeviceUpdate::new()
            .set_private_key(kp_b.private.clone())
            .apply(&iface_b, Backend::Embedded)
            .unwrap();

        let port_a = Device::get(&iface_a, Backend::Embedded).unwrap().listen_port.unwrap();
        let port_b = Device::get(&iface_b, Backend::Embedded).unwrap().listen_port.unwrap();

        DeviceUpdate::new()
            .add_peer(
                PeerConfigBuilder::new(&kp_b.public)
                    .set_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, port_b)))
                    .add_allowed_ip(IpAddr::V4(Ipv4Addr::new(10, 42, 0, 1)), 32)
                    .set_persistent_keepalive_interval(25),
            )
            .apply(&iface_a, Backend::Embedded)
            .unwrap();

        DeviceUpdate::new()
            .add_peer(
                PeerConfigBuilder::new(&kp_a.public)
                    .set_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, port_a)))
                    .add_allowed_ip(IpAddr::V4(Ipv4Addr::new(10, 42, 0, 5)), 32)
                    .set_persistent_keepalive_interval(25),
            )
            .apply(&iface_b, Backend::Embedded)
            .unwrap();

        // Create mock TUN fds using AF_UNIX SOCK_DGRAM socketpairs.
        let mut fds_a = [-1; 2];
        let mut fds_b = [-1; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds_a.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds_b.as_mut_ptr()) }, 0);

        let tunnel_a = tunnels_map().lock().unwrap().get(&iface_a).cloned().unwrap();
        let tunnel_b = tunnels_map().lock().unwrap().get(&iface_b).cloned().unwrap();

        tunnel_a.tun_fd.store(fds_a[0], Ordering::SeqCst);
        tunnel_b.tun_fd.store(fds_b[0], Ordering::SeqCst);
        tunnel_a.spawn_tun_loop(fds_a[0]);
        tunnel_b.spawn_tun_loop(fds_b[0]);

        // Set a read timeout on the host end of B's socketpair.
        let tv = libc::timeval { tv_sec: 3, tv_usec: 0 };
        unsafe {
            libc::setsockopt(
                fds_b[1],
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }

        // Write an IPv4 packet (10.42.0.5 -> 10.42.0.1) into A's TUN fd.
        let mut pkt = [0u8; 28];
        pkt[0] = 0x45;
        pkt[3] = 28;
        pkt[12..16].copy_from_slice(&[10, 42, 0, 5]);
        pkt[16..20].copy_from_slice(&[10, 42, 0, 1]);
        pkt[20..28].copy_from_slice(b"HELLO_WG");

        // Trigger handshake and send packet.
        tunnel_a.initiate_handshakes();
        thread::sleep(Duration::from_millis(200));
        let written = unsafe { libc::write(fds_a[1], pkt.as_ptr() as *const libc::c_void, pkt.len()) };
        assert_eq!(written as usize, pkt.len());

        let mut recv_buf = [0u8; 64];
        let n = unsafe { libc::read(fds_b[1], recv_buf.as_mut_ptr() as *mut libc::c_void, recv_buf.len()) };

        let diag_a = tunnel_a.format_diagnostics();
        let diag_b = tunnel_b.format_diagnostics();

        unsafe {
            libc::close(fds_a[1]);
            libc::close(fds_b[1]);
        }
        let _ = delete_interface(&iface_a);
        let _ = delete_interface(&iface_b);

        assert_eq!(n as usize, pkt.len(), "Expected decrypted IPv4 packet on peer B TUN. A={diag_a}, B={diag_b}");
        assert_eq!(&recv_buf[..pkt.len()], &pkt, "Decrypted payload mismatch");
    }

    fn compute_tcp_checksum(src: Ipv4Addr, dst: Ipv4Addr, tcp_segment: &[u8]) -> u16 {
        let mut sum: u32 = 0;
        let s = src.octets();
        let d = dst.octets();
        sum += u32::from(u16::from_be_bytes([s[0], s[1]]));
        sum += u32::from(u16::from_be_bytes([s[2], s[3]]));
        sum += u32::from(u16::from_be_bytes([d[0], d[1]]));
        sum += u32::from(u16::from_be_bytes([d[2], d[3]]));
        sum += 6u32; // TCP proto
        sum += tcp_segment.len() as u32;

        let mut i = 0;
        while i + 1 < tcp_segment.len() {
            if i != 16 {
                sum += u32::from(u16::from_be_bytes([tcp_segment[i], tcp_segment[i + 1]]));
            }
            i += 2;
        }
        if i < tcp_segment.len() {
            sum += u32::from(u16::from_be_bytes([tcp_segment[i], 0]));
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        !(sum as u16)
    }

    #[test]
    fn test_ipv4_tcp_snat_dnat_checksum() {
        let wifi_ip = Ipv4Addr::new(192, 168, 0, 195);
        let vpn_ip = Ipv4Addr::new(10, 42, 0, 5);
        let server_ip = Ipv4Addr::new(10, 42, 0, 1);

        // Build a 40-byte IPv4 + TCP SYN packet: 192.168.0.195:45678 -> 10.42.0.1:51820
        let mut pkt = [0u8; 40];
        pkt[0] = 0x45; // IPv4, IHL=5 (20 bytes)
        pkt[2..4].copy_from_slice(&40u16.to_be_bytes());
        pkt[8] = 64; // TTL
        pkt[9] = 6; // TCP
        pkt[12..16].copy_from_slice(&wifi_ip.octets());
        pkt[16..20].copy_from_slice(&server_ip.octets());
        recompute_ipv4_header_checksum(&mut pkt, 20);

        // TCP header (20 bytes)
        pkt[20..22].copy_from_slice(&45678u16.to_be_bytes()); // src port
        pkt[22..24].copy_from_slice(&51820u16.to_be_bytes()); // dst port
        pkt[32] = 0x50; // data offset = 5
        pkt[33] = 0x02; // SYN
        let orig_tcp_ck = compute_tcp_checksum(wifi_ip, server_ip, &pkt[20..40]);
        pkt[36..38].copy_from_slice(&orig_tcp_ck.to_be_bytes());

        // SNAT: 192.168.0.195 -> 10.42.0.5
        rewrite_ipv4_addr(&mut pkt, 12, wifi_ip, vpn_ip);
        assert_eq!(&pkt[12..16], &vpn_ip.octets());
        let expected_snat_ck = compute_tcp_checksum(vpn_ip, server_ip, &pkt[20..40]);
        let actual_snat_ck = u16::from_be_bytes([pkt[36], pkt[37]]);
        assert_eq!(actual_snat_ck, expected_snat_ck, "TCP checksum mismatch after SNAT");

        // Reverse: 10.42.0.5 -> 192.168.0.195
        rewrite_ipv4_addr(&mut pkt, 12, vpn_ip, wifi_ip);
        assert_eq!(&pkt[12..16], &wifi_ip.octets());
        let actual_restored_ck = u16::from_be_bytes([pkt[36], pkt[37]]);
        assert_eq!(actual_restored_ck, orig_tcp_ck, "TCP checksum mismatch after reverse rewrite");
    }
}
