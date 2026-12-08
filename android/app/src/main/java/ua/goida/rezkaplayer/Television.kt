package ua.goida.rezkaplayer

import android.view.KeyEvent
import androidx.compose.foundation.border
import androidx.compose.foundation.focusGroup
import androidx.compose.foundation.layout.*
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.composed
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusProperties
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusRestorer
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.unit.dp

internal val LocalTelevision = staticCompositionLocalOf { false }
internal val destinations = listOf("rezka" to "Резка", "youtube" to "YouTube", "settings" to "Настройки")

internal fun Modifier.tvFocus(shape: Shape): Modifier = composed {
    if (!LocalTelevision.current) return@composed this
    var focused by remember { mutableStateOf(false) }
    val outline = if (focused) MaterialTheme.colorScheme.primary else Color.Transparent
    onFocusChanged { focused = it.isFocused }.border(3.dp, outline, shape)
}

internal fun Modifier.tvKeyboard(): Modifier = composed {
    if (!LocalTelevision.current) return@composed this
    val keyboard = LocalSoftwareKeyboardController.current
    onPreviewKeyEvent { key ->
        val event = key.nativeKeyEvent
        if (event.keyCode != KeyEvent.KEYCODE_DPAD_CENTER) return@onPreviewKeyEvent false
        if (event.action == KeyEvent.ACTION_UP) keyboard?.show()
        true
    }
}

@Composable
internal fun TvNavigation(page: String, contentFocus: FocusRequester, changePage: (String) -> Unit) {
    val selectedFocus = remember { FocusRequester() }
    LaunchedEffect(Unit) { selectedFocus.requestFocus() }
    Column(
        modifier = Modifier.width(176.dp).focusRestorer(selectedFocus).focusGroup(),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Text(
            "Резка Плеер",
            modifier = Modifier.padding(start = 16.dp, bottom = 10.dp),
            color = MaterialTheme.colorScheme.primary,
            style = MaterialTheme.typography.titleLarge
        )
        destinations.forEach { (key, label) ->
            val selected = page == key
            val shape = MaterialTheme.shapes.large
            Surface(
                onClick = { if (!selected) changePage(key) },
                modifier = Modifier.fillMaxWidth().height(56.dp)
                    .then(if (selected) Modifier.focusRequester(selectedFocus) else Modifier)
                    .focusProperties { right = contentFocus }
                    .tvFocus(shape),
                shape = shape,
                color = if (selected) MaterialTheme.colorScheme.primaryContainer
                else MaterialTheme.colorScheme.surfaceContainer,
                contentColor = if (selected) MaterialTheme.colorScheme.onPrimaryContainer
                else MaterialTheme.colorScheme.onSurface
            ) {
                Box(Modifier.padding(horizontal = 16.dp), contentAlignment = Alignment.CenterStart) {
                    Text(label, style = MaterialTheme.typography.titleMedium)
                }
            }
        }
    }
}
