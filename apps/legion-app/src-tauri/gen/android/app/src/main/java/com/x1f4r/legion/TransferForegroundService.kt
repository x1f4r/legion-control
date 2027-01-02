package com.x1f4r.legion

import android.Manifest
import android.app.DownloadManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Data-sync foreground service that keeps background downloads and uploads running while Legion
 * is in the background, the screen is locked, or the activity is swiped away from Recents.
 *
 * Respects Android 14+ / 15+ `dataSync` foreground service rules:
 * - Declares `foregroundServiceType="dataSync"` and starts foreground with
 *   `FOREGROUND_SERVICE_TYPE_DATA_SYNC`.
 * - Detaches from foreground state when all remaining transfers are paused so Android's 6-hour
 *   rolling `dataSync` quota stops ticking while the notification keeps Resume and Cancel buttons.
 * - Handles `onTimeout` cleanly by pausing active transfers in Rust, notifying the person, and
 *   stopping within Android's grace window.
 */
class TransferForegroundService : Service() {
  private val inForeground = AtomicBoolean(false)

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onCreate() {
    super.onCreate()
    ensureChannels(this)
    runningInstance = this
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    runningInstance = this
    ensureChannels(this)
    if (BuildConfig.DEBUG && intent?.action == ACTION_DEBUG_SIMULATE_TIMEOUT) {
      handleSystemTimeout(startId)
      return START_NOT_STICKY
    }
    val summary = latestSummary
    if (summary == null) {
      promoteMinimalAndStop(startId)
      return START_NOT_STICKY
    }
    applySummary(summary, ensureForegroundFirst = true)
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    if (runningInstance === this) {
      runningInstance = null
    }
    inForeground.set(false)
    super.onDestroy()
  }

  override fun onTimeout(startId: Int) {
    handleSystemTimeout(startId)
  }

  override fun onTimeout(startId: Int, fgsType: Int) {
    handleSystemTimeout(startId)
  }

  private fun handleSystemTimeout(startId: Int) {
    Log.w(TAG, "Android dataSync foreground service timed out; pausing active transfers")
    TransferBridge.sendEvent(JSONObject().put("event", "fgs_timeout"))
    postTimeoutNotice(this)
    inForeground.set(false)
    runCatching {
      ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
    }
    stopSelf(startId)
  }

  private fun promoteMinimalAndStop(startId: Int) {
    val placeholder = NotificationCompat.Builder(this, CHANNEL_ONGOING)
      .setSmallIcon(R.drawable.ic_notification)
      .setColor(ContextCompat.getColor(this, R.color.mark_ground))
      .setContentTitle("Legion transfers")
      .setContentText("Finishing up")
      .setSilent(true)
      .build()
    runCatching {
      ServiceCompat.startForeground(
        this,
        ONGOING_NOTIFICATION_ID,
        placeholder,
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
      )
      ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
    }
    stopSelf(startId)
  }

