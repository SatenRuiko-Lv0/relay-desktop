package com.remotedesktop.client.ui

import android.os.Build
import android.widget.Toast
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.CircleShape
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.liquidPressScale
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import java.text.SimpleDateFormat
import java.util.Calendar
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiTransportKind

internal enum class HistoryDayBucket(val label: String) {
    TODAY("今天"),
    YESTERDAY("昨天"),
    EARLIER("更早"),
}

internal enum class HistoryPeriodFilter(val label: String) {
    TODAY("今天"),
    LAST_7_DAYS("近7天"),
    ALL("全部"),
}

internal data class DayActivityBar(
    val label: String,
    val count: Int,
    val isToday: Boolean,
)

internal data class CollapsedHistoryGroup(
    val key: String,
    val roomId: String,
    val hostName: String,
    val dayLabel: String,
    val totalDurationSec: Long,
    val latestConnectedAtMs: Long,
    val entries: List<ConnectionHistoryEntry>,
)

internal fun classifyHistoryDayBucket(
    timestampMs: Long,
    nowMs: Long,
    timeZone: TimeZone = TimeZone.getDefault(),
): HistoryDayBucket {
    val calNow = Calendar.getInstance(timeZone).apply {
        timeInMillis = nowMs
        set(Calendar.HOUR_OF_DAY, 0)
        set(Calendar.MINUTE, 0)
        set(Calendar.SECOND, 0)
        set(Calendar.MILLISECOND, 0)
    }
    val startToday = calNow.timeInMillis
    val startYesterday = calNow.apply { add(Calendar.DAY_OF_YEAR, -1) }.timeInMillis
    return when {
        timestampMs >= startToday -> HistoryDayBucket.TODAY
        timestampMs >= startYesterday -> HistoryDayBucket.YESTERDAY
        else -> HistoryDayBucket.EARLIER
    }
}

private fun startOfLocalDayMs(timestampMs: Long, timeZone: TimeZone): Long =
    Calendar.getInstance(timeZone).apply {
        timeInMillis = timestampMs
        set(Calendar.HOUR_OF_DAY, 0)
        set(Calendar.MINUTE, 0)
        set(Calendar.SECOND, 0)
        set(Calendar.MILLISECOND, 0)
    }.timeInMillis

internal fun filterHistoryByPeriod(
    history: List<ConnectionHistoryEntry>,
    period: HistoryPeriodFilter,
    nowMs: Long,
    timeZone: TimeZone = TimeZone.getDefault(),
): List<ConnectionHistoryEntry> {
    if (period == HistoryPeriodFilter.ALL) return history
    val todayStart = startOfLocalDayMs(nowMs, timeZone)
    val cutoff = when (period) {
        HistoryPeriodFilter.TODAY -> todayStart
        HistoryPeriodFilter.LAST_7_DAYS -> Calendar.getInstance(timeZone).apply {
            timeInMillis = todayStart
            add(Calendar.DAY_OF_YEAR, -6)
        }.timeInMillis
        HistoryPeriodFilter.ALL -> Long.MIN_VALUE
    }
    return history.filter { it.connectedAtMs >= cutoff }
}

internal fun computeSevenDayActivityBars(
    history: List<ConnectionHistoryEntry>,
    nowMs: Long,
    timeZone: TimeZone = TimeZone.getDefault(),
): List<DayActivityBar> {
    val labels = arrayOf("日", "一", "二", "三", "四", "五", "六")
    val todayStart = startOfLocalDayMs(nowMs, timeZone)
    return (6 downTo 0).map { daysAgo ->
        val cal = Calendar.getInstance(timeZone).apply {
            timeInMillis = todayStart
            add(Calendar.DAY_OF_YEAR, -daysAgo)
        }
        val dayStart = cal.timeInMillis
        val dayEnd = Calendar.getInstance(timeZone).apply {
            timeInMillis = dayStart
            add(Calendar.DAY_OF_YEAR, 1)
        }.timeInMillis
        val count = history.count { it.connectedAtMs in dayStart until dayEnd }
        DayActivityBar(
            label = if (daysAgo == 0) "今" else labels[cal.get(Calendar.DAY_OF_WEEK) - 1],
            count = count,
            isToday = daysAgo == 0,
        )
    }
}

