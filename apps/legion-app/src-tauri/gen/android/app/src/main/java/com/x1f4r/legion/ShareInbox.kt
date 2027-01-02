package com.x1f4r.legion

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.io.InputStream
import java.io.RandomAccessFile
import java.nio.ByteBuffer
import java.nio.channels.FileChannel
import java.security.SecureRandom
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/**
 * Shares other apps send to Legion through Android's share sheet.
 *
 * A share grant is temporary and tied to the activity that received it, so every shared file is
 * opened at once and its descriptor held: an open descriptor keeps working after the grant is
 * withdrawn, so a send survives the person leaving, the source app closing, and Legion being
 * swiped from Recents. A regular file is read straight from the held descriptor, nothing copied.
 * A source Android can only stream (a pipe) is copied once, as it is first read, into
 * `cacheDir/share-staging/<shareId>/<n>`, and later reads use the copy.
 *
 * Rust takes the share with `takePendingShare` and reads item `n` through `openShareRead`, which
 * registers an [InputStream] with [TransferBridge]'s readers so the existing chunked reads apply.
 * Nothing here ever reaches the web view: it gets names and sizes only.
 */
object ShareInbox {
  private const val TAG = "legion-share"
  private const val STAGING_DIR = "share-staging"
  private const val SPACE_MARGIN_BYTES = 64L * 1024L * 1024L
  private const val READING_WAIT_SECONDS = 30L

  /** The held file is gone: released, or the process that held it ended. */
  class SourceGoneException(message: String) : IOException(message)

  /** Not enough space on this device to keep a copy of a streamed source. */
  class NoSpaceException(message: String) : IOException(message)

  private class Item(
    val n: Int,
    val name: String,
    val size: Long?,
    val mime: String?,
    val pfd: ParcelFileDescriptor,
    val regular: Boolean,
    val stagingFile: File,
  ) {
    val lock = Any()
    var released = false

    // Regular file: one channel over the held descriptor, read by position.
    var input: FileInputStream? = null
    var channel: FileChannel? = null

    // Pipe: the stream and the copy it is written to as it is read.
    var pipe: InputStream? = null
    var staged: RandomAccessFile? = null
    var stagedBytes = 0L
    var stagedComplete = false
  }

  private class Share(
    val id: String,
    val kind: SharePlan.Kind,
    val skipped: Int,
    val truncated: Boolean,
    val text: String?,
    val subject: String?,
    val items: List<Item>,
    val stagingDir: File,
  )

  private val lock = Any()
  // An app that never hands over its file holds up only its own share.
  private val readers = Executors.newCachedThreadPool()
  private val random = SecureRandom()
  private val held = ConcurrentHashMap<String, Share>()

  // Guarded by [lock].
  private var readingId: String? = null
  private var readingDone: CountDownLatch? = null
  private var pendingId: String? = null
  // Asked for in vain while it was still being read.
  private var missedId: String? = null

  /** True for an intent that came in through the share target alias. */
  fun isShareIntent(intent: Intent?): Boolean {
    if (intent == null) return false
    if (intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE) {
      return false
    }
    return intent.component?.className?.endsWith(".ShareTarget") == true
  }

  /**
   * Takes in a share: plans it, then opens and holds every file off the main thread. A newer
   * share replaces one that was never taken.
   */
  fun accept(context: Context, intent: Intent) {
    val ctx = context.applicationContext
    val plan = SharePlan.of(
      streams = streamAddresses(intent),
      text = runCatching { intent.getCharSequenceExtra(Intent.EXTRA_TEXT) }.getOrNull(),
      subject = runCatching { intent.getStringExtra(Intent.EXTRA_SUBJECT) }.getOrNull(),
      title = runCatching { intent.getStringExtra(Intent.EXTRA_TITLE) }.getOrNull(),
      applicationId = ctx.packageName,
    )
    val id = newShareId()
    val done = CountDownLatch(1)
    synchronized(lock) {
      readingDone?.countDown()
      readingId = id
      readingDone = done
    }
    TransferBridge.sendEvent(JSONObject().put("event", "share_received"))
    readers.execute {
      var share: Share? = null
      try {
        sweepStaging(ctx)
        share = open(ctx, id, plan)
      } catch (e: Exception) {
        if (BuildConfig.DEBUG) Log.w(TAG, "Could not take in share: ${e.message}")
      } finally {
        val replaced: String?
        val missed: Boolean
        synchronized(lock) {
          if (share != null) held[id] = share
          missed = missedId == id
          if (readingId == id) {
            replaced = pendingId
            pendingId = id
            readingId = null
            readingDone = null
          } else {
            replaced = id
          }
        }
        done.countDown()
        if (replaced != null) release(replaced, null)
        if (missed) TransferBridge.sendEvent(JSONObject().put("event", "share_received"))
      }
    }
  }

