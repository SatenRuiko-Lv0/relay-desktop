package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.Spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.unit.Dp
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

private val DefaultCardSquircle = ContinuousRoundedRectangle(22.dp)
private val DefaultTileSquircle = ContinuousRoundedRectangle(15.dp)

private val CardSheenDarkBrush = Brush.verticalGradient(
    0f to Color.White.copy(alpha = 0.09f),
    0.28f to Color.Transparent,
)
private val CardSheenLightBrush = Brush.verticalGradient(
    0f to Color.White.copy(alpha = 0.50f),
    0.28f to Color.Transparent,
)

private val RemoteFlatFillBrush = Brush.verticalGradient(listOf(Color(0xE8121316), Color(0xE8121316)))
private val RemoteFlatRimBrush = Brush.linearGradient(
    listOf(Color.White.copy(alpha = 0.14f), Color.White.copy(alpha = 0.14f)),
)
private val RemoteSpecularOverlayBrush = Brush.verticalGradient(
    0f to Color.White.copy(alpha = 0.14f),
    0.38f to Color.White.copy(alpha = 0.02f),
    0.85f to Color.Transparent,
    1f to Color.White.copy(alpha = 0.05f),
)

private val FallbackDarkRimBrush = Brush.linearGradient(
    listOf(
        Color.White.copy(alpha = 0.34f),
        Color.White.copy(alpha = 0.10f),
        Color.White.copy(alpha = 0.22f),
    ),
)
private val FallbackLightRimBrush = Brush.linearGradient(
    listOf(
        Color.White,
        Color(0xFFD4D4D8).copy(alpha = 0.65f),
        Color.White,
    ),
)

/**
 * Luminous Apple iOS 26 neutral clear ambient canvas rendered behind `MainShell` so Liquid Glass
 * cards and refractive floating bars catch clean pearl/obsidian depth without heavy color casts.
 */
@Composable
fun LiquidGlassAmbientBackground(
    isDark: Boolean,
    @Suppress("UNUSED_PARAMETER") accent: Color,
    modifier: Modifier = Modifier,
) {
    val enabled = LocalEnableLiquidGlass.current
    val baseTop = if (isDark) Color(0xFF040406) else Color(0xFFEEF0F4)
    val baseMid = if (isDark) Color(0xFF0A0B0E) else Color(0xFFF7F8FA)
    val baseBottom = if (isDark) Color(0xFF050507) else Color(0xFFEBEDF2)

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
                            Color.White.copy(alpha = if (isDark) 0.045f else 0.65f),
                            Color.White.copy(alpha = if (isDark) 0.015f else 0.22f),
                            Color.Transparent,
                        ),
                        center = orb1Center,
                        radius = orb1Radius,
                    )

                    val orb2Center = Offset(size.width * 0.90f, size.height * 0.36f)
                    val orb2Radius = size.minDimension * 0.68f
                    val orb2Color = if (isDark) Color(0xFFD4D4D8) else Color(0xFFE4E4E7)
                    val orb2Brush = Brush.radialGradient(
                        colors = listOf(
                            orb2Color.copy(alpha = if (isDark) 0.030f else 0.35f),
                            Color.Transparent,
                        ),
                        center = orb2Center,
                        radius = orb2Radius,
                    )

                    val orb3Center = Offset(size.width * 0.24f, size.height * 0.92f)
                    val orb3Radius = size.minDimension * 0.65f
                    val orb3Brush = Brush.radialGradient(
                        colors = listOf(
                            Color.White.copy(alpha = if (isDark) 0.025f else 0.42f),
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
 * Apple iOS 26 Neutral Clear Liquid Glass Card (`ContinuousRoundedRectangle` G2 squircle) for MainShell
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
            val solid = if (isDark) Color(0xFF141518) else Color.White
            Brush.verticalGradient(listOf(solid, solid))
        } else if (isDark) {
            val top = accentTint?.copy(alpha = 0.14f) ?: Color.White.copy(alpha = 0.075f)
            val bot = accentTint?.copy(alpha = 0.07f) ?: Color.White.copy(alpha = 0.035f)
            Brush.verticalGradient(listOf(top, bot))
        } else {
            val top = accentTint?.copy(alpha = 0.14f) ?: Color.White.copy(alpha = 0.72f)
            val bot = accentTint?.copy(alpha = 0.08f) ?: Color.White.copy(alpha = 0.56f)
            Brush.verticalGradient(listOf(top, bot))
        }
    }

    val rimBrush = remember(isDark, liquid, accentTint) {
        if (!liquid) {
            val b = if (isDark) Color.White.copy(alpha = 0.08f) else Color.Black.copy(alpha = 0.07f)
            Brush.linearGradient(listOf(b, b))
        } else if (isDark) {
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.22f),
                0.35f to (accentTint?.copy(alpha = 0.18f) ?: Color.White.copy(alpha = 0.07f)),
                0.70f to Color.White.copy(alpha = 0.06f),
                1f to Color.White.copy(alpha = 0.16f),
            )
        } else {
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.95f),
                0.42f to Color.White.copy(alpha = 0.55f),
                0.76f to Color(0xFFD4D4D8).copy(alpha = 0.48f),
                1f to Color.White.copy(alpha = 0.85f),
            )
        }
    }
    val sheenBrush = if (isDark) CardSheenDarkBrush else CardSheenLightBrush

    Box(
        modifier = modifier
            .shadow(
                elevation = if (liquid) (if (isDark) 8.dp else 8.dp) else 2.dp,
                shape = shape,
                ambientColor = if (isDark) Color.Black.copy(alpha = 0.50f) else Color(0xFF18181B).copy(alpha = 0.10f),
                spotColor = if (isDark) Color.Black.copy(alpha = 0.60f) else Color(0xFF18181B).copy(alpha = 0.10f),
            )
            .clip(shape)
            .background(fillBrush)
            .drawBehind {
                if (liquid) {
                    drawRect(brush = sheenBrush)
                }
            }
            .border(width = if (liquid) 0.9.dp else 0.75.dp, brush = rimBrush, shape = shape),
        content = content,
    )
}