internal fun computeDirectPathPercent(history: List<ConnectionHistoryEntry>): Int {
    if (history.isEmpty()) return 0
    val direct = history.count {
        it.transportLabel.contains("LAN") || it.transportLabel.contains("P2P")
    }
    return ((direct * 100f) / history.size).toInt().coerceIn(0, 100)
}

internal fun collapseHistoryByDayAndHost(
    history: List<ConnectionHistoryEntry>,
    nowMs: Long,
    aliasByRoom: Map<String, String> = emptyMap(),
    timeZone: TimeZone = TimeZone.getDefault(),
): List<CollapsedHistoryGroup> {
    val dayFmt = SimpleDateFormat("M月d日", Locale.getDefault()).apply { this.timeZone = timeZone }
    val ordered = LinkedHashMap<String, MutableList<ConnectionHistoryEntry>>()
    for (entry in history) {
        val dayStart = startOfLocalDayMs(entry.connectedAtMs, timeZone)
        val key = "${dayStart}_${entry.roomId}"
        ordered.getOrPut(key) { mutableListOf() }.add(entry)
    }
    return ordered.entries.map { (key, list) ->
        val newest = list.maxByOrNull { it.connectedAtMs } ?: list.first()
        val dayLabel = when (classifyHistoryDayBucket(newest.connectedAtMs, nowMs, timeZone)) {
            HistoryDayBucket.TODAY -> "今天"
            HistoryDayBucket.YESTERDAY -> "昨天"
            HistoryDayBucket.EARLIER -> dayFmt.format(Date(newest.connectedAtMs))
        }
        val displayName = aliasByRoom[newest.roomId]?.takeIf { it.isNotBlank() } ?: newest.hostName
        CollapsedHistoryGroup(
            key = key,
            roomId = newest.roomId,
            hostName = displayName,
            dayLabel = dayLabel,
            totalDurationSec = list.sumOf { it.durationSec.coerceAtLeast(0L) },
            latestConnectedAtMs = newest.connectedAtMs,
            entries = list.sortedByDescending { it.connectedAtMs },
        )
    }
}

internal fun formatRelativeHistoryTime(
    timestampMs: Long,
    nowMs: Long,
    timeZone: TimeZone = TimeZone.getDefault(),
): String {
    if (timestampMs <= 0L) return "未知时间"
    val diffMs = (nowMs - timestampMs).coerceAtLeast(0L)
    if (diffMs < 60_000L) return "刚刚"
    if (diffMs < 3_600_000L) return "${diffMs / 60_000L} 分钟前"
    val hhmm = SimpleDateFormat("HH:mm", Locale.getDefault()).apply { this.timeZone = timeZone }
    return when (classifyHistoryDayBucket(timestampMs, nowMs, timeZone)) {
        HistoryDayBucket.TODAY -> hhmm.format(Date(timestampMs))
        HistoryDayBucket.YESTERDAY -> "昨天 ${hhmm.format(Date(timestampMs))}"
        HistoryDayBucket.EARLIER -> SimpleDateFormat("M月d日 HH:mm", Locale.getDefault()).apply {
            this.timeZone = timeZone
        }.format(Date(timestampMs))
    }
}

internal fun formatHistoryDuration(durationSec: Long): String? {
    if (durationSec <= 0L) return null
    if (durationSec < 60L) return "时长 ${durationSec} 秒"
    val mins = durationSec / 60L
    val remSec = durationSec % 60L
    if (mins < 60L) {
        return if (remSec > 0L) "时长 ${mins} 分 ${remSec} 秒" else "时长 ${mins} 分钟"
    }
    val hours = mins / 60L
    val remMin = mins % 60L
    return if (remMin > 0L) "时长 ${hours} 小时 ${remMin} 分" else "时长 ${hours} 小时"
}

