package io.github.addfsw.poigrulkiny

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.atomic.AtomicBoolean
import javax.net.ssl.HttpsURLConnection
import org.json.JSONObject

/// Тихий фоновый сервис «На связи»: держит живую подписку на темы приватных
/// каналов в ntfy.sh, чтобы сообщения и входящие видеозвонки приходили даже
/// при выключенном экране или после перезагрузки телефона.
class PresenceService : Service() {
  companion object {
    const val PREFS = "poigrulkiny_presence"
    const val KEY_ENABLED = "enabled"
    const val KEY_CONFIG = "config"
    const val ACTION_CANCEL_INCOMING_CALL = "io.github.addfsw.poigrulkiny.CANCEL_INCOMING_CALL"
    const val EXTRA_CALL_ID = "call_id"
    const val EXTRA_CHANNEL_ID = "channel_id"

    private const val CHANNEL_PRESENCE = "presence"
    private const val CHANNEL_RING = "incoming_call"
    private const val NOTIFICATION_PRESENCE_ID = 10
    private const val NOTIFICATION_RING_ID = 11

    @Volatile private var nativeLoaded = false

    fun ensureNativeLoaded() {
      if (!nativeLoaded) {
        try {
          System.loadLibrary("vwf_app_lib")
          nativeLoaded = true
        } catch (e: UnsatisfiedLinkError) {
          Log.w("PresenceService", "Не удалось загрузить libvwf_app_lib", e)
        }
      }
    }

    fun saveConfig(context: Context, configJson: String, enabled: Boolean) {
      context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        .edit()
        .putString(KEY_CONFIG, configJson)
        .putBoolean(KEY_ENABLED, enabled)
        .apply()
    }

    fun hasChannels(configJson: String?): Boolean {
      if (configJson.isNullOrBlank()) return false
      return try {
        val arr = JSONObject(configJson).optJSONArray("channels")
        arr != null && arr.length() > 0
      } catch (_: Exception) {
        false
      }
    }

    fun cancelRingNotification(context: Context) {
      context.getSystemService(NotificationManager::class.java).cancel(NOTIFICATION_RING_ID)
    }
  }

  private val running = AtomicBoolean(false)
  private var worker: Thread? = null
  @Volatile private var currentConfig: String? = null
  @Volatile private var activeConnection: HttpURLConnection? = null
  private val notifier by lazy { ChatNotifier(this) }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onCreate() {
    super.onCreate()
    ensureNativeLoaded()
    ensureChannels()
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    val prefs = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    val enabled = prefs.getBoolean(KEY_ENABLED, true)
    val config = prefs.getString(KEY_CONFIG, null)
    if (!enabled || !hasChannels(config)) {
      stopSelf()
      return START_NOT_STICKY
    }

    val notification = buildPresenceNotification()
    try {
      if (Build.VERSION.SDK_INT >= 34) {
        startForeground(
          NOTIFICATION_PRESENCE_ID,
          notification,
          ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING
        )
      } else {
        startForeground(NOTIFICATION_PRESENCE_ID, notification)
      }
    } catch (e: Exception) {
      Log.w("PresenceService", "Не удалось запустить foreground-сервис", e)
      stopSelf()
      return START_NOT_STICKY
    }

    val configChanged = config != currentConfig
    currentConfig = config
    if (configChanged) {
      restartWorker()
    }
    return START_STICKY
  }

  private fun restartWorker() {
    running.set(false)
    try {
      activeConnection?.disconnect()
    } catch (_: Exception) {}
    worker?.interrupt()

    running.set(true)
    worker = Thread({
      listenLoop()
    }, "poigrulkiny-presence").apply { start() }
  }