/**
 * Floating crystal **Remote Desktop Liquid Glass** container designed to sit over dark
 * pillarboxes AND live video frames (SurfaceView-safe: zero RenderNode recursion, zero frame lag):
 * neutral clear smoked glass with crisp white Fresnel highlights — zero navy/blue slabs.
 */
@Composable
fun RemoteLiquidGlassSurface(
    modifier: Modifier = Modifier,
    shape: Shape = DefaultCardSquircle,
    accentTint: Color? = null,
    alphaScale: Float = 1f,
    borderWidth: Dp = 0.9.dp,
    shadowElevation: Dp = 10.dp,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val safeAlpha = alphaScale.coerceIn(0.45f, 1.15f)

    val fillBrush = remember(liquid, accentTint, safeAlpha) {
        if (!liquid) {
            RemoteFlatFillBrush
        } else if (accentTint != null) {
            Brush.verticalGradient(
                0f to accentTint.copy(alpha = (0.28f * safeAlpha).coerceAtMost(0.65f)),
                0.5f to Color(0xFF0A0B0E).copy(alpha = (0.48f * safeAlpha).coerceAtMost(0.76f)),
                1f to Color(0xFF07080A).copy(alpha = (0.54f * safeAlpha).coerceAtMost(0.80f)),
            )
        } else {
            Brush.verticalGradient(
                0f to Color(0xFF0B0C0F).copy(alpha = (0.36f * safeAlpha).coerceAtMost(0.68f)),
                0.5f to Color(0xFF090A0C).copy(alpha = (0.40f * safeAlpha).coerceAtMost(0.72f)),
                1f to Color(0xFF07080A).copy(alpha = (0.44f * safeAlpha).coerceAtMost(0.76f)),
            )
        }
    }

    val rimBrush = remember(liquid, accentTint) {
        if (!liquid) {
            RemoteFlatRimBrush
        } else {
            val tailRim = accentTint?.copy(alpha = 0.40f) ?: Color.White.copy(alpha = 0.24f)
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.38f),
                0.30f to Color.White.copy(alpha = 0.12f),
                0.68f to Color.White.copy(alpha = 0.08f),
                1f to tailRim,
            )
        }
    }

    Box(
        modifier = modifier
            .shadow(
                elevation = if (liquid) shadowElevation else 4.dp,
                shape = shape,
                ambientColor = Color.Black.copy(alpha = 0.52f),
                spotColor = Color.Black.copy(alpha = 0.60f),
            )
            .clip(shape)
            .background(fillBrush)
            .drawBehind {
                if (liquid) {
                    drawRect(brush = RemoteSpecularOverlayBrush)
                }
            }
            .then(
                if (liquid) {
                    Modifier.innerShadow(shape = shape) {
                        InnerShadow(
                            radius = 3.dp,
                            color = Color.White.copy(alpha = 0.14f),
                            alpha = 0.52f,
                        )
                    }
                } else {
                    Modifier
                }
            )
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
    accentColor: Color = Color.White,
    shape: Shape = DefaultTileSquircle,
    modifier: Modifier = Modifier,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val useSemanticTint = accentColor != Color.White
    val fillBrush = remember(active, accentColor, useSemanticTint, liquid) {
        if (active) {
            if (useSemanticTint) {
                Brush.verticalGradient(
                    listOf(
                        accentColor.copy(alpha = if (liquid) 0.30f else 0.72f),
                        accentColor.copy(alpha = if (liquid) 0.18f else 0.56f),
                    ),
                )
            } else {
                Brush.verticalGradient(
                    listOf(
                        Color.White.copy(alpha = if (liquid) 0.18f else 0.24f),
                        Color.White.copy(alpha = if (liquid) 0.11f else 0.16f),
                    ),
                )
            }
        } else {
            if (useSemanticTint) {
                Brush.verticalGradient(
                    listOf(
                        accentColor.copy(alpha = if (liquid) 0.14f else 0.12f),
                        Color.White.copy(alpha = 0.04f),
                    ),
                )
            } else {
                Brush.verticalGradient(
                    listOf(
                        Color.White.copy(alpha = if (liquid) 0.07f else 0.06f),
                        Color.White.copy(alpha = if (liquid) 0.03f else 0.04f),
                    ),
                )
            }
        }
    }
    val rimBrush = remember(active, accentColor, useSemanticTint, liquid) {
        if (active) {
            Brush.linearGradient(
                listOf(
                    Color.White.copy(alpha = 0.48f),
                    if (useSemanticTint) accentColor.copy(alpha = 0.40f) else Color.White.copy(alpha = 0.16f),
                    Color.White.copy(alpha = 0.34f),
                ),
            )
        } else {
            Brush.linearGradient(
                listOf(
                    Color.White.copy(alpha = if (liquid) 0.20f else 0.12f),
                    Color.White.copy(alpha = 0.05f),
                    Color.White.copy(alpha = if (liquid) 0.12f else 0.08f),
                ),
            )
        }
    }
    Box(
        modifier = modifier
            .clip(shape)
            .background(fillBrush)
            .then(
                if (liquid) {
                    Modifier.innerShadow(shape = shape) {
                        InnerShadow(
                            radius = 2.5.dp,
                            color = Color.White.copy(alpha = if (active) 0.20f else 0.10f),
                            alpha = 0.46f,
                        )
                    }
                } else {
                    Modifier
                }
            )
            .border(0.8.dp, rimBrush, shape),
        content = content,
    )
}