private fun formatCompactDuration(durationSec: Long): String {
    if (durationSec <= 0L) return "0分钟"
    if (durationSec < 60L) return "${durationSec}秒"
    val mins = durationSec / 60L
    if (mins < 60L) return "${mins}分钟"
    val hours = mins / 60L
    val remMin = mins % 60L
    return if (remMin > 0L) "${hours}h ${remMin}m" else "${hours}小时"
}

internal fun abbreviateDeviceId(raw: String): String {
    val clean = raw.trim()
    if (clean.length <= 14) return clean
    return "${clean.take(6)}…${clean.takeLast(6)}"
}

internal fun formatHistoryTransportLabel(
    transport: FfiTransportKind?,
    directPath: FfiDirectPathKind,
): String = when (directPath) {
    FfiDirectPathKind.LAN_DIRECT -> "LAN 直连"
    FfiDirectPathKind.P2P_IPV6 -> "P2P IPv6"
    FfiDirectPathKind.P2P_IPV4 -> "P2P IPv4"
    FfiDirectPathKind.NONE -> when (transport) {
        FfiTransportKind.TCP_LAN_DIRECT,
        FfiTransportKind.QUIC_LAN_DIRECT,
        FfiTransportKind.WSS_LAN_DIRECT,
        FfiTransportKind.NOISE_UDP_LAN_DIRECT -> "LAN 直连"
        FfiTransportKind.NOISE_UDP -> "0-RTT UDP"
        FfiTransportKind.QUIC -> "UDP 中继"
        FfiTransportKind.TCP_RELAY -> "0-RTT TCP"
        FfiTransportKind.WSS -> "中继"
        FfiTransportKind.MOCK,
        null -> ""
    }
}

