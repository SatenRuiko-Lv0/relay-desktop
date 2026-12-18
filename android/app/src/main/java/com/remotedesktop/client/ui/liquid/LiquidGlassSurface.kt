package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.toggleableState
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import top.yukonga.miuix.kmp.blur.LayerBackdrop
import top.yukonga.miuix.kmp.blur.blur
import top.yukonga.miuix.kmp.blur.drawBackdrop
import top.yukonga.miuix.kmp.shader.isRenderEffectSupported
import kotlin.math.roundToInt

private val DefaultCardSquircle = ContinuousRoundedRectangle(22.dp)
private val DefaultTileSquircle = ContinuousRoundedRectangle(15.dp)

private val CardSheenDarkBrush = Brush.verticalGradient(
    0f to Color.White.copy(alpha = 0.11f),
    0.28f to Color.Transparent,
)
private val CardSheenLightBrush = Brush.verticalGradient(
    0f to Color.White.copy(alpha = 0.48f),
    0.28f to Color.Transparent,
)

private val RemoteFlatFillBrush = Brush.verticalGradient(listOf(Color(0xE8141821), Color(0xE8141821)))
private val RemoteFlatRimBrush = Brush.linearGradient(
    listOf(Color.White.copy(alpha = 0.14f), Color.White.copy(alpha = 0.14f)),
)
private val RemoteSpecularOverlayBrush = Brush.linearGradient(
    0f to Color.White.copy(alpha = 0.14f),
    0.38f to Color.White.copy(alpha = 0.03f),
    1f to Color.Transparent,
)

private val SwitchThumbLiquidBrush = Brush.verticalGradient(listOf(Color.White, Color(0xFFF1F5F9)))
private val SwitchThumbFlatBrush = Brush.verticalGradient(listOf(Color.White, Color.White))

private val FallbackDarkRimBrush = Brush.linearGradient(
    listOf(
        Color.White.copy(alpha = 0.36f),
        Color.White.copy(alpha = 0.10f),
        Color.White.copy(alpha = 0.24f),
    ),
)
private val FallbackLightRimBrush = Brush.linearGradient(
    listOf(
        Color.White,
        Color(0xFFCBD5E1).copy(alpha = 0.65f),
        Color.White,
    ),
)

/**
 * Luminous Apple iOS 26 ambient canvas rendered behind `MainShell` so Liquid Glass cards
 * and refractive floating bars catch soft specular color depth in both Light and Dark themes.
 */
@Composable
fun LiquidGlassAmbientBackground(
    isDark: Boolean,
    accent: Color,
    modifier: Modifier = Modifier,
) {
    val enabled = LocalEnableLiquidGlass.current
    val baseTop = if (isDark) Color(0xFF070B14) else Color(0xFFEAF1FC)
    val baseMid = if (isDark) Color(0xFF0B1120) else Color(0xFFF3F6FC)
    val baseBottom = if (isDark) Color(0xFF090D16) else Color(0xFFE8EEF8)

    Spacer(
        modifier = modifier
            .fillMaxSize()
            .drawWithCache {
                val bgBrush = Brush.verticalGradient(colors = listOf(baseTop, baseMid, baseBottom))
                if (!enabled) {
                    onDrawBehind { drawRect(brush = bgBrush) }
                } else {
                    val orb1Center = Offset(size.width * 0.14f, size.height * 0.08f)
                    val orb1Radius = size.minDimension * 0.72f
                    val orb1Brush = Brush.radialGradient(
                        colors = listOf(
                            accent.copy(alpha = if (isDark) 0.24f else 0.16f),
                            accent.copy(alpha = if (isDark) 0.08f else 0.05f),
                            Color.Transparent,
                        ),
                        center = orb1Center,
                        radius = orb1Radius,
                    )

                    val orb2Center = Offset(size.width * 0.90f, size.height * 0.36f)
                    val orb2Radius = size.minDimension * 0.68f
                    val orb2Color = if (isDark) Color(0xFF38BDF8) else Color(0xFF60A5FA)
                    val orb2Brush = Brush.radialGradient(
                        colors = listOf(
                            orb2Color.copy(alpha = if (isDark) 0.16f else 0.14f),
                            orb2Color.copy(alpha = if (isDark) 0.05f else 0.04f),
                            Color.Transparent,
                        ),
                        center = orb2Center,
                        radius = orb2Radius,
                    )

                    val orb3Center = Offset(size.width * 0.24f, size.height * 0.92f)
                    val orb3Radius = size.minDimension * 0.65f
                    val orb3Color = if (isDark) Color(0xFF6366F1) else Color(0xFF818CF8)
                    val orb3Brush = Brush.radialGradient(
                        colors = listOf(
                            orb3Color.copy(alpha = if (isDark) 0.18f else 0.13f),
                            Color.Transparent,
                        ),
                        center = orb3Center,
                        radius = orb3Radius,
                    )

                    onDrawBehind {
                        drawRect(brush = bgBrush)
                        drawCircle(brush = orb1Brush, radius = orb1Radius, center = orb1Center)
                        drawCircle(brush = orb2Brush, radius = orb2Radius, center = orb2Center)
                        drawCircle(brush = orb3Brush, radius = orb3Radius, center = orb3Center)
                    }
                }
            },
    )
}

