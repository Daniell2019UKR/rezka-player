package ua.goida.rezkaplayer

import android.content.Context
import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.util.UnstableApi
import androidx.media3.database.StandaloneDatabaseProvider
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.TransferListener
import androidx.media3.datasource.cache.CacheDataSource
import androidx.media3.datasource.cache.LeastRecentlyUsedCacheEvictor
import androidx.media3.datasource.cache.SimpleCache
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.hls.HlsMediaSource
import androidx.media3.exoplayer.upstream.DefaultBandwidthMeter
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy
import java.io.File

data class BufferSettings(val start: Int = 12, val ahead: Int = 120, val next: Int = 20) {
    val minimum get() = minOf(ahead, maxOf(30, start))
}

@UnstableApi
class Playback(context: Context, api: PlayerApi, settings: BufferSettings, cache: SimpleCache) {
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
                .setBufferDurationsMs(settings.minimum * 1000, settings.ahead * 1000, minOf(settings.start, 5) * 1000, settings.start * 1000)
                .setTargetBufferBytes(128 * 1024 * 1024)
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

    companion object {
        private var disk: SimpleCache? = null

        @Synchronized
        fun cache(context: Context): SimpleCache = disk ?: SimpleCache(
            File(context.cacheDir, "rezka-stream"),
            LeastRecentlyUsedCacheEvictor(512L * 1024 * 1024),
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