@Composable
internal fun RecordsTabScreen(
    deviceId: String,
    importedRelayConfig: FfiRelayConfig?,
    connectionHistory: List<ConnectionHistoryEntry>,
    pairedHosts: List<FfiPairedHost>,
    onlineHosts: List<FfiOnlineHost> = emptyList(),
    hostPrefs: Map<String, HostDevicePrefs> = emptyMap(),
    localHostRoomId: String? = null,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onConnectRoom: (String) -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit = {},
    onClearHistory: () -> Unit,
    onDeleteHistoryEntry: (ConnectionHistoryEntry) -> Unit = {},
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val colors = MaterialTheme.colorScheme
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    var showLegacyPair by remember { mutableStateOf(false) }
    var showClearConfirm by remember { mutableStateOf(false) }
    var periodFilter by remember { mutableStateOf(HistoryPeriodFilter.LAST_7_DAYS) }
    val expandedGroups = remember { mutableStateMapOf<String, Boolean>() }
    var legacyUriInput by remember { mutableStateOf("") }
    var legacyRoomId by remember { mutableStateOf("") }
    var legacyCode by remember { mutableStateOf("") }
    val baseDensity = LocalDensity.current

    val pairedRoomIds = remember(pairedHosts) { pairedHosts.map { it.roomId }.toSet() }
    val onlineByRoom = remember(onlineHosts) { onlineHosts.associateBy { it.roomId } }
    val aliasByRoom = remember(hostPrefs) {
        hostPrefs.mapValues { it.value.alias }.filterValues { it.isNotBlank() }
    }
    val lifecycleOwner = LocalLifecycleOwner.current
    var nowMs by remember(connectionHistory) { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(lifecycleOwner) {
        lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                nowMs = System.currentTimeMillis()
                delay(30_000L)
            }
        }
    }
    val filteredHistory = remember(connectionHistory, periodFilter, nowMs) {
        filterHistoryByPeriod(connectionHistory, periodFilter, nowMs)
    }
    val activityBars = remember(connectionHistory, nowMs) {
        computeSevenDayActivityBars(connectionHistory, nowMs)
    }
    val maxBarCount = remember(activityBars) { activityBars.maxOfOrNull { it.count }?.coerceAtLeast(1) ?: 1 }
    val directPct = remember(filteredHistory) { computeDirectPathPercent(filteredHistory) }
    val totalDurationSec = remember(filteredHistory) { filteredHistory.sumOf { it.durationSec.coerceAtLeast(0L) } }
    val activeHostCount = remember(filteredHistory) { filteredHistory.map { it.roomId }.distinct().size }
    val collapsedGroups = remember(filteredHistory, nowMs, aliasByRoom) {
        collapseHistoryByDayAndHost(filteredHistory, nowMs, aliasByRoom)
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier.fillMaxSize(),
    ) {
        item {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 2.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = "连接记录",
                        color = colors.onBackground,
                        fontSize = 28.sp,
                        fontWeight = FontWeight.Bold,
                    )
                    Text(
                        text = if (connectionHistory.isEmpty()) {
                            "远程连接历史与本机安全标识"
                        } else {
                            "${periodFilter.label} ${filteredHistory.size} 次会话 · 自动按日折叠"
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.5.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (connectionHistory.isNotEmpty()) {
                    SmallActionPill(
                        label = "清空",
                        color = accent,
                        onClick = { showClearConfirm = true },
                    )
                }
            }
        }

        if (connectionHistory.isEmpty()) {
            item {
                ShellCard(cornerRadius = 22.dp) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 24.dp, vertical = 32.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(48.dp)
                                .clip(CircleShape)
                                .background(accent.copy(alpha = if (isDark) 0.18f else 0.10f))
                                .border(
                                    0.75.dp,
                                    accent.copy(alpha = if (isDark) 0.34f else 0.22f),
                                    CircleShape,
                                ),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = GlassIcons.History,
                                contentDescription = null,
                                tint = accent,
                                modifier = Modifier.size(22.dp),
                            )
                        }
                        Text(
                            text = "暂无连接记录",
                            color = colors.onSurface,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                        Text(
                            text = "连接过电脑后，周统计与按日折叠记录会自动出现在这里",
                            color = colors.onSurfaceVariant,
                            fontSize = 12.sp,
                            maxLines = 2,
                        )
                    }
                }
            }
        } else {
            // Scheme 1: Compact weekly overview card + 7-day mini bar chart
            item(key = "weekly_overview") {
                ShellCard(cornerRadius = 22.dp) {
                    CompositionLocalProvider(
                        LocalDensity provides Density(
                            density = baseDensity.density,
                            fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
                        ),
                    ) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 14.dp, vertical = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Row(
                                    modifier = Modifier
                                        .clip(ContinuousRoundedRectangle(10.dp))
                                        .background(if (isDark) Color.White.copy(alpha = 0.08f) else Color.Black.copy(alpha = 0.05f))
                                        .padding(2.dp),
                                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                                ) {
                                    HistoryPeriodFilter.entries.forEach { p ->
                                        val active = periodFilter == p
                                        Box(
                                            modifier = Modifier
                                                .clip(ContinuousRoundedRectangle(8.dp))
                                                .background(
                                                    if (active) {
                                                        if (isDark) Color.White.copy(alpha = 0.16f) else Color.White
                                                    } else Color.Transparent,
                                                )
                                                .clickable { periodFilter = p }
                                                .padding(horizontal = 10.dp, vertical = 4.dp),
                                        ) {
                                            Text(
                                                text = p.label,
                                                color = if (active) colors.onSurface else colors.onSurfaceVariant,
                                                fontSize = 11.5.sp,
                                                fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                                            )
                                        }
                                    }
                                }
                                Text(
                                    text = if (filteredHistory.isNotEmpty()) "直连 $directPct%" else "暂无数据",
                                    color = if (directPct >= 50) okGreen else accent,
                                    fontSize = 11.5.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    modifier = Modifier
                                        .clip(ContinuousCapsule)
                                        .background((if (directPct >= 50) okGreen else accent).copy(alpha = if (isDark) 0.18f else 0.12f))
                                        .padding(horizontal = 8.dp, vertical = 2.5.dp),
                                )
                            }

                            Row(modifier = Modifier.fillMaxWidth()) {
                                OverviewMetricCell(
                                    value = "${filteredHistory.size} 次",
                                    label = "连接次数",
                                    modifier = Modifier.weight(1f),
                                )
                                OverviewMetricCell(
                                    value = formatCompactDuration(totalDurationSec),
                                    label = "累计时长",
                                    modifier = Modifier.weight(1f),
                                )
                                OverviewMetricCell(
                                    value = "$activeHostCount 台",
                                    label = "活跃主机",
                                    modifier = Modifier.weight(1f),
                                )
                            }

                            // 7-day activity mini bar chart
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(44.dp)
                                    .padding(top = 2.dp),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                                verticalAlignment = Alignment.Bottom,
                            ) {
                                activityBars.forEach { bar ->
                                    val ratio = if (bar.count == 0) 0.14f else (bar.count.toFloat() / maxBarCount).coerceIn(0.24f, 1f)
                                    Column(
                                        modifier = Modifier
                                            .weight(1f)
                                            .fillMaxHeight(),
                                        horizontalAlignment = Alignment.CenterHorizontally,
                                        verticalArrangement = Arrangement.Bottom,
                                    ) {
                                        Box(
                                            modifier = Modifier
                                                .width(18.dp)
                                                .height((26f * ratio).dp)
                                                .clip(ContinuousRoundedRectangle(topStart = 5.dp, topEnd = 5.dp, bottomStart = 2.dp, bottomEnd = 2.dp))
                                                .background(
                                                    when {
                                                        bar.isToday -> accent
                                                        bar.count > 0 -> accent.copy(alpha = if (isDark) 0.34f else 0.24f)
                                                        else -> colors.outlineVariant.copy(alpha = 0.45f)
                                                    },
                                                ),
                                        )
                                        Spacer(Modifier.height(3.dp))
                                        Text(
                                            text = bar.label,
                                            color = if (bar.isToday) accent else colors.onSurfaceVariant,
                                            fontSize = 10.5.sp,
                                            fontWeight = if (bar.isToday) FontWeight.Bold else FontWeight.Medium,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if (collapsedGroups.isEmpty()) {
                item(key = "period_empty") {
                    ShellCard(cornerRadius = 22.dp) {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(vertical = 22.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = "当前时间范围内暂无记录，可切换至「全部」查看",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.5.sp,
                            )
                        }
                    }
                }
            } else {
                item(key = "collapsed_groups_card") {
                    ShellCard(cornerRadius = 22.dp) {
                        Column(modifier = Modifier.fillMaxWidth()) {
                            collapsedGroups.forEachIndexed { idx, group ->
                                val onlineHost = onlineByRoom[group.roomId]
                                val isOnline = onlineHost != null
                                val isSelf = localHostRoomId != null && group.roomId == localHostRoomId
                                val canReconnect = !isSelf && (isOnline || group.roomId in pairedRoomIds)
                                val isExpanded = expandedGroups[group.key] == true
                                val latestTime = formatRelativeHistoryTime(group.latestConnectedAtMs, nowMs)
                                val subLine = "${group.dayLabel} · 共 ${formatCompactDuration(group.totalDurationSec)} · 最近 $latestTime"

                                Column(modifier = Modifier.fillMaxWidth()) {
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .clickable { expandedGroups[group.key] = !isExpanded }
                                            .padding(start = 13.dp, end = 10.dp, top = 11.dp, bottom = 11.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                                    ) {
                                        Box(modifier = Modifier.size(38.dp)) {
                                            Box(
                                                modifier = Modifier
                                                    .fillMaxSize()
                                                    .clip(ContinuousRoundedRectangle(11.dp))
                                                    .background(
                                                        if (isDark) Color.White.copy(alpha = 0.08f)
                                                        else Color.Black.copy(alpha = 0.045f),
                                                    )
                                                    .border(
                                                        0.65.dp,
                                                        if (isDark) Color.White.copy(alpha = 0.16f)
                                                        else Color.Black.copy(alpha = 0.06f),
                                                        ContinuousRoundedRectangle(11.dp),
                                                    ),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Icon(
                                                    imageVector = GlassIcons.Display,
                                                    contentDescription = null,
                                                    tint = if (isOnline) accent else colors.onSurfaceVariant,
                                                    modifier = Modifier.size(19.dp),
                                                )
                                            }
                                            if (isOnline) {
                                                Box(
                                                    modifier = Modifier
                                                        .size(9.dp)
                                                        .align(Alignment.BottomEnd)
                                                        .clip(CircleShape)
                                                        .background(colors.surface)
                                                        .padding(1.5.dp)
                                                        .clip(CircleShape)
                                                        .background(okGreen),
                                                )
                                            }
                                        }

                                        Column(
                                            modifier = Modifier.weight(1f),
                                            verticalArrangement = Arrangement.spacedBy(2.dp),
                                        ) {
                                            CompositionLocalProvider(
                                                LocalDensity provides Density(
                                                    density = baseDensity.density,
                                                    fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
                                                ),
                                            ) {
                                                Row(
                                                    verticalAlignment = Alignment.CenterVertically,
                                                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                                                ) {
                                                    Text(
                                                        text = group.hostName,
                                                        color = colors.onSurface,
                                                        fontSize = 14.5.sp,
                                                        fontWeight = FontWeight.SemiBold,
                                                        maxLines = 1,
                                                        overflow = TextOverflow.Ellipsis,
                                                        modifier = Modifier.weight(1f, fill = false),
                                                    )
                                                    if (group.entries.size > 1) {
                                                        Text(
                                                            text = "${group.entries.size}次",
                                                            color = colors.onSurfaceVariant,
                                                            fontSize = 10.sp,
                                                            fontWeight = FontWeight.SemiBold,
                                                            modifier = Modifier
                                                                .clip(ContinuousCapsule)
                                                                .background(if (isDark) Color.White.copy(alpha = 0.10f) else Color.Black.copy(alpha = 0.06f))
                                                                .padding(horizontal = 6.dp, vertical = 1.dp),
                                                        )
                                                    }
                                                }
                                            }
                                            Text(
                                                text = subLine,
                                                color = colors.onSurfaceVariant,
                                                fontSize = 11.5.sp,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }

                                        if (canReconnect) {
                                            Row(
                                                modifier = Modifier
                                                    .liquidPressScale()
                                                    .clip(ContinuousCapsule)
                                                    .background(accent.copy(alpha = if (isDark) 0.18f else 0.11f))
                                                    .border(
                                                        0.65.dp,
                                                        accent.copy(alpha = if (isDark) 0.36f else 0.26f),
                                                        ContinuousCapsule,
                                                    )
                                                    .clickable {
                                                        if (onlineHost != null) onConnectOnlineHost(onlineHost)
                                                        else onConnectRoom(group.roomId)
                                                    }
                                                    .padding(horizontal = 9.dp, vertical = 4.5.dp),
                                                verticalAlignment = Alignment.CenterVertically,
                                                horizontalArrangement = Arrangement.spacedBy(1.dp),
                                            ) {
                                                Text(
                                                    text = "重连",
                                                    color = accent,
                                                    fontSize = 11.sp,
                                                    fontWeight = FontWeight.SemiBold,
                                                )
                                                Icon(
                                                    imageVector = GlassIcons.ChevronRight,
                                                    contentDescription = null,
                                                    tint = accent,
                                                    modifier = Modifier.size(12.dp),
                                                )
                                            }
                                        }

                                        Icon(
                                            imageVector = GlassIcons.ChevronRight,
                                            contentDescription = if (isExpanded) "收起" else "展开",
                                            tint = colors.onSurfaceVariant,
                                            modifier = Modifier
                                                .size(15.dp)
                                                .graphicsLayer { rotationZ = if (isExpanded) -90f else 90f },
                                        )
                                    }

                                    AnimatedVisibility(visible = isExpanded) {
                                        Column(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .padding(start = 20.dp, end = 12.dp, bottom = 10.dp),
                                            verticalArrangement = Arrangement.spacedBy(5.dp),
                                        ) {
                                            group.entries.forEach { entry ->
                                                val tLabel = formatRelativeHistoryTime(entry.connectedAtMs, nowMs)
                                                val dLabel = formatHistoryDuration(entry.durationSec) ?: "时长 <1 秒"
                                                val txColor = if (entry.transportLabel.contains("LAN") || entry.transportLabel.contains("P2P")) okGreen else accent
                                                Row(
                                                    modifier = Modifier
                                                        .fillMaxWidth()
                                                        .clip(ContinuousRoundedRectangle(10.dp))
                                                        .background(if (isDark) Color.White.copy(alpha = 0.06f) else Color.Black.copy(alpha = 0.04f))
                                                        .padding(start = 10.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
                                                    verticalAlignment = Alignment.CenterVertically,
                                                    horizontalArrangement = Arrangement.SpaceBetween,
                                                ) {
                                                    Row(
                                                        verticalAlignment = Alignment.CenterVertically,
                                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                                        modifier = Modifier.weight(1f),
                                                    ) {
                                                        Text(
                                                            text = tLabel,
                                                            color = colors.onSurface,
                                                            fontSize = 11.5.sp,
                                                            fontFamily = FontFamily.Monospace,
                                                            maxLines = 1,
                                                        )
                                                        if (entry.transportLabel.isNotBlank()) {
                                                            Text(
                                                                text = entry.transportLabel,
                                                                color = txColor,
                                                                fontSize = 10.sp,
                                                                fontWeight = FontWeight.SemiBold,
                                                                modifier = Modifier
                                                                    .clip(ContinuousCapsule)
                                                                    .background(txColor.copy(alpha = if (isDark) 0.16f else 0.11f))
                                                                    .padding(horizontal = 5.5.dp, vertical = 1.dp),
                                                            )
                                                        }
                                                    }
                                                    Text(
                                                        text = dLabel,
                                                        color = colors.onSurfaceVariant,
                                                        fontSize = 11.sp,
                                                        maxLines = 1,
                                                    )
                                                    Box(
                                                        modifier = Modifier
                                                            .size(28.dp)
                                                            .clip(CircleShape)
                                                            .clickable { onDeleteHistoryEntry(entry) },
                                                        contentAlignment = Alignment.Center,
                                                    ) {
                                                        Icon(
                                                            imageVector = GlassIcons.Close,
                                                            contentDescription = "删除记录",
                                                            tint = colors.onSurfaceVariant.copy(alpha = 0.6f),
                                                            modifier = Modifier.size(12.dp),
                                                        )
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if (idx < collapsedGroups.lastIndex) {
                                    HorizontalDivider(
                                        color = colors.outlineVariant.copy(alpha = 0.60f),
                                        modifier = Modifier.padding(start = 60.dp, end = 12.dp),
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }

        item {
            SectionHeader("本机安全与备用配对")
        }

        item {
            ShellCard(cornerRadius = 22.dp) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 15.dp, vertical = 13.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(36.dp)
                            .clip(ContinuousRoundedRectangle(10.dp))
                            .background(accent.copy(alpha = if (isDark) 0.16f else 0.10f))
                            .border(
                                0.6.dp,
                                accent.copy(alpha = if (isDark) 0.30f else 0.22f),
                                ContinuousRoundedRectangle(10.dp),
                            ),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = GlassIcons.Shield,
                            contentDescription = null,
                            tint = accent,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                    Column(
                        modifier = Modifier.weight(1f),
                        verticalArrangement = Arrangement.spacedBy(2.dp),
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(7.dp),
                        ) {
                            Text(
                                text = "本机安全标识",
                                color = colors.onSurface,
                                fontSize = 14.5.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                text = abbreviateDeviceId(deviceId).ifBlank { "初始化中" },
                                color = accent,
                                fontSize = 11.5.sp,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Text(
                            text = "用于 Windows 主机端审计与设备管理",
                            color = colors.onSurfaceVariant,
                            fontSize = 11.5.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    SmallActionPill(
                        label = "复制",
                        color = accent,
                        onClick = {
                            if (deviceId.isNotBlank()) {
                                copyToClipboard(context, "Device ID", deviceId)
                                Toast.makeText(context, "已复制本机 Device ID", Toast.LENGTH_SHORT).show()
                            }
                        },
                    )
                }
            }
        }

        item {
            ShellCard(cornerRadius = 22.dp) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { showLegacyPair = !showLegacyPair }
                            .padding(horizontal = 15.dp, vertical = 13.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(36.dp)
                                .clip(ContinuousRoundedRectangle(10.dp))
                                .background(
                                    if (isDark) Color.White.copy(alpha = 0.08f)
                                    else Color.Black.copy(alpha = 0.045f),
                                )
                                .border(
                                    0.6.dp,
                                    if (isDark) Color.White.copy(alpha = 0.16f)
                                    else Color.Black.copy(alpha = 0.06f),
                                    ContinuousRoundedRectangle(10.dp),
                                ),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = GlassIcons.Key,
                                contentDescription = null,
                                tint = colors.onSurfaceVariant,
                                modifier = Modifier.size(18.dp),
                            )
                        }
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "传统一次性配对（备用）",
                                color = colors.onSurface,
                                fontSize = 14.5.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = "主机关闭「同 VPS 密钥免码直连」时使用",
                                color = colors.onSurfaceVariant,
                                fontSize = 11.5.sp,
                            )
                        }
                        Icon(
                            imageVector = GlassIcons.ChevronRight,
                            contentDescription = null,
                            tint = colors.onSurfaceVariant,
                            modifier = Modifier
                                .size(17.dp)
                                .graphicsLayer { rotationZ = if (showLegacyPair) -90f else 90f },
                        )
                    }
                    AnimatedVisibility(visible = showLegacyPair) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 15.dp, end = 15.dp, bottom = 15.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.65f))
                            LiquidGlassTextField(
                                value = legacyUriInput,
                                onValueChange = { legacyUriInput = it },
                                placeholder = "粘贴 rp-pair://v1/... 配对链接",
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            AccentPillButton(
                                label = "导入配对链接并连接",
                                icon = GlassIcons.Link,
                                accent = accent,
                                filled = true,
                                modifier = Modifier.fillMaxWidth(),
                                onClick = {
                                    if (legacyUriInput.isNotBlank()) {
                                        onImportLegacyUri(legacyUriInput.trim())
                                    }
                                },
                            )
                            if (importedRelayConfig != null) {
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    LiquidGlassTextField(
                                        value = legacyRoomId,
                                        onValueChange = { legacyRoomId = it },
                                        placeholder = "Room ID",
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                    LiquidGlassTextField(
                                        value = legacyCode,
                                        onValueChange = { legacyCode = it.uppercase() },
                                        placeholder = "配对码",
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                }
                                AccentPillButton(
                                    label = "使用配对码连接",
                                    icon = GlassIcons.Play,
                                    accent = accent,
                                    filled = false,
                                    modifier = Modifier.fillMaxWidth(),
                                    onClick = {
                                        if (legacyRoomId.isNotBlank() && legacyCode.isNotBlank()) {
                                            onPairWithCode(
                                                importedRelayConfig,
                                                legacyRoomId.trim(),
                                                legacyCode.trim(),
                                                "Android-${Build.MODEL ?: "Client"}",
                                            )
                                        }
                                    },
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    if (showClearConfirm) {
        LiquidGlassDialog(
            onDismissRequest = { showClearConfirm = false },
            title = "清空连接记录",
            darkSurface = isDark,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "清空",
                    primary = true,
                    darkSurface = isDark,
                    onClick = {
                        showClearConfirm = false
                        onClearHistory()
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = { showClearConfirm = false },
                )
            },
        ) {
            Text(
                text = "将清除全部 ${connectionHistory.size} 条本地连接记录，不会影响已保存的 VPS 配置或解锁密码。",
                color = colors.onSurfaceVariant,
                fontSize = 13.sp,
                lineHeight = 18.sp,
            )
        }
    }
}

@Composable
private fun OverviewMetricCell(
    value: String,
    label: String,
    modifier: Modifier = Modifier,
) {
    Column(modifier = modifier) {
        Text(
            text = value,
            color = MaterialTheme.colorScheme.onSurface,
            fontSize = 15.5.sp,
            fontWeight = FontWeight.Bold,
            maxLines = 1,
        )
        Text(
            text = label,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            fontSize = 11.sp,
            maxLines = 1,
        )
    }
}
