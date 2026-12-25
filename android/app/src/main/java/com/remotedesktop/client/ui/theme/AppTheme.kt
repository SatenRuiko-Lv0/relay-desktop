package com.remotedesktop.client.ui.theme

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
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
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.core.view.WindowInsetsControllerCompat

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

private tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext?.findActivity()
    else -> null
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
    val configuration = LocalConfiguration.current
    val systemDark = isSystemInDarkTheme()
    val darkTheme = when (themeMode) {
        ThemeMode.LIGHT -> false
        ThemeMode.DARK -> true
        ThemeMode.SYSTEM -> systemDark
    }

    val colorScheme = remember(darkTheme, useMonet, context, configuration) {
        val baseAccent = if (darkTheme) AppleSystemBlueDark else AppleSystemBlueLight
        if (useMonet && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (darkTheme) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        } else if (darkTheme) {
            darkColorScheme(
                primary = baseAccent,
                onPrimary = Color.White,
                primaryContainer = Color(0xFF202228),
                onPrimaryContainer = Color(0xFFF5F5F7),
                secondary = Color(0xFF9CA3AF),
                onSecondary = Color(0xFF0A0B0E),
                secondaryContainer = Color(0xFF23252C),
                onSecondaryContainer = Color(0xFFE4E4E7),
                tertiary = Color(0xFFB4B8C2),
                onTertiary = Color(0xFF0A0B0E),
                tertiaryContainer = Color(0xFF262930),
                onTertiaryContainer = Color(0xFFF4F4F5),
                background = Color(0xFF050507),
                onBackground = Color(0xFFF5F5F7),
                surface = Color(0xFF050507),
                onSurface = Color(0xFFF5F5F7),
                surfaceVariant = Color(0xFF1C1E24),
                onSurfaceVariant = Color(0xFFA1A1AA),
                surfaceContainer = Color(0xFF141518),
                surfaceContainerHigh = Color(0xFF1E1F24),
                surfaceContainerHighest = Color(0xFF282A30),
                outline = Color(0xFF2E3038),
                outlineVariant = Color(0xFF22242A),
                error = Color(0xFFFF453A),
                onError = Color(0xFF1A0504),
                errorContainer = Color(0xFF3F1210),
                onErrorContainer = Color(0xFFFFD5D2),
            )
        } else {
            lightColorScheme(
                primary = baseAccent,
                onPrimary = Color.White,
                primaryContainer = Color(0xFFEAECEF),
                onPrimaryContainer = Color(0xFF111827),
                secondary = Color(0xFF6B7280),
                onSecondary = Color.White,
                secondaryContainer = Color(0xFFE5E7EB),
                onSecondaryContainer = Color(0xFF1F2937),
                tertiary = Color(0xFF525866),
                onTertiary = Color.White,
                tertiaryContainer = Color(0xFFEAECEF),
                onTertiaryContainer = Color(0xFF111827),
                background = Color(0xFFF2F2F7),
                onBackground = Color(0xFF111827),
                surface = Color(0xFFF2F2F7),
                onSurface = Color(0xFF111827),
                surfaceVariant = Color(0xFFE8E9EE),
                onSurfaceVariant = Color(0xFF636366),
                surfaceContainer = Color(0xFFFFFFFF),
                surfaceContainerHigh = Color(0xFFE5E5EA),
                surfaceContainerHighest = Color(0xFFD8D8DF),
                outline = Color(0xFFC7C7CC),
                outlineVariant = Color(0xFFE5E5EA),
                error = Color(0xFFDC2626),
                onError = Color.White,
                errorContainer = Color(0xFFFEE2E2),
                onErrorContainer = Color(0xFF7F1D1D),
            )
        }
    }

    MaterialTheme(colorScheme = colorScheme) {
        LaunchedEffect(context, darkTheme, immersiveDarkStatus) {
            val window = context.findActivity()?.window ?: return@LaunchedEffect
            WindowInsetsControllerCompat(window, window.decorView).apply {
                isAppearanceLightStatusBars = !darkTheme && !immersiveDarkStatus
                isAppearanceLightNavigationBars = !darkTheme && !immersiveDarkStatus
            }
        }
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