  /** Hands the waiting share to Rust once (waiting for one still being read when [wait]). */
  fun takePending(wait: Boolean): JSONObject {
    val latch = synchronized(lock) { readingDone }
    if (wait && latch != null) {
      latch.await(READING_WAIT_SECONDS, TimeUnit.SECONDS)
    }
    val share = synchronized(lock) {
      val id = pendingId
      pendingId = null
      if (id == null) missedId = readingId
      id?.let { held[it] }
    }
    return JSONObject().put("share", share?.let { describe(it) } ?: JSONObject.NULL)
  }

  /** A reader over item [n] of share [shareId], from its start. Its size is -1 when unknown. */
  fun openReader(context: Context, shareId: String, n: Int): Pair<InputStream, Long> {
    val share = held[shareId] ?: throw SourceGoneException("This shared file is no longer held.")
    val item = share.items.firstOrNull { it.n == n }
      ?: throw SourceGoneException("This shared file is no longer held.")
    synchronized(item.lock) {
      if (item.released) throw SourceGoneException("This shared file is no longer held.")
      if (item.regular) {
        if (item.channel == null) {
          val stream = FileInputStream(item.pfd.fileDescriptor)
          item.input = stream
          item.channel = stream.channel
        }
        return Pair(RegularReader(item), item.size ?: -1L)
      }
      if (item.staged == null) {
        val dir = item.stagingFile.parentFile
          ?: throw IOException("Could not prepare a copy of ${item.name}.")
        if (!dir.isDirectory && !dir.mkdirs()) {
          throw IOException("Could not prepare a copy of ${item.name}.")
        }
        val need = (item.size ?: 0L) + SPACE_MARGIN_BYTES
        if (dir.usableSpace < need) {
          throw NoSpaceException("Not enough space on this phone to prepare ${item.name}.")
        }
        item.pipe = FileInputStream(item.pfd.fileDescriptor)
        item.staged = RandomAccessFile(item.stagingFile, "rw")
      }
      val known = if (item.stagedComplete) item.stagedBytes else (item.size ?: -1L)
      return Pair(PipeReader(item), known)
    }
  }

  /** Lets go of item [n] of share [shareId], or of the whole share when [n] is null. */
  fun release(shareId: String, n: Int?) {
    val share = held[shareId] ?: return
    if (n == null) {
      held.remove(shareId)
      synchronized(lock) {
        if (pendingId == shareId) pendingId = null
      }
      share.items.forEach { releaseItem(it) }
      share.stagingDir.deleteRecursively()
      return
    }
    share.items.firstOrNull { it.n == n }?.let { releaseItem(it) }
    if (share.items.all { synchronized(it.lock) { it.released } }) {
      held.remove(shareId)
      share.stagingDir.deleteRecursively()
    }
  }

  /**
   * Removes staged copies that no live share uses. Held descriptors die with the process, so a
   * copy left by an earlier process can never be read again.
   */
  fun sweepStaging(context: Context) {
    val root = File(context.cacheDir, STAGING_DIR)
    val children = root.listFiles() ?: return
    val live = synchronized(lock) {
      held.keys.toMutableSet().also { set -> readingId?.let { set.add(it) } }
    }
    for (child in children) {
      if (child.name !in live) child.deleteRecursively()
    }
  }

