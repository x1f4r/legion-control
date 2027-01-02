package com.x1f4r.legion

import java.io.Closeable
import java.io.Writer

/**
 * The writing end of the socket between Kotlin and Rust.
 *
 * Rust refuses a connection whose first line is not `hello`. Events come from other threads at any
 * time, so nobody can write to a connection before its `hello` went out.
 */
internal class BridgeLink {
  private var turn = 0L
  private var socket: Closeable? = null
  private var out: Writer? = null

  /** Ends the connection there is. The returned turn is good until somebody else begins. */
  @Synchronized
  fun begin(): Long {
    runCatching { socket?.close() }
    socket = null
    out = null
    return ++turn
  }

  /** Writes [hello] to [to], and only then lets others write there. False when [turn] is over. */
  @Synchronized
  fun open(turn: Long, socket: Closeable, to: Writer, hello: () -> String): Boolean {
    if (turn != this.turn) return false
    writeLine(to, hello())
    this.socket = socket
    out = to
    return true
  }

  /**
   * Writes [line] at once. Returns false when nobody is connected. An answer names the connection
   * its question came [over]: the next one counts its questions from 1 again.
   */
  @Synchronized
  fun write(line: String, over: Writer? = null): Boolean {
    if (over != null && over !== out) return false
    return writeLine(out, line)
  }

  @Synchronized
  fun close(socket: Closeable) {
    if (this.socket === socket) {
      this.socket = null
      out = null
    }
    runCatching { socket.close() }
  }

  @Synchronized
  private fun isOver(turn: Long): Boolean = turn != this.turn

  /**
   * Connects again whenever the connection ends, until somebody else begins. [connect] returns
   * after the connection ended, and says whether Rust spoke on it. Until it does, every pause is
   * twice as long as the one before.
   */
  fun keep(turn: Long, pause: (Long) -> Unit = Thread::sleep, connect: () -> Boolean) {
    var wait = FIRST_PAUSE_MS
    while (!isOver(turn)) {
      if (connect()) wait = FIRST_PAUSE_MS
      if (isOver(turn)) return
      try {
        pause(wait)
      } catch (_: InterruptedException) {
        return
      }
      wait = (wait * 2).coerceAtMost(LONGEST_PAUSE_MS)
    }
  }

  companion object {
    const val FIRST_PAUSE_MS = 100L
    const val LONGEST_PAUSE_MS = 5_000L

    /** Writes [line] to [out] at once. Returns false when there is nothing to write to. */
    fun writeLine(out: Writer?, line: String): Boolean {
      if (out == null) return false
      out.write(line)
      out.flush()
      return true
    }
  }
}
