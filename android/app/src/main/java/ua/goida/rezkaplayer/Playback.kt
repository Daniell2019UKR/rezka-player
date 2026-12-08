package ua.goida.rezkaplayer

import android.content.Context
import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.common.util.UriUtil
import androidx.media3.database.StandaloneDatabaseProvider
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.TransferListener
import androidx.media3.datasource.cache.CacheDataSource
import androidx.media3.datasource.cache.CacheWriter
import androidx.media3.datasource.cache.ContentMetadata
import androidx.media3.datasource.cache.LeastRecentlyUsedCacheEvictor
import androidx.media3.datasource.cache.SimpleCache
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.hls.HlsMediaSource
import androidx.media3.exoplayer.hls.HlsManifest
import androidx.media3.exoplayer.upstream.DefaultBandwidthMeter
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy
import java.io.File
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

internal const val MAX_AHEAD_SECONDS = 20 * 60
internal const val MEMORY_AHEAD_SECONDS = 5 * 60
private const val MIB = 1024L * 1024

data class BufferSettings(val start: Int = 12, val ahead: Int = 120, val next: Int = 20) {
    val minimum get() = minOf(ahead, maxOf(30, start))
}

@UnstableApi
class Playback(context: Context, api: PlayerApi, private val settings: BufferSettings, private val cache: SimpleCache) {
    private val cacheDir = context.cacheDir
    private val bandwidth = DefaultBandwidthMeter.Builder(context).build()
    private val http = DefaultHttpDataSource.Factory()
        .setDefaultRequestProperties(api.headers)
        .setConnectTimeoutMs(5_000)
        .setReadTimeoutMs(7_000)
    private val media = CacheDataSource.Factory()
        .setCache(cache)
        .setUpstreamDataSourceFactory { AdaptiveRanges(http.createDataSource(), bandwidth) }
        .setFlags(CacheDataSource.FLAG_IGNORE_CACHE_ON_ERROR)
    private val source = HlsMediaSource.Factory { type ->
        if (type == C.DATA_TYPE_MANIFEST) http.createDataSource() else media.createDataSource()
    }.setLoadErrorHandlingPolicy(DefaultLoadErrorHandlingPolicy(14))

    val player = ExoPlayer.Builder(context)
        .setBandwidthMeter(bandwidth)
        .setLoadControl(
            DefaultLoadControl.Builder()
                .setBufferDurationsMs(
                    settings.minimum * 1000,
                    minOf(settings.ahead, MEMORY_AHEAD_SECONDS) * 1000,
                    minOf(settings.start, 5) * 1000,
                    settings.start * 1000
                )
                .setTargetBufferBytes((128 * MIB).toInt())
                .build()
        )
        .build()
        .also { it.setPreloadConfiguration(ExoPlayer.PreloadConfiguration(settings.next * 1_000_000L)) }

    fun source(url: String) = source.createMediaSource(
        MediaItem.Builder().setUri(url)
            .setLiveConfiguration(
                MediaItem.LiveConfiguration.Builder().setMinPlaybackSpeed(1f).setMaxPlaybackSpeed(1f).build()
            ).build()
    )

    fun startupSeconds(settings: BufferSettings): Int {
        val sourceBitrate = player.videoFormat?.bitrate?.takeIf { it > 0 } ?: -1
        return if (sourceBitrate > 0 && bandwidth.bitrateEstimate < sourceBitrate * 1.25) {
            minOf(settings.minimum, settings.start + 8)
        } else settings.start
    }

