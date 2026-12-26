package dev.filink.app

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Bundle
import dev.rune.RuneActivity

/**
 * Host activity for FiLink. Holds a Wi-Fi multicast lock for the lifetime of
 * the activity so UDP discovery on 224.0.0.167 reaches the app on Android.
 */
class FilinkActivity : RuneActivity() {
    private var multicastLock: WifiManager.MulticastLock? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
        multicastLock = wifi?.createMulticastLock("filink-discovery")?.apply {
            setReferenceCounted(false)
            runCatching { acquire() }
        }
    }

    override fun onDestroy() {
        multicastLock?.let { lock ->
            runCatching { if (lock.isHeld) lock.release() }
        }
        multicastLock = null
        super.onDestroy()
    }
}
