package io.github.addfsw.poigrulkiny

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import androidx.core.content.ContextCompat

/// Автоматически поднимает фоновый сервис «На связи» после перезагрузки
/// телефона или обновления программы, если в настройках он включён.
class BootReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    val action = intent.action ?: return
    if (action != Intent.ACTION_BOOT_COMPLETED && action != Intent.ACTION_MY_PACKAGE_REPLACED) {
      return
    }
    val prefs = context.getSharedPreferences(PresenceService.PREFS, Context.MODE_PRIVATE)
    val enabled = prefs.getBoolean(PresenceService.KEY_ENABLED, true)
    val config = prefs.getString(PresenceService.KEY_CONFIG, null)
    if (!enabled || !PresenceService.hasChannels(config)) return
    try {
      ContextCompat.startForegroundService(context, Intent(context, PresenceService::class.java))
    } catch (e: Exception) {
      Log.w("BootReceiver", "Не удалось запустить сервис после загрузки", e)
    }
  }
}
