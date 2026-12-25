package com.remotedesktop.client.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.input.WheelScrollIntegrator
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.RemoteGlassTileSurface
import com.remotedesktop.client.ui.liquid.liquidPressScale
import kotlin.math.abs
import kotlin.math.roundToLong
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiVideoCodec

val RIGHT_SIDEBAR_WIDTH_DP = 64.dp
val COLLAPSED_SIDEBAR_RESERVED_END_DP = 36.dp

internal val OverlayGlassCardShape10 = ContinuousRoundedRectangle(10.dp)
internal val OverlayGlassCardShape12 = ContinuousRoundedRectangle(12.dp)
internal val OverlayGlassCardShape14 = ContinuousRoundedRectangle(14.dp)
internal val OverlayGlassCardShape15 = ContinuousRoundedRectangle(15.dp)
internal val OverlayGlassCardShape16 = ContinuousRoundedRectangle(16.dp)
internal val OverlayGlassCardShape24 = ContinuousRoundedRectangle(24.dp)
internal val OverlayRightFlushDockShape = ContinuousRoundedRectangle(
    topStart = 24.dp,
    bottomStart = 24.dp,
    topEnd = 0.dp,
    bottomEnd = 0.dp,
)
internal val OverlayGlassCardShape26 = ContinuousRoundedRectangle(26.dp)

/**
 * Computes the right docked sidebar width so that on wide landscape phones with a right
 * pillarbox bar (`rightBlackBarDp >= 54.dp`), the dock stays strictly inside the black bar
 * (`<= rightBlackBarDp`, 0 px desktop overlap) while remaining flush against the right edge.
 */
internal fun computeRightSidebarDockWidthDp(
    rightBlackBarDp: Dp,
    @Suppress("UNUSED_PARAMETER") safeEndDp: Dp = 0.dp,
): Dp = when {
    rightBlackBarDp >= 54.dp -> rightBlackBarDp.coerceAtMost(76.dp)
    else -> 58.dp
}

/**
 * Right-edge horizontal clearance reserved for overlays (such as the collapsed Virtual Mouse orb)
 * so collapsing the sidebar never places the `VirtualMouseToggle` underneath the drawer/edge handle.
 */
internal fun computeRightOverlayReservedEndDp(
    sidebarVisible: Boolean,
    safeEndDp: Dp,
    rightBlackBarDp: Dp = 0.dp,
): Dp = if (sidebarVisible) {
    computeRightSidebarDockWidthDp(rightBlackBarDp, safeEndDp)
} else {
    COLLAPSED_SIDEBAR_RESERVED_END_DP + safeEndDp
}

/** Pure JVM-testable helper for vertical right black-bar scrollbar thumb & wheel deltas. */
internal object RightBarScrollHelper {
    const val SCROLL_SLOP_DP = 12f
    const val DEFAULT_STEP_PX = 14f
    const val DEFAULT_NOTCH_DELTA = 90
    const val MAX_WHEEL_DELTA = 600

    /** Returns `true` when vertical displacement crosses [slopPx], cancelling sidebar tap for scroll. */
    fun shouldEnterScrollMode(dyFromDownPx: Float, slopPx: Float): Boolean {
        if (!dyFromDownPx.isFinite() || !slopPx.isFinite()) return false
        return abs(dyFromDownPx) >= slopPx.coerceAtLeast(1f)
    }

    /**
     * Converts vertical finger delta [dyPx] into Windows mouse wheel delta scaled by [scrollSpeed]
     * and signed by [naturalScroll]. Returns `(wheelDyToEmit, remainingAccumPx)`.
     */
    fun accumulateWheelDelta(
        prevAccumPx: Float,
        dyPx: Float,
        stepPx: Float = DEFAULT_STEP_PX,
        naturalScroll: Boolean = true,
        scrollSpeed: Float = 1.0f,
        notchDelta: Int = DEFAULT_NOTCH_DELTA,
    ): Pair<Short, Float> = WheelScrollIntegrator.accumulate(
        prevAccumPx = prevAccumPx,
        dyPx = dyPx,
        stepPx = stepPx,
        naturalScroll = naturalScroll,
        scrollSpeed = scrollSpeed,
        notchDelta = notchDelta,
    )

    /** Computes top Y pixel offset for the centered white capsule scrollbar thumb clamped inside the track. */
    fun computeThumbTopPx(
        fingerYPx: Float,
        trackHeightPx: Float,
        thumbHeightPx: Float,
        verticalPaddingPx: Float,
    ): Float {
        if (!trackHeightPx.isFinite() || trackHeightPx <= 0f) return 0f
        val safePad = if (verticalPaddingPx.isFinite()) verticalPaddingPx.coerceAtLeast(0f) else 0f
        val safeThumb = if (thumbHeightPx.isFinite()) thumbHeightPx.coerceAtLeast(0f) else 0f
        val minY = safePad
        val maxY = (trackHeightPx - safeThumb - safePad).coerceAtLeast(minY)
        val safeFinger = if (fingerYPx.isFinite()) fingerYPx else trackHeightPx * 0.5f
        return (safeFinger - safeThumb * 0.5f).coerceIn(minY, maxY)
    }
}

