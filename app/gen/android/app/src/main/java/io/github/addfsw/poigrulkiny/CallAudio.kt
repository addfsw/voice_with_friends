package io.github.addfsw.poigrulkiny

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat

/// Звук на время звонка: режим «разговор» (в нём телефон включает
/// эхоподавление для микрофона, см. client/src/aaudio.rs) и куда идёт голос
/// собеседников.
///
/// Куда — выбирает человек в настройках:
/// - `auto` — в гарнитуру или наушники, если подключены, иначе в громкий
///   динамик (как громкая связь: телефон можно не держать у уха);
/// - `speaker` — всегда громкий динамик;
/// - `earpiece` — динамик у уха, как в обычном звонке. Тогда, как в
///   обычном звонке, экран гаснет, когда телефон поднесли к уху (датчик
///   приближения), чтобы щека не нажимала кнопки.
class CallAudio(context: Context) {
  private val appContext = context.applicationContext
  private val audio = appContext.getSystemService(AudioManager::class.java)
  private val proximity: PowerManager.WakeLock? =
    appContext.getSystemService(PowerManager::class.java)
      ?.takeIf { it.isWakeLockLevelSupported(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK) }
      ?.newWakeLock(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK, "poigrulkiny:proximity")
      ?.apply { setReferenceCounted(false) }
  private val handler = Handler(Looper.getMainLooper())
  private var active = false
  private var route = "auto"
  private var scoStarted = false
  private var scoReceiverRegistered = false