  // SEND carries one address and SEND_MULTIPLE a list; asking a Bundle for the other shape logs a
  // stack trace, so each is read only for its own action. ClipData covers senders that use it.
  private fun streamAddresses(intent: Intent): List<String?> {
    val out = mutableListOf<String?>()
    if (intent.action == Intent.ACTION_SEND) runCatching {
      val one: Uri? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
      } else {
        @Suppress("DEPRECATION")
        intent.getParcelableExtra(Intent.EXTRA_STREAM)
      }
      one?.let { out.add(it.toString()) }
    }
    if (intent.action == Intent.ACTION_SEND_MULTIPLE) runCatching {
      val many: ArrayList<Uri>? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
      } else {
        @Suppress("DEPRECATION")
        intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
      }
      many?.forEach { out.add(it?.toString()) }
    }
    runCatching {
      val clip = intent.clipData
      if (clip != null) {
        for (i in 0 until clip.itemCount) {
          clip.getItemAt(i)?.uri?.let { out.add(it.toString()) }
        }
      }
    }
    return out
  }

  private fun open(context: Context, id: String, plan: SharePlan): Share {
    val resolver = context.contentResolver
    val stagingDir = File(File(context.cacheDir, STAGING_DIR), id)
    val items = mutableListOf<Item>()
    var skipped = plan.refused
    for ((n, address) in plan.accepted.withIndex()) {
      val uri = Uri.parse(address)
      var name: String? = null
      var size: Long? = null
      runCatching {
        resolver.query(
          uri,
          arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
          null,
          null,
          null,
        )?.use { cursor ->
          if (cursor.moveToFirst()) {
            val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
            if (nameIdx >= 0 && !cursor.isNull(nameIdx)) {
              name = cursor.getString(nameIdx)?.takeIf { it.isNotBlank() }
            }
            val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
            if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
              size = cursor.getLong(sizeIdx).takeIf { it >= 0L }
            }
          }
        }
      }
      val mime = runCatching { resolver.getType(uri) }.getOrNull()
      val pfd = runCatching { resolver.openFileDescriptor(uri, "r") }.getOrNull()
      if (pfd == null) {
        skipped += 1
        continue
      }
      val stat = runCatching { Os.fstat(pfd.fileDescriptor) }.getOrNull()
      val regular = stat != null && OsConstants.S_ISREG(stat.st_mode)
      items.add(
        Item(
          n = n,
          name = name ?: uri.lastPathSegment?.substringAfterLast('/') ?: "Shared file ${n + 1}",
          size = if (regular) stat!!.st_size else size,
          mime = mime,
          pfd = pfd,
          regular = regular,
          stagingFile = File(stagingDir, n.toString()),
        ),
      )
    }
    if (BuildConfig.DEBUG) {
      Log.i(TAG, "Share $id: ${items.size} held, $skipped skipped, kind ${plan.kind}")
    }
    return Share(
      id = id,
      kind = plan.kind,
      skipped = skipped,
      truncated = plan.truncated,
      text = plan.text,
      subject = plan.subject,
      items = items,
      stagingDir = stagingDir,
    )
  }

  private fun describe(share: Share): JSONObject = JSONObject().apply {
    put("shareId", share.id)
    put("kind", share.kind.wire)
    put("skipped", share.skipped)
    put("truncated", share.truncated)
    share.text?.let { put("text", it) }
    share.subject?.let { put("subject", it) }
    put(
      "items",
      JSONArray().apply {
        for (item in share.items) {
          put(
            JSONObject().apply {
              put("n", item.n)
              put("name", item.name)
              item.size?.let { put("size", it) }
              item.mime?.let { put("mime", it) }
            },
          )
        }
      },
    )
  }

  private fun releaseItem(item: Item) {
    synchronized(item.lock) {
      if (item.released) return
      item.released = true
      runCatching { item.channel?.close() }
      runCatching { item.input?.close() }
      runCatching { item.pipe?.close() }
      runCatching { item.staged?.close() }
      runCatching { item.pfd.close() }
      item.channel = null
      item.input = null
      item.pipe = null
      item.staged = null
      item.stagingFile.delete()
    }
  }

  private fun newShareId(): String {
    val bytes = ByteArray(8)
    random.nextBytes(bytes)
    return "s" + bytes.joinToString("") { "%02x".format(it) }
  }

  private fun gone(): Nothing = throw SourceGoneException("Android withdrew access to this shared file.")

  /** Reads a regular file by position over the held descriptor; closing it keeps the file held. */
  private class RegularReader(private val item: Item) : InputStream() {
    private var pos = 0L

    override fun read(): Int {
      val one = ByteArray(1)
      return if (read(one, 0, 1) <= 0) -1 else one[0].toInt() and 0xff
    }

    override fun read(b: ByteArray, off: Int, len: Int): Int {
      if (len == 0) return 0
      synchronized(item.lock) {
        if (item.released) gone()
        val channel = item.channel ?: gone()
        val n = channel.read(ByteBuffer.wrap(b, off, len), pos)
        if (n <= 0) return -1
        pos += n
        return n
      }
    }

    override fun skip(n: Long): Long {
      if (n <= 0L) return 0L
      pos += n
      return n
    }
  }

  /**
   * Reads a streamed source: first what is already copied, then on from the stream, copying as it
   * goes so the next pass reads the copy. Closing it keeps the source held.
   */
  private class PipeReader(private val item: Item) : InputStream() {
    private var pos = 0L

    override fun read(): Int {
      val one = ByteArray(1)
      return if (read(one, 0, 1) <= 0) -1 else one[0].toInt() and 0xff
    }

    override fun read(b: ByteArray, off: Int, len: Int): Int {
      if (len == 0) return 0
      synchronized(item.lock) {
        if (item.released) gone()
        val staged = item.staged ?: gone()
        if (pos < item.stagedBytes) {
          val want = minOf(len.toLong(), item.stagedBytes - pos).toInt()
          val n = staged.channel.read(ByteBuffer.wrap(b, off, want), pos)
          if (n <= 0) gone()
          pos += n
          return n
        }
        if (item.stagedComplete) return -1
        val pipe = item.pipe ?: gone()
        val dir = item.stagingFile.parentFile
        if (dir != null && dir.usableSpace < SPACE_MARGIN_BYTES) {
          throw NoSpaceException("Not enough space on this phone to prepare ${item.name}.")
        }
        val n = pipe.read(b, off, len)
        if (n <= 0) {
          item.stagedComplete = true
          // A stream that ends short of the size its app gave was cut off; never send part of it.
          val said = item.size
          if (said != null && said > 0L && item.stagedBytes < said) gone()
          return -1
        }
        staged.channel.write(ByteBuffer.wrap(b, off, n), item.stagedBytes)
        item.stagedBytes += n
        pos += n
        return n
      }
    }

    override fun skip(n: Long): Long {
      if (n <= 0L) return 0L
      val scratch = ByteArray(64 * 1024)
      var left = n
      while (left > 0L) {
        val r = read(scratch, 0, minOf(left, scratch.size.toLong()).toInt())
        if (r <= 0) break
        left -= r
      }
      return n - left
    }
  }
}