data class ControlPanelUiState(
    val privacyScreen: Boolean = false,
    val virtualDisplay: Boolean = false,
    val selectedWidth: Int = 0,
    val selectedHeight: Int = 0,
    val selectedFps: Int = 60,
    val maxFpsMode: Boolean = false,
    val selectedMaxBitrate: UInt = 15000u,
    val selectedCodec: FfiVideoCodec = FfiVideoCodec.H264,
    val directCommitEnabled: Boolean = true,
)

internal fun resolveResolutionModeDims(mode: String): Pair<Int, Int> = when (mode.trim().lowercase()) {
    "1080p" -> 1920 to 1080
    "720p" -> 1280 to 720
    else -> 0 to 0
}

internal fun buildInitialControlPanelUiState(
    uiSettings: AppUiSettings,
    directCommitEnabled: Boolean = true,
    hevcSupported: Boolean = false,
): ControlPanelUiState {
    val (w, h) = resolveResolutionModeDims(uiSettings.defaultResolutionMode)
    val bitrate = uiSettings.defaultBitrateKbps.coerceIn(2000, 35000).toUInt()
    return ControlPanelUiState(
        selectedWidth = w,
        selectedHeight = h,
        selectedMaxBitrate = bitrate,
        selectedCodec = if (hevcSupported) FfiVideoCodec.HEVC else FfiVideoCodec.H264,
        directCommitEnabled = directCommitEnabled,
    )
}

internal fun buildDisplayConfig(state: ControlPanelUiState): FfiDisplayConfig = FfiDisplayConfig(
    targetWidth = state.selectedWidth.coerceAtLeast(0).toUShort(),
    targetHeight = state.selectedHeight.coerceAtLeast(0).toUShort(),
    fps = if (state.maxFpsMode) 0u else state.selectedFps.coerceIn(1, 240).toUByte(),
    privacyScreen = state.privacyScreen,
    virtualDisplay = state.virtualDisplay,
)

internal fun formatDrawerFpsSummary(
    panelUiState: ControlPanelUiState,
    activeVideoFps: Int,
): String = if (panelUiState.maxFpsMode) {
    val resolved = activeVideoFps.takeIf { it in 15..240 }
        ?: panelUiState.selectedFps.takeIf { it in 15..240 }
    if (resolved != null) "Max (${resolved}帧)" else "Max"
} else {
    "${panelUiState.selectedFps}帧"
}

internal fun computePresetMinBitrateKbps(maxBitrateKbps: UInt): UInt =
    (maxBitrateKbps / 4u).coerceIn(500u, 4000u)

internal fun formatDrawerResolutionSummary(
    panelUiState: ControlPanelUiState,
    streamWidth: Int,
    streamHeight: Int,
): String = when {
    panelUiState.selectedWidth > 0 && panelUiState.selectedHeight > 0 ->
        "${panelUiState.selectedWidth}×${panelUiState.selectedHeight}"
    streamWidth > 0 && streamHeight > 0 ->
        "跟随 (${streamWidth}×${streamHeight})"
    else -> "跟随"
}

internal fun resolveActiveTransport(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
): FfiTransportKind? =
    stats.activeTransport ?: (sessionState as? FfiSessionState.Connected)?.transport

internal fun resolveDisplayRttMs(stats: FfiSessionStats): Long {
    val ewma = stats.ewmaRttMs
    return if (ewma.isFinite() && ewma > 0.0) {
        ewma.roundToLong()
    } else {
        stats.lastRttMs.toLong()
    }
}

internal fun isLanDirectTransport(kind: FfiTransportKind?): Boolean =
    kind == FfiTransportKind.WSS_LAN_DIRECT ||
        kind == FfiTransportKind.QUIC_LAN_DIRECT ||
        kind == FfiTransportKind.TCP_LAN_DIRECT ||
        kind == FfiTransportKind.NOISE_UDP_LAN_DIRECT

internal fun isDirectPathActive(
    stats: FfiSessionStats,
    activeTransport: FfiTransportKind?,
): Boolean =
    stats.directPath != FfiDirectPathKind.NONE || isLanDirectTransport(activeTransport)

internal fun resolveTransportAccentColor(
    stats: FfiSessionStats,
    activeTransport: FfiTransportKind?,
): Color = when (stats.directPath) {
    FfiDirectPathKind.LAN_DIRECT -> Color(0xFF34D399)
    FfiDirectPathKind.P2P_IPV6,
    FfiDirectPathKind.P2P_IPV4 -> Color(0xFF22D3EE)
    FfiDirectPathKind.NONE -> if (isLanDirectTransport(activeTransport)) {
        Color(0xFF34D399)
    } else {
        Color(0xFF60A5FA)
    }
}

