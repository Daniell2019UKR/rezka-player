package ua.goida.rezkaplayer

import android.content.Context
import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.os.Build
import android.provider.Settings
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import androidx.core.content.pm.PackageInfoCompat
import androidx.core.net.toUri
import java.io.File
import java.net.URL
import javax.net.ssl.HttpsURLConnection
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

private const val REPO = "Daniell2019UKR/rezka-player"
private const val MAX_APK_BYTES = 150L * 1024 * 1024
private val apkName = Regex("rezka-player-([1-9][0-9]*)\\.apk")
private data class AppRelease(val label: String, val version: Long, val url: URL, val size: Long)

@Composable
internal fun UpdatesSettings() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var release by remember { mutableStateOf<AppRelease?>(null) }
    var busy by remember { mutableStateOf(false) }
    var note by remember { mutableStateOf("") }
    fun perform(status: String, action: suspend () -> Unit) {
        busy = true
        note = status
        scope.launch {
            try {
                action()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                note = failure.localizedMessage ?: "Действие не удалось"
            } finally {
                busy = false
            }
        }
    }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        BigButton("Проверить обновления", !busy) {
            release = null
            perform("Проверяем GitHub…") {
                val installed = installedPackage(context)
                release = withContext(Dispatchers.IO) { latestRelease(PackageInfoCompat.getLongVersionCode(installed)) }
                note = release?.let { "Доступна версия ${it.label}" } ?: "У вас последняя версия"
            }
        }
        release?.let { update ->
            BigButton("Установить обновление", !busy) {
                perform("Скачиваем обновление…") {
                    if (!context.packageManager.canRequestPackageInstalls()) {
                        context.startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, "package:${context.packageName}".toUri()))
                        note = "Разрешите установку для плеера и снова нажмите «Установить обновление»"
                    } else {
                        val apk = withContext(Dispatchers.IO) { downloadUpdate(context, update) }
                        val uri = FileProvider.getUriForFile(context, "${context.packageName}.updates", apk)
                        context.startActivity(Intent(Intent.ACTION_VIEW).apply {
                            setDataAndType(uri, "application/vnd.android.package-archive")
                            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                        })
                        note = "Подтвердите обновление в установщике Android"
                    }
                }
            }
        }
        if (note.isNotBlank()) Text(note)
    }
}

private fun latestRelease(installedVersion: Long): AppRelease? {
    val connection = connect(URL("https://api.github.com/repos/$REPO/releases/latest"))
    connection.setRequestProperty("Accept", "application/vnd.github+json")
    val release = try {
        val status = connection.responseCode
        check(status != 404) { "Публичные релизы пока недоступны" }
        check(status == 200) { "GitHub вернул ошибку ($status)" }
        val json = connection.inputStream.bufferedReader().use { reader ->
            val data = CharArray(256 * 1024)
            var length = 0
            while (length < data.size) {
                val count = reader.read(data, length, data.size - length)
                if (count < 0) break
                length += count
            }
            check(length in 1 until data.size) { "Не удалось прочитать данные релиза" }
            String(data, 0, length)
        }
        JSONObject(json)
    } finally {
        connection.disconnect()
    }
    val assets = release.getJSONArray("assets")
    for (index in 0 until assets.length()) {
        val asset = assets.getJSONObject(index)
        val version = apkName.matchEntire(asset.optString("name"))?.groupValues?.get(1)?.toLongOrNull() ?: continue
        if (version <= installedVersion) return null
        val address = URL(asset.getString("browser_download_url"))
        val size = asset.getLong("size")
        check(address.protocol == "https" && address.host == "github.com" && address.userInfo == null &&
            address.path.startsWith("/$REPO/releases/download/") && size in 1..MAX_APK_BYTES
        ) { "Некорректная ссылка на APK в релизе" }
        return AppRelease(release.getString("tag_name"), version, address, size)
    }
    error("В последнем релизе нет APK для обновления")
}

private fun connect(url: URL) = (url.openConnection() as HttpsURLConnection).apply {
    connectTimeout = 10_000
    readTimeout = 20_000
    instanceFollowRedirects = false
}

private fun openDownload(url: URL): HttpsURLConnection {
    var address = url
    repeat(5) {
        val connection = connect(address)
        try {
            val status = connection.responseCode
            if (status == 200) return connection
            check(status in setOf(301, 302, 303, 307, 308)) { "Не удалось скачать APK ($status)" }
            val location = checkNotNull(connection.getHeaderField("Location"))
            address = URL(address, location)
            check(address.protocol == "https" && address.userInfo == null &&
                address.host in setOf("github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com")
            ) { "GitHub перенаправил скачивание на неизвестный сервер" }
        } catch (failure: Exception) {
            connection.disconnect()
            throw failure
        }
        connection.disconnect()
    }
    error("Слишком много перенаправлений при скачивании APK")
}

private suspend fun downloadUpdate(context: Context, release: AppRelease): File {
    val directory = File(context.cacheDir, "updates").apply { mkdirs() }
    val download = File.createTempFile("rezka-", ".apk", directory)
    var verified = false
    try {
        val connection = openDownload(release.url)
        try {
            download.outputStream().use { output ->
                connection.inputStream.use { input ->
                    val buffer = ByteArray(64 * 1024)
                    var bytes = 0L
                    while (true) {
                        currentCoroutineContext().ensureActive()
                        val count = input.read(buffer)
                        if (count < 0) break
                        bytes += count
                        check(bytes <= release.size) { "Размер APK не совпадает с релизом" }
                        output.write(buffer, 0, count)
                    }
                    check(bytes == release.size) { "APK загрузился не полностью" }
                }
            }
        } finally {
            connection.disconnect()
        }
        val installed = installedPackage(context)
        val archive = context.packageManager.getPackageArchiveInfo(download.path, signingFlag())
        check(archive != null && archive.packageName == installed.packageName &&
            PackageInfoCompat.getLongVersionCode(archive) == release.version &&
            release.version > PackageInfoCompat.getLongVersionCode(installed) &&
            signers(archive).isNotEmpty() && signers(archive) == signers(installed)
        ) { "Пакет, версия или подпись APK не совпадают" }
        directory.listFiles()?.filter { it != download }?.forEach { it.delete() }
        verified = true
        return download
    } finally {
        if (!verified) download.delete()
    }
}

@Suppress("DEPRECATION")
private fun signingFlag(): Int = if (Build.VERSION.SDK_INT >= 28)
    PackageManager.GET_SIGNING_CERTIFICATES else PackageManager.GET_SIGNATURES

@Suppress("DEPRECATION")
private fun installedPackage(context: Context): PackageInfo =
    context.packageManager.getPackageInfo(context.packageName, signingFlag())

@Suppress("DEPRECATION")
private fun signers(info: PackageInfo) = if (Build.VERSION.SDK_INT >= 28)
    info.signingInfo?.apkContentsSigners.orEmpty().toSet() else info.signatures.orEmpty().toSet()
