package io.github.addfsw.poigrulkiny

import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.media.AudioAttributes
import android.media.Ringtone
import android.media.RingtoneManager
import android.os.Build
import android.os.Bundle
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.view.Gravity
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import org.json.JSONObject

/// Полноэкранный экран входящего звонка поверх блокировки (для телефона мамы).
class IncomingCallActivity : AppCompatActivity() {
  companion object {
    const val EXTRA_CHANNEL_ID = "channel_id"
    const val EXTRA_CHANNEL_NAME = "channel_name"
    const val EXTRA_CALL_ID = "call_id"
    const val EXTRA_CALLER_NAME = "caller_name"
    const val EXTRA_VIDEO = "video"
  }

  private var callId: Long = 0L
  private var channelId: String = ""
  private var video: Boolean = true
  private var ringtone: Ringtone? = null
  private var vibrator: Vibrator? = null

  private val cancelReceiver = object : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
      val cancelledId = intent.getLongExtra(PresenceService.EXTRA_CALL_ID, 0L)
      if (cancelledId == 0L || cancelledId == callId) {
        finishAndRemoveTask()
      }
    }
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    if (Build.VERSION.SDK_INT >= 27) {
      setShowWhenLocked(true)
      setTurnScreenOn(true)
    }

    channelId = intent.getStringExtra(EXTRA_CHANNEL_ID).orEmpty()
    val channelName = intent.getStringExtra(EXTRA_CHANNEL_NAME).orEmpty()
    callId = intent.getLongExtra(EXTRA_CALL_ID, 0L)
    val callerName = intent.getStringExtra(EXTRA_CALLER_NAME).orEmpty().ifBlank { channelName }
    video = intent.getBooleanExtra(EXTRA_VIDEO, true)

    buildUi(callerName, video)

    ContextCompat.registerReceiver(
      this,
      cancelReceiver,
      IntentFilter(PresenceService.ACTION_CANCEL_INCOMING_CALL),
      ContextCompat.RECEIVER_NOT_EXPORTED
    )
    startRingAndVibration()
  }

  private fun buildUi(callerName: String, video: Boolean) {
    val root = LinearLayout(this).apply {
      orientation = LinearLayout.VERTICAL
      gravity = Gravity.CENTER_HORIZONTAL
      setBackgroundColor(Color.rgb(15, 17, 21))
      setPadding(64, 140, 64, 96)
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
      layoutParams = LinearLayout.LayoutParams(240, 240).apply {
        gravity = Gravity.CENTER_HORIZONTAL
        bottomMargin = 40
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
      setPadding(0, 16, 0, 0)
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

    val declineBtn = Button(this).apply {
      text = "Отклонить"
      setTextColor(Color.WHITE)
      textSize = 16f
      typeface = Typeface.DEFAULT_BOLD
      isAllCaps = false
      background = GradientDrawable().apply {
        cornerRadius = 36f
        setColor(Color.rgb(229, 72, 77))
      }
      layoutParams = LinearLayout.LayoutParams(0, 148, 1f).apply { marginEnd = 20 }
      setOnClickListener { sendAction("decline_call", unlock = false) }
    }

    val answerBtn = Button(this).apply {
      text = "Ответить"
      setTextColor(Color.rgb(8, 18, 12))
      textSize = 16f
      typeface = Typeface.DEFAULT_BOLD
      isAllCaps = false
      background = GradientDrawable().apply {
        cornerRadius = 36f
        setColor(Color.rgb(61, 220, 132))
      }
      layoutParams = LinearLayout.LayoutParams(0, 148, 1f).apply { marginStart = 20 }
      setOnClickListener { sendAction("answer_call", unlock = true) }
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
  }

  private fun sendAction(kind: String, unlock: Boolean) {
    stopRingAndVibration()
    PresenceService.cancelRingNotification(this)

    val launchMain = {
      val json = JSONObject()
        .put("kind", kind)
        .put("channelId", channelId)
        .put("callId", callId)
        .put("video", video)
        .toString()
      startActivity(
        Intent(this, MainActivity::class.java)
          .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
          .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, json)
      )
      finishAndRemoveTask()
    }

    if (unlock && Build.VERSION.SDK_INT >= 26) {
      val kg = getSystemService(KeyguardManager::class.java)
      if (kg.isKeyguardLocked) {
        kg.requestDismissKeyguard(this, object : KeyguardManager.KeyguardDismissCallback() {
          override fun onDismissSucceeded() = launchMain()
          override fun onDismissCancelled() = finishAndRemoveTask()
          override fun onDismissError() = launchMain()
        })
        return
      }
    }
    launchMain()
  }

  private fun startRingAndVibration() {
    try {
      val uri = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE)
      ringtone = RingtoneManager.getRingtone(this, uri)?.apply {
        audioAttributes = AudioAttributes.Builder()
          .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
          .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
          .build()
        if (Build.VERSION.SDK_INT >= 28) isLooping = true
        play()
      }
    } catch (_: Exception) {}

    try {
      vibrator = if (Build.VERSION.SDK_INT >= 31) {
        getSystemService(VibratorManager::class.java).defaultVibrator
      } else {
        @Suppress("DEPRECATION")
        getSystemService(Vibrator::class.java)
      }
      val pattern = longArrayOf(0, 600, 900)
      if (Build.VERSION.SDK_INT >= 26) {
        vibrator?.vibrate(VibrationEffect.createWaveform(pattern, 0))
      } else {
        @Suppress("DEPRECATION")
        vibrator?.vibrate(pattern, 0)
      }
    } catch (_: Exception) {}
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
    stopRingAndVibration()
    try {
      unregisterReceiver(cancelReceiver)
    } catch (_: Exception) {}
    super.onDestroy()
  }
}