  private val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
    if (change == AudioManager.AUDIOFOCUS_GAIN) reapply()
  }

  private val focusRequest: AudioFocusRequest = AudioFocusRequest.Builder(
    AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE
  )
    .setAudioAttributes(
      AudioAttributes.Builder()
        .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
        .build()
    )
    .setOnAudioFocusChangeListener(focusListener, handler)
    .build()

  /// Подключили или отключили наушники — выбираем заново.
  private val devices = object : AudioDeviceCallback() {
    override fun onAudioDevicesAdded(added: Array<out AudioDeviceInfo>) = reapply()
    override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) = reapply()
  }

  @Suppress("DEPRECATION")
  private val scoReceiver = object : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
      if (intent.action != AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED) return
      val state = intent.getIntExtra(
        AudioManager.EXTRA_SCO_AUDIO_STATE,
        AudioManager.SCO_AUDIO_STATE_ERROR
      )
      when (state) {
        AudioManager.SCO_AUDIO_STATE_CONNECTED -> {
          scoStarted = true
          if (active) audio.isBluetoothScoOn = true
        }
        AudioManager.SCO_AUDIO_STATE_DISCONNECTED,
        AudioManager.SCO_AUDIO_STATE_ERROR -> {
          scoStarted = false
          audio.isBluetoothScoOn = false
        }
      }
    }
  }

  fun start() {
    if (active) return
    active = true
    audio.requestAudioFocus(focusRequest)
    audio.mode = AudioManager.MODE_IN_COMMUNICATION
    audio.registerAudioDeviceCallback(devices, handler)
    if (Build.VERSION.SDK_INT < 31 && !scoReceiverRegistered) {
      @Suppress("DEPRECATION")
      ContextCompat.registerReceiver(
        appContext,
        scoReceiver,
        IntentFilter(AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED),
        ContextCompat.RECEIVER_EXPORTED
      )
      scoReceiverRegistered = true
    }
    apply()
  }

  fun stop() {
    if (!active) return
    active = false
    if (scoReceiverRegistered) {
      try {
        appContext.unregisterReceiver(scoReceiver)
      } catch (_: IllegalArgumentException) {}
      scoReceiverRegistered = false
    }
    audio.unregisterAudioDeviceCallback(devices)
    setProximity(false)
    if (Build.VERSION.SDK_INT >= 31) {
      audio.clearCommunicationDevice()
    } else {
      @Suppress("DEPRECATION")
      audio.isSpeakerphoneOn = false
      stopSco()
    }
    audio.mode = AudioManager.MODE_NORMAL
    audio.abandonAudioFocusRequest(focusRequest)
  }

  fun setRoute(value: String) {
    route = value
    if (active) apply()
  }

  private fun reapply() {
    if (active) apply()
  }

  private fun apply() {
    val usingEarpiece = if (Build.VERSION.SDK_INT >= 31) applyModern() else applyLegacy()
    setProximity(usingEarpiece)
  }

  /// Гасить экран у уха — только пока звук идёт в динамик у уха.
  private fun setProximity(on: Boolean) {
    val lock = proximity ?: return
    if (on && !lock.isHeld) {
      // С запасом на самый долгий разговор: снимается при выходе из комнаты.
      lock.acquire(12 * 60 * 60 * 1000L)
    } else if (!on && lock.isHeld) {
      // Экран включится, когда телефон уберут от уха.
      lock.release(PowerManager.RELEASE_FLAG_WAIT_FOR_NO_PROXIMITY)
    }
  }

  @RequiresApi(31)
  private fun applyModern(): Boolean {
    val available = audio.availableCommunicationDevices
    // Первое доступное устройство из `types` (в порядке предпочтения).
    fun find(vararg types: Int): AudioDeviceInfo? {
      for (type in types) {
        available.firstOrNull { it.type == type }?.let { return it }
      }
      return null
    }
    val speaker = find(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER)
    val target = when (route) {
      "speaker" -> speaker
      "earpiece" -> find(AudioDeviceInfo.TYPE_BUILTIN_EARPIECE)
      else -> find(*HEADSETS) ?: speaker
    }
    if (target == null) {
      audio.clearCommunicationDevice()
      return false
    }
    if (audio.communicationDevice?.id == target.id) {
      return target.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE
    }
    val ok = audio.setCommunicationDevice(target)
    if (ok) {
      return target.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE
    }
    if (speaker != null && target.id != speaker.id) {
      if (audio.communicationDevice?.id != speaker.id) {
        audio.setCommunicationDevice(speaker)
      }
      return false
    }
    return audio.communicationDevice?.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE
  }

  @Suppress("DEPRECATION")
  private fun applyLegacy(): Boolean {
    val outputs = audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
    val wired = outputs.any { it.type in WIRED }
    val bluetooth = outputs.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }
    val hasEarpiece = outputs.any { it.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE }
    return when {
      route == "speaker" -> {
        stopSco()
        audio.isSpeakerphoneOn = true
        false
      }
      route == "earpiece" -> {
        stopSco()
        audio.isSpeakerphoneOn = false
        hasEarpiece
      }
      // Проводные наушники система выбирает сама, когда громкая связь выключена.
      wired -> {
        stopSco()
        audio.isSpeakerphoneOn = false
        false
      }
      bluetooth -> {
        audio.isSpeakerphoneOn = false
        if (!scoStarted) {
          scoStarted = true
          audio.startBluetoothSco()
          audio.isBluetoothScoOn = true
        }
        false
      }
      else -> {
        stopSco()
        audio.isSpeakerphoneOn = true
        false
      }
    }
  }

  @Suppress("DEPRECATION")
  private fun stopSco() {
    if (!scoStarted) return
    scoStarted = false
    audio.isBluetoothScoOn = false
    audio.stopBluetoothSco()
  }

  private companion object {
    val WIRED = intArrayOf(
      AudioDeviceInfo.TYPE_WIRED_HEADSET,
      AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
      AudioDeviceInfo.TYPE_USB_HEADSET,
      AudioDeviceInfo.TYPE_USB_DEVICE,
    ).toList()

    /// В порядке предпочтения: беспроводная гарнитура, затем проводная.
    val HEADSETS = intArrayOf(
      AudioDeviceInfo.TYPE_BLE_HEADSET,
      AudioDeviceInfo.TYPE_HEARING_AID,
      AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
      AudioDeviceInfo.TYPE_WIRED_HEADSET,
      AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
      AudioDeviceInfo.TYPE_USB_HEADSET,
      AudioDeviceInfo.TYPE_USB_DEVICE,
    )
  }
}
