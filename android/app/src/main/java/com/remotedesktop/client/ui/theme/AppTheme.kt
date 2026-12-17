package com.remotedesktop.client.ui.theme

import android.app.Activity
import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.core.view.WindowInsetsControllerCompat

import com.remotedesktop.client.ui.liquid.ProvideSharedGravityLighting

/** Clean neutral-accent System Blue tokens. */
val AppleSystemBlueLight = Color(0xFF007AFF)
val AppleSystemBlueDark = Color(0xFF0A84FF)

enum class ThemeMode(val id: Int) {
    SYSTEM(0),
    LIGHT(1),
    DARK(2);

    companion object {
        fun fromId(id: Int): ThemeMode = entries.find { it.id == id } ?: SYSTEM
    }
}

val LocalThemeMode = staticCompositionLocalOf { ThemeMode.SYSTEM }
val LocalEnableFloatingBottomBar = staticCompositionLocalOf { true }
val LocalUseMonet = staticCompositionLocalOf { false }
val LocalEnableLiquidGlass = staticCompositionLocalOf { true }
val LocalEnableBlur = staticCompositionLocalOf { true }

@Composable
@ReadOnlyComposable
fun isInDarkTheme(): Boolean = when (LocalThemeMode.current) {
    ThemeMode.LIGHT -> false
    ThemeMode.DARK -> true
    ThemeMode.SYSTEM -> isSystemInDarkTheme()
}

@Composable
@ReadOnlyComposable
fun appleAccentColor(): Color {
    return if (LocalUseMonet.current) {
        MaterialTheme.colorScheme.primary
    } else {
        if (isInDarkTheme()) AppleSystemBlueDark else AppleSystemBlueLight
    }
}

@Composable
fun AppTheme(
    themeMode: ThemeMode,
    useMonet: Boolean,
    enableFloatingBottomBar: Boolean,
    enableLiquidGlass: Boolean = true,
    enableBlur: Boolean = true,
    immersiveDarkStatus: Boolean = false,
    content: @Composable () -> Unit,
) {
    val context = LocalContext.current
    val systemDark = isSystemInDarkTheme()
    val darkTheme = when (themeMode) {
        ThemeMode.LIGHT -> false
        ThemeMode.DARK -> true
        ThemeMode.SYSTEM -> systemDark
    }

    val colorScheme = remember(darkTheme, useMonet, context) {
        val baseAccent = if (darkTheme) AppleSystemBlueDark else AppleSystemBlueLight
        if (useMonet && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (darkTheme) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        } else if (darkTheme) {
            darkColorScheme(
                primary = baseAccent,
                onPrimary = Color.White,
                primaryContainer = Color(0xFF132A4A),
                onPrimaryContainer = Color(0xFFD6E6FF),
                secondary = Color(0xFF5E5CE6),
                background = Color(0xFF0B0E14),
                onBackground = Color(0xFFF2F5FA),
                surface = Color(0xFF0B0E14),
                onSurface = Color(0xFFF2F5FA),
                surfaceContainer = Color(0xFF151B25),
                surfaceContainerHigh = Color(0xFF1E2634),
                surfaceContainerHighest = Color(0xFF283244),
                onSurfaceVariant = Color(0xFF94A3B8),
                outline = Color(0xFF334155),
                outlineVariant = Color(0xFF232C3B),
                error = Color(0xFFFF453A),
            )
        } else {
            lightColorScheme(
                primary = baseAccent,
                onPrimary = Color.White,
                primaryContainer = Color(0xFFDCEBFF),
                onPrimaryContainer = Color(0xFF002B5C),
                secondary = Color(0xFF5856D6),
                background = Color(0xFFF2F3F7),
                onBackground = Color(0xFF111827),
                surface = Color(0xFFF2F3F7),
                onSurface = Color(0xFF111827),
                surfaceContainer = Color(0xFFFFFFFF),
                surfaceContainerHigh = Color(0xFFE6E9F0),
                surfaceContainerHighest = Color(0xFFD9DEE8),
                onSurfaceVariant = Color(0xFF5B6472),
                outline = Color(0xFFC5CBD6),
                outlineVariant = Color(0xFFE5E7EB),
                error = Color(0xFFDC2626),
            )
        }
    }

    MaterialTheme(colorScheme = colorScheme) {
        LaunchedEffect(darkTheme, immersiveDarkStatus) {
            val window = (context as? Activity)?.window ?: return@LaunchedEffect
            WindowInsetsControllerCompat(window, window.decorView).apply {
                isAppearanceLightStatusBars = !darkTheme && !immersiveDarkStatus
                isAppearanceLightNavigationBars = !darkTheme && !immersiveDarkStatus
            }
        }
        ProvideSharedGravityLighting(enabled = enableLiquidGlass && enableBlur) {
            CompositionLocalProvider(
                LocalThemeMode provides themeMode,
                LocalEnableFloatingBottomBar provides enableFloatingBottomBar,
                LocalUseMonet provides useMonet,
                LocalEnableLiquidGlass provides enableLiquidGlass,
                LocalEnableBlur provides enableBlur,
                LocalContentColor provides MaterialTheme.colorScheme.onBackground,
            ) {
                content()
            }
        }
    }
}