/**
 * Apple iOS 26 Liquid Glass Card (`ContinuousRoundedRectangle` G2 squircle) for MainShell
 * Devices / Records / Settings / Dialogs. Zero RenderNode recursion risk inside scrolling lists.
 */
@Composable
fun LiquidGlassCard(
    modifier: Modifier = Modifier,
    cornerRadius: Dp = 22.dp,
    accentTint: Color? = null,
    content: @Composable BoxScope.() -> Unit,
) {
    val isDark = isInDarkTheme()
    val liquid = LocalEnableLiquidGlass.current
    val shape = if (cornerRadius == 22.dp) {
        DefaultCardSquircle
    } else {
        remember(cornerRadius) { ContinuousRoundedRectangle(cornerRadius) }
    }

    val fillBrush = remember(isDark, liquid, accentTint) {
        if (!liquid) {
            val solid = if (isDark) Color(0xFF151B25) else Color.White
            Brush.verticalGradient(listOf(solid, solid))
        } else if (isDark) {
            val top = accentTint?.copy(alpha = 0.20f) ?: Color(0xB81E2738)
            val bot = accentTint?.copy(alpha = 0.10f) ?: Color(0x9E121824)
            Brush.verticalGradient(listOf(top, bot))
        } else {
            val top = accentTint?.copy(alpha = 0.14f) ?: Color(0xD8FFFFFF)
            val bot = accentTint?.copy(alpha = 0.08f) ?: Color(0xB8F5F8FF)
            Brush.verticalGradient(listOf(top, bot))
        }
    }

    val rimBrush = remember(isDark, liquid, accentTint) {
        if (!liquid) {
            val b = if (isDark) Color.White.copy(alpha = 0.08f) else Color.Black.copy(alpha = 0.07f)
            Brush.linearGradient(listOf(b, b))
        } else if (isDark) {
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.30f),
                0.35f to (accentTint?.copy(alpha = 0.22f) ?: Color.White.copy(alpha = 0.10f)),
                0.70f to Color.White.copy(alpha = 0.06f),
                1f to Color.White.copy(alpha = 0.22f),
            )
        } else {
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.95f),
                0.42f to Color.White.copy(alpha = 0.50f),
                0.76f to Color(0xFFCBD5E1).copy(alpha = 0.45f),
                1f to Color.White.copy(alpha = 0.85f),
            )
        }
    }
    val sheenBrush = if (isDark) CardSheenDarkBrush else CardSheenLightBrush

    Box(
        modifier = modifier
            .shadow(
                elevation = if (liquid) (if (isDark) 10.dp else 8.dp) else 2.dp,
                shape = shape,
                ambientColor = if (isDark) Color.Black.copy(alpha = 0.55f) else Color(0xFF0F172A).copy(alpha = 0.12f),
                spotColor = if (isDark) Color.Black.copy(alpha = 0.65f) else Color(0xFF1E3A8A).copy(alpha = 0.12f),
            )
            .clip(shape)
            .background(fillBrush)
            .drawBehind {
                if (liquid) {
                    drawRect(brush = sheenBrush)
                }
            }
            .border(width = if (liquid) 1.dp else 0.75.dp, brush = rimBrush, shape = shape),
        content = content,
    )
}

/**
 * Floating crystal **Remote Desktop Liquid Glass** container designed to sit over dark
 * pillarboxes AND live video frames (SurfaceView-safe: zero RenderNode recursion, zero frame lag):
 * used by the Left Telemetry HUD, Left Swipe-Out Shortcut Rail, Left `屏1/2` pill, Widened Right
 * Liquid Glass Dock, Right `操作` Drawer, Virtual Mouse Ball, and `解锁电脑` Hero Pill.
 */
