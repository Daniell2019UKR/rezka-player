package ua.goida.rezkaplayer

import java.net.URL
import java.net.URLEncoder
import java.io.IOException
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLHandshakeException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener

data class Movie(val title: String, val details: String, val url: String, val poster: String? = null)
data class PreparedMedia(val url: String, val durationMs: Long?)
data class YouTubeVideo(val id: String, val title: String, val details: String)
data class Episode(val season: Int, val number: Int) {
    override fun toString() = "Сезон $season · Серия $number"
}
data class Dub(val name: String, val episodes: List<Episode>)
data class Selection(val movie: Movie, val dub: Dub, val episode: Episode?, val quality: String = "") {
    fun json() = JSONObject().apply {
        put("url", movie.url)
        put("dubbing", dub.name)
        put("season", episode?.season ?: JSONObject.NULL)
        put("episode", episode?.number ?: JSONObject.NULL)
        put("quality", quality)
    }

    fun next(): Selection? {
        if (episode == null) return null
        val index = dub.episodes.indexOf(episode)
        return dub.episodes.getOrNull(index + 1)?.let { copy(episode = it) }
    }
}

class PlayerApi(val server: String, val token: String) {
    val headers = mapOf("Authorization" to "Bearer $token")

    private suspend fun fetch(path: String, body: JSONObject? = null): Any = withContext(Dispatchers.IO) {
        val url = URL(server.trimEnd('/') + path)
        require(url.protocol == "https") { "Нужен HTTPS-адрес сервера" }
        val connection = (url.openConnection() as HttpsURLConnection).apply {
            connectTimeout = 8_000
            readTimeout = 65_000
            instanceFollowRedirects = false
            setRequestProperty("Authorization", "Bearer $token")
        }
        try {
            if (body != null) {
                connection.requestMethod = "POST"
                connection.doOutput = true
                connection.setRequestProperty("Content-Type", "application/json")
                connection.outputStream.use { it.write(body.toString().toByteArray()) }
            }
            val status = connection.responseCode
            check(status in 200..299) {
                connection.errorStream?.bufferedReader()?.use {
                    runCatching { JSONObject(it.readText()).getString("error") }.getOrNull()
                } ?: "Ошибка сервера ($status)"
            }
            JSONTokener(connection.inputStream.bufferedReader().use { it.readText() }).nextValue()
        } finally {
            connection.disconnect()
        }
    }

    suspend fun search(query: String): List<Movie> =
        (fetch("/api/search?q=" + encode(query)) as JSONArray).objects().map {
            Movie(
                it.getString("title"), it.getString("details"), it.getString("url"),
                it.optString("poster", "").takeIf { url -> !it.isNull("poster") && url.isNotBlank() }
            )
        }

    suspend fun searchYouTube(query: String): List<YouTubeVideo> =
        (fetch("/api/youtube/search?q=" + encode(query)) as JSONArray).objects().map { result ->
            val channel = result.optString("channel", "").takeIf { it.isNotBlank() }
            val duration = result.optLong("duration", 0).takeIf { it > 0 }?.let {
                val minutes = (it / 60 % 60).toString().padStart(2, '0')
                val seconds = (it % 60).toString().padStart(2, '0')
                if (it >= 3600) "${it / 3600}:$minutes:$seconds" else "${it / 60}:$seconds"
            }
            YouTubeVideo(result.getString("id"), result.getString("title"), listOfNotNull(channel, duration).joinToString(" · "))
        }

    suspend fun dubs(movie: Movie): List<Dub> =
        (fetch("/api/tracks?url=" + encode(movie.url)) as JSONArray).objects().map { dub ->
            val seasons = dub.getJSONObject("seasons")
            val episodes = seasons.keys().asSequence().map(String::toInt).sorted().flatMap { season ->
                val entries = seasons.getJSONArray(season.toString())
                (0 until entries.length()).map { Episode(season, entries.getInt(it)) }
            }.toList()
            Dub(dub.getString("name"), episodes)
        }

    suspend fun qualities(selection: Selection): List<String> {
        val values = fetch("/api/qualities", selection.json()) as JSONArray
        return (0 until values.length()).map(values::getString)
    }

    suspend fun prepare(selection: Selection, onProgress: (String) -> Unit = {}): PreparedMedia =
        prepare("/api/jobs", selection.json(), onProgress)

    suspend fun prepareYouTube(id: String, onProgress: (String) -> Unit): PreparedMedia =
        prepare("/api/youtube/jobs", JSONObject().put("video_id", id), onProgress)

    private suspend fun prepare(path: String, body: JSONObject, onProgress: (String) -> Unit): PreparedMedia {
        suspend fun load(path: String, data: JSONObject? = null): JSONObject {
            var retryDelay = 750L
            while (true) {
                try {
                    return fetch(path, data) as JSONObject
                } catch (failure: SSLHandshakeException) {
                    throw failure
                } catch (_: IOException) {
                    onProgress("Ждём сеть")
                    delay(retryDelay)
                    retryDelay = (retryDelay * 2).coerceAtMost(8_000L)
                }
            }
        }
        var job = load(path, body)
        val id = job.getString("id")
        val statusPath = "/api/jobs/$id"
        if (job.getString("phase") in listOf("streaming", "complete")) job = load(statusPath)
        while (true) {
            val phase = job.getString("phase")
            when (phase) {
                "streaming", "complete" -> return PreparedMedia(
                    server.trimEnd('/') + "/media/$id/index.m3u8",
                    job.optLong("duration_ms").takeIf { it > 0 }
                )
                "failed" -> error("Сервер не смог подготовить видео")
                "queued" -> onProgress("В очереди на сервере")
                else -> onProgress("Сервер получает видео")
            }
            delay(if (phase == "preparing") 600 else 1200)
            job = load(statusPath)
        }
    }
}

private fun encode(value: String) = URLEncoder.encode(value, "UTF-8")
private fun JSONArray.objects() = List(length(), ::getJSONObject)

fun youtubeId(input: String): String? {
    val uri = android.net.Uri.parse(input.trim())
    if (uri.scheme !in listOf("https", "http")) return null
    val parts = uri.pathSegments
    val candidate = when (uri.host) {
        "youtu.be" -> parts.firstOrNull()
        "youtube.com", "www.youtube.com", "m.youtube.com" -> when (parts.firstOrNull()) {
            "watch" -> uri.getQueryParameter("v")
            "shorts", "live", "embed" -> parts.getOrNull(1)
            else -> null
        }
        else -> null
    }
    return candidate?.takeIf { it.matches(Regex("[A-Za-z0-9_-]{11}")) }
}
