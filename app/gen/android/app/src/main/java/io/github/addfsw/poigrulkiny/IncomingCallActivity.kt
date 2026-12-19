package io.github.addfsw.poigrulkiny

import android.app.KeyguardManager
import android.app.NotificationManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.Ringtone
import android.media.RingtoneManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.VibrationAttributes
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.util.Log
import android.view.Gravity
import android.view.WindowManager
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.enableEdgeToEdge
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject

/// Полноэкранный экран входящего звонка поверх блокировки.
class IncomingCallActivity : AppCompatActivity() {
  companion object {
    const val EXTRA_CHANNEL_ID = "channel_id"
    const val EXTRA_CHANNEL_NAME = "channel_name"
    const val EXTRA_CALL_ID = "call_id"
    const val EXTRA_CALLER_NAME = "caller_name"
    const val EXTRA_VIDEO = "video"
    private const val AUTO_DISMISS_MS = 90_000L
  }

  private var callId: Long = 0L
  private var channelId: String = ""
  private var video: Boolean = true
  private var ringtone: Ringtone? = null
  private var vibrator: Vibrator? = null
  private val timeoutHandler = Handler(Looper.getMainLooper())
  private val timeoutRunnable = Runnable {
    stopRingAndVibration()
    PresenceService.cancelRingNotification(this)
    finishAndRemoveTask()
  }

