package io.github.addfsw.poigrulkiny

import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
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
    private const val KEY_LAST_ID = "last_id"
    private const val KEY_LAST_ID_HASH = "last_id_config_hash"

    const val ACTION_CANCEL_INCOMING_CALL = "io.github.addfsw.poigrulkiny.CANCEL_INCOMING_CALL"
    const val ACTION_DECLINE_CALL = "io.github.addfsw.poigrulkiny.DECLINE_CALL"
    const val EXTRA_CALL_ID = "call_id"
    const val EXTRA_CHANNEL_ID = "channel_id"

    private const val CHANNEL_PRESENCE = "presence"
    private const val CHANNEL_RING_LEGACY = "incoming_call"
    private const val CHANNEL_RING = "incoming_call_v2"
    private const val CHANNEL_RING_ALERT = "incoming_call_alert"
    private const val CHANNEL_RING_QUIET = "incoming_call_quiet"
    private const val NOTIFICATION_PRESENCE_ID = 10
    private const val NOTIFICATION_RING_ID = 11
    private val LAST_ID_REGEX = Regex("^[A-Za-z0-9_-]{1,64}$")

    @Volatile private var nativeLoaded = false
    @Volatile var isRunning: Boolean = false
      private set
    @Volatile var activeRingCallId: Long = 0L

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
      activeRingCallId = 0L
      context.getSystemService(NotificationManager::class.java).cancel(NOTIFICATION_RING_ID)
    }
  }

  private val generation = AtomicLong(0L)
  private val bgExecutor = Executors.newCachedThreadPool { r ->
    Thread(r, "poigrulkiny-presence-bg").apply { isDaemon = true }
  }
  private val mainHandler = Handler(Looper.getMainLooper())
  private val reconnectSignal = Object()
  private val connLock = Object()

  private var worker: Thread? = null
  @Volatile private var currentConfig: String? = null
  private var activeConnection: HttpURLConnection? = null
  @Volatile private var networkAvailable = true
  @Volatile private var activeNetwork: Network? = null
  private var connectivityManager: ConnectivityManager? = null
  private var networkCallbackRegistered = false

  private val networkCallback = object : ConnectivityManager.NetworkCallback() {
    override fun onAvailable(network: Network) {
      val prev = activeNetwork
      activeNetwork = network
      networkAvailable = true
      if (prev != null && prev != network) {
        val stale = synchronized(connLock) {
          val c = activeConnection
          activeConnection = null
          c
        }
        disconnectAsync(stale)
      }
      synchronized(reconnectSignal) { reconnectSignal.notifyAll() }
    }

    override fun onLost(network: Network) {
      val cm = connectivityManager
      val current = cm?.activeNetwork
      if (current == null || current == network) {
        activeNetwork = null
        networkAvailable = false
        val stale = synchronized(connLock) {
          val c = activeConnection
          activeConnection = null
          c
        }
        disconnectAsync(stale)
        synchronized(reconnectSignal) { reconnectSignal.notifyAll() }
      }
    }
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onCreate() {
    super.onCreate()
    isRunning = true
    ensureNativeLoaded()
    ensureChannels()
    registerNetworkCallback()
  }

  private fun registerNetworkCallback() {
    try {
      val cm = getSystemService(ConnectivityManager::class.java) ?: return
      connectivityManager = cm
      val net = cm.activeNetwork
      activeNetwork = net
      val caps = if (net != null) cm.getNetworkCapabilities(net) else null
      networkAvailable = caps != null && caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
      cm.registerDefaultNetworkCallback(networkCallback)
      networkCallbackRegistered = true
    } catch (e: Exception) {
      Log.w("PresenceService", "Не удалось подписаться на события сети", e)
      networkAvailable = true
    }
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    // Всегда переходим в foreground до проверок, чтобы избежать ForegroundServiceDidNotStartInTimeException.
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

    val prefs = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    val enabled = prefs.getBoolean(KEY_ENABLED, true)
    val config = prefs.getString(KEY_CONFIG, null)

    if (intent?.action == ACTION_DECLINE_CALL) {
      return handleDeclineAction(intent, startId, enabled, config)
    }

    if (!enabled || !hasChannels(config)) {
      stopWorker()
      stopForeground(STOP_FOREGROUND_REMOVE)
      stopSelf()
      return START_NOT_STICKY
    }

    val configChanged = config != currentConfig || worker?.isAlive != true
    currentConfig = config
    if (configChanged) {
      restartWorker()
    }
    return START_STICKY
  }

  private fun handleDeclineAction(
    intent: Intent,
    startId: Int,
    enabled: Boolean,
    config: String?
  ): Int {
    val channelId = intent.getStringExtra(EXTRA_CHANNEL_ID).orEmpty()
    val callId = intent.getLongExtra(EXTRA_CALL_ID, 0L)
    if (callId == 0L || activeRingCallId == callId) {
      cancelRingNotification(this)
    }
    sendBroadcast(
      Intent(ACTION_CANCEL_INCOMING_CALL)
        .setPackage(packageName)
        .putExtra(EXTRA_CHANNEL_ID, channelId)
        .putExtra(EXTRA_CALL_ID, callId)
    )
    val shouldStopAfter = !enabled || !hasChannels(config)
    val declineGen = generation.get()
    if (nativeLoaded && !config.isNullOrBlank() && channelId.isNotBlank() && callId > 0L) {
      bgExecutor.execute {
        try {
          nativeDeclineChannelCall(config, channelId, callId)
        } catch (e: Throwable) {
          Log.w("PresenceService", "Не удалось отклонить звонок в фоне", e)
        } finally {
          if (shouldStopAfter) {
            mainHandler.post {
              if (generation.get() == declineGen && worker == null) {
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf(startId)
              }
            }
          }
        }
      }
    } else if (shouldStopAfter) {
      stopForeground(STOP_FOREGROUND_REMOVE)
      stopSelf(startId)
    }
    if (!shouldStopAfter && worker?.isAlive != true && !config.isNullOrBlank()) {
      currentConfig = config
      restartWorker()
    }
    return if (shouldStopAfter) START_NOT_STICKY else START_STICKY
  }

  private fun disconnectAsync(conn: HttpURLConnection?) {
    if (conn == null || bgExecutor.isShutdown) return
    try {
      bgExecutor.execute {
        try {
          conn.disconnect()
        } catch (_: Exception) {}
      }
    } catch (_: java.util.concurrent.RejectedExecutionException) {
      // Сервис уже завершается.
    }
  }

  private fun stopWorker() {
    val conn = synchronized(connLock) {
      generation.incrementAndGet()
      val c = activeConnection
      activeConnection = null
      c
    }
    disconnectAsync(conn)
    synchronized(reconnectSignal) { reconnectSignal.notifyAll() }
    worker?.interrupt()
    worker = null
  }

  private fun restartWorker() {
    val myGen: Long
    val prevConn: HttpURLConnection?
    synchronized(connLock) {
      myGen = generation.incrementAndGet()
      prevConn = activeConnection
      activeConnection = null
    }
    disconnectAsync(prevConn)
    synchronized(reconnectSignal) { reconnectSignal.notifyAll() }
    worker?.interrupt()

    worker = Thread({
      listenLoop(myGen)
    }, "poigrulkiny-presence").apply {
      isDaemon = true
      start()
    }
  }

  private fun loadLastId(configJson: String): String? {
    val prefs = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    val savedHash = prefs.getInt(KEY_LAST_ID_HASH, 0)
    if (savedHash != configJson.hashCode()) return null
    return prefs.getString(KEY_LAST_ID, null)?.takeIf { LAST_ID_REGEX.matches(it) }
  }

  private fun persistLastId(configJson: String, id: String?) {
    val prefs = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    val edit = prefs.edit().putInt(KEY_LAST_ID_HASH, configJson.hashCode())
    if (id != null && LAST_ID_REGEX.matches(id)) {
      edit.putString(KEY_LAST_ID, id)
    } else {
      edit.remove(KEY_LAST_ID)
    }
    edit.apply()
  }

  private fun waitForReconnectOrOffline(myGen: Long, waitMs: Long) {
    val deadline = System.currentTimeMillis() + waitMs
    synchronized(reconnectSignal) {
      while (generation.get() == myGen) {
        if (!networkAvailable) {
          try {
            reconnectSignal.wait(30_000L)
          } catch (_: InterruptedException) {
            return
          }
          continue
        }
        val remaining = deadline - System.currentTimeMillis()
        if (remaining <= 0L) return
        try {
          reconnectSignal.wait(remaining)
        } catch (_: InterruptedException) {
          return
        }
      }
    }
  }

  private fun listenLoop(myGen: Long) {
    var backoffMs = 1500L
    val initialCfg = currentConfig ?: return
    var lastId: String? = loadLastId(initialCfg)

    while (generation.get() == myGen) {
      if (!networkAvailable) {
        waitForReconnectOrOffline(myGen, 30_000L)
        continue
      }

      val cfg = currentConfig
      if (cfg.isNullOrBlank()) break
      val urlStr = buildSubscribeUrl(cfg, lastId)
      if (urlStr == null) {
        Log.w("PresenceService", "Некорректный URL подписки, останавливаем сервис")
        mainHandler.post {
          if (generation.get() == myGen) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
          }
        }
        break
      }

      val url = try {
        URL(urlStr)
      } catch (_: Exception) {
        null
      }
      if (url == null || url.protocol != "https" || url.host.isBlank()) {
        Log.w("PresenceService", "Небезопасный URL подписки (требуется HTTPS)")
        mainHandler.post {
          if (generation.get() == myGen) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
          }
        }
        break
      }

      var conn: HttpsURLConnection? = null
      try {
        conn = (url.openConnection() as HttpsURLConnection).apply {
          connectTimeout = 15_000
          readTimeout = 90_000
          useCaches = false
        }
        val registered = synchronized(connLock) {
          if (generation.get() != myGen) {
            false
          } else {
            activeConnection = conn
            true
          }
        }
        if (!registered) {
          disconnectAsync(conn)
          break
        }
        val code = conn.responseCode
        if (code in 200..299) {
          backoffMs = 1500L
          BufferedReader(InputStreamReader(conn.inputStream, Charsets.UTF_8)).use { reader ->
            while (generation.get() == myGen) {
              val line = reader.readLine() ?: break
              if (line.isBlank()) continue
              val obj = try {
                JSONObject(line)
              } catch (_: Exception) {
                continue
              }
              if (obj.optString("event") != "message") continue
              val id = obj.optString("id")
              if (LAST_ID_REGEX.matches(id)) {
                lastId = id
                persistLastId(cfg, id)
              }
              val topic = obj.optString("topic")
              val message = obj.optString("message")
              if (topic.isNotBlank() && message.isNotBlank()) {
                handleEncryptedMessage(cfg, topic, message)
              }
            }
          }
        } else if (code in 400..499 && lastId != null) {
          // Устаревший идентификатор сообщения — сбрасываем, чтобы перейти на since=60s.
          lastId = null
          persistLastId(cfg, null)
        }
      } catch (_: Exception) {
        // Обычный разрыв сети — переподключаемся с экспоненциальной задержкой.
      } finally {
        synchronized(connLock) {
          if (activeConnection === conn) {
            activeConnection = null
          }
        }
        disconnectAsync(conn)
      }

      if (generation.get() != myGen) break
      waitForReconnectOrOffline(myGen, backoffMs)
      backoffMs = (backoffMs * 2).coerceAtMost(30_000L)
    }
  }

  private fun buildSubscribeUrl(configJson: String, sinceId: String?): String? {
    return try {
      val root = JSONObject(configJson)
      val base = root.optString("signalUrl", "https://ntfy.sh").trim().trimEnd('/')
      val parsedBase = URL(base)
      if (parsedBase.protocol != "https" || parsedBase.host.isBlank()) return null
      val arr = root.optJSONArray("channels") ?: return null
      if (arr.length() == 0) return null
      val utf8 = Charsets.UTF_8.name()
      val topics = (0 until arr.length())
        .mapNotNull { arr.optJSONObject(it)?.optString("topic")?.takeIf { t -> t.isNotBlank() } }
        .distinct()
        .map { URLEncoder.encode(it, utf8) }
      if (topics.isEmpty()) return null
      val joined = topics.joinToString(",")
      val since = if (!sinceId.isNullOrBlank() && LAST_ID_REGEX.matches(sinceId)) {
        URLEncoder.encode(sinceId, utf8)
      } else {
        "60s"
      }
      "$base/$joined/json?since=$since"
    } catch (_: Exception) {
      null
    }
  }

  private fun handleEncryptedMessage(configJson: String, topic: String, wire: String) {
    if (!nativeLoaded) return
    // Когда окно открыто и активного фонового звонка нет, Rust-менеджер сам всё обработает.
    if (MainActivity.isForeground && activeRingCallId == 0L) return
    val raw = try {
      nativeInspectEnvelope(configJson, topic, wire)
    } catch (e: Throwable) {
      Log.w("PresenceService", "Ошибка разбора конверта", e)
      return
    } ?: return
    val verdict = try {
      JSONObject(raw)
    } catch (_: Exception) {
      return
    }
    when (verdict.optString("kind")) {
      "text" -> {
        if (!MainActivity.isForeground) {
          ChatNotifier.get(this).showChannel(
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
        val stopCallId = verdict.optLong("call_id")
        if (stopCallId == 0L || activeRingCallId == stopCallId) {
          cancelRingNotification(this)
        }
        val cancel = Intent(ACTION_CANCEL_INCOMING_CALL)
          .setPackage(packageName)
          .putExtra(EXTRA_CHANNEL_ID, verdict.optString("channel_id"))
          .putExtra(EXTRA_CALL_ID, stopCallId)
        sendBroadcast(cancel)
      }
    }
  }

  private fun ensureChannels() {
    val manager = getSystemService(NotificationManager::class.java)
    try {
      manager.deleteNotificationChannel(CHANNEL_RING_LEGACY)
    } catch (_: Exception) {}
    manager.createNotificationChannel(
      NotificationChannel(CHANNEL_PRESENCE, "Связь с близкими", NotificationManager.IMPORTANCE_MIN)
        .apply { setShowBadge(false) }
    )
    manager.createNotificationChannel(
      NotificationChannel(CHANNEL_RING, "Входящие звонки", NotificationManager.IMPORTANCE_HIGH)
        .apply {
          lockscreenVisibility = Notification.VISIBILITY_PUBLIC
          setSound(null, null)
          enableVibration(false)
        }
    )
    manager.createNotificationChannel(
      NotificationChannel(
        CHANNEL_RING_ALERT,
        "Входящие звонки (без полноэкранного режима)",
        NotificationManager.IMPORTANCE_HIGH
      ).apply {
        lockscreenVisibility = Notification.VISIBILITY_PUBLIC
        enableVibration(true)
      }
    )
    manager.createNotificationChannel(
      NotificationChannel(
        CHANNEL_RING_QUIET,
        "Входящий звонок во время разговора",
        NotificationManager.IMPORTANCE_LOW
      ).apply {
        setShowBadge(false)
        setSound(null, null)
        enableVibration(false)
      }
    )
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
    if (callId <= 0L) return
    activeRingCallId = callId

    val manager = getSystemService(NotificationManager::class.java)
    val quiet = CallService.isActive
    val canFullScreen = Build.VERSION.SDK_INT < 34 || manager.canUseFullScreenIntent()
    val screenLocked = !getSystemService(PowerManager::class.java).isInteractive ||
      getSystemService(KeyguardManager::class.java).isKeyguardLocked
    val notifChannel = when {
      quiet -> CHANNEL_RING_QUIET
      screenLocked && canFullScreen -> CHANNEL_RING
      else -> CHANNEL_RING_ALERT
    }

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
    val answerIntent = MainActivity.withInternalToken(
      this,
      Intent(this, MainActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, answerJson)
    )
    val answerPending = PendingIntent.getActivity(
      this,
      12,
      answerIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    val declineIntent = Intent(this, PresenceService::class.java)
      .setAction(ACTION_DECLINE_CALL)
      .putExtra(EXTRA_CHANNEL_ID, channelId)
      .putExtra(EXTRA_CALL_ID, callId)
    val declinePending = PendingIntent.getService(
      this,
      13,
      declineIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )

    val title = callerName.ifBlank { channelName.ifBlank { "Входящий звонок" } }
    val caller = Person.Builder().setName(title).build()
    val builder = NotificationCompat.Builder(this, notifChannel)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(0xFF3DDC84.toInt())
      .setContentTitle(title)
      .setContentText(if (video) "Входящий видеозвонок" else "Входящий голосовой звонок")
      .setCategory(NotificationCompat.CATEGORY_CALL)
      .setPriority(if (quiet) NotificationCompat.PRIORITY_LOW else NotificationCompat.PRIORITY_MAX)
      .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
      .setOngoing(true)
      .setAutoCancel(true)
      .setContentIntent(if (quiet) answerPending else fullPending)

    if (quiet) {
      builder
        .setSilent(true)
        .addAction(0, "Отклонить", declinePending)
        .addAction(0, "Ответить", answerPending)
    } else {
      builder.setFullScreenIntent(fullPending, true)
      if (Build.VERSION.SDK_INT >= 31) {
        builder.setStyle(
          NotificationCompat.CallStyle.forIncomingCall(caller, declinePending, answerPending)
            .setIsVideo(video)
        )
      } else {
        builder
          .addAction(0, "Отклонить", declinePending)
          .addAction(0, "Ответить", answerPending)
      }
    }

    manager.notify(NOTIFICATION_RING_ID, builder.build())
  }

  override fun onDestroy() {
    isRunning = false
    stopWorker()
    if (networkCallbackRegistered) {
      try {
        connectivityManager?.unregisterNetworkCallback(networkCallback)
      } catch (_: Exception) {}
      networkCallbackRegistered = false
    }
    bgExecutor.shutdown()
    super.onDestroy()
  }

  private external fun nativeInspectEnvelope(
    configJson: String,
    topic: String,
    wire: String
  ): String?

  private external fun nativeDeclineChannelCall(
    configJson: String,
    channelId: String,
    callId: Long
  ): Boolean
}