    suspend fun fillDiskBuffer(onBuffered: (Int) -> Unit) {
        while (true) {
            val manifest = player.currentManifest as? HlsManifest
            if (manifest == null || player.playbackState != Player.STATE_READY) {
                onBuffered(0)
                delay(1000)
                continue
            }
            val item = player.currentMediaItem
            val positionUs = player.currentPosition * 1000
            val loadedUs = player.bufferedPosition * 1000
            val targetUs = positionUs + settings.ahead * 1_000_000L
            val playlist = manifest.mediaPlaylist
            val (cachedUs, wroteSegment) = withContext(Dispatchers.IO) {
                var endUs = loadedUs
                var heldBytes = 0L
                for (segment in playlist.segments) {
                    currentCoroutineContext().ensureActive()
                    val start = segment.relativeStartTimeUs
                    val end = start + segment.durationUs
                    if (end <= positionUs) continue
                    if (start >= targetUs) break
                    val uri = UriUtil.resolveToUri(playlist.baseUri, segment.url)
                    val key = uri.toString()
                    val offset = segment.byteRangeOffset
                    val length = if (segment.byteRangeLength == C.LENGTH_UNSET.toLong()) {
                        ContentMetadata.getContentLength(cache.getContentMetadata(key)) - offset
                    } else segment.byteRangeLength
                    if (length > 0 && cache.isCached(key, offset, length)) {
                        heldBytes += length
                        endUs = maxOf(endUs, end)
                        continue
                    }
                    if (end <= loadedUs) continue
                    if (loadedUs - positionUs < maxOf(10, settings.start) * 1_000_000L ||
                        heldBytes >= cacheLimit(cacheDir) * 3 / 4 || cacheDir.usableSpace < 512 * MIB
                    ) break

                    val spec = DataSpec.Builder().setUri(uri).setPosition(offset)
                        .setLength(segment.byteRangeLength).build()
                    try {
                        CacheWriter(media.createDataSource(), spec, null, null).cache()
                        return@withContext (end - positionUs) to true
                    } catch (_: IOException) {
                        break
                    }
                }
                (endUs - positionUs) to false
            }
            if (item == player.currentMediaItem) onBuffered((cachedUs / 1_000_000).toInt().coerceAtLeast(0))
            if (!wroteSegment) delay(1000)
        }
    }

    companion object {
        private var disk: SimpleCache? = null

        private fun cacheLimit(directory: File) = (directory.totalSpace / 20).coerceIn(512 * MIB, 4096 * MIB)

        @Synchronized
        fun cache(context: Context): SimpleCache = disk ?: SimpleCache(
            File(context.cacheDir, "rezka-stream"),
            LeastRecentlyUsedCacheEvictor(cacheLimit(context.cacheDir)),
            StandaloneDatabaseProvider(context.applicationContext)
        ).also { disk = it }
    }
}

/** Fetch shorter HTTP ranges on slow links and resume at the first missing byte. */
@UnstableApi
private class AdaptiveRanges(
    private val upstream: DataSource,
    private val meter: DefaultBandwidthMeter
) : DataSource {
    private lateinit var original: DataSpec
    private var position = 0L
    private var end = Long.MAX_VALUE
    private var rangeEnd = 0L
    private var useRanges = false
    private var opened = false

    override fun addTransferListener(listener: TransferListener) = upstream.addTransferListener(listener)
    override fun getUri(): Uri? = upstream.uri
    override fun getResponseHeaders(): Map<String, List<String>> = upstream.responseHeaders

    override fun open(dataSpec: DataSpec): Long {
        original = dataSpec
        position = dataSpec.position
        useRanges = dataSpec.uri.lastPathSegment?.endsWith(".m4s") == true
        end = if (dataSpec.length == C.LENGTH_UNSET.toLong()) Long.MAX_VALUE else position + dataSpec.length
        opened = true
        if (!useRanges) return upstream.open(dataSpec)
        openRange()
        return if (end == Long.MAX_VALUE) C.LENGTH_UNSET.toLong() else end - position
    }

    private fun openRange() {
        val bytes = (meter.bitrateEstimate / 4).coerceIn(24_576L, 2_097_152L)
        val length = minOf(end - position, bytes)
        val count = upstream.open(original.subrange(position - original.position, length))
        val total = upstream.responseHeaders.entries
            .firstOrNull { it.key.equals("Content-Range", ignoreCase = true) }
            ?.value?.firstOrNull()?.substringAfterLast('/')?.toLongOrNull()
        if (total != null) end = minOf(end, total)
        rangeEnd = minOf(end, position + if (count < 0) length else count)
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (!useRanges) return upstream.read(buffer, offset, length)
        if (length == 0) return 0
        if (position >= end) return C.RESULT_END_OF_INPUT
        if (position == rangeEnd) {
            upstream.close()
            openRange()
        }
        val count = upstream.read(buffer, offset, minOf(length.toLong(), rangeEnd - position).toInt())
        if (count > 0) position += count
        if (count == C.RESULT_END_OF_INPUT && position < end) throw java.io.EOFException()
        return count
    }

    override fun close() {
        if (!opened) return
        opened = false
        upstream.close()
    }
}
