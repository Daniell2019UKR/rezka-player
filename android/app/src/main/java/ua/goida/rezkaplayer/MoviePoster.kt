package ua.goida.rezkaplayer

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.unit.dp
import java.io.ByteArrayOutputStream
import java.net.URL
import javax.net.ssl.HttpsURLConnection
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

@Composable
internal fun MoviePoster(address: String) {
    val poster by produceState<Bitmap?>(null, address) {
        value = null
        value = withContext(Dispatchers.IO) { runCatching { loadPoster(address) }.getOrNull() }
    }
    val bitmap = poster ?: return
    val width = if (LocalTelevision.current) 64.dp else 48.dp
    Image(
        bitmap.asImageBitmap(), contentDescription = null,
        modifier = Modifier.size(width, width * 1.5f).clip(RoundedCornerShape(8.dp)),
        contentScale = ContentScale.Crop
    )
}

private fun loadPoster(address: String): Bitmap? {
    val url = URL(address)
    if (url.protocol != "https" || url.userInfo != null) return null
    val connection = (url.openConnection() as HttpsURLConnection).apply {
        connectTimeout = 4_000
        readTimeout = 4_000
        instanceFollowRedirects = false
    }
    try {
        if (connection.responseCode != 200 || connection.contentType?.startsWith("image/") != true) return null
        val output = ByteArrayOutputStream()
        connection.inputStream.use { input ->
            val buffer = ByteArray(8192)
            while (true) {
                val count = input.read(buffer)
                if (count < 0) break
                if (output.size() + count > 512 * 1024) return null
                output.write(buffer, 0, count)
            }
        }
        val bytes = output.toByteArray()
        val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options)
        val largestSide = maxOf(options.outWidth, options.outHeight)
        if (largestSide !in 1..10_000) return null
        options.inSampleSize = Integer.highestOneBit(maxOf(1, largestSide / 320))
        options.inJustDecodeBounds = false
        return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options)
    } finally {
        connection.disconnect()
    }
}
