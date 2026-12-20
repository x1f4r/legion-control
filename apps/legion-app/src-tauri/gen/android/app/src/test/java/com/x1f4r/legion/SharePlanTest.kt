package com.x1f4r.legion

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SharePlanTest {
  private val appId = "com.x1f4r.legion"

  private fun plan(
    streams: List<String?> = emptyList(),
    text: String? = null,
    subject: String? = null,
    title: String? = null,
  ) = SharePlan.of(streams, text, subject, title, appId)

  @Test
  fun oneFile() {
    val p = plan(listOf("content://media/external/images/media/41"))
    assertEquals(SharePlan.Kind.FILES, p.kind)
    assertEquals(listOf("content://media/external/images/media/41"), p.accepted)
    assertEquals(0, p.refused)
    assertFalse(p.truncated)
  }

  @Test
  fun manyFilesKeepTheirOrder() {
    val many = (1..3).map { "content://com.example.photos/item/$it" }
    assertEquals(many, plan(many).accepted)
  }

  @Test
  fun clipDataOnlyCounts() {
    // EXTRA_STREAM absent, the addresses arrive through ClipData alone.
    val p = plan(listOf(null, "content://com.example.files/doc/7"))
    assertEquals(listOf("content://com.example.files/doc/7"), p.accepted)
  }

  @Test
  fun duplicatesAreSentOnce() {
    val a = "content://com.example.photos/item/1"
    val b = "content://com.example.photos/item/2"
    // EXTRA_STREAM list followed by the same addresses again in ClipData.
    assertEquals(listOf(a, b), plan(listOf(a, b, a, b)).accepted)
  }

  @Test
  fun fileAddressesAreRefused() {
    val p = plan(listOf("file:///sdcard/DCIM/a.jpg", "content://com.example.photos/item/1"))
    assertEquals(listOf("content://com.example.photos/item/1"), p.accepted)
    assertEquals(1, p.refused)
  }

  @Test
  fun legionsOwnFilesAreRefused() {
    val p = plan(
      listOf(
        "content://com.x1f4r.legion.fileprovider/open_externally/x.pdf",
        "content://com.x1f4r.legion.debug.fileprovider/open_externally/x.pdf",
        "content://10@com.x1f4r.legion.fileprovider/x",
        "content://COM.X1F4R.LEGION.fileprovider/x",
      ),
    )
    assertTrue(p.accepted.isEmpty())
    assertEquals(4, p.refused)
    assertEquals(SharePlan.Kind.EMPTY, p.kind)
  }

  @Test
  fun malformedAddressesAreRefused() {
    val p = plan(listOf("content://", "content:///no-authority", "content://ok.example/a\u0000b"))
    assertTrue(p.accepted.isEmpty())
    assertEquals(3, p.refused)
  }

  @Test
  fun overTheLimitKeepsTheFirstFiveHundred() {
    val many = (1..501).map { "content://com.example.photos/item/$it" }
    val p = plan(many)
    assertEquals(500, p.accepted.size)
    assertEquals("content://com.example.photos/item/500", p.accepted.last())
    assertTrue(p.truncated)
  }

  @Test
  fun filesWinOverText() {
    val p = plan(listOf("content://com.example.photos/item/1"), text = "Look at this")
    assertEquals(SharePlan.Kind.FILES, p.kind)
    assertNull(p.text)
  }

  @Test
  fun textOnly() {
    val p = plan(text = "Pick up bread\nand milk", subject = "  ")
    assertEquals(SharePlan.Kind.TEXT, p.kind)
    assertEquals("Pick up bread\nand milk", p.text)
    assertNull(p.subject)
  }

  @Test
  fun subjectThenTitleIsTheSuggestedName() {
    assertEquals("Groceries", plan(text = "x", subject = " Groceries ", title = "Other").subject)
    assertEquals("Other", plan(text = "x", title = "Other").subject)
  }

  @Test
  fun linkDetection() {
    assertEquals(SharePlan.Kind.LINK, plan(text = "  https://example.com/a?b=c  ").kind)
    assertEquals(SharePlan.Kind.LINK, plan(text = "HTTP://example.com").kind)
    assertEquals(SharePlan.Kind.TEXT, plan(text = "see https://example.com").kind)
    assertEquals(SharePlan.Kind.TEXT, plan(text = "https://example.com\nhttps://example.org").kind)
    assertEquals(SharePlan.Kind.TEXT, plan(text = "https://").kind)
    assertEquals(SharePlan.Kind.TEXT, plan(text = "ftp://example.com").kind)
    assertEquals(SharePlan.Kind.TEXT, plan(text = "https://exa\u0007mple.com").kind)
  }

  @Test
  fun textIsCutAtOneMebibyteOnACharacterBoundary() {
    val big = "é".repeat(SharePlan.MAX_TEXT_BYTES)
    val p = plan(text = big)
    assertEquals(SharePlan.MAX_TEXT_BYTES / 2, p.text!!.length)
    assertEquals("ab", SharePlan.cutUtf8("ab😀", 5))
  }

  @Test
  fun emptyIntent() {
    val p = plan()
    assertEquals(SharePlan.Kind.EMPTY, p.kind)
    assertTrue(p.accepted.isEmpty())
    assertNull(p.text)
  }
}