  internal fun applySummary(summary: JSONObject, ensureForegroundFirst: Boolean = false) {
    val activeCount = summary.optInt("activeCount", 0)
    val pausedCount = summary.optInt("pausedCount", 0)
    val cancellingCount = summary.optInt("cancellingCount", 0)
    val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager

    if (activeCount > 0 || cancellingCount > 0) {
      nm?.cancel(PAUSED_NOTIFICATION_ID)
      val notification = buildOngoingNotification(this, summary, isActive = true)
      if (!inForeground.get() || ensureForegroundFirst) {
        try {
          ServiceCompat.startForeground(
            this,
            ONGOING_NOTIFICATION_ID,
            notification,
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
          )
          inForeground.set(true)
        } catch (e: Exception) {
          if (BuildConfig.DEBUG) {
            Log.w(TAG, "startForeground(dataSync) failed: ${e.message}")
          } else {
            Log.w(TAG, "startForeground(dataSync) failed (${e.javaClass.simpleName})")
          }
          notifySafely(this, nm, ONGOING_NOTIFICATION_ID, notification)
        }
      } else {
        notifySafely(this, nm, ONGOING_NOTIFICATION_ID, notification)
      }
      return
    }

    if (pausedCount > 0) {
      // Detach/stop the dataSync foreground service cleanly so Android's 6-hour rolling quota
      // stops immediately, then show the paused notification under its own ID so Android never
      // races an ongoing FGS detach against an in-place update on ONGOING_NOTIFICATION_ID.
      val notification = buildOngoingNotification(this, summary, isActive = false)
      if (ensureForegroundFirst && !inForeground.get()) {
        runCatching {
          ServiceCompat.startForeground(
            this,
            ONGOING_NOTIFICATION_ID,
            notification,
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
          )
        }
      }
      if (inForeground.getAndSet(false) || ensureForegroundFirst) {
        runCatching {
          ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
      }
      nm?.cancel(ONGOING_NOTIFICATION_ID)
      notifySafely(this, nm, PAUSED_NOTIFICATION_ID, notification)
      stopSelf()
      return
    }

    // Queue empty.
    if (ensureForegroundFirst && !inForeground.get()) {
      nm?.cancel(PAUSED_NOTIFICATION_ID)
      promoteMinimalAndStop(0)
      return
    }
    if (inForeground.getAndSet(false)) {
      runCatching {
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
      }
    }
    nm?.cancel(ONGOING_NOTIFICATION_ID)
    nm?.cancel(PAUSED_NOTIFICATION_ID)
    stopSelf()
  }

  internal fun stopServiceCleanly() {
    val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
    if (inForeground.getAndSet(false)) {
      runCatching {
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
      }
    }
    nm?.cancel(ONGOING_NOTIFICATION_ID)
    nm?.cancel(PAUSED_NOTIFICATION_ID)
    stopSelf()
  }

  companion object {
    private const val TAG = "legion-transfers"
    private const val ACTION_DEBUG_SIMULATE_TIMEOUT = "com.x1f4r.legion.DEBUG_SIMULATE_TIMEOUT"
    const val CHANNEL_ONGOING = "legion_transfers_ongoing"
    const val CHANNEL_COMPLETE = "legion_transfers_complete"
    const val ONGOING_NOTIFICATION_ID = 4101
    private const val TIMEOUT_NOTIFICATION_ID = 4102
    private const val PAUSED_NOTIFICATION_ID = 4103
    private const val COMPLETE_NOTIFICATION_BASE = 4200
    private const val BATCH_NOTIFICATION_BASE = 40000
    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile
    private var runningInstance: TransferForegroundService? = null

    @Volatile
    private var latestSummary: JSONObject? = null

    @Volatile
    private var lastLoggedShape: String = ""

    fun ensureChannels(context: Context) {
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      if (nm.getNotificationChannel(CHANNEL_ONGOING) == null) {
        val ongoing = NotificationChannel(
          CHANNEL_ONGOING,
          "Active transfers",
          NotificationManager.IMPORTANCE_LOW,
        ).apply {
          description = "Progress and controls for ongoing Legion downloads and uploads."
          setShowBadge(false)
        }
        nm.createNotificationChannel(ongoing)
      }
      if (nm.getNotificationChannel(CHANNEL_COMPLETE) == null) {
        val complete = NotificationChannel(
          CHANNEL_COMPLETE,
          "Finished transfers",
          NotificationManager.IMPORTANCE_DEFAULT,
        ).apply {
          description = "Notifications when Legion downloads or uploads finish."
        }
        nm.createNotificationChannel(complete)
      }
    }

    fun sync(context: Context, summary: JSONObject) {
      val appCtx = context.applicationContext
      if (Looper.myLooper() == Looper.getMainLooper()) {
        syncOnMain(appCtx, summary)
        return
      }
      val latch = CountDownLatch(1)
      mainHandler.post {
        try {
          syncOnMain(appCtx, summary)
        } finally {
          latch.countDown()
        }
      }
      runCatching { latch.await(5L, TimeUnit.SECONDS) }
    }

    private fun syncOnMain(context: Context, summary: JSONObject) {
      ensureChannels(context)
      latestSummary = summary
      val activeCount = summary.optInt("activeCount", 0)
      val pausedCount = summary.optInt("pausedCount", 0)
      val cancellingCount = summary.optInt("cancellingCount", 0)
      val canPause = summary.optBoolean("canPause", false)
      val canResume = summary.optBoolean("canResume", false)
      val shape = "active=$activeCount paused=$pausedCount cancelling=$cancellingCount canPause=$canPause canResume=$canResume"
      if (shape != lastLoggedShape) {
        lastLoggedShape = shape
        if (BuildConfig.DEBUG) {
          Log.i(TAG, "Transfer notification state: $shape title=${summary.optString("title", "")}")
        } else {
          Log.i(TAG, "Transfer notification state: $shape")
        }
      }
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
      val instance = runningInstance

      if (activeCount > 0 || cancellingCount > 0) {
        nm?.cancel(PAUSED_NOTIFICATION_ID)
        if (instance != null) {
          instance.applySummary(summary, ensureForegroundFirst = false)
        } else {
          val intent = Intent(context, TransferForegroundService::class.java)
          try {
            ContextCompat.startForegroundService(context, intent)
          } catch (e: Exception) {
            if (BuildConfig.DEBUG) {
              Log.w(TAG, "Background foreground-service start disallowed: ${e.message}")
            } else {
              Log.w(TAG, "Background foreground-service start disallowed")
            }
            val fallback = buildOngoingNotification(context, summary, isActive = false)
            notifySafely(context, nm, ONGOING_NOTIFICATION_ID, fallback)
          }
        }
        return
      }

      if (pausedCount > 0) {
        if (instance != null) {
          instance.applySummary(summary, ensureForegroundFirst = false)
        } else {
          nm?.cancel(ONGOING_NOTIFICATION_ID)
          val pausedNotification = buildOngoingNotification(context, summary, isActive = false)
          notifySafely(context, nm, PAUSED_NOTIFICATION_ID, pausedNotification)
        }
        return
      }

      if (instance != null) {
        instance.stopServiceCleanly()
      } else {
        nm?.cancel(ONGOING_NOTIFICATION_ID)
        nm?.cancel(PAUSED_NOTIFICATION_ID)
      }
    }

    fun notifyComplete(context: Context, params: JSONObject) {
      ensureChannels(context)
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      val transferId = params.optString("transferId", "done")
      val direction = params.optString("direction", "download")
      val name = params.optString("name", "File")
      val localUri = params.optString("localUri", "").trim()
      // What it said when this failed before.
      cancelBatchNotification(context, transferId)

      // Decide notification tap behavior strictly on this device from the sanitized file name:
      // safe downloads always go through Intent.createChooser with device-derived MIME; refused
      // executables/installers open the Downloads folder instead of launching an installer.
      val decision = TransferPathPolicy.decideCompletedNotificationTap(direction, name, localUri)
      val tapIntent: Intent = when (decision.target) {
        TransferPathPolicy.NotificationTapTarget.OPEN_WITH_CHOOSER -> {
          val uri = Uri.parse(localUri)
          val viewIntent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, decision.mime ?: "application/octet-stream")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
          }
          Intent.createChooser(viewIntent, "Open with").apply {
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            clipData = ClipData.newRawUri("", uri)
          }
        }
        TransferPathPolicy.NotificationTapTarget.OPEN_DOWNLOADS -> {
          Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
          }
        }
        TransferPathPolicy.NotificationTapTarget.OPEN_APP -> {
          Intent(context, MainActivity::class.java).apply {
            addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
          }
        }
      }

