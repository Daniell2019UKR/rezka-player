package ua.goida.rezkaplayer

import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.os.Bundle
import android.os.SystemClock
import android.view.KeyEvent
import android.view.View
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.focusable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusRestorer
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.onKeyEvent
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.PlayerView
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private sealed interface WatchTarget {
    data class Rezka(val selection: Selection) : WatchTarget
    data class YouTube(val id: String, val title: String = "YouTube") : WatchTarget
}

class MainActivity : ComponentActivity() {
    private var shared by mutableStateOf("")
    private var foreground by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(android.graphics.Color.rgb(15, 23, 20))
        )
        shared = intent.getStringExtra(Intent.EXTRA_TEXT).orEmpty()
        val prefs = getSharedPreferences("player", MODE_PRIVATE)
        setContent {
            val colors = darkColorScheme(
                primary = Color(0xFFA0E0C5), onPrimary = Color(0xFF003827),
                primaryContainer = Color(0xFF1C513F), onPrimaryContainer = Color(0xFFBBFCE0),
                secondaryContainer = Color(0xFF263C35), onSecondaryContainer = Color(0xFFD7EEE5),
                background = Color(0xFF0F1714), surface = Color(0xFF14201B),
                surfaceContainer = Color(0xFF1D2A25), surfaceContainerHigh = Color(0xFF2A3932),
                onSurface = Color(0xFFE2EEE8), onSurfaceVariant = Color(0xFFBDD0C5),
            )
            MaterialExpressiveTheme(colorScheme = colors) {
                val television = LocalConfiguration.current.uiMode and Configuration.UI_MODE_TYPE_MASK ==
                    Configuration.UI_MODE_TYPE_TELEVISION
                CompositionLocalProvider(LocalTelevision provides television) {
                    App(prefs, shared, foreground)
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        foreground = true
    }

    override fun onStop() {
        foreground = false
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        shared = intent.getStringExtra(Intent.EXTRA_TEXT).orEmpty()
    }
}

@Composable
private fun App(prefs: SharedPreferences, shared: String, foreground: Boolean) {
    val television = LocalTelevision.current
    val scope = rememberCoroutineScope()
    val tvContent = remember { FocusRequester() }
    val tvEntry = if (television) Modifier.focusRequester(tvContent) else Modifier
    var server by rememberSaveable {
        val saved = prefs.getString("server", null)
        mutableStateOf(if (saved == null || saved == "https://mac.west-bangus.ts.net:9449") "https://player.goida.pp.ua" else saved)
    }
    var token by remember { mutableStateOf(prefs.getString("token", "").orEmpty()) }
    var settings by remember { mutableStateOf(BufferSettings(prefs.getInt("start", 12), prefs.getInt("ahead", 120), prefs.getInt("next", 20))) }
    var page by rememberSaveable { mutableStateOf(if (token.isEmpty()) "settings" else "rezka") }
    var query by rememberSaveable { mutableStateOf("") }
    var youtube by rememberSaveable { mutableStateOf("") }
    var youtubeResults by remember { mutableStateOf<List<YouTubeVideo>>(emptyList()) }
    var movies by remember { mutableStateOf<List<Movie>>(emptyList()) }
    var movie by remember { mutableStateOf<Movie?>(null) }
    var dubs by remember { mutableStateOf<List<Dub>>(emptyList()) }
    var pickedDub by remember { mutableStateOf<Dub?>(null) }
    var selection by remember { mutableStateOf<Selection?>(null) }
    var qualities by remember { mutableStateOf<List<String>>(emptyList()) }
    var watch by remember { mutableStateOf<WatchTarget?>(null) }
    var fullscreen by remember { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var notice by remember { mutableStateOf("") }
    var operation by remember { mutableStateOf<Job?>(null) }
    val api = remember(server, token) { PlayerApi(server.trim(), token.trim()) }

    fun run(action: suspend () -> Unit) {
        operation?.cancel()
        operation = scope.launch {
            busy = true
            notice = ""
            try {
                action()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (e: Exception) {
                notice = e.localizedMessage ?: "Проверьте подключение и повторите"
            } finally {
                busy = false
            }
        }
    }

    fun changePage(target: String) {
        operation?.cancel()
        fullscreen = false
        watch = null
        notice = ""
        page = target
    }

    fun choose(dub: Dub, episode: Episode?) {
        val item = Selection(checkNotNull(movie), dub, episode)
        selection = item
        qualities = emptyList()
        run {
            qualities = api.qualities(item)
            if (qualities.isEmpty()) notice = "Нет доступных вариантов качества"
        }
    }

    fun submitYouTube() {
        val input = youtube.trim()
        if (input.isEmpty() || token.isBlank() || busy) return
        val id = youtubeId(input)
        if (id != null) {
            notice = ""
            watch = WatchTarget.YouTube(id)
        } else if ("://" in input) {
            notice = "Проверьте ссылку на видео YouTube"
        } else {
            youtubeResults = emptyList()
            run {
                val matches = api.searchYouTube(input)
                if (youtube.trim() == input) {
                    youtubeResults = matches
                    if (matches.isEmpty()) notice = "По этому запросу ничего не найдено"
                }
            }
        }
    }

    LaunchedEffect(shared) {
        if (shared.isBlank()) return@LaunchedEffect
        val link = Regex("https?://[^\\s]+").find(shared)?.value ?: shared
        val id = youtubeId(link)
        if (id != null) {
            changePage("youtube")
            youtube = link
            youtubeResults = emptyList()
            if (token.isNotBlank()) watch = WatchTarget.YouTube(id)
        } else {
            changePage(if (token.isBlank()) "settings" else "rezka")
            query = link
        }
    }

    BackHandler(watch != null || movie != null || page != "rezka") {
        when {
            fullscreen -> fullscreen = false
            watch != null -> watch = null
            page != "rezka" -> changePage("rezka")
            choiceIsOpen(pickedDub, selection) -> {
                operation?.cancel()
                if (selection != null && pickedDub?.episodes?.isNotEmpty() == true) {
                    selection = null
                } else {
                    selection = null
                    pickedDub = null
                }
                notice = ""
            }
            else -> {
                operation?.cancel()
                movie = null
                notice = ""
            }
        }
    }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        bottomBar = {
            if (watch == null && !television) {
                NavigationBar(containerColor = MaterialTheme.colorScheme.surfaceContainer) {
                    destinations.forEach { (key, label) ->
                        NavigationBarItem(
                            selected = page == key,
                            onClick = { changePage(key) },
                            icon = { Text(when (key) { "rezka" -> "▶"; "youtube" -> "▷"; else -> "⚙" }) },
                            label = { Text(label) }
                        )
                    }
                }
            }
        }
    ) { insets ->
        val active = watch
        Box(Modifier.fillMaxSize().then(if (fullscreen || television) Modifier else Modifier.padding(insets)), contentAlignment = Alignment.TopCenter) {
            if (active != null) {
                WatchScreen(active, api, settings, foreground, fullscreen || television, { fullscreen = it }) { watch = null }
                return@Box
            }
            Row(
                Modifier.fillMaxSize().then(
                    if (television) Modifier.padding(horizontal = 32.dp, vertical = 24.dp) else Modifier
                ),
                horizontalArrangement = if (television) Arrangement.spacedBy(30.dp) else Arrangement.Center
            ) {
                if (television) TvNavigation(page, tvContent, ::changePage)
                LazyColumn(
                    if (television) Modifier.weight(1f).fillMaxHeight().focusRestorer()
                    else Modifier.widthIn(max = 640.dp).fillMaxWidth(),
                    contentPadding = if (television) PaddingValues(top = 8.dp, bottom = 20.dp, start = 4.dp, end = 20.dp)
                    else PaddingValues(horizontal = 20.dp, vertical = 18.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    item {
                        Text(
                            when (page) { "youtube" -> "YouTube"; "settings" -> "Настройки"; else -> movie?.title ?: "Резка" },
                            style = MaterialTheme.typography.displaySmall
                        )
                    }
                    when (page) {
                        "settings" -> {
                            item {
                                OutlinedTextField(server, { server = it }, label = { Text("Адрес сервера") }, singleLine = true, modifier = Modifier.fillMaxWidth().then(tvEntry).tvKeyboard())
                            }
                            item {
                                OutlinedTextField(token, { token = it }, label = { Text("Ключ доступа") }, visualTransformation = PasswordVisualTransformation(), singleLine = true, modifier = Modifier.fillMaxWidth().tvKeyboard())
                            }
                            item {
                                Surface(shape = RoundedCornerShape(28.dp), color = MaterialTheme.colorScheme.surfaceContainer) {
                                    Column(Modifier.fillMaxWidth().padding(18.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                        Text("Буфер в дороге", style = MaterialTheme.typography.titleLarge)
                                        BufferSlider("Перед стартом", settings.start, 3..30) { settings = settings.copy(start = it) }
                                        BufferSlider("Запас вперёд", settings.ahead, 30..MAX_AHEAD_SECONDS) { settings = settings.copy(ahead = it) }
                                        BufferSlider("Следующая серия", settings.next, 0..60) { settings = settings.copy(next = it) }
                                    }
                                }
                            }
                            item {
                                BigButton("Сохранить настройки", server.startsWith("https://") && token.trim().length >= 32) {
                                    prefs.edit().putString("server", server.trim()).putString("token", token.trim())
                                        .putInt("start", settings.start).putInt("ahead", settings.ahead).putInt("next", settings.next).apply()
                                    changePage("rezka")
                                }
                            }
                            item { UpdatesSettings() }
                        }
                        "youtube" -> {
                            val directLink = youtubeId(youtube) != null || "://" in youtube
                            item {
                                OutlinedTextField(
                                    youtube,
                                    { youtube = it; youtubeResults = emptyList(); notice = "" },
                                    label = { Text("Название или ссылка YouTube") },
                                    singleLine = true,
                                    keyboardOptions = KeyboardOptions(imeAction = if (directLink) ImeAction.Go else ImeAction.Search),
                                    keyboardActions = KeyboardActions(onSearch = { submitYouTube() }, onGo = { submitYouTube() }),
                                    modifier = Modifier.fillMaxWidth().then(tvEntry).tvKeyboard()
                                )
                            }
                            item {
                                BigButton(
                                    if (directLink) "Смотреть через сервер" else "Найти видео",
                                    youtube.isNotBlank() && token.isNotBlank() && !busy,
                                    ::submitYouTube
                                )
                            }
                            if (token.isBlank()) item {
                                TextButton({ changePage("settings") }) { Text("Подключить сервер") }
                            }
                            items(youtubeResults) { video ->
                                ChoiceRow(video.title, video.details) {
                                    watch = WatchTarget.YouTube(video.id, video.title)
                                }
                            }
                        }
                        else -> {
                            if (movie == null) {
                                item {
                                    OutlinedTextField(query, { query = it }, label = { Text("Название или ссылка на Резку") }, singleLine = true, modifier = Modifier.fillMaxWidth().then(tvEntry).tvKeyboard())
                                }
                                item {
                                    BigButton("Найти видео", query.isNotBlank() && !busy && token.isNotBlank()) {
                                        run {
                                            movies = api.search(query)
                                            if (movies.isEmpty()) notice = "По этому запросу ничего не найдено"
                                        }
                                    }
                                }
                                if (token.isBlank()) item {
                                    TextButton({ changePage("settings") }) { Text("Подключить сервер") }
                                }
                                items(movies) { found ->
                                    ChoiceRow(found.title, found.details, found.poster) {
                                        movie = found
                                        dubs = emptyList()
                                        selection = null
                                        pickedDub = null
                                        run {
                                            dubs = api.dubs(found)
                                            if (dubs.isEmpty()) notice = "Озвучки не найдены"
                                        }
                                    }
                                }
                            } else {
                                item {
                                    TextButton(onClick = {
                                        operation?.cancel()
                                        if (selection != null && pickedDub?.episodes?.isNotEmpty() == true) {
                                            selection = null
                                        } else if (pickedDub != null || selection != null) {
                                            selection = null
                                            pickedDub = null
                                        } else movie = null
                                        notice = ""
                                    }, modifier = tvEntry) { Text("Назад") }
                                }
                                val item = selection
                                val dub = pickedDub
                                when {
                                    item != null -> {
                                        item { Text(item.episode?.toString() ?: "Качество видео", style = MaterialTheme.typography.titleLarge) }
                                        items(qualities) { quality ->
                                            ChoiceRow(quality, "") { watch = WatchTarget.Rezka(item.copy(quality = quality)) }
                                        }
                                        if (!busy && qualities.isEmpty()) item {
                                            TextButton(onClick = { choose(item.dub, item.episode) }) { Text("Повторить запрос") }
                                        }
                                    }
                                    dub != null -> {
                                        item { Text(dub.name, style = MaterialTheme.typography.titleLarge) }
                                        items(dub.episodes) { episode -> ChoiceRow(episode.toString(), "") { choose(dub, episode) } }
                                    }
                                    else -> {
                                        item { Text("Озвучка", style = MaterialTheme.typography.titleLarge) }
                                        items(dubs) { voice ->
                                            ChoiceRow(voice.name, "") {
                                                pickedDub = voice
                                                if (voice.episodes.isEmpty()) choose(voice, null)
                                            }
                                        }
                                        if (!busy && dubs.isEmpty()) item {
                                            TextButton(onClick = { run { movie?.let { dubs = api.dubs(it) } } }) { Text("Повторить запрос") }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    item {
                        AnimatedVisibility(busy) { LinearWavyProgressIndicator(Modifier.fillMaxWidth()) }
                        if (notice.isNotEmpty()) Text(notice, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
        }
    }
}

private fun choiceIsOpen(dub: Dub?, selection: Selection?) = dub != null || selection != null

@Composable
internal fun BigButton(label: String, enabled: Boolean, action: () -> Unit) {
    val television = LocalTelevision.current
    Button(
        action,
        enabled = enabled,
        modifier = Modifier.fillMaxWidth().heightIn(min = if (television) 60.dp else 54.dp)
            .tvFocus(MaterialTheme.shapes.extraLarge)
    ) {
        Text(label, style = MaterialTheme.typography.titleMedium)
    }
}

@Composable
private fun ChoiceRow(title: String, details: String, poster: String? = null, action: () -> Unit) {
    val television = LocalTelevision.current
    val shape = RoundedCornerShape(22.dp)
    Surface(
        onClick = action,
        modifier = Modifier.tvFocus(shape),
        color = MaterialTheme.colorScheme.surfaceContainer,
        shape = shape
    ) {
        Row(
            Modifier.fillMaxWidth().heightIn(min = if (television) 60.dp else 54.dp).padding(15.dp),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            if (poster != null) MoviePoster(poster)
            Column(Modifier.weight(1f)) {
                Text(title, style = MaterialTheme.typography.titleMedium)
                if (details.isNotBlank()) Text(details, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            Text("›", style = MaterialTheme.typography.titleLarge)
        }
    }
}

@Composable
private fun BufferSlider(label: String, value: Int, range: IntRange, update: (Int) -> Unit) {
    val duration = when {
        value < 60 -> "$value с"
        value % 60 == 0 -> "${value / 60} мин"
        else -> "${value / 60} мин ${value % 60} с"
    }
    Column {
        Text("$label · $duration")
        Slider(
            value.toFloat(), { update(kotlin.math.round(it).toInt()) },
            valueRange = range.first.toFloat()..range.last.toFloat(),
            steps = if (range.last == MAX_AHEAD_SECONDS) (range.last - range.first) / 30 - 1 else 0
        )
    }
}

@androidx.annotation.OptIn(UnstableApi::class)
@Composable
private fun WatchScreen(
    target: WatchTarget,
    api: PlayerApi,
    settings: BufferSettings,
    foreground: Boolean,
    fullscreen: Boolean,
    setFullscreen: (Boolean) -> Unit,
    close: () -> Unit
) {
    val context = LocalContext.current
    val television = LocalTelevision.current
    val activity = context as? ComponentActivity
    val first = (target as? WatchTarget.Rezka)?.selection
    val title = when (target) {
        is WatchTarget.Rezka -> target.selection.movie.title
        is WatchTarget.YouTube -> target.title
    }
    val playback = remember(target, api, settings) {
        Playback(context, api, settings, Playback.cache(context))
    }
    val player = playback.player
    val tvPlayerFocus = remember { FocusRequester() }
    var controlsVisible by remember(player) { mutableStateOf(false) }
    val playerView = remember(context, player, television) {
        object : PlayerView(context) {
            private var openingKey: Int? = null

            override fun dispatchKeyEvent(event: KeyEvent): Boolean {
                if (television && event.keyCode in playbackConfirmKeys) {
                    if (event.action == KeyEvent.ACTION_UP && openingKey == event.keyCode) {
                        openingKey = null
                        return true
                    }
                    if (event.action == KeyEvent.ACTION_DOWN) {
                        if (event.repeatCount > 0 && openingKey == event.keyCode) return true
                        if (event.repeatCount == 0 && !isControllerFullyVisible) {
                            openingKey = event.keyCode
                            showController()
                            findViewById<View>(androidx.media3.ui.R.id.exo_play_pause)?.requestFocus()
                            return true
                        }
                    }
                }
                return super.dispatchKeyEvent(event)
            }
        }.apply {
            this.player = player
            setEnableComposeSurfaceSyncWorkaround(true)
            setControllerVisibilityListener(PlayerView.ControllerVisibilityListener { controlsVisible = it == View.VISIBLE })
            controlsVisible = isControllerFullyVisible
            findViewById<View>(androidx.media3.ui.R.id.exo_duration)?.visibility = View.GONE
            if (!television) setFullscreenButtonClickListener { setFullscreen(it) }
        }
    }
    LaunchedEffect(television, playerView) {
        if (television) tvPlayerFocus.requestFocus()
    }
    var current by remember(target) { mutableStateOf(first) }
    var status by remember(target) { mutableStateOf("Сервер получает видео") }
    var nextStatus by remember(target) { mutableStateOf("") }
    var error by remember(target) { mutableStateOf("") }
    var buffered by remember(target) { mutableIntStateOf(0) }
    var diskBuffered by remember(player) { mutableIntStateOf(0) }
    val availableBuffer = maxOf(buffered, diskBuffered)
    var started by remember(target) { mutableStateOf(false) }
    var initialTarget by remember(target) { mutableIntStateOf(settings.start) }
    var ready by remember(target) { mutableStateOf(false) }
    var attempt by remember(target) { mutableIntStateOf(0) }
    var resumeOnStart by remember(target) { mutableStateOf(false) }
    var networkFailure by remember(target) { mutableStateOf(false) }
    val queued = remember(target) { mutableMapOf<Int, Selection>() }
    val durations = remember(player) { mutableMapOf<Int, Long>() }
    var durationMs by remember(player) { mutableLongStateOf(0L) }

    fun updateDuration() {
        durationMs = durations[player.currentMediaItemIndex]
            ?: player.duration.takeIf { !player.isCurrentMediaItemLive && !player.isCurrentMediaItemDynamic && it > 0 }
            ?: 0L
    }

    DisposableEffect(activity, fullscreen, television) {
        if (!fullscreen || activity == null) return@DisposableEffect onDispose {}
        val initialOrientation = activity.requestedOrientation
        val window = activity.window
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        val initialBehavior = controller.systemBarsBehavior
        controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        controller.hide(WindowInsetsCompat.Type.systemBars())
        if (!television) activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        onDispose {
            if (!television) activity.requestedOrientation = initialOrientation
            controller.systemBarsBehavior = initialBehavior
            controller.show(WindowInsetsCompat.Type.systemBars())
        }
    }

    DisposableEffect(player) {
        val window = activity?.window
        window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        val listener = object : Player.Listener {
            override fun onMediaItemTransition(mediaItem: androidx.media3.common.MediaItem?, reason: Int) {
                queued[player.currentMediaItemIndex]?.let { current = it }
                diskBuffered = 0
                updateDuration()
            }
            override fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) {
                updateDuration()
            }
            override fun onPlayerError(failure: PlaybackException) {
                networkFailure = failure.errorCode in 2001..2004
                error = if (networkFailure) "Связь прервалась. Ждём сеть…" else "Видео не удалось воспроизвести"
            }
        }
        player.addListener(listener)
        onDispose {
            window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            player.removeListener(listener)
            player.release()
        }
    }

    LaunchedEffect(foreground) {
        if (!foreground) {
            resumeOnStart = player.playWhenReady
            player.pause()
        } else if (resumeOnStart) player.play()
    }

    LaunchedEffect(target, attempt) {
        if (ready) {
            player.prepare()
            return@LaunchedEffect
        }
        try {
            val media = when (target) {
                is WatchTarget.Rezka -> api.prepare(target.selection) { status = it }
                is WatchTarget.YouTube -> api.prepareYouTube(target.id) { status = it }
            }
            status = "Наполняем буфер"
            if (first != null) queued[0] = first
            media.durationMs?.let { durations[0] = it }
            player.setMediaSource(playback.source(media.url), 0L)
            player.prepare()
            ready = true
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (failure: Exception) {
            error = failure.localizedMessage ?: "Не удалось открыть видео"
        }
    }

    LaunchedEffect(current, ready) {
        if (!ready || settings.next == 0) return@LaunchedEffect
        val next = current?.next() ?: return@LaunchedEffect
        val index = player.currentMediaItemIndex + 1
        if (queued[index] == next) return@LaunchedEffect
        nextStatus = "Готовим следующую серию"
        try {
            val media = api.prepare(next) { progress -> nextStatus = "Следующая серия · $progress" }
            queued[index] = next
            media.durationMs?.let { durations[index] = it }
            player.addMediaSource(playback.source(media.url))
            nextStatus = "Следующая серия в очереди"
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            nextStatus = "Следующая серия в выбранном качестве недоступна"
        }
    }

    LaunchedEffect(ready, foreground) {
        if (!ready) return@LaunchedEffect
        val bufferingSince = SystemClock.elapsedRealtime()
        while (true) {
            buffered = (player.totalBufferedDuration / 1000).toInt()
            if (!started) {
                val elapsed = (SystemClock.elapsedRealtime() - bufferingSince) / 1000
                val slowFill = elapsed >= 5 && buffered < elapsed
                val currentTarget = if (slowFill) minOf(settings.minimum, settings.start + 8) else settings.start
                initialTarget = maxOf(initialTarget, currentTarget, playback.startupSeconds(settings))
            }
            if (foreground && !started && player.playbackState == Player.STATE_READY &&
                (buffered >= initialTarget || (!player.isCurrentMediaItemLive && player.bufferedPercentage == 100))
            ) {
                started = true
                status = ""
                player.play()
            }
            if (foreground && networkFailure && player.playerError != null) {
                delay(2500)
                networkFailure = false
                error = ""
                player.prepare()
            }
            if (started && error.isBlank()) {
                status = if (player.playbackState == Player.STATE_BUFFERING) "Пополняем буфер" else ""
            }
            delay(500)
        }
    }

    LaunchedEffect(player, started, foreground) {
        if (started && foreground && settings.ahead > MEMORY_AHEAD_SECONDS) {
            playback.fillDiskBuffer { diskBuffered = it }
        }
    }

    val landscape = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE
    val retry: () -> Unit = {
        error = ""
        networkFailure = false
        attempt++
    }
    Column(
        if (fullscreen) Modifier.fillMaxSize()
        else Modifier.widthIn(max = 920.dp).fillMaxSize().padding(horizontal = 16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        if (!fullscreen) {
            if (landscape) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    TextButton(close) { Text("Назад") }
                    Text(title, style = MaterialTheme.typography.titleMedium, maxLines = 1)
                }
            } else {
                TextButton(close) { Text("Назад") }
                Text(title, style = MaterialTheme.typography.headlineMedium)
            }
            current?.let { item ->
                Text(listOfNotNull(item.episode?.toString(), item.quality).joinToString(" · "), color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        Box(
            Modifier.fillMaxWidth().then(
                if (fullscreen || landscape) Modifier.weight(1f) else Modifier.aspectRatio(16f / 9f)
            )
        ) {
            AndroidView(
                factory = { playerView },
                update = { if (!television) it.setFullscreenButtonState(fullscreen) },
                modifier = Modifier.matchParentSize().then(
                    if (television) Modifier.focusRequester(tvPlayerFocus).focusable().onKeyEvent {
                        val event = it.nativeKeyEvent
                        event.keyCode != android.view.KeyEvent.KEYCODE_BACK && playerView.dispatchKeyEvent(event)
                    } else Modifier
                )
            )
            if (controlsVisible && durationMs > 0) {
                Surface(
                    Modifier.align(Alignment.TopEnd).padding(if (television) 24.dp else 12.dp),
                    color = Color.Black.copy(alpha = 0.75f),
                    contentColor = Color.White,
                    shape = MaterialTheme.shapes.small
                ) {
                    Text("Всего ${formatDuration(durationMs)}", Modifier.padding(horizontal = 10.dp, vertical = 6.dp))
                }
            }
            if (fullscreen && error.isEmpty() && status.isNotBlank()) {
                Surface(
                    modifier = Modifier.align(Alignment.TopCenter).padding(20.dp),
                    color = MaterialTheme.colorScheme.surfaceContainer,
                    shape = MaterialTheme.shapes.medium
                ) {
                    Text(
                        if (availableBuffer == 0) status else "$status · ${formatDuration(availableBuffer * 1000L)}",
                        modifier = Modifier.padding(horizontal = 20.dp, vertical = 12.dp)
                    )
                }
            }
            if (fullscreen && error.isNotEmpty()) {
                Surface(
                    modifier = Modifier.align(Alignment.TopCenter).padding(16.dp),
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.surfaceContainerHigh
                ) {
                    Row(Modifier.padding(start = 16.dp, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(error, color = MaterialTheme.colorScheme.error)
                        TextButton(retry) { Text("Повторить") }
                    }
                }
            }
        }
        if (!fullscreen) {
            Text(if (availableBuffer == 0) status else "В буфере ${formatDuration(availableBuffer * 1000L)}", style = MaterialTheme.typography.titleMedium)
            if (status.isNotEmpty() || availableBuffer > 0) {
                val bufferTarget = if (started) settings.ahead else initialTarget
                if (availableBuffer == 0 && !ready) LinearWavyProgressIndicator(Modifier.fillMaxWidth())
                else LinearWavyProgressIndicator({ (availableBuffer.toFloat() / bufferTarget).coerceIn(0f, 1f) }, Modifier.fillMaxWidth())
            }
            if (nextStatus.isNotEmpty()) Text(nextStatus, color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (error.isNotEmpty()) {
                Text(error, color = MaterialTheme.colorScheme.error)
                TextButton(retry) { Text("Повторить") }
            }
        }
    }
}

private val playbackConfirmKeys = setOf(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER)

private fun formatDuration(milliseconds: Long): String {
    val seconds = milliseconds / 1000
    val minutes = (seconds / 60 % 60).toString().padStart(2, '0')
    val remainder = (seconds % 60).toString().padStart(2, '0')
    return if (seconds >= 3600) "${seconds / 3600}:$minutes:$remainder" else "${seconds / 60}:$remainder"
}
