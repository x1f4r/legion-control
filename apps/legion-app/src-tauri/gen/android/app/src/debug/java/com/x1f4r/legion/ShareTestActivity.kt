package com.x1f4r.legion

import android.app.Activity
import android.content.ClipData
import android.content.ComponentName
import android.content.Intent
import android.os.Bundle
import android.util.Log

/**
 * Debug builds only. Shares made-up files at Legion's share target, as another app would, for the
 * emulator tests (am cannot send several files, a streamed source, or withdraw access):
 *
 *   am start -n com.x1f4r.legion.debug/com.x1f4r.legion.ShareTestActivity \
 *     --ei count 3 --el size 200000 --ei pipe 1
 *
 * Extras: `count` files (default 3), `size` bytes each (default 200000), `pipe` the index of one
 * item served as a stream (default none), `single` true for SEND with one EXTRA_STREAM instead of
 * SEND_MULTIPLE, `prefix` to name the items `<prefix>-1.bin`, `<prefix>-2.bin` and so on instead of
 * camera-style names, `names` to name the items exactly, split at `|`, `revoke` true to make every later open fail (sends nothing), `allow` true to
 * undo that.
 */
class ShareTestActivity : Activity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    val extras = intent.extras ?: Bundle()
    when {
      extras.getBoolean("revoke", false) -> ShareTestProvider.refuseOpens = true
      extras.getBoolean("allow", false) -> ShareTestProvider.refuseOpens = false
      else -> share(extras)
    }
    finish()
  }

  private fun share(extras: Bundle) {
    val names = extras.getString("names")?.split('|').orEmpty()
    val count = if (names.isEmpty()) extras.getInt("count", 3).coerceIn(1, 600) else names.size
    val size = extras.getLong("size", extras.getInt("size", 200_000).toLong()).coerceAtLeast(0L)
    val pipeIndex = extras.getInt("pipe", -1)
    val single = extras.getBoolean("single", false) || count == 1
    val prefix = extras.getString("prefix")?.filter { it.isLetterOrDigit() || it == '-' }.orEmpty()
    val uris = (0 until count).map { n ->
      val pipe = n == pipeIndex
      val name = when {
        names.isNotEmpty() -> names[n]
        prefix.isNotEmpty() -> "$prefix-${n + 1}.bin"
        pipe -> "clip-${n + 1}.mp4"
        else -> "IMG_${2041 + n}.jpg"
      }
      ShareTestProvider.uri(pipe, n, size, name)
    }
    val send = Intent(if (single) Intent.ACTION_SEND else Intent.ACTION_SEND_MULTIPLE).apply {
      component = ComponentName(packageName, "com.x1f4r.legion.ShareTarget")
      type = if (uris.size == 1 && pipeIndex == 0) "video/mp4" else "image/*"
      if (single) {
        putExtra(Intent.EXTRA_STREAM, uris[0])
      } else {
        putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris))
      }
      clipData = ClipData.newRawUri("", uris[0]).also { clip ->
        uris.drop(1).forEach { clip.addItem(ClipData.Item(it)) }
      }
      addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }
    Log.i("legion-share-test", "Sharing ${uris.size} items (pipe=$pipeIndex, size=$size)")
    startActivity(send)
  }
}