  private fun listenLoop() {
    var backoffMs = 1500L
    var lastId: String? = null
    while (running.get()) {
      val cfg = currentConfig
      if (cfg.isNullOrBlank()) break
      val urlStr = buildSubscribeUrl(cfg, lastId) ?: break
      var conn: HttpsURLConnection? = null
      try {
        val url = URL(urlStr)
        if (url.protocol != "https") break
        conn = (url.openConnection() as HttpsURLConnection).apply {
          connectTimeout = 15_000
          readTimeout = 90_000
          useCaches = false
        }
        activeConnection = conn
        if (conn.responseCode in 200..299) {
          backoffMs = 1500L
          BufferedReader(InputStreamReader(conn.inputStream, Charsets.UTF_8)).use { reader ->
            while (running.get()) {
              val line = reader.readLine() ?: break
              if (line.isBlank()) continue
              val obj = try {
                JSONObject(line)
              } catch (_: Exception) {
                continue
              }
              if (obj.optString("event") != "message") continue
              val id = obj.optString("id")
              if (id.isNotBlank()) lastId = id
              val topic = obj.optString("topic")
              val message = obj.optString("message")
              if (topic.isNotBlank() && message.isNotBlank()) {
                handleEncryptedMessage(cfg, topic, message)
              }
            }
          }
        }
      } catch (_: Exception) {
        // Обычный разрыв сети — переподключаемся с экспоненциальной задержкой.
      } finally {
        activeConnection = null
        try {
          conn?.disconnect()
        } catch (_: Exception) {}
      }

      if (!running.get()) break
      try {
        Thread.sleep(backoffMs)
      } catch (_: InterruptedException) {
        if (!running.get()) break
      }
      backoffMs = (backoffMs * 2).coerceAtMost(30_000L)
    }
  }

  private fun buildSubscribeUrl(configJson: String, sinceId: String?): String? {
    return try {
      val root = JSONObject(configJson)
      val base = root.optString("signalUrl", "https://ntfy.sh").trimEnd('/')
      val arr = root.optJSONArray("channels") ?: return null
      if (arr.length() == 0) return null
      val topics = (0 until arr.length())
        .mapNotNull { arr.optJSONObject(it)?.optString("topic")?.takeIf { t -> t.isNotBlank() } }
        .distinct()
      if (topics.isEmpty()) return null
      val joined = topics.joinToString(",")
      if (sinceId.isNullOrBlank()) "$base/$joined/json" else "$base/$joined/json?since=$sinceId"
    } catch (_: Exception) {
      null
    }
  }

  private fun handleEncryptedMessage(configJson: String, topic: String, wire: String) {
    if (!nativeLoaded) return
    val raw = try {
      nativeInspectEnvelope(configJson, topic, wire)
    } catch (e: Throwable) {
      Log.w("PresenceService", "Ошибка разбора конверта", e)
      return
    }
    val verdict = try {
      JSONObject(raw)
    } catch (_: Exception) {
      return
    }
    when (verdict.optString("kind")) {
      "text" -> {
        if (!MainActivity.isForeground) {
          notifier.showChannel(
            verdict.optString("channel_id"),
            verdict.optString("channel_name"),
            verdict.optString("sender_name"),
            verdict.optString("text"),
            verdict.optLong("time_ms", System.currentTimeMillis())
          )
        }
      }
      "call_offer" -> {
        if (!MainActivity.isForeground) {
          showIncomingCallNotification(
            verdict.optString("channel_id"),
            verdict.optString("channel_name"),
            verdict.optLong("call_id"),
            verdict.optString("caller_name"),
            verdict.optBoolean("video", true)
          )
        }
      }
      "call_stop" -> {
        cancelRingNotification(this)
        val cancel = Intent(ACTION_CANCEL_INCOMING_CALL)
          .setPackage(packageName)
          .putExtra(EXTRA_CHANNEL_ID, verdict.optString("channel_id"))
          .putExtra(EXTRA_CALL_ID, verdict.optLong("call_id"))
        sendBroadcast(cancel)
      }
    }
  }