      val requestCode = COMPLETE_NOTIFICATION_BASE + (transferId.hashCode() and 0x7FFF)
      val pending = PendingIntent.getActivity(
        context,
        requestCode,
        tapIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )

      val notification = NotificationCompat.Builder(context, CHANNEL_COMPLETE)
        .setSmallIcon(R.drawable.ic_notification)
        .setColor(ContextCompat.getColor(context, R.color.mark_ground))
        .setContentTitle(decision.title)
        .setContentText(decision.body)
        .setGroup("legion_complete_$requestCode")
        .setAutoCancel(true)
        .setContentIntent(pending)
        .build()
      notifySafely(context, nm, requestCode, notification)
    }

    /**
     * Posts the one notification a batch (a share, or several picked files) gets when its last
     * member ends, or a transfer that belongs to none when it fails. Rust writes the words;
     * tapping opens the folder in Legion when everything arrived, otherwise Legion itself, and
     * Retry sends the batch again to the same place.
     */
    fun notifyBatch(context: Context, params: JSONObject) {
      ensureChannels(context)
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      val batch = params.optString("batch", "").trim()
      val title = params.optString("title", "").trim()
      if (batch.isEmpty() || batch.length > 64 || title.isEmpty()) return
      val id = batchNotificationId(batch)
      val tap = Intent(context, MainActivity::class.java).apply {
        addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        if (params.optBoolean("openFolder", false)) {
          putExtra(MainActivity.EXTRA_OPEN_FILES_MACHINE, params.optString("machine", ""))
          putExtra(MainActivity.EXTRA_OPEN_FILES_DIR, params.optString("dir", ""))
        }
      }
      val builder = NotificationCompat.Builder(context, CHANNEL_COMPLETE)
        .setSmallIcon(R.drawable.ic_notification)
        .setColor(ContextCompat.getColor(context, R.color.mark_ground))
        .setContentTitle(title)
        .setContentText(params.optString("text", ""))
        .setAutoCancel(true)
        .setContentIntent(
          PendingIntent.getActivity(
            context,
            id,
            tap,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
          ),
        )
      if (params.optBoolean("retry", false)) {
        val retry = Intent(context, TransferActionReceiver::class.java).apply {
          action = TransferActionReceiver.ACTION_RETRY_BATCH
          putExtra(TransferActionReceiver.EXTRA_BATCH, batch)
        }
        builder.addAction(
          0,
          "Try again",
          PendingIntent.getBroadcast(
            context,
            id,
            retry,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
          ),
        )
      }
      notifySafely(context, nm, id, builder.build())
    }

    /** Removes batch [batch]'s notification (its Retry was pressed). */
    fun cancelBatchNotification(context: Context, batch: String) {
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      runCatching { nm.cancel(batchNotificationId(batch)) }
    }

    /** Batch [batch]'s Retry reached nobody, as Legion was not running. */
    fun askToOpenForBatch(context: Context, batch: String) =
      askToOpen(context, "Open Legion to go on.", batchNotificationId(batch))

    /** Pause, Resume or Cancel reached nobody, as Legion was not running. */
    fun askToOpenForTransfers(context: Context, toCancel: Boolean) = askToOpen(
      context,
      if (toCancel) "Open Legion to cancel." else "Open Legion to go on.",
      ONGOING_NOTIFICATION_ID,
      PAUSED_NOTIFICATION_ID,
    )

    /**
     * Shows notifications [ids] again with [text] and without their buttons. A tap on one opens
     * Legion, which a button's receiver may not do.
     */
    private fun askToOpen(context: Context, text: String, vararg ids: Int) {
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      for (shown in nm.activeNotifications) {
        if (shown.id !in ids) continue
        val notification = Notification.Builder.recoverBuilder(context, shown.notification)
          .setContentText(text)
          .setOnlyAlertOnce(true)
          .build()
        // The builder keeps the old buttons when it is given none.
        notification.actions = null
        notifySafely(context, nm, shown.id, notification)
      }
    }

    /** Legion is on screen again, where its transfers go on. */
    fun cancelTimeoutNotice(context: Context) {
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
      nm?.cancel(TIMEOUT_NOTIFICATION_ID)
    }

    private fun batchNotificationId(batch: String): Int =
      BATCH_NOTIFICATION_BASE + (batch.hashCode() and 0x7FFF)

    private fun postTimeoutNotice(context: Context) {
      ensureChannels(context)
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        ?: return
      val openApp = PendingIntent.getActivity(
        context,
        TIMEOUT_NOTIFICATION_ID,
        Intent(context, MainActivity::class.java).apply {
          addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        },
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )
      val notification = NotificationCompat.Builder(context, CHANNEL_COMPLETE)
        .setSmallIcon(R.drawable.ic_notification)
        .setColor(ContextCompat.getColor(context, R.color.mark_ground))
        .setContentTitle("Transfers paused by Android")
        .setContentText("Background transfer time limit reached. Open Legion to go on.")
        .setAutoCancel(true)
        .setContentIntent(openApp)
        .build()
      notifySafely(context, nm, TIMEOUT_NOTIFICATION_ID, notification)
    }

    private fun buildOngoingNotification(
      context: Context,
      summary: JSONObject,
      isActive: Boolean,
    ): Notification {
      val title = summary.optString("title", "Legion transfers")
      val detail = summary.optString("detail", "")
      val bytesDone = summary.optLong("bytesDone", 0L).coerceAtLeast(0L)
      val bytesTotal = summary.optLong("bytesTotal", 0L).coerceAtLeast(0L)
      val indeterminate = summary.optBoolean("indeterminate", true)
      val canPause = summary.optBoolean("canPause", false)
      val canResume = summary.optBoolean("canResume", false)
      val primaryId = summary.optString("primaryTransferId", "")

      val openApp = PendingIntent.getActivity(
        context,
        ONGOING_NOTIFICATION_ID,
        Intent(context, MainActivity::class.java).apply {
          addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        },
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )

      val builder = NotificationCompat.Builder(context, CHANNEL_ONGOING)
        .setSmallIcon(R.drawable.ic_notification)
        .setColor(ContextCompat.getColor(context, R.color.mark_ground))
        .setContentTitle(title)
        .setContentText(detail)
        .setOnlyAlertOnce(true)
        .setSilent(true)
        .setOngoing(isActive)
        .setContentIntent(openApp)
        .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)

      if (indeterminate || bytesTotal <= 0L) {
        builder.setProgress(0, 0, isActive)
      } else {
        val pct = ((bytesDone.toDouble() / bytesTotal.toDouble()) * 1000.0)
          .toInt()
          .coerceIn(0, 1000)
        builder.setProgress(1000, pct, false)
      }

      val activeCount = summary.optInt("activeCount", 0)
      val pausedCount = summary.optInt("pausedCount", 0)
      if (canPause) {
        builder.addAction(
          0,
          "Pause",
          actionPendingIntent(context, TransferActionReceiver.ACTION_PAUSE, primaryId, 1),
        )
      } else if (canResume) {
        builder.addAction(
          0,
          "Resume",
          actionPendingIntent(context, TransferActionReceiver.ACTION_RESUME, primaryId, 2),
        )
      }
      if (activeCount > 0 || pausedCount > 0) {
        builder.addAction(
          0,
          "Cancel",
          actionPendingIntent(context, TransferActionReceiver.ACTION_CANCEL, primaryId, 3),
        )
      }

      return builder.build()
    }

    private fun actionPendingIntent(
      context: Context,
      action: String,
      transferId: String,
      requestCode: Int,
    ): PendingIntent {
      val intent = Intent(context, TransferActionReceiver::class.java).apply {
        this.action = action
        putExtra(TransferActionReceiver.EXTRA_TRANSFER_ID, transferId)
      }
      return PendingIntent.getBroadcast(
        context,
        requestCode,
        intent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )
    }

    private fun notifySafely(
      context: Context,
      nm: NotificationManager?,
      id: Int,
      notification: Notification,
    ) {
      if (nm == null) return
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        val granted = ContextCompat.checkSelfPermission(
          context,
          Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) return
      }
      runCatching { nm.notify(id, notification) }
    }
  }
}
