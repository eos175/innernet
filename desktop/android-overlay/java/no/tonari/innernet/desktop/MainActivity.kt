package no.tonari.innernet.desktop

import android.os.Bundle

class MainActivity : TauriActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        InnernetVpnBridge.attachActivity(this)
    }
}
