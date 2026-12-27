package no.tonari.innernet.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.util.Log
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.util.concurrent.CountDownLatch

class InnernetVpnService : VpnService() {

    companion object {
        private const val TAG = "InnernetVpnService"
        private const val CHANNEL_ID = "innernet_vpn_status_v2"
        private const val NOTIFICATION_ID = 1001
        private const val VIRTUAL_DNS_IP = "100.100.100.53"
        const val ACTION_DISCONNECT = "no.tonari.innernet.desktop.ACTION_DISCONNECT"

        @Volatile
        var activeInstance: InnernetVpnService? = null

        @Volatile
        var readyLatch: CountDownLatch? = null
    }

    private var connectivityManager: ConnectivityManager? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null

    @Volatile
    private var currentNetwork: Network? = null

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
        createNotificationChannel()
        registerNetworkCallback()
        readyLatch?.countDown()
        Log.i(TAG, "InnernetVpnService created")
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_DISCONNECT) {
            Log.i(TAG, "Disconnect action tapped in notification")
            InnernetVpnBridge.requestStopAll()
            stopVpn()
            return START_NOT_STICKY
        }

        activeInstance = this
        try {
            val notif = buildNotification("Connecting...")
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(
                    NOTIFICATION_ID,
                    notif,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
                )
            } else {
                startForeground(NOTIFICATION_ID, notif)
            }
        } catch (e: Throwable) {
            Log.w(TAG, "startForeground failed (continuing as VpnService): ${e.message}")
        }
        readyLatch?.countDown()
        return START_STICKY
    }

    override fun onRevoke() {
        Log.w(TAG, "VPN permission revoked by system/user")
        stopVpn()
        super.onRevoke()
    }

    override fun onDestroy() {
        unregisterNetworkCallback()
        if (activeInstance === this) {
            activeInstance = null
        }
        Log.i(TAG, "InnernetVpnService destroyed")
        super.onDestroy()
    }

    fun establishTun(
        iface: String,
        addressCidr: String,
        mtu: Int,
        routes: List<String>
    ): Int {
        val (addrIp, addrPrefix) = parseCidr(addressCidr)
            ?: throw IllegalArgumentException("Invalid interface CIDR: $addressCidr")

        val builder = Builder()
            .setSession("innernet ($iface)")
            .setMtu(if (mtu > 0) mtu else 1280)
            .setBlocking(true)
            .addAddress(addrIp, addrPrefix)

        // Note: Do NOT exclude this app via addDisallowedApplication(packageName).
        // innernet-client-core sends REST requests to the coordination server's internal
        // WireGuard IP over the TUN interface, while outbound WireGuard UDP sockets are
        // individually protected via VpnService.protect(fd).
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            builder.setMetered(false)
        }

        val effectiveRoutes = if (routes.isEmpty()) listOf(addressCidr) else routes
        for (route in effectiveRoutes) {
            val parsed = parseCidr(route) ?: continue
            val networkIp = maskToNetworkAddress(parsed.first, parsed.second)
            builder.addRoute(networkIp, parsed.second)
        }

        // Route & configure our in-process virtual DNS server for *.<iface>.wg resolution
        // with transparent upstream forwarding for all public domains.
        builder.addRoute(VIRTUAL_DNS_IP, 32)
        builder.addDnsServer(VIRTUAL_DNS_IP)
        builder.addSearchDomain("$iface.wg")

        val pfd = builder.establish() ?: run {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            return -1
        }

        val statusText = "Connected to $iface ($addrIp)"
        try {
            val notif = buildNotification(statusText)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(
                    NOTIFICATION_ID,
                    notif,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
                )
            } else {
                startForeground(NOTIFICATION_ID, notif)
            }
        } catch (_: Throwable) {
            updateNotification(statusText)
        }
        val fd = pfd.detachFd()
        Log.i(TAG, "Established TUN fd=$fd for $iface ($addressCidr, mtu=$mtu, dns=$VIRTUAL_DNS_IP)")
        return fd
    }

    fun stopVpn() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } else {
            @Suppress("DEPRECATION")
            stopForeground(true)
        }
        stopSelf()
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "innernet VPN",
                NotificationManager.IMPORTANCE_DEFAULT
            ).apply {
                description = "Persistent status notification while innernet WireGuard tunnel is active"
                setSound(null, null)
                enableVibration(false)
                setShowBadge(false)
            }
            val nm = getSystemService(NotificationManager::class.java)
            nm?.createNotificationChannel(channel)
        }
    }

    private fun buildNotification(statusText: String): Notification {
        val launchIntent = packageManager.getLaunchIntentForPackage(packageName)
        val pendingIntent = PendingIntent.getActivity(
            this,
            0,
            launchIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val disconnectIntent = Intent(this, InnernetVpnService::class.java).apply {
            action = ACTION_DISCONNECT
        }
        val disconnectPendingIntent = PendingIntent.getService(
            this,
            1,
            disconnectIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        }

        return builder
            .setContentTitle("innernet Mesh VPN")
            .setContentText(statusText)
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(pendingIntent)
            .addAction(
                Notification.Action.Builder(
                    null,
                    "Disconnect",
                    disconnectPendingIntent
                ).build()
            )
            .build()
    }

    private fun updateNotification(statusText: String) {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        nm?.notify(NOTIFICATION_ID, buildNotification(statusText))
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        connectivityManager = cm
        val request = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()

        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val prev = currentNetwork
                currentNetwork = network
                // Ignore the initial onAvailable fired right after registering the callback;
                // only rebind UDP sockets on an actual network switch (e.g., WiFi <-> Cellular).
                if (prev != null && prev != network) {
                    Log.i(TAG, "Underlying network changed ($prev -> $network); rebinding UDP sockets")
                    InnernetVpnBridge.notifyNetworkChanged()
                }
            }

            override fun onLost(network: Network) {
                if (currentNetwork == network) {
                    Log.i(TAG, "Underlying network lost ($network)")
                }
            }
        }
        networkCallback = cb
        try {
            cm.registerNetworkCallback(request, cb)
        } catch (e: Exception) {
            Log.w(TAG, "Failed to register network callback: ${e.message}")
        }
    }

    private fun unregisterNetworkCallback() {
        val cb = networkCallback ?: return
        try {
            connectivityManager?.unregisterNetworkCallback(cb)
        } catch (_: Exception) {
        }
        networkCallback = null
    }

    private fun parseCidr(cidr: String): Pair<String, Int>? {
        val parts = cidr.trim().split("/")
        if (parts.size != 2) return null
        val prefix = parts[1].toIntOrNull() ?: return null
        return Pair(parts[0], prefix)
    }

    /**
     * Android's VpnService.Builder.addRoute() requires host bits to be zero.
     */
    private fun maskToNetworkAddress(ipStr: String, prefixLen: Int): String {
        val addr = InetAddress.getByName(ipStr)
        val bytes = addr.address
        val maxBits = when (addr) {
            is Inet4Address -> 32
            is Inet6Address -> 128
            else -> bytes.size * 8
        }
        val clamped = prefixLen.coerceIn(0, maxBits)
        for (i in bytes.indices) {
            val bitStart = i * 8
            val remaining = (clamped - bitStart).coerceIn(0, 8)
            val mask = if (remaining == 0) 0 else (0xFF shl (8 - remaining)) and 0xFF
            bytes[i] = (bytes[i].toInt() and mask).toByte()
        }
        return InetAddress.getByAddress(bytes).hostAddress ?: ipStr
    }
}
