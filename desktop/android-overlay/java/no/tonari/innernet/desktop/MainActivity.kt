package no.tonari.innernet.desktop

import android.os.Bundle
import android.util.Log
import java.io.File

class MainActivity : TauriActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        installCrashLogger()
        super.onCreate(savedInstanceState)
        InnernetVpnBridge.attachActivity(this)
    }

    private fun installCrashLogger() {
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            try {
                val crashFile = File(filesDir, "innernet/last_crash.txt")
                crashFile.parentFile?.mkdirs()
                val trace = Log.getStackTraceString(throwable)
                crashFile.writeText("JVM Crash on thread ${thread.name}:\n$trace")
            } catch (_: Throwable) {
            }
            previous?.uncaughtException(thread, throwable)
        }
    }
}