@Composable
fun RemoteLiquidGlassSurface(
    modifier: Modifier = Modifier,
    shape: Shape = DefaultCardSquircle,
    accentTint: Color? = null,
    alphaScale: Float = 1f,
    borderWidth: Dp = 1.dp,
    shadowElevation: Dp = 12.dp,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val safeAlpha = alphaScale.coerceIn(0.45f, 1.15f)

    val fillBrush = remember(liquid, accentTint, safeAlpha) {
        if (!liquid) {
            RemoteFlatFillBrush
        } else if (accentTint != null) {
            Brush.verticalGradient(
                0f to accentTint.copy(alpha = (0.34f * safeAlpha).coerceAtMost(0.92f)),
                0.45f to Color(0xC4131B2B).copy(alpha = (0.80f * safeAlpha).coerceAtMost(0.95f)),
                1f to Color(0xD40B101A).copy(alpha = (0.86f * safeAlpha).coerceAtMost(0.96f)),
            )
        } else {
            Brush.verticalGradient(
                0f to Color(0xCC1E283B).copy(alpha = (0.76f * safeAlpha).coerceAtMost(0.94f)),
                0.45f to Color(0xBD121826).copy(alpha = (0.72f * safeAlpha).coerceAtMost(0.92f)),
                1f to Color(0xCC0B1019).copy(alpha = (0.80f * safeAlpha).coerceAtMost(0.95f)),
            )
        }
    }

    val rimBrush = remember(liquid, accentTint) {
        if (!liquid) {
            RemoteFlatRimBrush
        } else {
            val accentRim = accentTint?.copy(alpha = 0.55f) ?: Color(0xFF93C5FD).copy(alpha = 0.34f)
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.42f),
                0.28f to Color.White.copy(alpha = 0.14f),
                0.68f to Color.White.copy(alpha = 0.07f),
                1f to accentRim,
            )
        }
    }

    Box(
        modifier = modifier
            .shadow(
                elevation = if (liquid) shadowElevation else 4.dp,
                shape = shape,
                ambientColor = Color.Black.copy(alpha = 0.65f),
                spotColor = Color.Black.copy(alpha = 0.72f),
            )
            .clip(shape)
            .background(fillBrush)
            .drawBehind {
                if (liquid) {
                    drawRect(brush = RemoteSpecularOverlayBrush)
                }
            }
            .border(width = borderWidth, brush = rimBrush, shape = shape),
        content = content,
    )
}

/**
 * Interactive crystal-glass tile used inside the Right Control Drawer and Left Swipe-Out Shortcut Rail.
 */
@Composable
fun RemoteGlassTileSurface(
    active: Boolean,
    accentColor: Color = Color(0xFF3B82F6),
    shape: Shape = DefaultTileSquircle,
    modifier: Modifier = Modifier,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val fillBrush = remember(active, accentColor, liquid) {
        if (active) {
            Brush.verticalGradient(
                listOf(
                    accentColor.copy(alpha = if (liquid) 0.52f else 0.85f),
                    accentColor.copy(alpha = if (liquid) 0.34f else 0.72f),
                ),
            )
        } else {
            Brush.verticalGradient(
                listOf(
                    Color.White.copy(alpha = if (liquid) 0.13f else 0.09f),
                    Color.White.copy(alpha = if (liquid) 0.06f else 0.05f),
                ),
            )
        }
    }
    val rimBrush = remember(active, accentColor, liquid) {
        if (active) {
            Brush.linearGradient(
                listOf(
                    Color.White.copy(alpha = 0.55f),
                    accentColor.copy(alpha = 0.45f),
                    Color.White.copy(alpha = 0.32f),
                ),
            )
        } else {
            Brush.linearGradient(
                listOf(
                    Color.White.copy(alpha = if (liquid) 0.24f else 0.12f),
                    Color.White.copy(alpha = 0.05f),
                    Color.White.copy(alpha = if (liquid) 0.14f else 0.08f),
                ),
            )
        }
    }
    Box(
        modifier = modifier
            .clip(shape)
            .background(fillBrush)
            .border(0.85.dp, rimBrush, shape),
        content = content,
    )
}

/**
 * Apple iOS 26 Liquid Glass capsule switch usable across BOTH MainShell Settings and Remote Drawer.
 */
