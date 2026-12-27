//! In-process innernet service for Android (replaces the root `innernetd` daemon).
//!
//! Runs inside the Android app process using `wireguard_control::Backend::Embedded`
//! (BoringTun) and stores interface configurations & peer cache inside Android's
//! private app data directory.

use anyhow::{anyhow, Context, Result};
use innernet_client_core::{
    data_store::DataStore,
    interface::{fetch, interface_is_up, redeem_invite},
};
use innernet_shared::{
    daemon_protocol::{InterfaceStatus, NetworkSummary, PeerDetail},
    interface_config::InterfaceConfig,
    wg, HostsOpts, NatOpts, NetworkOpts,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    net::IpAddr,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::RwLock;
use wireguard_control::{Backend, Device, InterfaceName};

#[derive(Clone)]
pub struct AndroidInnernetService {
    config_dir: PathBuf,
    data_dir: PathBuf,
    backend: Backend,
    hosts_opts: HostsOpts,
    nat_opts: NatOpts,
    active_interfaces: Arc<RwLock<HashSet<String>>>,
    syncing_interfaces: Arc<Mutex<HashSet<String>>>,
}

impl AndroidInnernetService {
    pub fn new(base_dir: PathBuf) -> Self {
        let config_dir = base_dir.join("config");
        let data_dir = base_dir.join("data");
        let _ = std::fs::create_dir_all(&config_dir);
        let _ = std::fs::create_dir_all(&data_dir);

        Self {
            config_dir,
            data_dir,
            backend: Backend::Embedded,
            hosts_opts: HostsOpts {
                hosts_path: PathBuf::from("/etc/hosts"),
                // On Android, update_hosts_file populates our in-memory local DNS table (*.<iface>.wg).
                no_write_hosts: false,
                host_suffix: None,
            },
            nat_opts: NatOpts {
                no_nat_traversal: false,
                no_nat_candidates: false,
                exclude_nat_candidates: vec![],
            },
            active_interfaces: Arc::new(RwLock::new(HashSet::new())),
            syncing_interfaces: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn build_network_opts(&self) -> NetworkOpts {
        NetworkOpts {
            backend: self.backend,
            mtu: Some(1280),
            no_routing: false,
        }
    }

    pub fn list_networks(&self) -> Result<Vec<NetworkSummary>> {
        if !self.config_dir.exists() {
            return Ok(Vec::new());
        }

        let entries = std::fs::read_dir(&self.config_dir)
            .with_context(|| format!("Failed to read config dir {}", self.config_dir.display()))?;

        let mut networks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension() == Some(OsStr::new("conf")) {
                if let Some(stem) = path.file_stem() {
                    let iface_str = stem.to_string_lossy().to_string();
                    if let Ok(iface_name) = iface_str.parse::<InterfaceName>() {
                        let is_up = interface_is_up(self.backend, &iface_name);
                        let config =
                            InterfaceConfig::from_interface(&self.config_dir, &iface_name).ok();
                        let address = config.as_ref().map(|c| c.interface.address.addr());
                        let listen_port = config.as_ref().and_then(|c| c.interface.listen_port);

                        networks.push(NetworkSummary {
                            interface: iface_str,
                            is_up,
                            address,
                            listen_port,
                        });
                    }
                }
            }
        }

        networks.sort_by(|a, b| a.interface.cmp(&b.interface));
        Ok(networks)
    }

    pub fn get_status(&self, interface_str: &str) -> Result<InterfaceStatus> {
        let iface: InterfaceName = interface_str
            .parse()
            .map_err(|e| anyhow!("Invalid interface name '{}': {}", interface_str, e))?;

        let is_up = interface_is_up(self.backend, &iface);
        let config = InterfaceConfig::from_interface(&self.config_dir, &iface).ok();

        let mut status = InterfaceStatus {
            interface: interface_str.to_string(),
            is_up,
            address: config.as_ref().map(|c| c.interface.address.addr()),
            listen_port: config.as_ref().and_then(|c| c.interface.listen_port),
            public_key: None,
            server_endpoint: config
                .as_ref()
                .map(|c| c.server.external_endpoint.to_string()),
            peer_count: 0,
            active_peer_count: 0,
            total_rx_bytes: 0,
            total_tx_bytes: 0,
        };

        if let Ok(store) = DataStore::open_or_create(&self.data_dir, &iface) {
            status.peer_count = store.peers().len();
        }

        if is_up {
            if let Ok(device) = Device::get(&iface, self.backend) {
                status.public_key = device.public_key.map(|k| k.to_base64());
                if status.listen_port.is_none() {
                    status.listen_port = device.listen_port;
                }

                let now = SystemTime::now();
                let active_threshold = Duration::from_secs(180);

                for peer in &device.peers {
                    status.total_rx_bytes += peer.stats.rx_bytes;
                    status.total_tx_bytes += peer.stats.tx_bytes;

                    if let Some(last_handshake) = peer.stats.last_handshake_time {
                        if let Ok(elapsed) = now.duration_since(last_handshake) {
                            if elapsed <= active_threshold {
                                status.active_peer_count += 1;
                            }
                        }
                    }
                }
            }
        }

        Ok(status)
    }

    pub async fn up(&self, interface_str: &str) -> Result<()> {
        let svc = self.clone();
        let iface_owned = interface_str.to_string();

        tauri::async_runtime::spawn_blocking(move || {
            let iface: InterfaceName = iface_owned
                .parse()
                .map_err(|e| anyhow!("Invalid interface name '{}': {}", iface_owned, e))?;
            let network_opts = svc.build_network_opts();
            fetch(
                &svc.config_dir,
                &svc.data_dir,
                &network_opts,
                &svc.hosts_opts,
                &svc.nat_opts,
                &iface,
                true,
            )
        })
        .await
        .map_err(|e| anyhow!("Task join error: {}", e))??;

        let mut active = self.active_interfaces.write().await;
        active.insert(interface_str.to_string());
        Ok(())
    }

    pub async fn down(&self, interface_str: &str) -> Result<()> {
        let iface: InterfaceName = interface_str
            .parse()
            .map_err(|e| anyhow!("Invalid interface name '{}': {}", interface_str, e))?;

        wg::down(&iface, self.backend)?;

        let mut active = self.active_interfaces.write().await;
        active.remove(interface_str);
        Ok(())
    }

    pub async fn fetch_sync(&self, interface_str: &str) -> Result<()> {
        let svc = self.clone();
        let iface_owned = interface_str.to_string();

        tauri::async_runtime::spawn_blocking(move || svc.fetch_sync_blocking(&iface_owned))
            .await
            .map_err(|e| anyhow!("Task join error: {}", e))?
    }

    fn fetch_sync_blocking(&self, interface_str: &str) -> Result<()> {
        let iface: InterfaceName = interface_str
            .parse()
            .map_err(|e| anyhow!("Invalid interface name '{}': {}", interface_str, e))?;

        {
            let mut syncing = self
                .syncing_interfaces
                .lock()
                .map_err(|e| anyhow!("Lock error: {}", e))?;
            if !syncing.insert(interface_str.to_string()) {
                return Ok(());
            }
        }

        struct SyncGuard<'a>(&'a AndroidInnernetService, String);
        impl<'a> Drop for SyncGuard<'a> {
            fn drop(&mut self) {
                if let Ok(mut syncing) = self.0.syncing_interfaces.lock() {
                    syncing.remove(&self.1);
                }
            }
        }
        let _guard = SyncGuard(self, interface_str.to_string());

        let network_opts = self.build_network_opts();
        fetch(
            &self.config_dir,
            &self.data_dir,
            &network_opts,
            &self.hosts_opts,
            &self.nat_opts,
            &iface,
            false,
        )
    }

    pub fn get_peers(&self, interface_str: &str) -> Result<Vec<PeerDetail>> {
        let iface: InterfaceName = interface_str
            .parse()
            .map_err(|e| anyhow!("Invalid interface name '{}': {}", interface_str, e))?;

        let store = DataStore::open_or_create(&self.data_dir, &iface)
            .map_err(|e| anyhow!("Failed to open data store: {}", e))?;

        let is_up = interface_is_up(self.backend, &iface);
        let config = InterfaceConfig::from_interface(&self.config_dir, &iface).ok();
        let my_ip = config.as_ref().map(|c| c.interface.address.addr());
        let my_pubkey = config.as_ref().and_then(|c| {
            wireguard_control::Key::from_base64(&c.interface.private_key)
                .ok()
                .map(|k| k.get_public().to_base64())
        });

        let live_peers_map: HashMap<String, wireguard_control::PeerInfo> = if is_up {
            Device::get(&iface, self.backend)
                .map(|d| {
                    d.peers
                        .into_iter()
                        .map(|p| (p.config.public_key.to_base64(), p))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            HashMap::new()
        };

        let cidr_map: HashMap<i64, String> = store
            .cidrs()
            .iter()
            .map(|c| (c.id, c.name.to_string()))
            .collect();

        let now = SystemTime::now();
        let active_threshold = Duration::from_secs(180);
        let mut result = Vec::new();

        for peer in store.peers() {
            if peer.is_disabled {
                continue;
            }

            let is_self = my_ip.map_or(false, |ip| ip == peer.ip)
                || my_pubkey.as_deref().map_or(false, |k| k == peer.public_key);

            let live = live_peers_map.get(&peer.public_key);
            let (last_handshake_time, is_connected, rx_bytes, tx_bytes) = if is_self {
                (None, is_up, 0, 0)
            } else if let Some(live) = live {
                let handshake_epoch = live
                    .stats
                    .last_handshake_time
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()));
                let connected = live
                    .stats
                    .last_handshake_time
                    .and_then(|t| now.duration_since(t).ok())
                    .map(|elapsed| elapsed <= active_threshold)
                    .unwrap_or(false);
                (
                    handshake_epoch,
                    connected,
                    live.stats.rx_bytes,
                    live.stats.tx_bytes,
                )
            } else {
                (None, false, 0, 0)
            };

            let cidr_name = cidr_map.get(&peer.cidr_id).cloned();

            result.push(PeerDetail {
                name: peer.name.to_string(),
                ip: peer.ip,
                public_key: Some(peer.public_key.to_string()),
                cidr_name,
                is_admin: peer.is_admin,
                endpoint: peer.endpoint.as_ref().map(|e| e.to_string()),
                last_handshake_time,
                rx_bytes,
                tx_bytes,
                is_connected,
                is_self,
            });
        }

        result.sort_by_key(|p| p.ip);
        Ok(result)
    }

    pub async fn install_invite(&self, invite_toml: &str) -> Result<String> {
        let svc = self.clone();
        let toml_owned = invite_toml.to_string();

        let iface_str = tauri::async_runtime::spawn_blocking(move || -> Result<String> {
            let config: InterfaceConfig = toml::from_str(&toml_owned)
                .map_err(|e| anyhow!("Failed to parse invitation TOML: {}", e))?;

            let iface: InterfaceName = config
                .interface
                .network_name
                .parse()
                .map_err(|e| anyhow!("Invalid network name in invitation: {}", e))?;

            let network_opts = svc.build_network_opts();
            redeem_invite(&svc.config_dir, &network_opts, &iface, config).map_err(|e| {
                let diag = wireguard_control::backends::embedded::last_diagnostics();
                anyhow!("Failed to redeem invitation: {} [{}]", e, diag)
            })?;

            Ok(iface.to_string())
        })
        .await
        .map_err(|e| anyhow!("Task join error: {}", e))??;

        let mut active = self.active_interfaces.write().await;
        active.insert(iface_str.clone());

        // Fetch peer list and run NAT traversal in the background so the import dialog
        // closes immediately once the main coordination server accepts the invitation.
        let bg_svc = self.clone();
        let bg_iface = iface_str.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = bg_svc.fetch_sync(&bg_iface).await {
                log::warn!("Initial background fetch for {} failed: {}", bg_iface, e);
            }
        });

        Ok(iface_str)
    }

    /// Save an already-redeemed innernet `.conf` file directly without calling `/user/redeem`.
    pub async fn import_config(&self, config_toml: &str) -> Result<String> {
        let svc = self.clone();
        let toml_owned = config_toml.to_string();

        tauri::async_runtime::spawn_blocking(move || -> Result<String> {
            let config: InterfaceConfig = toml::from_str(&toml_owned)
                .map_err(|e| anyhow!("Failed to parse config TOML: {}", e))?;

            let iface: InterfaceName = config
                .interface
                .network_name
                .parse()
                .map_err(|e| anyhow!("Invalid network name in config: {}", e))?;

            std::fs::create_dir_all(&svc.config_dir)?;
            config
                .save(&svc.config_dir, &iface)
                .map_err(|e| anyhow!("Failed to save config: {}", e))?;

            Ok(iface.to_string())
        })
        .await
        .map_err(|e| anyhow!("Task join error: {}", e))?
    }

    pub fn spawn_refresher(self: Arc<Self>, interval: Duration) {
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                let interfaces: Vec<String> = {
                    let active = self.active_interfaces.read().await;
                    active.iter().cloned().collect()
                };
                for iface_str in interfaces {
                    if let Ok(iface_name) = iface_str.parse::<InterfaceName>() {
                        if !interface_is_up(self.backend, &iface_name) {
                            let mut active = self.active_interfaces.write().await;
                            active.remove(&iface_str);
                            continue;
                        }
                        if let Err(e) = self.fetch_sync(&iface_str).await {
                            log::warn!("Background fetch failed for {}: {}", iface_str, e);
                        }
                    }
                }
            }
        });
    }

    /// Ping a peer IP using Android's system `/system/bin/ping` binary (works unrooted).
    pub async fn ping(&self, target_ip: IpAddr) -> Result<f64> {
        tauri::async_runtime::spawn_blocking(move || -> Result<f64> {
            let bin = match target_ip {
                IpAddr::V4(_) => "/system/bin/ping",
                IpAddr::V6(_) => "/system/bin/ping6",
            };
            let output = Command::new(bin)
                .args(["-c", "1", "-W", "2", &target_ip.to_string()])
                .output()
                .map_err(|e| anyhow!("Failed to run {}: {}", bin, e))?;

            if !output.status.success() {
                return Err(anyhow!("Ping to {} timed out or failed", target_ip));
            }

            let stdout = String::from_utf8_lossy(&output.stdout);
            for token in stdout.split_whitespace() {
                if let Some(val) = token.strip_prefix("time=") {
                    if let Ok(ms) = val.parse::<f64>() {
                        return Ok(ms);
                    }
                }
            }
            Err(anyhow!("Could not parse ping latency from output"))
        })
        .await
        .map_err(|e| anyhow!("Task join error: {}", e))?
    }
}