  private val cancelReceiver = object : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
      val cancelledId = intent.getLongExtra(PresenceService.EXTRA_CALL_ID, 0L)
      if (cancelledId == 0L || cancelledId == callId) {
        finishAndRemoveTask()
      }
    }
  }

  private fun dp(value: Int): Int = (value * resources.displayMetrics.density + 0.5f).toInt()
  private fun dpf(value: Float): Float = value * resources.displayMetrics.density

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    setShowWhenLocked(true)
    setTurnScreenOn(true)
    window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

    applyIntent(intent)

    ContextCompat.registerReceiver(
      this,
      cancelReceiver,
      IntentFilter(PresenceService.ACTION_CANCEL_INCOMING_CALL),
      ContextCompat.RECEIVER_NOT_EXPORTED
    )
    if (callId != 0L && PresenceService.activeRingCallId != callId) {
      finishAndRemoveTask()
      return
    }
    startRingAndVibration()
    resetTimeout()
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    stopRingAndVibration()
    applyIntent(intent)
    if (callId != 0L && PresenceService.activeRingCallId != callId) {
      finishAndRemoveTask()
      return
    }
    startRingAndVibration()
    resetTimeout()
  }

  private fun applyIntent(src: Intent) {
    channelId = src.getStringExtra(EXTRA_CHANNEL_ID).orEmpty()
    val channelName = src.getStringExtra(EXTRA_CHANNEL_NAME).orEmpty()
    callId = src.getLongExtra(EXTRA_CALL_ID, 0L)
    val callerName = src.getStringExtra(EXTRA_CALLER_NAME).orEmpty().ifBlank { channelName }
    video = src.getBooleanExtra(EXTRA_VIDEO, true)
    buildUi(callerName, video)
  }

  private fun resetTimeout() {
    timeoutHandler.removeCallbacks(timeoutRunnable)
    timeoutHandler.postDelayed(timeoutRunnable, AUTO_DISMISS_MS)
  }

  private fun buildUi(callerName: String, video: Boolean) {
    val baseH = dp(24)
    val baseTop = dp(48)
    val baseBottom = dp(32)
    val root = LinearLayout(this).apply {
      orientation = LinearLayout.VERTICAL
      gravity = Gravity.CENTER_HORIZONTAL
      setBackgroundColor(Color.rgb(15, 17, 21))
      setPadding(baseH, baseTop, baseH, baseBottom)
    }
    ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
      )
      view.setPadding(
        baseH + bars.left,
        baseTop + bars.top,
        baseH + bars.right,
        baseBottom + bars.bottom
      )
      insets
    }

    val badge = TextView(this).apply {
      text = if (video) "Входящий видеозвонок" else "Входящий звонок"
      setTextColor(Color.rgb(180, 186, 200))
      textSize = 15f
      gravity = Gravity.CENTER
    }

    val spacerTop = LinearLayout(this).apply {
      layoutParams = LinearLayout.LayoutParams(1, 0, 1f)
    }

    val initial = (callerName.trim().firstOrNull() ?: 'П').uppercaseChar().toString()
    val avatarSize = dp(96)
    val avatar = TextView(this).apply {
      text = initial
      setTextColor(Color.WHITE)
      textSize = 42f
      typeface = Typeface.DEFAULT_BOLD
      gravity = Gravity.CENTER
      background = GradientDrawable().apply {
        shape = GradientDrawable.OVAL
        setColor(Color.rgb(124, 108, 255))
      }
      layoutParams = LinearLayout.LayoutParams(avatarSize, avatarSize).apply {
        gravity = Gravity.CENTER_HORIZONTAL
        bottomMargin = dp(16)
      }
    }

    val nameView = TextView(this).apply {
      text = callerName.ifBlank { "Поигрулькины" }
      setTextColor(Color.WHITE)
      textSize = 30f
      typeface = Typeface.DEFAULT_BOLD
      gravity = Gravity.CENTER
    }

    val hintView = TextView(this).apply {
      text = if (video) "При ответе сразу включатся камера и микрофон" else "Нажмите зелёную кнопку, чтобы ответить"
      setTextColor(Color.rgb(154, 160, 173))
      textSize = 14f
      gravity = Gravity.CENTER
      setPadding(0, dp(8), 0, 0)
    }

    val spacerBottom = LinearLayout(this).apply {
      layoutParams = LinearLayout.LayoutParams(1, 0, 1.2f)
    }

    val buttons = LinearLayout(this).apply {
      orientation = LinearLayout.HORIZONTAL
      layoutParams = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT
      )
    }

    val btnHeight = dp(56)
    val btnRadius = dpf(18f)
    val btnGap = dp(8)

    val declineBtn = Button(this).apply {
      text = "Отклонить"
      setTextColor(Color.WHITE)
      textSize = 16f
      typeface = Typeface.DEFAULT_BOLD
      isAllCaps = false
      background = GradientDrawable().apply {
        cornerRadius = btnRadius
        setColor(Color.rgb(229, 72, 77))
      }
      layoutParams = LinearLayout.LayoutParams(0, btnHeight, 1f).apply { marginEnd = btnGap }
      setOnClickListener { declineCall() }
    }

    val answerBtn = Button(this).apply {
      text = "Ответить"
      setTextColor(Color.rgb(8, 18, 12))
      textSize = 16f
      typeface = Typeface.DEFAULT_BOLD
      isAllCaps = false
      background = GradientDrawable().apply {
        cornerRadius = btnRadius
        setColor(Color.rgb(61, 220, 132))
      }
      layoutParams = LinearLayout.LayoutParams(0, btnHeight, 1f).apply { marginStart = btnGap }
      setOnClickListener { answerCall() }
    }

    buttons.addView(declineBtn)
    buttons.addView(answerBtn)

    root.addView(badge)
    root.addView(spacerTop)
    root.addView(avatar)
    root.addView(nameView)
    root.addView(hintView)
    root.addView(spacerBottom)
    root.addView(buttons)
    setContentView(root)
    ViewCompat.requestApplyInsets(root)
  }

  private fun declineCall() {
    timeoutHandler.removeCallbacks(timeoutRunnable)
    stopRingAndVibration()
    PresenceService.cancelRingNotification(this)
    val declineIntent = Intent(this, PresenceService::class.java)
      .setAction(PresenceService.ACTION_DECLINE_CALL)
      .putExtra(PresenceService.EXTRA_CHANNEL_ID, channelId)
      .putExtra(PresenceService.EXTRA_CALL_ID, callId)
    try {
      ContextCompat.startForegroundService(this, declineIntent)
    } catch (e: Exception) {
      Log.w("IncomingCallActivity", "Не удалось передать отклонение в сервис", e)
    }
    finishAndRemoveTask()
  }

  private fun finishAndAnswer() {
    timeoutHandler.removeCallbacks(timeoutRunnable)
    stopRingAndVibration()
    PresenceService.cancelRingNotification(this)
    val json = JSONObject()
      .put("kind", "answer_call")
      .put("channelId", channelId)
      .put("callId", callId)
      .put("video", video)
      .toString()
    val mainIntent = MainActivity.withInternalToken(
      this,
      Intent(this, MainActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, json)
    )
    startActivity(mainIntent)
    finishAndRemoveTask()
  }

  private fun answerCall() {
    val kg = getSystemService(KeyguardManager::class.java)
    if (kg.isKeyguardLocked) {
      kg.requestDismissKeyguard(this, object : KeyguardManager.KeyguardDismissCallback() {
        override fun onDismissSucceeded() = finishAndAnswer()
        override fun onDismissCancelled() {
          // Пользователь отменил разблокировку — оставляем экран звонка открытым.
        }
        override fun onDismissError() = finishAndAnswer()
      })
      return
    }
    finishAndAnswer()
  }

  private fun startRingAndVibration() {
    val nm = getSystemService(NotificationManager::class.java)
    val am = getSystemService(AudioManager::class.java)
    val dnd = nm.currentInterruptionFilter
    val allowSound = am.ringerMode == AudioManager.RINGER_MODE_NORMAL &&
      (dnd == NotificationManager.INTERRUPTION_FILTER_ALL ||
        dnd == NotificationManager.INTERRUPTION_FILTER_UNKNOWN)
    val allowVibrate = am.ringerMode != AudioManager.RINGER_MODE_SILENT &&
      (dnd == NotificationManager.INTERRUPTION_FILTER_ALL ||
        dnd == NotificationManager.INTERRUPTION_FILTER_UNKNOWN ||
        dnd == NotificationManager.INTERRUPTION_FILTER_PRIORITY)

    if (allowSound) {
      try {
        val uri = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE)
        ringtone = RingtoneManager.getRingtone(this, uri)?.apply {
          audioAttributes = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
            .build()
          isLooping = true
          play()
        }
      } catch (_: Exception) {}
    }

    if (allowVibrate) {
      try {
        vibrator = if (Build.VERSION.SDK_INT >= 31) {
          getSystemService(VibratorManager::class.java).defaultVibrator
        } else {
          @Suppress("DEPRECATION")
          getSystemService(Vibrator::class.java)
        }
        val effect = VibrationEffect.createWaveform(longArrayOf(0, 600, 900), 0)
        if (Build.VERSION.SDK_INT >= 33) {
          val attrs = VibrationAttributes.Builder()
            .setUsage(VibrationAttributes.USAGE_RINGTONE)
            .build()
          vibrator?.vibrate(effect, attrs)
        } else {
          @Suppress("DEPRECATION")
          val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
            .build()
          @Suppress("DEPRECATION")
          vibrator?.vibrate(effect, attrs)
        }
      } catch (_: Exception) {}
    }
  }

  private fun stopRingAndVibration() {
    try {
      ringtone?.stop()
    } catch (_: Exception) {}
    ringtone = null
    try {
      vibrator?.cancel()
    } catch (_: Exception) {}
    vibrator = null
  }

  override fun onDestroy() {
    timeoutHandler.removeCallbacks(timeoutRunnable)
    stopRingAndVibration()
    try {
      unregisterReceiver(cancelReceiver)
    } catch (_: Exception) {}
    super.onDestroy()
  }
}
