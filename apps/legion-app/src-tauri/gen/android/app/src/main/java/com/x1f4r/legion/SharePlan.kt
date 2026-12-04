package com.x1f4r.legion

/**
 * What a share intent asks Legion to send, decided from plain values only (no Android classes),
 * so it runs in the JVM unit tests.
 *
 * Everything here is untrusted: any app can fire a share at Legion. Only `content://` addresses
 * are accepted, never `file://`, and never an address served by Legion itself, so another app
 * cannot make Legion send its own private files.
 */
data class SharePlan(
  val kind: Kind,
  /** Accepted `content://` addresses, without duplicates, in the order given. */
  val accepted: List<String>,
  /** Addresses refused or not usable; they count as items that will not be sent. */
  val refused: Int,
  /** True when more than [MAX_ITEMS] addresses were offered and only the first were kept. */
  val truncated: Boolean,
  /** Shared text, cut at [MAX_TEXT_BYTES], for [Kind.TEXT] and [Kind.LINK]. */
  val text: String?,
  /** Suggested name: the subject, else the title. */
  val subject: String?,
) {
  enum class Kind(val wire: String) {
    FILES("files"),
    TEXT("text"),
    LINK("link"),
    /** Nothing usable came with the intent. */
    EMPTY("files"),
  }

  companion object {
    const val MAX_ITEMS = 500
    const val MAX_TEXT_BYTES = 1024 * 1024
    private const val MAX_SUBJECT_CHARS = 1000

    /**
     * Plans a share. [streams] holds the addresses from EXTRA_STREAM (one or a list) followed by
     * the ClipData items, as given. [applicationId] is Legion's own id; any address whose
     * authority starts with it is refused.
     */
    fun of(
      streams: List<String?>,
      text: CharSequence?,
      subject: String?,
      title: String?,
      applicationId: String,
    ): SharePlan {
      val offered = streams.filterNotNull().map { it.trim() }.filter { it.isNotEmpty() }
      val suggested = (subject?.trim()?.takeIf { it.isNotEmpty() }
        ?: title?.trim()?.takeIf { it.isNotEmpty() })?.take(MAX_SUBJECT_CHARS)

      if (offered.isNotEmpty()) {
        // Files win: text that came along (a caption) is dropped.
        val unique = LinkedHashSet<String>()
        var refused = 0
        for (address in offered) {
          if (unique.contains(address)) continue
          if (!isAcceptable(address, applicationId)) {
            refused += 1
            continue
          }
          unique.add(address)
        }
        val all = unique.toList()
        val kept = all.take(MAX_ITEMS)
        return SharePlan(
          kind = if (kept.isEmpty()) Kind.EMPTY else Kind.FILES,
          accepted = kept,
          refused = refused,
          truncated = all.size > MAX_ITEMS,
          text = null,
          subject = suggested,
        )
      }

      val raw = text?.toString()
      if (raw.isNullOrBlank()) {
        return SharePlan(Kind.EMPTY, emptyList(), 0, false, null, suggested)
      }
      val cut = cutUtf8(raw, MAX_TEXT_BYTES)
      return SharePlan(
        kind = if (isLink(cut)) Kind.LINK else Kind.TEXT,
        accepted = emptyList(),
        refused = 0,
        truncated = false,
        text = cut,
        subject = suggested,
      )
    }

    /** The authority of a `content://` address, without any `user@` prefix, or null. */
    fun contentAuthority(address: String): String? {
      if (!address.regionMatches(0, "content://", 0, 10, ignoreCase = true)) return null
      val rest = address.substring(10)
      val end = rest.indexOfFirst { it == '/' || it == '?' || it == '#' }
      val authority = (if (end < 0) rest else rest.substring(0, end)).substringAfter('@')
      return authority.takeIf { it.isNotEmpty() }
    }

    private fun isAcceptable(address: String, applicationId: String): Boolean {
      if (address.any { it.isISOControl() }) return false
      val authority = contentAuthority(address)?.lowercase() ?: return false
      val own = applicationId.lowercase()
      return own.isNotEmpty() && !authority.startsWith(own)
    }

    /** True when [text], trimmed, is exactly one http or https address. */
    fun isLink(text: String): Boolean {
      val t = text.trim()
      val scheme = when {
        t.startsWith("https://", ignoreCase = true) -> 8
        t.startsWith("http://", ignoreCase = true) -> 7
        else -> return false
      }
      if (t.any { it.isWhitespace() || it.isISOControl() }) return false
      val host = t.substring(scheme).substringBefore('/').substringBefore('?').substringBefore('#')
      return host.isNotEmpty()
    }

    /** [text] cut to at most [maxBytes] UTF-8 bytes, never inside a character. */
    fun cutUtf8(text: String, maxBytes: Int): String {
      var bytes = 0
      var i = 0
      while (i < text.length) {
        val cp = text.codePointAt(i)
        val len = when {
          cp < 0x80 -> 1
          cp < 0x800 -> 2
          cp < 0x10000 -> 3
          else -> 4
        }
        if (bytes + len > maxBytes) return text.substring(0, i)
        bytes += len
        i += Character.charCount(cp)
      }
      return text
    }
  }
}
