package com.x1f4r.legion

import android.app.Activity
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

@InvokeArg
class ConnectAudioBridgeArgs {
  var socketPath: String? = null
  var token: String? = null
}

/** Connects the process-scoped [AudioBridge] of background music to Rust's private `LocalSocket`. */
@TauriPlugin
class AudioPlugin(private val activity: Activity) : Plugin(activity) {
  @Command
  fun connectAudioBridge(invoke: Invoke) {
    val args = invoke.parseArgs(ConnectAudioBridgeArgs::class.java)
    val socketPath = args.socketPath?.trim().orEmpty()
    val token = args.token?.trim().orEmpty()
    if (socketPath.isEmpty() || token.isEmpty()) {
      invoke.reject("Audio bridge socketPath and token are required.")
      return
    }
    AudioBridge.connect(activity.applicationContext, socketPath, token)
    invoke.resolve(JSObject().put("ok", true))
  }
}
