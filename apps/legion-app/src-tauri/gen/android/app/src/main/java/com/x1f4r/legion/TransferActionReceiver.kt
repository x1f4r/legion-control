package com.x1f4r.legion

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import org.json.JSONObject

/**
 * Non-exported receiver for Pause, Resume, and Cancel action buttons on the transfer notification,
 * and Retry on a batch's notification.
 */
class TransferActionReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    if (intent.action == ACTION_RETRY_BATCH) {
      val batch = intent.getStringExtra(EXTRA_BATCH).orEmpty()
      if (batch.isEmpty()) return
      val event = JSONObject().apply {
        put("event", "notification_action")
        put("action", "retry_batch")
        put("batch", batch)
      }
      if (TransferBridge.sendEvent(event)) {
        TransferForegroundService.cancelBatchNotification(context, batch)
      } else {
        TransferBridge.keepForStart(context, event)
        TransferForegroundService.askToOpenForBatch(context, batch)
      }
      return
    }
    val actionName = when (intent.action) {
      ACTION_PAUSE -> "pause"
      ACTION_RESUME -> "resume"
      ACTION_CANCEL -> "cancel"
      else -> return
    }
    val transferId = intent.getStringExtra(EXTRA_TRANSFER_ID).orEmpty()
    val event = JSONObject().apply {
      put("event", "notification_action")
      put("action", actionName)
      if (transferId.isNotEmpty()) {
        put("transferId", transferId)
      }
    }
    if (!TransferBridge.sendEvent(event)) {
      // Without Legion running nothing moves, and opening it is for things to go on.
      if (actionName != "pause") {
        TransferBridge.keepForStart(context, event)
      }
      TransferForegroundService.askToOpenForTransfers(context, toCancel = actionName == "cancel")
    }
  }

  companion object {
    const val ACTION_PAUSE = "com.x1f4r.legion.TRANSFER_PAUSE"
    const val ACTION_RESUME = "com.x1f4r.legion.TRANSFER_RESUME"
    const val ACTION_CANCEL = "com.x1f4r.legion.TRANSFER_CANCEL"
    const val EXTRA_TRANSFER_ID = "transfer_id"
    const val ACTION_RETRY_BATCH = "com.x1f4r.legion.TRANSFER_RETRY_BATCH"
    const val EXTRA_BATCH = "batch"
  }
}
