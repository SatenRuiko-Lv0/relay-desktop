package com.remotedesktop.client.host

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.UserManager
import androidx.core.content.ContextCompat

/**
 * Automatically starts [AndroidHostService] after device unlock (`BOOT_COMPLETED`) when the user
 * has enabled both Android Root Host mode and boot autostart.
 */
class BootHostReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action != Intent.ACTION_BOOT_COMPLETED) return
        val um = context.getSystemService(UserManager::class.java)
        if (um != null && !um.isUserUnlocked) return
        if (AndroidHostManager.isBootAutostartEnabled(context)) {
            runCatching {
                ContextCompat.startForegroundService(
                    context.applicationContext,
                    Intent(context.applicationContext, AndroidHostService::class.java),
                )
            }
        }
    }
}