@Composable
fun LiquidGlassSwitch(
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    modifier: Modifier = Modifier,
    darkGlass: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
    enabled: Boolean = true,
) {
    val liquid = LocalEnableLiquidGlass.current
    val density = LocalDensity.current
    val startPx = with(density) { 2.dp.toPx() }
    val endPx = with(density) { 22.dp.toPx() }

    val trackColorState = animateColorAsState(
        targetValue = when {
            checked -> if (liquid) accentColor.copy(alpha = 0.84f) else accentColor
            darkGlass -> Color.White.copy(alpha = if (liquid) 0.16f else 0.22f)
            else -> Color(0xFF64748B).copy(alpha = if (liquid) 0.42f else 0.48f)
        },
        label = "liquid_switch_track",
    )
    val thumbOffsetPxState = animateFloatAsState(
        targetValue = if (checked) endPx else startPx,
        animationSpec = spring(
            dampingRatio = 0.72f,
            stiffness = Spring.StiffnessMediumLow,
        ),
        label = "liquid_switch_thumb",
    )
    val rimColor = when {
        checked -> Color.White.copy(alpha = 0.44f)
        darkGlass -> Color.White.copy(alpha = 0.24f)
        else -> Color(0xFF475569).copy(alpha = if (liquid) 0.28f else 0.22f)
    }
    val thumbBrush = if (liquid) SwitchThumbLiquidBrush else SwitchThumbFlatBrush

    Box(
        modifier = modifier
            .width(50.dp)
            .height(30.dp)
            .graphicsLayer { alpha = if (enabled) 1f else 0.45f }
            .clip(ContinuousCapsule)
            .drawBehind { drawRect(trackColorState.value) }
            .border(0.85.dp, rimColor, ContinuousCapsule)
            .semantics { toggleableState = ToggleableState(checked) }
            .clickable(
                enabled = enabled,
                role = Role.Switch,
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = { onCheckedChange(!checked) },
            ),
        contentAlignment = Alignment.CenterStart,
    ) {
        Box(
            modifier = Modifier
                .offset { IntOffset(thumbOffsetPxState.value.roundToInt(), 0) }
                .size(26.dp)
                .shadow(4.dp, CircleShape)
                .clip(CircleShape)
                .background(thumbBrush)
                .border(0.6.dp, Color.White.copy(alpha = 0.9f), CircleShape),
        )
    }
}

/**
 * True AGSL refractive Liquid Glass Floating Container backed by a sibling [LayerBackdrop]
 * (for MainShell floating bottom pill bar & floating overlays — NEVER nested inside its own backdrop!).
 */
@Composable
fun RefractiveGlassContainer(
    backdrop: LayerBackdrop?,
    shape: Shape = ContinuousCapsule,
    isDark: Boolean = isInDarkTheme(),
    blurRadiusDp: Dp = 20.dp,
    refractionHeightDp: Dp = 14.dp,
    refractionAmountDp: Dp = 18.dp,
    modifier: Modifier = Modifier,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val enableBlur = LocalEnableBlur.current
    val realBackdrop = if (liquid && enableBlur && isRenderEffectSupported()) backdrop else null

    if (realBackdrop != null) {
        val gravityHighlightState = rememberGravityRotatedHighlight(IosClearSpecular)
        val tint = if (isDark) Color(0x8C111827) else Color(0x88FFFFFF)
        Box(
            modifier = modifier
                .shadow(
                    elevation = if (isDark) 16.dp else 14.dp,
                    shape = shape,
                    ambientColor = Color.Black.copy(alpha = if (isDark) 0.55f else 0.16f),
                    spotColor = Color.Black.copy(alpha = if (isDark) 0.65f else 0.18f),
                )
                .drawBackdrop(
                    backdrop = realBackdrop,
                    shape = { shape },
                    effects = {
                        vibrancy(
                            brightness = if (isDark) 0.02f else 0.04f,
                            contrast = 1.04f,
                            saturation = if (isDark) 1.38f else 1.28f,
                        )
                        val r = blurRadiusDp.toPx()
                        blur(r, r)
                        lens(
                            refractionHeight = refractionHeightDp.toPx(),
                            refractionAmount = refractionAmountDp.toPx(),
                            depthEffect = true,
                            chromaticAberration = 0.35f,
                        )
                    },
                    highlight = { gravityHighlightState.value },
                    onDrawSurface = { drawRect(tint) },
                ),
            content = content,
        )
    } else {
        // High-craft fallback on Robolectric / API < 31 / blur disabled
        val bg = if (isDark) Color(0xEB151D2C) else Color(0xF0FFFFFF)
        val rim = if (isDark) FallbackDarkRimBrush else FallbackLightRimBrush
        Surface(
            modifier = modifier.border(1.dp, rim, shape),
            shape = shape,
            color = bg,
            shadowElevation = if (isDark) 14.dp else 12.dp,
            tonalElevation = 0.dp,
        ) {
            Box(content = content)
        }
    }
}