  private fun ensureChannels() {
    if (Build.VERSION.SDK_INT >= 26) {
      val manager = getSystemService(NotificationManager::class.java)
      manager.createNotificationChannel(
        NotificationChannel(CHANNEL_PRESENCE, "Связь с близкими", NotificationManager.IMPORTANCE_MIN)
          .apply { setShowBadge(false) }
      )
      manager.createNotificationChannel(
        NotificationChannel(CHANNEL_RING, "Входящие звонки", NotificationManager.IMPORTANCE_HIGH)
          .apply {
            lockscreenVisibility = Notification.VISIBILITY_PUBLIC
            enableVibration(true)
          }
      )
    }
  }

  private fun buildPresenceNotification(): Notification {
    val open = PendingIntent.getActivity(
      this,
      10,
      Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )
    return NotificationCompat.Builder(this, CHANNEL_PRESENCE)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(0xFF7C6CFF.toInt())
      .setContentTitle("Поигрулькины")
      .setContentText("На связи — чаты и звонки активны")
      .setContentIntent(open)
      .setOngoing(true)
      .setSilent(true)
      .setShowWhen(false)
      .setPriority(NotificationCompat.PRIORITY_MIN)
      .build()
  }

  private fun showIncomingCallNotification(
    channelId: String,
    channelName: String,
    callId: Long,
    callerName: String,
    video: Boolean
  ) {
    val fullIntent = Intent(this, IncomingCallActivity::class.java)
      .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
      .putExtra(IncomingCallActivity.EXTRA_CHANNEL_ID, channelId)
      .putExtra(IncomingCallActivity.EXTRA_CHANNEL_NAME, channelName)
      .putExtra(IncomingCallActivity.EXTRA_CALL_ID, callId)
      .putExtra(IncomingCallActivity.EXTRA_CALLER_NAME, callerName)
      .putExtra(IncomingCallActivity.EXTRA_VIDEO, video)

    val fullPending = PendingIntent.getActivity(
      this,
      11,
      fullIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    val answerJson = JSONObject()
      .put("kind", "answer_call")
      .put("channelId", channelId)
      .put("callId", callId)
      .put("video", video)
      .toString()
    val answerIntent = Intent(this, MainActivity::class.java)
      .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
      .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, answerJson)
    val answerPending = PendingIntent.getActivity(
      this,
      12,
      answerIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    val declineJson = JSONObject()
      .put("kind", "decline_call")
      .put("channelId", channelId)
      .put("callId", callId)
      .toString()
    val declineIntent = Intent(this, MainActivity::class.java)
      .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
      .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, declineJson)
    val declinePending = PendingIntent.getActivity(
      this,
      13,
      declineIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    val title = callerName.ifBlank { channelName.ifBlank { "Входящий звонок" } }
    val notification = NotificationCompat.Builder(this, CHANNEL_RING)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(0xFF3DDC84.toInt())
      .setContentTitle(title)
      .setContentText(if (video) "Входящий видеозвонок" else "Входящий голосовой звонок")
      .setCategory(NotificationCompat.CATEGORY_CALL)
      .setPriority(NotificationCompat.PRIORITY_MAX)
      .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
      .setOngoing(true)
      .setAutoCancel(true)
      .setFullScreenIntent(fullPending, true)
      .addAction(0, "Отклонить", declinePending)
      .addAction(0, "Ответить", answerPending)
      .build()

    getSystemService(NotificationManager::class.java).notify(NOTIFICATION_RING_ID, notification)

    try {
      startActivity(fullIntent)
    } catch (_: Exception) {
      // На Android 10+ система может открыть fullScreenIntent сама из уведомления.
    }
  }

  override fun onDestroy() {
    running.set(false)
    try {
      activeConnection?.disconnect()
    } catch (_: Exception) {}
    worker?.interrupt()
    super.onDestroy()
  }

  private external fun nativeInspectEnvelope(
    configJson: String,
    topic: String,
    wire: String
  ): String
}
