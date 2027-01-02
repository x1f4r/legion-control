package com.x1f4r.legion

import android.content.Context
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.util.Log
import org.json.JSONObject
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.io.Writer
import java.lang.ref.WeakReference
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * Process-scoped Android bridge between Rust's [AudioManager] and [MusicPlaybackService].
 *
 * Uses a private owner-only (`0o600`, 256-bit random token) Unix domain socket at
 * `<dataDir>/audio/bridge.sock` so [MusicPlaybackService] can mint fresh short-lived loopback
 * content URLs, revoke old tickets, fetch tags/covers on track transitions, and react to device
 * revocation even when the screen is off or `MainActivity` was swiped away.
 */
object AudioBridge {
  private const val TAG = "legion-audio"

  class BridgeRpcException(
    val errorCode: String,
    override val message: String,
    val revoked: Boolean = false,
  ) : IllegalStateException(message)

  @Volatile
  private var appContext: Context? = null

  @Volatile
  private var activeActivityRef: WeakReference<MainActivity>? = null

  private val link = BridgeLink()
  private val workerPool = Executors.newCachedThreadPool()
  private val pendingRustCalls = ConcurrentHashMap<Long, CompletableFuture<JSONObject>>()
  private val nextReqId = AtomicLong(1L)

  fun setActiveActivity(activity: MainActivity?) {
    activeActivityRef = activity?.let { WeakReference(it) }
    if (activity != null && appContext == null) {
      appContext = activity.applicationContext
    }
  }

  fun currentActivity(): MainActivity? {
    val act = activeActivityRef?.get() ?: return null
    return if (act.isFinishing || act.isDestroyed) null else act
  }

  fun connect(context: Context, socketPath: String, token: String) {
    val ctx = context.applicationContext
    appContext = ctx
    workerPool.execute {
      val turn = link.begin()
      link.keep(turn) { serveConnection(ctx, turn, socketPath, token) }
    }
  }

  fun sendEvent(payload: JSONObject) {
    sendRaw(payload)
  }

  fun callRust(method: String, params: JSONObject, timeoutMs: Long = 15_000L): JSONObject {
    val reqId = nextReqId.getAndIncrement()
    val future = CompletableFuture<JSONObject>()
    pendingRustCalls[reqId] = future

    val envelope = JSONObject().apply {
      put("reqId", reqId)
      put("method", method)
      put("params", params)
    }
    if (!sendRaw(envelope)) {
      pendingRustCalls.remove(reqId)
      throw BridgeRpcException("unreachable", "Audio bridge to Legion is not connected.")
    }

    val reply = try {
      future.get(timeoutMs, TimeUnit.MILLISECONDS)
    } catch (e: Exception) {
      pendingRustCalls.remove(reqId)
      throw BridgeRpcException("timeout", "Timed out waiting for Legion ($method).")
    }

    val err = reply.optString("error", "")
    if (err.isNotEmpty()) {
      val code = reply.optString("errorCode", "unreachable")
      val revoked = reply.optBoolean("revoked", false)
      throw BridgeRpcException(code, err, revoked)
    }
    return reply.optJSONObject("result") ?: JSONObject()
  }

  /** One connection, from connecting to its end. Returns whether Rust spoke on it. */
  private fun serveConnection(context: Context, turn: Long, socketPath: String, token: String): Boolean {
    var heard = false
    val socket = LocalSocket()
    try {
      socket.connect(LocalSocketAddress(socketPath, LocalSocketAddress.Namespace.FILESYSTEM))
      val out = BufferedWriter(OutputStreamWriter(socket.outputStream, Charsets.UTF_8))
      val inReader = BufferedReader(InputStreamReader(socket.inputStream, Charsets.UTF_8))
      val opened = link.open(turn, socket, out) {
        JSONObject().apply {
          put("type", "hello")
          put("token", token)
        }.toString() + "\n"
      }
      if (!opened) return false
      Log.i(TAG, "Connected to Rust audio bridge")

      while (true) {
        val line = inReader.readLine() ?: break
        heard = true
        if (line.isBlank()) continue
        val msg = runCatching { JSONObject(line) }.getOrNull() ?: continue
        if (msg.has("respId")) {
          val respId = msg.optLong("respId", -1L)
          pendingRustCalls.remove(respId)?.complete(msg)
          continue
        }
        val id = msg.optLong("id", -1L)
        val method = msg.optString("method", "")
        val params = msg.optJSONObject("params") ?: JSONObject()
        if (id < 0L || method.isEmpty()) continue
        workerPool.execute {
          handleRustRequest(context, out, id, method, params)
        }
      }
      Log.i(TAG, "Rust audio bridge closed")
    } catch (e: Exception) {
      if (BuildConfig.DEBUG) {
        Log.w(TAG, "Rust audio bridge ended: ${e.message}")
      } else {
        Log.w(TAG, "Rust audio bridge ended")
      }
    } finally {
      link.close(socket)
      failAllPendingRustCalls()
    }
    return heard
  }

  /** [over] is the connection an answer belongs to, null for what nobody asked for. */
  private fun sendRaw(obj: JSONObject, over: Writer? = null): Boolean {
    return try {
      link.write(obj.toString() + "\n", over)
    } catch (e: Exception) {
      if (BuildConfig.DEBUG) {
        Log.w(TAG, "Failed writing to Rust audio bridge: ${e.message}")
      } else {
        Log.w(TAG, "Failed writing to Rust audio bridge")
      }
      false
    }
  }

  private fun handleRustRequest(context: Context, out: Writer, id: Long, method: String, params: JSONObject) {
    try {
      val result = MusicPlaybackService.handleBridgeCommand(context, method, params)
      sendRaw(over = out, obj = JSONObject().apply {
        put("id", id)
        put("result", result)
      })
    } catch (e: BridgeRpcException) {
      sendRaw(over = out, obj = JSONObject().apply {
        put("id", id)
        put("error", e.message)
        put("errorCode", e.errorCode)
      })
    } catch (e: Exception) {
      if (BuildConfig.DEBUG) {
        Log.w(TAG, "Audio bridge method $method failed: ${e.message}")
      } else {
        Log.w(TAG, "Audio bridge method $method failed (${e.javaClass.simpleName})")
      }
      sendRaw(over = out, obj = JSONObject().apply {
        put("id", id)
        put("error", e.message ?: "Android audio playback command failed.")
      })
    }
  }

  private fun failAllPendingRustCalls() {
    val err = JSONObject().apply {
      put("error", "Audio bridge disconnected.")
      put("errorCode", "unreachable")
    }
    val keys = pendingRustCalls.keys().toList()
    for (k in keys) {
      pendingRustCalls.remove(k)?.complete(err)
    }
  }
}
