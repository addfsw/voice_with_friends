package io.github.addfsw.poigrulkiny

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import org.json.JSONObject

/// Уведомление о сообщениях чата, пока программа свёрнута: одно на комнату и
/// по одному на каждый личный чат, как в мессенджерах.
class ChatNotifier private constructor(context: Context) {
  companion object {
    private const val CHANNEL = "chat"
    private const val NOTIFICATION_ID = 2
    private const val CHANNEL_NOTIF_ID = 100
    /// Сколько последних сообщений видно в уведомлении.
    private const val KEEP = 8

    @Volatile private var instance: ChatNotifier? = null

    @JvmStatic
    @Synchronized
    fun get(context: Context): ChatNotifier =
      instance ?: ChatNotifier(context.applicationContext).also { instance = it }
  }

  private class Message(val name: String, val text: String, val timeMs: Long)

  private val context: Context = context.applicationContext
  private val manager = this.context.getSystemService(NotificationManager::class.java)
  private val unread = ArrayDeque<Message>()
  private val channelUnread = HashMap<String, ArrayDeque<Message>>()
  private val channelTags = HashSet<String>()

  init {
    manager.createNotificationChannel(
      NotificationChannel(CHANNEL, "Сообщения чата", NotificationManager.IMPORTANCE_DEFAULT)
    )
  }

  @Synchronized
  fun show(room: String, name: String, text: String, timeMs: Long) {
    if (!manager.areNotificationsEnabled()) return
    unread.addLast(Message(name, text, timeMs))
    while (unread.size > KEEP) unread.removeFirst()

    val style = NotificationCompat.MessagingStyle(Person.Builder().setName("Вы").build())
      .setConversationTitle(room.ifBlank { "Чат комнаты" })
      .setGroupConversation(true)
    for (m in unread) {
      style.addMessage(m.text, m.timeMs, Person.Builder().setName(m.name).build())
    }
    val openIntent = MainActivity.withInternalToken(
      context,
      Intent(context, MainActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
        .putExtra(MainActivity.EXTRA_OPEN_CHAT, true)
    )
    val open = PendingIntent.getActivity(
      context,
      NOTIFICATION_ID,
      openIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )
    val notification = NotificationCompat.Builder(context, CHANNEL)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(0xFF7C6CFF.toInt())
      .setStyle(style)
      .setContentIntent(open)
      .setAutoCancel(true)
      .setOnlyAlertOnce(true)
      .setCategory(NotificationCompat.CATEGORY_MESSAGE)
      .build()
    manager.notify(NOTIFICATION_ID, notification)
  }

  /// Уведомление о новом сообщении из приватного канала в фоне.
  @Synchronized
  fun showChannel(
    channelId: String,
    channelName: String,
    senderName: String,
    text: String,
    timeMs: Long
  ) {
    if (!manager.areNotificationsEnabled()) return
    val list = channelUnread.getOrPut(channelId) { ArrayDeque() }
    list.addLast(Message(senderName, text, timeMs))
    while (list.size > KEEP) list.removeFirst()

    val style = NotificationCompat.MessagingStyle(Person.Builder().setName("Вы").build())
      .setConversationTitle(channelName.ifBlank { senderName.ifBlank { "Чат" } })
      .setGroupConversation(false)
    for (m in list) {
      style.addMessage(m.text, m.timeMs, Person.Builder().setName(m.name).build())
    }

    val actionJson = JSONObject()
      .put("kind", "open_channel")
      .put("channelId", channelId)
      .toString()
    val openIntent = MainActivity.withInternalToken(
      context,
      Intent(context, MainActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
        .putExtra(MainActivity.EXTRA_CHANNEL_ACTION, actionJson)
    )
    val open = PendingIntent.getActivity(
      context,
      channelId.hashCode(),
      openIntent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )
    val notification = NotificationCompat.Builder(context, CHANNEL)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(0xFF7C6CFF.toInt())
      .setStyle(style)
      .setContentIntent(open)
      .setAutoCancel(true)
      .setCategory(NotificationCompat.CATEGORY_MESSAGE)
      .build()
    channelTags.add(channelId)
    manager.notify(channelId, CHANNEL_NOTIF_ID, notification)
  }

  /// Программу открыли или вышли из комнаты: сообщения прочитаны.
  @Synchronized
  fun clear() {
    unread.clear()
    channelUnread.clear()
    manager.cancel(NOTIFICATION_ID)
    try {
      for (sbn in manager.activeNotifications) {
        if (sbn.id == NOTIFICATION_ID || sbn.id == CHANNEL_NOTIF_ID) {
          manager.cancel(sbn.tag, sbn.id)
        }
      }
    } catch (_: Exception) {
      // На отдельных прошивках чтение activeNotifications может бросить исключение.
    }
    for (tag in channelTags) {
      manager.cancel(tag, CHANNEL_NOTIF_ID)
    }
    channelTags.clear()
  }
}
