package no.tonari.innernet.desktop

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.net.VpnService
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

object InnernetVpnBridge {
    private const val TAG = "InnernetVpnBridge"

    private var activityRef: WeakReference<ComponentActivity>? = null
    private var vpnPermissionLauncher: ActivityResultLauncher<Intent>? = null
    private var filePickerLauncher: ActivityResultLauncher<Array<String>>? = null

    @Volatile
    private var permissionLatch: CountDownLatch? = null
    private val permissionGranted = AtomicBoolean(false)

    @Volatile
    private var filePickerLatch: CountDownLatch? = null

    @Volatile
    private var pickedFileContent: String? = null

    private val nativeInitialized = AtomicBoolean(false)

    @JvmStatic
    external fun nativeInit()

    @JvmStatic
    external fun nativeOnNetworkChanged()

    @JvmStatic
    external fun nativeStopAll()

    fun attachActivity(activity: ComponentActivity) {
        activityRef = WeakReference(activity)

        vpnPermissionLauncher = activity.registerForActivityResult(
            ActivityResultContracts.StartActivityForResult()
        ) { result ->
            permissionGranted.set(result.resultCode == Activity.RESULT_OK)
            permissionLatch?.countDown()
        }

        filePickerLauncher = activity.registerForActivityResult(
            ActivityResultContracts.OpenDocument()
        ) { uri: Uri? ->
            pickedFileContent = readUriText(activity, uri)
            filePickerLatch?.countDown()
        }

        if (nativeInitialized.compareAndSet(false, true)) {
            try {
                System.loadLibrary("innernet_desktop")
                nativeInit()
                Log.i(TAG, "Native innernet_desktop JNI bridge initialized")
            } catch (e: Throwable) {
                nativeInitialized.set(false)
                Log.e(TAG, "Failed to initialize native bridge", e)
            }
        }
    }

    private fun readUriText(activity: ComponentActivity, uri: Uri?): String? {
        if (uri == null) return null
        return try {
            activity.contentResolver.openInputStream(uri)?.use { stream ->
                stream.bufferedReader(Charsets.UTF_8).readText()
            }
        } catch (e: Throwable) {
            Log.e(TAG, "Failed to read selected file URI: ${e.message}", e)
            null
        }
    }

    @JvmStatic
    fun pickFileContent(): String? {
        val activity = activityRef?.get() ?: run {
            Log.e(TAG, "No attached MainActivity available for file picker")
            return null
        }
        val launcher = filePickerLauncher ?: run {
            Log.e(TAG, "File picker launcher not registered")
            return null
        }

        pickedFileContent = null
        val latch = CountDownLatch(1)
        filePickerLatch = latch

        activity.runOnUiThread {
            try {
                launcher.launch(arrayOf("*/*"))
            } catch (e: Throwable) {
                Log.e(TAG, "Failed to launch OpenDocument file picker: ${e.message}", e)
                latch.countDown()
            }
        }

        try {
            latch.await(120, TimeUnit.SECONDS)
        } catch (_: InterruptedException) {
        }
        return pickedFileContent
    }

    fun notifyNetworkChanged() {
        if (nativeInitialized.get()) {
            try {
                nativeOnNetworkChanged()
            } catch (e: Throwable) {
                Log.w(TAG, "nativeOnNetworkChanged error: ${e.message}")
            }
        }
    }

    fun requestStopAll() {
        if (nativeInitialized.get()) {
            try {
                nativeStopAll()
            } catch (e: Throwable) {
                Log.w(TAG, "nativeStopAll error: ${e.message}")
            }
        }
    }

    @JvmStatic
    fun openTun(iface: String, address: String, mtu: Int, routesCsv: String): Int {
        val activity = activityRef?.get() ?: run {
            Log.e(TAG, "No attached MainActivity available for VpnService.prepare()")
            return -1
        }

        // 1. Ensure user granted VPN permission.
        val prepareIntent = try {
            VpnService.prepare(activity)
        } catch (e: Throwable) {
            Log.e(TAG, "VpnService.prepare() threw: ${e.message}", e)
            return -1
        }

        if (prepareIntent != null) {
            val launcher = vpnPermissionLauncher ?: run {
                Log.e(TAG, "VPN permission launcher not registered")
                return -1
            }
            permissionGranted.set(false)
            val latch = CountDownLatch(1)
            permissionLatch = latch

            activity.runOnUiThread {
                try {
                    launcher.launch(prepareIntent)
                } catch (e: Throwable) {
                    Log.e(TAG, "Failed to launch VPN permission dialog: ${e.message}", e)
                    permissionGranted.set(false)
                    latch.countDown()
                }
            }

            val completed = try {
                latch.await(60, TimeUnit.SECONDS)
            } catch (_: InterruptedException) {
                false
            }
            if (!completed || !permissionGranted.get()) {
                Log.w(TAG, "User denied or timed out VPN permission request")
                return -1
            }
        }

        // 2. Start InnernetVpnService if not active yet.
        var service = InnernetVpnService.activeInstance
        if (service == null) {
            val ready = CountDownLatch(1)
            InnernetVpnService.readyLatch = ready
            val svcIntent = Intent(activity, InnernetVpnService::class.java)
            try {
                activity.startService(svcIntent)
            } catch (e: Throwable) {
                Log.e(TAG, "Failed to start InnernetVpnService: ${e.message}", e)
                return -1
            }
            try {
                ready.await(10, TimeUnit.SECONDS)
            } catch (_: InterruptedException) {
            }
            service = InnernetVpnService.activeInstance
        }

        if (service == null) {
            Log.e(TAG, "InnernetVpnService failed to start in time")
            return -1
        }

        // 3. Establish TUN interface and return detached fd.
        val routes = routesCsv
            .split(",")
            .map { it.trim() }
            .filter { it.isNotEmpty() }

        return try {
            service.establishTun(iface, address, mtu, routes)
        } catch (e: Throwable) {
            Log.e(TAG, "establishTun failed: ${e.message}", e)
            -1
        }
    }

    @JvmStatic
    fun protectSocket(fd: Int): Boolean {
        val service = InnernetVpnService.activeInstance ?: return false
        return try {
            service.protect(fd)
        } catch (e: Throwable) {
            Log.w(TAG, "VpnService.protect($fd) threw: ${e.message}")
            false
        }
    }

    @JvmStatic
    fun closeTun(iface: String) {
        Log.i(TAG, "Closing TUN for $iface")
        try {
            InnernetVpnService.activeInstance?.stopVpn()
        } catch (e: Throwable) {
            Log.w(TAG, "stopVpn() threw: ${e.message}")
        }
    }
}
