package ua.goida.rezkaplayer

import java.net.URL
import java.net.URLEncoder
import javax.net.ssl.HttpsURLConnection
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener

data class Movie(val title: String, val details: String, val url: String)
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
            Movie(it.getString("title"), it.getString("details"), it.getString("url"))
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

    suspend fun prepare(selection: Selection, onProgress: (String) -> Unit = {}): String {
        var job = fetch("/api/jobs", selection.json()) as JSONObject
        val id = job.getString("id")
        while (true) {
            when (job.getString("phase")) {
                "streaming", "complete" -> return server.trimEnd('/') + "/media/$id/index.m3u8"
                "failed" -> error("Сервер не смог подготовить выбранное качество")
                "queued" -> onProgress("В очереди на сервере")
                else -> onProgress("Сервер получает видео")
            }
            delay(1200)
            job = fetch("/api/jobs/$id") as JSONObject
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
