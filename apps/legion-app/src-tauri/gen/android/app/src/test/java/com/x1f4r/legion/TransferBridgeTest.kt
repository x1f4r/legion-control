package com.x1f4r.legion

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.BufferedWriter
import java.io.IOException
import java.io.StringWriter
import java.io.Writer

class TransferBridgeTest {
  @Test
  fun aLineCountsAsSentOnlyWhenItWentOut() {
    assertFalse("nobody is connected", TransferBridge.writeLine(null, "{}\n"))

    val out = StringWriter()
    assertTrue(TransferBridge.writeLine(BufferedWriter(out), "{}\n"))
    assertEquals("{}\n", out.toString())

    val closed = object : Writer() {
      override fun write(chars: CharArray, offset: Int, length: Int): Unit = throw IOException("closed")
      override fun flush() = Unit
      override fun close() = Unit
    }
    assertThrows(IOException::class.java) {
      TransferBridge.writeLine(BufferedWriter(closed), "{}\n")
    }
  }
}