/**
 * Apple iOS 26 Liquid Glass capsule switch usable across BOTH MainShell Settings and Remote Drawer,
 * powered by [LiquidToggle] optics + Q-elastic spring physics with a safe local [ColorBackdrop].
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
    val safeBackdrop = remember(darkGlass) {
        ColorBackdrop(if (darkGlass) Color(0xFF141518) else Color(0xFFF2F2F7))
    }
    LiquidToggle(
        checked = checked,
        onCheckedChange = onCheckedChange,
        backdrop = safeBackdrop,
        modifier = modifier,
        enabled = enabled,
        darkSurface = darkGlass,
        accentColor = accentColor,
    )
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
        val tint = if (isDark) Color(0x4D0D0E12) else Color(0x66FFFFFF)
        Box(
            modifier = modifier
                .shadow(
                    elevation = if (isDark) 14.dp else 12.dp,
                    shape = shape,
                    ambientColor = Color.Black.copy(alpha = if (isDark) 0.48f else 0.14f),
                    spotColor = Color.Black.copy(alpha = if (isDark) 0.56f else 0.16f),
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
        val bg = if (isDark) Color(0xE8141518) else Color(0xF0FFFFFF)
        val rim = if (isDark) FallbackDarkRimBrush else FallbackLightRimBrush
        Surface(
            modifier = modifier.border(1.dp, rim, shape),
            shape = shape,
            color = bg,
            shadowElevation = if (isDark) 12.dp else 10.dp,
            tonalElevation = 0.dp,
        ) {
            Box(content = content)
        }
    }
}
