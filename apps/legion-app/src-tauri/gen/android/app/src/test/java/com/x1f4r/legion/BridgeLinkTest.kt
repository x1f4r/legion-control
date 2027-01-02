package com.x1f4r.legion

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.BufferedWriter
import java.io.Closeable
import java.io.IOException
import java.io.StringWriter
import java.io.Writer
import kotlin.concurrent.thread

class BridgeLinkTest {
  private class Socket : Closeable {
    var closed = false
    override fun close() {
      closed = true
    }
  }

  @Test
  fun aLineCountsAsSentOnlyWhenItWentOut() {
    val link = BridgeLink()
    assertFalse("nobody is connected", link.write("{}\n"))

    val out = StringWriter()
    assertTrue(link.open(link.begin(), Socket(), BufferedWriter(out)) { "hello\n" })
    assertTrue(link.write("{}\n"))
    assertEquals("hello\n{}\n", out.toString())

    val closed = object : Writer() {
      override fun write(chars: CharArray, offset: Int, length: Int): Unit = throw IOException("closed")
      override fun flush() = Unit
      override fun close() = Unit
    }
    assertThrows(IOException::class.java) {
      link.open(link.begin(), Socket(), BufferedWriter(closed)) { "hello\n" }
    }
    assertFalse("a connection that took no hello takes nothing", link.write("{}\n"))
  }

  @Test
  fun anEventThatComesWhileHelloIsMadeGoesOutAfterIt() {
    val link = BridgeLink()
    val out = StringWriter()
    var sent = false
    lateinit var event: Thread
    link.open(link.begin(), Socket(), out) {
      event = thread { sent = link.write("event\n") }
      // Blocked means it waits for hello. A link that lets it write ends the thread instead.
      val deadline = System.nanoTime() + 5_000_000_000L
      while (event.state != Thread.State.BLOCKED && event.isAlive && System.nanoTime() < deadline) {
        Thread.sleep(1)
      }
      "hello\n"
    }
    event.join(5_000)
    assertTrue(sent)
    assertEquals("hello\nevent\n", out.toString())
  }

  @Test
  fun anAnswerGoesOnlyToTheConnectionThatAsked() {
    val link = BridgeLink()
    val turn = link.begin()
    val first = StringWriter()
    val second = StringWriter()
    val socket = Socket()
    link.open(turn, socket, first) { "hello\n" }
    link.close(socket)
    link.open(turn, Socket(), second) { "hello\n" }

    assertFalse(link.write("late\n", over = first))
    assertTrue(link.write("answer\n", over = second))
    assertEquals("hello\n", first.toString())
    assertEquals("hello\nanswer\n", second.toString())
  }

  @Test
  fun aConnectionThatEndsIsMadeAgainUntilSomebodyElseBegins() {
    val link = BridgeLink()
    val pauses = mutableListOf<Long>()
    var tries = 0
    link.keep(link.begin(), pause = { pauses += it }) {
      tries += 1
      if (tries == 10) link.begin()
      tries == 8
    }
    assertEquals(10, tries)
    assertEquals(listOf(100L, 200L, 400L, 800L, 1600L, 3200L, 5000L, 100L, 200L), pauses)
  }

  @Test
  fun aTurnThatIsOverOpensNothing() {
    val link = BridgeLink()
    val old = link.begin()
    val current = Socket()
    val out = StringWriter()
    link.open(link.begin(), current, out) { "hello\n" }

    val late = StringWriter()
    assertFalse(link.open(old, Socket(), late) { "hello\n" })
    assertEquals("", late.toString())
    assertTrue(link.write("event\n"))

    link.begin()
    assertTrue("a new turn ends the connection there is", current.closed)
    assertFalse(link.write("event\n"))
  }
}
