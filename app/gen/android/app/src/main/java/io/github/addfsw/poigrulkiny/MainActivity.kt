package io.github.addfsw.poigrulkiny

import android.Manifest
import android.app.NotificationManager
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.graphics.Color
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import android.webkit.JavascriptInterface
import android.webkit.WebView
import java.io.File
import java.io.IOException
import java.lang.ref.WeakReference
import java.net.HttpURLConnection
import java.net.URL
import java.security.SecureRandom
import java.util.concurrent.atomic.AtomicBoolean
import javax.net.ssl.HttpsURLConnection
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import org.json.JSONObject

class MainActivity : TauriActivity() {
  companion object {
    /// Нажали уведомление чата: открыть вкладку «Чат».
    const val EXTRA_OPEN_CHAT = "open_chat"
    /// Нажали «Выйти» в уведомлении звонка.
    const val EXTRA_LEAVE = "leave"
    /// Действие с приватным каналом (открыть чат, ответить или отклонить звонок).
    const val EXTRA_CHANNEL_ACTION = "channel_action"
    const val EXTRA_INTERNAL_TOKEN = "internal_token"

    /// Случайный токен процесса для защиты внутренних extras от подмены извне.
    private val internalToken: String = ByteArray(16).let { bytes ->
      SecureRandom().nextBytes(bytes)
      bytes.joinToString("") { "%02x".format(it) }
    }

    fun withInternalToken(context: Context, intent: Intent): Intent =
      intent.setPackage(context.packageName).putExtra(EXTRA_INTERNAL_TOKEN, internalToken)

    private fun hasValidInternalToken(intent: Intent?): Boolean =
      intent?.getStringExtra(EXTRA_INTERNAL_TOKEN) == internalToken

    /// Активно ли сейчас окно программы (чтобы фон не слал лишние уведомления).
    @Volatile var isForeground = false
    /// Номер запроса разрешения на камеру (см. onRequestPermissionsResult).
    private const val CAMERA_REQUEST = 2
    private const val WIZARD_NOTIF_REQUEST = 4
    private const val WIZARD_MEDIA_REQUEST = 5
    private const val PREFS_PERMS = "poigrulkiny_perms"
    private const val MAX_APK_BYTES = 128L * 1024 * 1024

    // Флаги и кэш последнего syncPresence общие даже при пересоздании Activity.
    private val updating = AtomicBoolean(false)
    private val sharingApp = AtomicBoolean(false)
    @Volatile private var lastPresenceConfig: String? = null
    @Volatile private var lastPresenceEnabled: Boolean? = null

    /// GitHub перенаправляет к файлу релиза. Проверяем схему перед каждым новым соединением.
    private fun downloadApk(appCtx: Context, address: String, onProgress: (Int) -> Unit): File {
      var url = URL(address)
      repeat(6) {
        if (url.protocol != "https" || url.host.isBlank()) throw IOException("для обновления нужен HTTPS")
        val connection = url.openConnection() as HttpsURLConnection
        connection.instanceFollowRedirects = false
        connection.connectTimeout = 15_000
        connection.readTimeout = 30_000
        try {
          when (val code = connection.responseCode) {
            HttpURLConnection.HTTP_OK -> return saveApk(appCtx, connection, onProgress)
            301, 302, 303, 307, 308 -> {
              val location = connection.getHeaderField("Location") ?: throw IOException("нет адреса обновления")
              url = URL(url, location)
            }
            else -> throw IOException("HTTP $code")
          }
        } finally {
          connection.disconnect()
        }
      }
      throw IOException("слишком много переадресаций при обновлении")
    }

    private fun saveApk(
      appCtx: Context,
      connection: HttpsURLConnection,
      onProgress: (Int) -> Unit
    ): File {
      val total = connection.contentLengthLong
      if (total > MAX_APK_BYTES) throw IOException("обновление слишком большое")
      val dir = File(appCtx.cacheDir, "apk").apply { mkdirs() }
      val apk = File(dir, "Poigrulkiny-update.apk")
      var done = 0L
      var shown = -1
      try {
        connection.inputStream.use { input ->
          apk.outputStream().use { output ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
              val read = input.read(buffer)
              if (read < 0) break
              done += read
              if (done > MAX_APK_BYTES) throw IOException("обновление слишком большое")
              output.write(buffer, 0, read)
              // 100 сообщаем только после успешного запуска установщика.
              val percent = if (total > 0) (done * 99 / total).coerceAtMost(99).toInt() else 0
              if (percent != shown) {
                shown = percent
                onProgress(percent)
              }
            }
          }
        }
        if (done == 0L || (total >= 0 && done != total)) throw IOException("неполное обновление")
        return apk
      } catch (e: Exception) {
        apk.delete()
        throw e
      }
    }
  }

  private val audioDelegate = lazy { CallAudio(this) }
  private val callAudio by audioDelegate
  private val cameraDelegate = lazy {
    CameraCapture(this) { token ->
      if (alive) webView?.evaluateJavascript("window.onAndroidCameraError && window.onAndroidCameraError($token)", null)
    }
  }
  private val cameraCapture by cameraDelegate
  private val chatNotifier get() = ChatNotifier.get(this)
  private val alive: Boolean get() = !isFinishing && !isDestroyed
  private var webView: WebView? = null
  /// Приглашение, с которым программу открыли (ссылка или «Поделиться»),
  /// пока интерфейс его не забрал (takeInvite).
  @Volatile private var pendingInvite: String? = null
  @Volatile private var pendingChannelAction: String? = null

  private val qrLauncher = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
    val code = result.data?.getStringExtra(QrScannerActivity.EXTRA_QR_TEXT)
    if (alive && result.resultCode == RESULT_OK && !code.isNullOrBlank()) {
      webView?.evaluateJavascript(
        "window.onAndroidQrResult && window.onAndroidQrResult(${JSONObject.quote(code)})",
        null
      )
    }
  }

  /// Кнопка микрофона в уведомлении звонка (CallService). Интерфейс
  /// переключает микрофон и сам сообщает новое состояние через setMuted.
  private val micToggle = object : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
      if (alive) {
        webView?.evaluateJavascript("window.onAndroidToggleMic && window.onAndroidToggleMic()", null)
      }
    }
  }

  private fun safeStartActivity(intent: Intent): Boolean = try {
    startActivity(intent)
    true
  } catch (e: ActivityNotFoundException) {
    Log.w("MainActivity", "Не найдено приложение для действия: ${intent.action}", e)
    false
  }

  private fun markPermissionsRequested(perms: Array<String>) {
    val edit = getSharedPreferences(PREFS_PERMS, Context.MODE_PRIVATE).edit()
    for (p in perms) edit.putBoolean(p, true)
    edit.apply()
  }

  private fun isPermanentlyDenied(perm: String): Boolean {
    if (ContextCompat.checkSelfPermission(this, perm) == PackageManager.PERMISSION_GRANTED) {
      return false
    }
    val requested = getSharedPreferences(PREFS_PERMS, Context.MODE_PRIVATE).getBoolean(perm, false)
    return requested && !ActivityCompat.shouldShowRequestPermissionRationale(this, perm)
  }

  private fun openAppSettings() {
    safeStartActivity(
      Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName"))
    )
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)

    // Интерфейс не залезает под строку состояния и панель навигации, а поле
    // чата — под клавиатуру.
    val content = findViewById<android.view.View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or
          WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
      WindowInsetsCompat.CONSUMED
    }
    setDarkTheme(true)

    // «Назад» сначала закрывает то, что открыто поверх комнаты (просмотр
    // экрана, см. window.onAndroidBack в app.js), а иначе сворачивает
    // программу, а не закрывает: иначе при следующем открытии окно
    // загрузилось бы заново и звонок оборвался.
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        val view = webView
        if (view == null) {
          moveTaskToBack(true)
          return
        }
        view.evaluateJavascript("Boolean(window.onAndroidBack && window.onAndroidBack())") {
          if (it != "true") moveTaskToBack(true)
        }
      }
    })

    ContextCompat.registerReceiver(
      this,
      micToggle,
      IntentFilter(CallService.ACTION_TOGGLE_MIC),
      ContextCompat.RECEIVER_NOT_EXPORTED
    )
    pendingInvite = inviteText(intent)
    pendingChannelAction = if (hasValidInternalToken(intent)) {
      intent?.getStringExtra(EXTRA_CHANNEL_ACTION)
    } else {
      null
    }
    requestPermissions()
  }

  /// Текст с кодом приглашения: ссылка poigrulkiny://join/poi-… или текст,
  /// которым поделились из мессенджера. Код в нём ищет интерфейс.
  private fun inviteText(intent: Intent?): String? {
    if (intent == null) return null
    val text = when (intent.action) {
      Intent.ACTION_VIEW -> intent.dataString
      Intent.ACTION_SEND -> intent.getStringExtra(Intent.EXTRA_TEXT)
      else -> null
    }
    return text?.takeIf { it.contains("poi-") || it.contains("poich-") || it.contains("poidev-") }
  }

  override fun onWebViewCreate(webView: WebView) {
    this.webView = webView
    webView.addJavascriptInterface(AndroidBridge(), "PoigrulkinyAndroid")
  }

  /// Микрофон нужен для разговора, уведомления — чтобы Android показал, что
  /// звонок идёт в фоне (без этого он отключит микрофон).
  private fun requestPermissions() {
    val wanted = mutableListOf(Manifest.permission.RECORD_AUDIO)
    if (Build.VERSION.SDK_INT >= 33) wanted += Manifest.permission.POST_NOTIFICATIONS
    val missing = wanted.filter {
      ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
    }
    if (missing.isNotEmpty()) {
      val arr = missing.toTypedArray()
      markPermissionsRequested(arr)
      ActivityCompat.requestPermissions(this, arr, 1)
    }
  }

  /// Программа на экране — сообщения чата видны в ней самой.
  override fun onResume() {
    super.onResume()
    isForeground = true
    PresenceService.cancelRingNotification(this)
    chatNotifier.clear()
    webView?.evaluateJavascript("window.onAndroidPermissionsChanged && window.onAndroidPermissionsChanged()", null)
  }

  override fun onPause() {
    isForeground = false
    super.onPause()
  }

  /// Нажатие на уведомление, когда программа уже запущена.
  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    inviteText(intent)?.let { text ->
      pendingInvite = text
      webView?.evaluateJavascript("window.onAndroidInvite && window.onAndroidInvite()", null)
      return
    }
    if (!hasValidInternalToken(intent)) return
    intent.getStringExtra(EXTRA_CHANNEL_ACTION)?.let { action ->
      pendingChannelAction = action
      webView?.evaluateJavascript(
        "window.onAndroidChannelAction && window.onAndroidChannelAction(window.PoigrulkinyAndroid?.takeChannelAction?.())",
        null
      )
      return
    }
    val script = when {
      intent.getBooleanExtra(EXTRA_LEAVE, false) -> "window.onAndroidLeave && window.onAndroidLeave()"
      intent.getBooleanExtra(EXTRA_OPEN_CHAT, false) -> "window.onAndroidOpenChat && window.onAndroidOpenChat()"
      else -> return
    }
    webView?.evaluateJavascript(script, null)
  }

  /// Ответ на вопрос о камере (requestCameraPermission) и мастере разрешений — в интерфейс.
  @Deprecated("Ответ на ActivityCompat.requestPermissions")
  override fun onRequestPermissionsResult(
    requestCode: Int,
    permissions: Array<out String>,
    grantResults: IntArray
  ) {
    super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    if (!alive) return
    if (requestCode == CAMERA_REQUEST) {
      val granted = grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED
      webView?.evaluateJavascript("window.onAndroidCamera && window.onAndroidCamera($granted)", null)
    } else if (requestCode == WIZARD_NOTIF_REQUEST || requestCode == WIZARD_MEDIA_REQUEST) {
      webView?.evaluateJavascript("window.onAndroidPermissionsChanged && window.onAndroidPermissionsChanged()", null)
    }
  }

  override fun onDestroy() {
    try {
      unregisterReceiver(micToggle)
    } catch (_: IllegalArgumentException) {}
    if (cameraDelegate.isInitialized()) cameraCapture.release()
    if (audioDelegate.isInitialized()) callAudio.stop()
    if (isFinishing) {
      chatNotifier.clear()
      stopService(Intent(this, CallService::class.java))
    }
    webView?.removeJavascriptInterface("PoigrulkinyAndroid")
    webView = null
    super.onDestroy()
  }

  private fun updateProgress(percent: Int) {
    if (!alive) return
    webView?.evaluateJavascript("window.onAndroidUpdate && window.onAndroidUpdate($percent)", null)
  }

  private fun finishUpdate(percent: Int) {
    try {
      updateProgress(percent)
    } finally {
      updating.set(false)
    }
  }

  /// Цвет подложки под системными панелями — как фон интерфейса.
  fun setDarkTheme(dark: Boolean, background: Int = if (dark) Color.rgb(15, 17, 21) else Color.rgb(243, 244, 247)) {
    window.decorView.setBackgroundColor(background)
    val controller = WindowCompat.getInsetsController(window, window.decorView)
    controller.isAppearanceLightStatusBars = !dark
    controller.isAppearanceLightNavigationBars = !dark
  }

  /// Вызовы из интерфейса (app/ui/app.js): `window.PoigrulkinyAndroid`.
  inner class AndroidBridge {
    /// Перед подключением: режим «разговор» (эхоподавление) и куда идёт звук.
    /// Включаем до того, как откроется звук, — иначе Android переключит его
    /// на ходу.
    @JavascriptInterface
    fun prepareCall(route: String) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        callAudio.setRoute(route)
        callAudio.start()
      }
    }

    /// Куда идёт звук: "auto", "speaker" или "earpiece" (см. CallAudio).
    @JavascriptInterface
    fun setAudioRoute(route: String) {
      runOnUiThread { if (alive) callAudio.setRoute(route) }
    }

    /// Начался звонок: сервис с уведомлением держит микрофон и сеть в фоне.
    @JavascriptInterface
    fun callStarted(room: String) = callStarted(room, false)

    /// То же с явным признаком, раздаём ли LAN-комнату (для MulticastLock).
    @JavascriptInterface
    fun callStarted(room: String, hostingLan: Boolean) {
      // Состояние микрофона интерфейс сообщит сразу после (setMuted).
      runOnUiThread {
        if (!alive) return@runOnUiThread
        CallService.setMuted(false)
        val intent = Intent(this@MainActivity, CallService::class.java)
          .putExtra(CallService.EXTRA_ROOM, room)
          .putExtra(CallService.EXTRA_HOSTING, hostingLan)
        try {
          ContextCompat.startForegroundService(this@MainActivity, intent)
        } catch (e: Exception) {
          // Android может запретить сервис в фоне; открытая Activity продолжит звонок.
          Log.w("CallService", "Не удалось запустить фоновый сервис звонка", e)
        }
      }
    }

    /// Микрофон выключили или включили — обновить уведомление звонка.
    @JavascriptInterface
    fun setMuted(muted: Boolean) {
      runOnUiThread { if (alive) CallService.setMuted(muted) }
    }

    @JavascriptInterface
    fun callEnded() {
      runOnUiThread {
        if (isDestroyed) return@runOnUiThread
        stopService(Intent(this@MainActivity, CallService::class.java))
        if (cameraDelegate.isInitialized()) cameraCapture.stop()
        if (audioDelegate.isInitialized()) callAudio.stop()
        chatNotifier.clear()
      }
    }

    /// Новое сообщение чата от собеседника. Уведомление — только если
    /// программа не на экране.
    @JavascriptInterface
    fun chatMessage(room: String, name: String, text: String, timeMs: Double) {
      runOnUiThread {
        if (alive && !lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
          chatNotifier.show(room, name, text, timeMs.toLong())
        }
      }
    }

    /// Просмотр чужого экрана: на весь экран, без строки состояния и панели
    /// навигации (их можно вытянуть жестом).
    @JavascriptInterface
    fun setImmersive(on: Boolean) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        if (on) {
          controller.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
          controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
          controller.show(WindowInsetsCompat.Type.systemBars())
        }
      }
    }

    /// «Повернуть» в просмотре экрана: альбомная ориентация, даже если
    /// автоповорот выключен; false — снова как настроено в телефоне.
    @JavascriptInterface
    fun setLandscape(on: Boolean) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        requestedOrientation = if (on) {
          ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        } else {
          ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
      }
    }

    /// Какая сейчас сеть: "wifi" (или проводная), "cellular" или "none".
    /// Своя комната на телефоне доступна друзьям только из Wi-Fi.
    @JavascriptInterface
    fun networkType(): String {
      val connectivity = getSystemService(ConnectivityManager::class.java)
      val caps = connectivity.getNetworkCapabilities(connectivity.activeNetwork) ?: return "none"
      return when {
        caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
          caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "wifi"
        caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
        else -> "other"
      }
    }

    /// Забрать приглашение, с которым открыли программу (или null).
    @JavascriptInterface
    fun takeInvite(): String? {
      val text = pendingInvite
      pendingInvite = null
      return text
    }

    /// «Поделиться» приглашением: системное меню (мессенджеры и т.п.).
    @JavascriptInterface
    fun share(text: String) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        val send = Intent(Intent.ACTION_SEND)
          .setType("text/plain")
          .putExtra(Intent.EXTRA_TEXT, text)
        // Себя в списке не показываем: «Поигрулькины» принимают приглашения.
        val chooser = Intent.createChooser(send, "Пригласить в комнату")
          .putExtra(
            Intent.EXTRA_EXCLUDE_COMPONENTS,
            arrayOf(ComponentName(this@MainActivity, MainActivity::class.java))
          )
        safeStartActivity(chooser)
      }
    }

    /// «Отправить программу другу»: установленный APK — в системное меню
    /// (Telegram и т.п.). Подписан тем же ключом, поэтому у друга встаёт
    /// поверх старой версии.
    @JavascriptInterface
    fun shareApp() {
      if (!sharingApp.compareAndSet(false, true)) return
      val appCtx = applicationContext
      val pkg = packageName
      val sourcePath = applicationInfo.sourceDir
      val activityRef = WeakReference(this@MainActivity)
      Thread {
        val uri = try {
          val dir = File(appCtx.cacheDir, "apk").apply { mkdirs() }
          val src = File(sourcePath)
          val apk = File(dir, "Poigrulkiny.apk")
          val srcLen = src.length()
          val srcMtime = src.lastModified()
          val reusable = apk.exists() && apk.length() == srcLen && apk.lastModified() == srcMtime
          if (!reusable) {
            val tmp = File(dir, "Poigrulkiny.apk.tmp")
            src.copyTo(tmp, overwrite = true)
            tmp.setLastModified(srcMtime)
            if (apk.exists()) apk.delete()
            if (!tmp.renameTo(apk)) {
              src.copyTo(apk, overwrite = true)
              apk.setLastModified(srcMtime)
              tmp.delete()
            }
          }
          FileProvider.getUriForFile(appCtx, "$pkg.fileprovider", apk)
        } catch (_: Exception) {
          sharingApp.set(false)
          return@Thread
        }
        val act = activityRef.get()
        if (act == null) {
          sharingApp.set(false)
          return@Thread
        }
        act.runOnUiThread {
          try {
            if (!act.alive) return@runOnUiThread
            val send = Intent(Intent.ACTION_SEND)
              .setType("application/vnd.android.package-archive")
              .putExtra(Intent.EXTRA_STREAM, uri)
              .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            act.safeStartActivity(Intent.createChooser(send, "Отправить программу"))
          } finally {
            sharingApp.set(false)
          }
        }
      }.start()
    }

    /// «Обновить»: скачать APK из релиза и открыть системный установщик.
    /// Ход скачивания — в window.onAndroidUpdate(проценты); -1 — ошибка,
    /// -2 — нужно разрешить установку из этой программы (открыли настройки).
    /// Поверх встанет только APK, подписанный тем же ключом, — это проверяет
    /// сам Android.
    @JavascriptInterface
    fun installUpdate(url: String) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        if (!url.startsWith("https://")) {
          updateProgress(-1)
          return@runOnUiThread
        }
        if (!updating.compareAndSet(false, true)) {
          updateProgress(-3)
          return@runOnUiThread
        }
        val appCtx = applicationContext
        val pkg = packageName
        val activityRef = WeakReference(this@MainActivity)
        try {
          if (!appCtx.packageManager.canRequestPackageInstalls()) {
            safeStartActivity(
              Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:$pkg"))
            )
            finishUpdate(-2)
            return@runOnUiThread
          }
          Thread {
            val apk = try {
              downloadApk(appCtx, url) { percent ->
                activityRef.get()?.let { act ->
                  act.runOnUiThread { act.updateProgress(percent) }
                }
              }
            } catch (_: Exception) {
              val act = activityRef.get()
              if (act != null) {
                act.runOnUiThread { act.finishUpdate(-1) }
              } else {
                updating.set(false)
              }
              return@Thread
            }
            val act = activityRef.get()
            if (act == null) {
              updating.set(false)
              return@Thread
            }
            act.runOnUiThread {
              try {
                if (!act.alive) return@runOnUiThread
                val uri = FileProvider.getUriForFile(appCtx, "$pkg.fileprovider", apk)
                val intent = Intent(Intent.ACTION_VIEW)
                  .setDataAndType(uri, "application/vnd.android.package-archive")
                  .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                if (act.safeStartActivity(intent)) {
                  act.updateProgress(100)
                } else {
                  act.updateProgress(-1)
                }
              } catch (_: Exception) {
                act.updateProgress(-1)
              } finally {
                updating.set(false)
              }
            }
          }.start()
        } catch (_: Exception) {
          finishUpdate(-1)
        }
      }
    }

    /// Перед включением камеры: есть ли разрешение (если нет — спросить).
    /// Ответ — в window.onAndroidCamera(true/false).
    @JavascriptInterface
    fun requestCameraPermission() {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        val perm = Manifest.permission.CAMERA
        val granted = ContextCompat.checkSelfPermission(this@MainActivity, perm) ==
          PackageManager.PERMISSION_GRANTED
        if (granted) {
          webView?.evaluateJavascript("window.onAndroidCamera && window.onAndroidCamera(true)", null)
        } else if (isPermanentlyDenied(perm)) {
          openAppSettings()
          webView?.evaluateJavascript("window.onAndroidCamera && window.onAndroidCamera(false)", null)
        } else {
          val perms = arrayOf(perm)
          markPermissionsRequested(perms)
          ActivityCompat.requestPermissions(this@MainActivity, perms, CAMERA_REQUEST)
        }
      }
    }

    /// Включить камеру (фронтальную или основную): кадры пойдут в Rust.
    @JavascriptInterface
    fun startCamera(front: Boolean, token: Long) {
      runOnUiThread { if (alive) cameraCapture.start(front, token) }
    }

    @JavascriptInterface
    fun stopCamera() {
      runOnUiThread { if (!isDestroyed && cameraDelegate.isInitialized()) cameraCapture.stop() }
    }

    @JavascriptInterface
    fun setTheme(dark: Boolean) {
      runOnUiThread { if (alive) setDarkTheme(dark) }
    }

    /// Тема с фоном `#rrggbb` (--bg из style.css): у тем свой цвет фона.
    @JavascriptInterface
    fun setThemeColor(background: String, dark: Boolean) {
      val color = try {
        Color.parseColor(background)
      } catch (_: IllegalArgumentException) {
        null
      }
      runOnUiThread {
        if (!alive) return@runOnUiThread
        if (color != null) setDarkTheme(dark, color) else setDarkTheme(dark)
      }
    }

    /// Синхронизирует список каналов для фонового сервиса «На связи».
    @JavascriptInterface
    fun syncPresence(configJson: String, enabled: Boolean) {
      runOnUiThread {
        if (isDestroyed) return@runOnUiThread
        if (configJson == lastPresenceConfig && enabled == lastPresenceEnabled &&
          (PresenceService.isRunning == (enabled && PresenceService.hasChannels(configJson)))
        ) {
          return@runOnUiThread
        }
        val prefs = getSharedPreferences(PresenceService.PREFS, Context.MODE_PRIVATE)
        val savedConfig = prefs.getString(PresenceService.KEY_CONFIG, null)
        val savedEnabled = prefs.getBoolean(PresenceService.KEY_ENABLED, true)
        val changed = savedConfig != configJson || savedEnabled != enabled
        lastPresenceConfig = configJson
        lastPresenceEnabled = enabled
        if (changed) {
          PresenceService.saveConfig(this@MainActivity, configJson, enabled)
        }
        val shouldRun = enabled && PresenceService.hasChannels(configJson)
        val serviceIntent = Intent(this@MainActivity, PresenceService::class.java)
        if (shouldRun) {
          if (changed || !PresenceService.isRunning) {
            try {
              ContextCompat.startForegroundService(this@MainActivity, serviceIntent)
            } catch (e: Exception) {
              Log.w("PresenceService", "Не удалось запустить фоновый сервис каналов", e)
            }
          }
        } else if (changed || PresenceService.isRunning) {
          stopService(serviceIntent)
        }
      }
    }

    /// Открывает офлайн-сканер QR-кодов.
    @JavascriptInterface
    fun scanQr() {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        try {
          qrLauncher.launch(Intent(this@MainActivity, QrScannerActivity::class.java))
        } catch (e: ActivityNotFoundException) {
          Log.w("MainActivity", "Не удалось открыть сканер QR", e)
        }
      }
    }

    /// Забирает отложенное действие канала из уведомления или экрана звонка.
    @JavascriptInterface
    fun takeChannelAction(): String? {
      val action = pendingChannelAction
      pendingChannelAction = null
      return action
    }

    /// Закрывает уведомление и экран входящего звонка, если они активны.
    @JavascriptInterface
    fun dismissIncomingCall() {
      runOnUiThread {
        if (isDestroyed) return@runOnUiThread
        PresenceService.cancelRingNotification(this@MainActivity)
        sendBroadcast(
          Intent(PresenceService.ACTION_CANCEL_INCOMING_CALL).setPackage(packageName)
        )
      }
    }

    /// Текущее состояние разрешений для мастера настройки телефона.
    @JavascriptInterface
    fun getWizardPermissions(): String {
      val nm = getSystemService(NotificationManager::class.java)
      val notifPerm = Build.VERSION.SDK_INT < 33 ||
        ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.POST_NOTIFICATIONS) ==
          PackageManager.PERMISSION_GRANTED
      val notif = notifPerm && nm.areNotificationsEnabled()
      val mic = ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.RECORD_AUDIO) ==
        PackageManager.PERMISSION_GRANTED
      val cam = ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.CAMERA) ==
        PackageManager.PERMISSION_GRANTED
      val pm = getSystemService(PowerManager::class.java)
      val battery = pm.isIgnoringBatteryOptimizations(packageName)
      val fullScreenIntent = Build.VERSION.SDK_INT < 34 || nm.canUseFullScreenIntent()
      return JSONObject()
        .put("notifications", notif)
        .put("mic", mic)
        .put("camera", cam)
        .put("battery", battery)
        .put("fullScreenIntent", fullScreenIntent)
        .toString()
    }

    /// Запрашивает шаг мастера разрешений: "notif", "media", "battery" или "fsi".
    @JavascriptInterface
    fun requestWizardStep(step: String) {
      runOnUiThread {
        if (!alive) return@runOnUiThread
        when (step) {
          "notif" -> {
            if (Build.VERSION.SDK_INT >= 33 &&
              ContextCompat.checkSelfPermission(this@MainActivity, Manifest.permission.POST_NOTIFICATIONS) !=
                PackageManager.PERMISSION_GRANTED
            ) {
              if (isPermanentlyDenied(Manifest.permission.POST_NOTIFICATIONS)) {
                val intent = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                  .putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
                if (!safeStartActivity(intent)) openAppSettings()
              } else {
                val perms = arrayOf(Manifest.permission.POST_NOTIFICATIONS)
                markPermissionsRequested(perms)
                ActivityCompat.requestPermissions(this@MainActivity, perms, WIZARD_NOTIF_REQUEST)
              }
            } else {
              val intent = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                .putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
              if (!safeStartActivity(intent)) openAppSettings()
            }
          }
          "media" -> {
            val missing = arrayOf(Manifest.permission.RECORD_AUDIO, Manifest.permission.CAMERA)
              .filter {
                ContextCompat.checkSelfPermission(this@MainActivity, it) !=
                  PackageManager.PERMISSION_GRANTED
              }
            if (missing.isEmpty()) return@runOnUiThread
            if (missing.any { isPermanentlyDenied(it) }) {
              openAppSettings()
            } else {
              val arr = missing.toTypedArray()
              markPermissionsRequested(arr)
              ActivityCompat.requestPermissions(this@MainActivity, arr, WIZARD_MEDIA_REQUEST)
            }
          }
          "battery" -> {
            val reqIntent = Intent(
              Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
              Uri.parse("package:$packageName")
            )
            if (!safeStartActivity(reqIntent)) {
              safeStartActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
            }
          }
          "fsi" -> {
            if (Build.VERSION.SDK_INT >= 34) {
              val intent = Intent(
                Settings.ACTION_MANAGE_APP_USE_FULL_SCREEN_INTENT,
                Uri.parse("package:$packageName")
              )
              if (!safeStartActivity(intent)) openAppSettings()
            }
          }
        }
      }
    }
  }
}
