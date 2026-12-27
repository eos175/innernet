import type { NetworkSummary, InterfaceStatus, PeerDetail } from "../types";

const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

let cachedIsMobile: boolean | null = null;

/**
 * Returns true when running on Android/iOS mobile.
 */
export async function isMobilePlatform(): Promise<boolean> {
  if (cachedIsMobile !== null) return cachedIsMobile;
  if (isTauri) {
    try {
      cachedIsMobile = await invokeCommand<boolean>("is_mobile");
      return cachedIsMobile;
    } catch {
      // Fallback to UA sniffing if command is unavailable
    }
  }
  cachedIsMobile =
    typeof navigator !== "undefined" && /Android|iPhone|iPad|iPod/i.test(navigator.userAgent);
  return cachedIsMobile;
}

/**
 * Invoke a command on the Tauri backend with mock fallback for browser preview.
 */
export async function invokeCommand<T>(
  cmd: string,
  args: Record<string, unknown> = {}
): Promise<T> {
  if (isTauri) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<T>(cmd, args);
  }

  // Development mock data when running in a standard browser
  if (cmd === "get_networks") {
    return [
      {
        interface: "corp-mesh",
        is_up: true,
        address: "10.60.64.12",
        listen_port: 51820,
      },
      {
        interface: "homelab",
        is_up: false,
        address: "10.80.0.5",
        listen_port: 51821,
      },
    ] as T;
  }

  if (cmd === "get_status") {
    return {
      interface: "corp-mesh",
      is_up: true,
      address: "10.60.64.12",
      listen_port: 51820,
      public_key: "K7lH...abc=",
      server_endpoint: "vpn.corp.tonari.no:51820",
      peer_count: 5,
      active_peer_count: 3,
      total_rx_bytes: 48592300,
      total_tx_bytes: 12940200,
    } as T;
  }

  if (cmd === "get_peers") {
    const now = Math.floor(Date.now() / 1000);
    return [
      {
        name: "gateway-tokyo",
        ip: "10.60.0.1",
        is_admin: true,
        endpoint: "203.0.113.10:51820",
        last_handshake_time: now - 25,
        rx_bytes: 15420000,
        tx_bytes: 8420000,
        is_connected: true,
      },
      {
        name: "build-agent-01",
        ip: "10.60.64.20",
        is_admin: false,
        endpoint: "198.51.100.42:51820",
        last_handshake_time: now - 65,
        rx_bytes: 23140000,
        tx_bytes: 3120000,
        is_connected: true,
      },
      {
        name: "storage-nas",
        ip: "10.60.64.88",
        is_admin: false,
        endpoint: "198.51.100.88:51820",
        last_handshake_time: now - 110,
        rx_bytes: 9840000,
        tx_bytes: 1250000,
        is_connected: true,
      },
      {
        name: "dev-laptop",
        ip: "10.60.64.33",
        is_admin: false,
        endpoint: undefined,
        last_handshake_time: undefined,
        rx_bytes: 0,
        tx_bytes: 0,
        is_connected: false,
      },
    ] as T;
  }

  if (cmd === "toggle_connect") {
    return { success: true } as T;
  }

  if (cmd === "ping_peer") {
    return (Math.floor(Math.random() * 25) + 8) as T;
  }

  return {} as T;
}

/**
 * Hide the desktop window to system tray.
 */
export async function hideWindowToTray(): Promise<void> {
  if (isTauri && !(await isMobilePlatform())) {
    await invokeCommand("hide_window");
  }
}

/**
 * Minimize the desktop window to dock/taskbar.
 */
export async function minimizeWindow(): Promise<void> {
  if (isTauri && !(await isMobilePlatform())) {
    await invokeCommand("minimize_window");
  }
}

/**
 * Start dragging the window (reliable on Linux/Wayland/X11).
 */
export async function dragWindow(): Promise<void> {
  if (isTauri && !(await isMobilePlatform())) {
    await invokeCommand("drag_window");
  }
}

/**
 * Check if the application is set to start automatically on system boot.
 */
export async function isAutostartEnabled(): Promise<boolean> {
  if (isTauri) {
    return await invokeCommand<boolean>("is_autostart_enabled");
  }
  return false;
}

/**
 * Enable or disable automatic launch on system boot.
 */
export async function toggleAutostart(enable: boolean): Promise<boolean> {
  if (isTauri) {
    return await invokeCommand<boolean>("toggle_autostart", { enable });
  }
  return false;
}

/**
 * Open native system file picker to select and read an invitation .toml file.
 */
export async function pickInviteFile(): Promise<string | null> {
  if (isTauri) {
    if (await isMobilePlatform()) {
      try {
        return await invokeCommand<string | null>("pick_mobile_file");
      } catch (e) {
        console.error("Failed to open Android file picker:", e);
        return null;
      }
    }
    try {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const selected = await open({
        multiple: false,
        filters: [{ name: "Innernet Config", extensions: ["toml", "conf"] }],
      });
      if (selected && typeof selected === "string") {
        return await invokeCommand<string>("read_invite_file", { path: selected });
      }
    } catch (e) {
      console.error("Failed to open file picker:", e);
    }
  }
  return null;
}

/**
 * Ping a peer IP and return round-trip latency in milliseconds.
 */
export async function pingPeer(ip: string): Promise<number> {
  return await invokeCommand<number>("ping_peer", { ip });
}

/**
 * Listen for tray toggle connect event.
 */
export async function listenTrayToggleConnect(callback: () => void): Promise<() => void> {
  if (isTauri) {
    const { listen } = await import("@tauri-apps/api/event");
    const unlisten = await listen("tray-toggle-connect", () => {
      callback();
    });
    return unlisten;
  }
  return () => {};
}

/**
 * Update system tray icon and tooltip status.
 */
export async function updateTrayStatus(
  isConnected: boolean,
  iface?: string,
  ip?: string
): Promise<void> {
  if (isTauri) {
    await invokeCommand("update_tray_status", {
      isConnected,
      interface: iface || null,
      ip: ip || null,
    });
  }
}

/**
 * Dispatch a native desktop notification.
 */
export async function sendNotification(
  title: string,
  body: string
): Promise<void> {
  if (isTauri) {
    await invokeCommand("send_desktop_notification", { title, body });
  } else {
    console.log(`[Notification] ${title}: ${body}`);
  }
}