internal fun formatTransportLabel(
    kind: FfiTransportKind?,
    directPath: FfiDirectPathKind = FfiDirectPathKind.NONE,
): String = when (directPath) {
    FfiDirectPathKind.LAN_DIRECT -> "LAN 直连"
    FfiDirectPathKind.P2P_IPV6 -> "P2P IPv6"
    FfiDirectPathKind.P2P_IPV4 -> "P2P IPv4"
    FfiDirectPathKind.NONE -> when (kind) {
        FfiTransportKind.NOISE_UDP -> "0-RTT UDP"
        FfiTransportKind.QUIC -> "UDP 中继"
        FfiTransportKind.TCP_RELAY -> "0-RTT TCP"
        FfiTransportKind.WSS -> "WSS 中继"
        FfiTransportKind.TCP_LAN_DIRECT,
        FfiTransportKind.WSS_LAN_DIRECT,
        FfiTransportKind.QUIC_LAN_DIRECT,
        FfiTransportKind.NOISE_UDP_LAN_DIRECT -> "LAN 直连"
        FfiTransportKind.MOCK -> "MOCK"
        null -> "--"
    }
}

internal fun formatShortTransportLabel(
    kind: FfiTransportKind?,
    directPath: FfiDirectPathKind = FfiDirectPathKind.NONE,
): String = formatTransportLabel(kind, directPath)

internal fun formatDurationHms(seconds: Long): String {
    val s = seconds.coerceAtLeast(0L)
    val h = s / 3600L
    val m = (s % 3600L) / 60L
    val sec = s % 60L
    return "%02d:%02d:%02d".format(h, m, sec)
}

internal fun formatBytesMb(bytes: ULong): String {
    val mb = bytes.toDouble() / (1024.0 * 1024.0)
    return if (mb >= 100.0) "${"%.0f".format(mb)} MB" else "${"%.2f".format(mb)} MB"
}

internal fun formatBitrate(kbps: UInt): String =
    if (kbps >= 1000u) "${"%.1f".format(kbps.toFloat() / 1000f)} Mbps" else "$kbps Kbps"

@Composable
internal fun SignalStrengthBars(
    activeBars: Int,
    activeColor: Color,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        val barCount = 4
        val gap = size.width * 0.12f
        val barW = (size.width - gap * (barCount - 1)) / barCount
        val inactiveColor = Color.White.copy(alpha = 0.24f)
        for (i in 0 until barCount) {
            val fraction = (i + 1) / barCount.toFloat()
            val barH = size.height * (0.28f + 0.72f * fraction)
            val left = i * (barW + gap)
            val top = size.height - barH
            drawRoundRect(
                color = if (i < activeBars) activeColor else inactiveColor,
                topLeft = Offset(left, top),
                size = Size(barW, barH),
                cornerRadius = CornerRadius(barW * 0.45f, barW * 0.45f),
            )
        }
    }
}

@Composable
internal fun UuSubPageHeader(
    title: String,
    onBack: () -> Unit,
    onClose: () -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Row(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .liquidPressScale()
                .clip(OverlayGlassCardShape10)
                .clickable(onClick = onBack)
                .padding(horizontal = 6.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = GlassIcons.ChevronLeft,
                contentDescription = "返回",
                tint = Color(0xFFE5E7EB),
                modifier = Modifier.size(19.dp),
            )
            Text(
                text = title,
                color = Color.White,
                fontSize = 14.sp,
                fontWeight = FontWeight.SemiBold,
            )
        }
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .liquidPressScale()
                .clip(CircleShape)
                .clickable(onClick = onClose),
            contentAlignment = Alignment.Center,
        ) {
            Box(
                modifier = Modifier
                    .size(30.dp)
                    .clip(CircleShape)
                    .background(Color.White.copy(alpha = 0.10f)),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = GlassIcons.Close,
                    contentDescription = "关闭抽屉",
                    tint = Color(0xFFE5E7EB),
                    modifier = Modifier.size(15.dp),
                )
            }
        }
    }
}

@Composable
internal fun UuDrawerNavRow(
    icon: ImageVector,
    title: String,
    subtitle: String,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 11.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(30.dp)
                .clip(ContinuousRoundedRectangle(8.dp))
                .background(Color.White.copy(alpha = 0.10f)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = Color(0xFFE5E7EB),
                modifier = Modifier.size(17.dp),
            )
        }
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = Color.White,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = subtitle,
                color = Color(0xFFA1A1AA),
                fontSize = 10.5.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Icon(
            imageVector = GlassIcons.ChevronRight,
            contentDescription = null,
            tint = Color(0xFF9CA3AF),
            modifier = Modifier.size(17.dp),
        )
    }
}

@Composable
internal fun UuQuickTile(
    icon: ImageVector,
    label: String,
    active: Boolean,
    tintOverride: Color? = null,
    onClick: () -> Unit,
) {
    val contentTint = tintOverride ?: if (active) Color.White else Color(0xFFE5E7EB)
    RemoteGlassTileSurface(
        active = active,
        accentColor = tintOverride ?: Color.White,
        shape = OverlayGlassCardShape16,
        modifier = Modifier
            .size(width = 62.dp, height = 62.dp)
            .liquidPressScale()
            .clickable(onClick = onClick),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(6.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = label,
                tint = contentTint,
                modifier = Modifier.size(22.dp),
            )
            Spacer(Modifier.height(4.dp))
            Text(
                text = label,
                color = contentTint,
                fontSize = 10.sp,
                fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
            )
        }
    }
}
