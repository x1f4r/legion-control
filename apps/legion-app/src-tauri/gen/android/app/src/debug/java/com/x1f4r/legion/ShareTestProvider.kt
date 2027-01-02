package com.x1f4r.legion

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import java.io.File
import java.io.FileNotFoundException
import java.io.FileOutputStream
import java.io.IOException
import java.io.OutputStream

/**
 * Debug builds only. Serves made-up files for [ShareTestActivity], as another app's provider
 * would: `content://com.x1f4r.sharetest.files/<kind>/<n>/<size>/<name>`, where kind is `file`
 * (a regular file, so the receiver can hold its descriptor) or `pipe` (streamed, the way
 * cloud-only photos arrive). Byte `i` of item `n` is `(i * 31 + n) % 251`, so a test can check
 * what arrived without copying anything back. After [refuseOpens] is set, every open fails, the
 * way a withdrawn grant does.
 */
class ShareTestProvider : ContentProvider() {
  override fun onCreate(): Boolean = true

  override fun query(
    uri: Uri,
    projection: Array<out String>?,
    selection: String?,
    selectionArgs: Array<out String>?,
    sortOrder: String?,
  ): Cursor {
    val spec = parse(uri)
    val columns = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
    val row = columns.map { col ->
      when (col) {
        OpenableColumns.DISPLAY_NAME -> spec.name
        OpenableColumns.SIZE -> spec.size
        else -> null
      }
    }
    return MatrixCursor(columns).apply { addRow(row) }
  }

  override fun getType(uri: Uri): String = when {
    parse(uri).name.endsWith(".mp4") -> "video/mp4"
    parse(uri).name.endsWith(".jpg") -> "image/jpeg"
    else -> "application/octet-stream"
  }

  override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
    if (refuseOpens) throw FileNotFoundException("Access withdrawn.")
    if (mode != "r") throw SecurityException("Read only.")
    val spec = parse(uri)
    if (spec.pipe) {
      return openPipeHelper(uri, getType(uri), null as Bundle?, spec) { output, _, _, _, s ->
        try {
          FileOutputStream(output.fileDescriptor).use { write(it, s ?: spec) }
        } catch (_: IOException) {
          // Nobody reads any more: the upload was paused or cancelled.
        }
      }
    }
    val dir = File(requireNotNull(context).cacheDir, "sharetest").apply { mkdirs() }
    val file = File(dir, "${spec.n}-${spec.size}.bin")
    if (!file.isFile || file.length() != spec.size) {
      FileOutputStream(file).use { write(it, spec) }
    }
    return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
  }

  override fun insert(uri: Uri, values: ContentValues?): Uri? = null

  override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

  override fun update(
    uri: Uri,
    values: ContentValues?,
    selection: String?,
    selectionArgs: Array<out String>?,
  ): Int = 0

  data class Spec(val pipe: Boolean, val n: Int, val size: Long, val name: String)

  companion object {
    const val AUTHORITY = "com.x1f4r.sharetest.files"

    @Volatile
    var refuseOpens = false

    fun uri(pipe: Boolean, n: Int, size: Long, name: String): Uri = Uri.Builder()
      .scheme("content")
      .authority(AUTHORITY)
      .appendPath(if (pipe) "pipe" else "file")
      .appendPath(n.toString())
      .appendPath(size.toString())
      .appendPath(name)
      .build()

    private fun parse(uri: Uri): Spec {
      val seg = uri.pathSegments
      if (seg.size != 4) throw FileNotFoundException("Unknown item.")
      return Spec(
        pipe = seg[0] == "pipe",
        n = seg[1].toIntOrNull() ?: throw FileNotFoundException("Unknown item."),
        size = seg[2].toLongOrNull() ?: throw FileNotFoundException("Unknown item."),
        name = seg[3],
      )
    }

    private fun write(out: OutputStream, spec: Spec) {
      val buf = ByteArray(64 * 1024)
      var written = 0L
      while (written < spec.size) {
        val len = minOf(buf.size.toLong(), spec.size - written).toInt()
        for (k in 0 until len) {
          buf[k] = (((written + k) * 31 + spec.n) % 251).toByte()
        }
        out.write(buf, 0, len)
        written += len
      }
      out.flush()
    }
  }
}
