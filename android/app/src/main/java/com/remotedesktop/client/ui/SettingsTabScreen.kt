package com.remotedesktop.client.ui

import android.os.Build
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.bridge.RelayGeoPolicyUiState
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.host.AndroidHostManager
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.liquidPressScale
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.ThemeMode
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import java.util.Locale
import kotlin.math.abs
import kotlin.math.roundToInt
import uniffi.core_client_ffi.FfiFecMode
import uniffi.core_client_ffi.FfiGeoPolicyMode
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVpsRegion

private val NetworkModeCardShape = ContinuousRoundedRectangle(15.dp)
private val GeoOptionShape = ContinuousRoundedRectangle(12.dp)
private val CategoryIconShape = ContinuousRoundedRectangle(10.dp)

internal fun <T> resolveSegmentedIndex(options: List<T>, value: T, fallback: Int = 1): Int {
    val idx = options.indexOf(value)
    return if (idx >= 0) idx else fallback.coerceIn(0, (options.size - 1).coerceAtLeast(0))
}

internal enum class SettingsSubPage(val title: String) {
    HUB("设置"),
    DISPLAY_QUALITY("画面与画质"),
    CONTROL_MOUSE("操控与鼠标"),
    NETWORK_NODE("网络与安全节点"),
    ANDROID_HOST("本机作为被控端 (Root)"),
    APPEARANCE("外观与液态玻璃"),
}

@Composable
internal fun SettingsTabScreen(
    uiSettings: AppUiSettings,
    p2pEnabled: Boolean,
    importedRelayConfig: FfiRelayConfig?,
    relayGeoPolicy: RelayGeoPolicyUiState,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
    onSelectNetworkMode: (Boolean) -> Unit,
    onRefreshRelayGeoPolicy: () -> Unit,
    onUpdateRelayGeoPolicy: (FfiGeoPolicyMode) -> Unit,
    onOpenVpsConfig: () -> Unit,
    onClearRelayUri: () -> Unit,
    savedUnlockHostCount: Int = 0,
    onClearAllUnlockCredentials: () -> Unit = {},
    transportMode: FfiTransportMode = FfiTransportMode.AUTO,
    onSetTransportMode: (FfiTransportMode) -> Unit = {},
    fecMode: FfiFecMode = FfiFecMode.AUTO,
    onSelectFecMode: (FfiFecMode) -> Unit = {},
    isActiveTab: Boolean = true,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val colors = MaterialTheme.colorScheme
    val latestOnRefreshGeoPolicy by rememberUpdatedState(onRefreshRelayGeoPolicy)

    var activeSubPage by remember { mutableStateOf(SettingsSubPage.HUB) }
    var pendingGeoConfirmMode by remember { mutableStateOf<FfiGeoPolicyMode?>(null) }
    var pendingUserGeoUpdate by remember { mutableStateOf(false) }

    BackHandler(enabled = isActiveTab && activeSubPage != SettingsSubPage.HUB) {
        activeSubPage = SettingsSubPage.HUB
    }

    LaunchedEffect(importedRelayConfig?.wssUrl, importedRelayConfig?.relayToken) {
        if (importedRelayConfig != null) {
            latestOnRefreshGeoPolicy()
        }
    }

    LaunchedEffect(relayGeoPolicy.loading, relayGeoPolicy.status, relayGeoPolicy.error) {
        if (pendingUserGeoUpdate && !relayGeoPolicy.loading) {
            pendingUserGeoUpdate = false
            val s = relayGeoPolicy.status
            val err = relayGeoPolicy.error
            val msg = when {
                !err.isNullOrBlank() -> "地域策略更新失败：$err"
                s != null -> "已更新地域策略：${formatGeoEffectiveBadge(s.effective)}"
                else -> null
            }
            if (msg != null) {
                Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
            }
        }
    }

    val displaySummary = remember(
        uiSettings.defaultResolutionMode,
        uiSettings.defaultBitrateKbps,
        uiSettings.previewQuality,
    ) {
        val res = when (uiSettings.defaultResolutionMode) {
            "1080p" -> "1080p"
            "720p" -> "720p"
            else -> "原画跟随"
        }
        val bitrate = "${(uiSettings.defaultBitrateKbps / 1000).coerceAtLeast(1)}M"
        val prev = when (uiSettings.previewQuality) {
            "standard" -> "预览标准"
            "ultra" -> "预览极清"
            else -> "预览高清"
        }
        "$res · $bitrate · $prev"
    }
    val controlSummary = remember(
        uiSettings.defaultInputMode,
        uiSettings.cursorSensitivity,
        uiSettings.scrollSpeed,
    ) {
        val mode = if (uiSettings.defaultInputMode == InputMode.TRACKPAD) "传统鼠标" else "Win 触控"
        String.format(
            Locale.US,
            "%s · 灵敏度 %.2fx · 滚轮 %.1fx",
            mode,
            uiSettings.cursorSensitivity,
            uiSettings.scrollSpeed,
        )
    }
    val networkSummary = remember(p2pEnabled, importedRelayConfig, relayGeoPolicy.status) {
        val tx = if (p2pEnabled) "智能直连" else "仅走中继"
        val node = when {
            importedRelayConfig == null -> "未配置节点"
            relayGeoPolicy.status?.effective == FfiGeoPolicyMode.BLOCK_CN -> "拦截CN"
            relayGeoPolicy.status?.effective == FfiGeoPolicyMode.BLOCK_NON_CN -> "拦截海外"
            relayGeoPolicy.status?.effective == FfiGeoPolicyMode.ALLOW_ALL -> "全部放行"
            else -> "已配置节点"
        }
        "$tx · $node"
    }
    val appearanceSummary = remember(uiSettings.enableLiquidGlass, uiSettings.enableFloatingBottomBar) {
        val glass = if (uiSettings.enableLiquidGlass) "液态玻璃开" else "简约纯色"
        val bar = if (uiSettings.enableFloatingBottomBar) "悬浮底栏" else "贴底导航"
        "$glass · $bar"
    }
    val hostState by AndroidHostManager.state.collectAsState()
    val androidHostSummary = remember(hostState.enabled, hostState.running, hostState.connectedClient) {
        when {
            hostState.connectedClient != null -> "控制中 · ${hostState.connectedClient}"
            hostState.running -> "待机在线"
            hostState.enabled -> "启动中"
            else -> "未开启 · 需 Root"
        }
    }

    AnimatedContent(
        targetState = activeSubPage,
        transitionSpec = {
            val goingForward = targetState != SettingsSubPage.HUB
            if (goingForward) {
                (slideInHorizontally(tween(240)) { it / 3 } + fadeIn(tween(200))) togetherWith
                    (slideOutHorizontally(tween(220)) { -it / 5 } + fadeOut(tween(150)))
            } else {
                (slideInHorizontally(tween(220)) { -it / 5 } + fadeIn(tween(200))) togetherWith
                    (slideOutHorizontally(tween(240)) { it / 3 } + fadeOut(tween(150)))
            }
        },
        label = "SettingsSubPageTransition",
        modifier = Modifier.fillMaxSize(),
    ) { page ->
        when (page) {
            SettingsSubPage.HUB -> {
                SettingsHubContent(
                    uiSettings = uiSettings,
                    importedRelayConfig = importedRelayConfig,
                    displaySummary = displaySummary,
                    controlSummary = controlSummary,
                    networkSummary = networkSummary,
                    androidHostSummary = androidHostSummary,
                    appearanceSummary = appearanceSummary,
                    accent = accent,
                    isDark = isDark,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onUpdateUiSettings = onUpdateUiSettings,
                    onOpenSubPage = { activeSubPage = it },
                    onOpenVpsConfig = onOpenVpsConfig,
                )
            }

            SettingsSubPage.DISPLAY_QUALITY -> {
                SettingsDisplayQualitySubPage(
                    uiSettings = uiSettings,
                    accent = accent,
                    isDark = isDark,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onBack = { activeSubPage = SettingsSubPage.HUB },
                    onUpdateUiSettings = onUpdateUiSettings,
                )
            }

            SettingsSubPage.CONTROL_MOUSE -> {
                SettingsControlMouseSubPage(
                    uiSettings = uiSettings,
                    accent = accent,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onBack = { activeSubPage = SettingsSubPage.HUB },
                    onUpdateUiSettings = onUpdateUiSettings,
                )
            }

            SettingsSubPage.NETWORK_NODE -> {
                SettingsNetworkNodeSubPage(
                    p2pEnabled = p2pEnabled,
                    importedRelayConfig = importedRelayConfig,
                    relayGeoPolicy = relayGeoPolicy,
                    savedUnlockHostCount = savedUnlockHostCount,
                    accent = accent,
                    isDark = isDark,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onBack = { activeSubPage = SettingsSubPage.HUB },
                    onSelectNetworkMode = onSelectNetworkMode,
                    onRefreshRelayGeoPolicy = onRefreshRelayGeoPolicy,
                    onSelectGeoPolicy = { targetMode ->
                        val status = relayGeoPolicy.status
                        if (status == null || relayGeoPolicy.loading || targetMode == status.configured) {
                            return@SettingsNetworkNodeSubPage
                        }
                        val targetEffective = resolveTargetGeoEffective(targetMode, status.vpsRegion)
                        val triggersLockoutConfirm =
                            (targetEffective == FfiGeoPolicyMode.BLOCK_CN || targetEffective == FfiGeoPolicyMode.BLOCK_NON_CN) &&
                                targetEffective != status.effective
                        if (triggersLockoutConfirm) {
                            pendingGeoConfirmMode = targetMode
                        } else {
                            pendingUserGeoUpdate = true
                            onUpdateRelayGeoPolicy(targetMode)
                        }
                    },
                    onOpenVpsConfig = onOpenVpsConfig,
                    onClearRelayUri = onClearRelayUri,
                    onClearAllUnlockCredentials = onClearAllUnlockCredentials,
                    transportMode = transportMode,
                    onSetTransportMode = onSetTransportMode,
                    fecMode = fecMode,
                    onSelectFecMode = onSelectFecMode,
                )
            }

            SettingsSubPage.ANDROID_HOST -> {
                SettingsAndroidHostSubPage(
                    accent = accent,
                    isDark = isDark,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onBack = { activeSubPage = SettingsSubPage.HUB },
                )
            }

            SettingsSubPage.APPEARANCE -> {
                SettingsAppearanceSubPage(
                    uiSettings = uiSettings,
                    accent = accent,
                    topInset = topInset,
                    startInset = startInset,
                    endInset = endInset,
                    bottomBarClearance = bottomBarClearance,
                    onBack = { activeSubPage = SettingsSubPage.HUB },
                    onUpdateUiSettings = onUpdateUiSettings,
                )
            }
        }
    }

    val confirmMode = pendingGeoConfirmMode
    if (confirmMode != null) {
        val targetEffective = resolveTargetGeoEffective(confirmMode, relayGeoPolicy.status?.vpsRegion)
        val targetDetail = if (confirmMode == FfiGeoPolicyMode.AUTO) {
            "智能默认（生效：${formatGeoEffectiveBadge(targetEffective)}）"
        } else {
            formatGeoEffectiveBadge(confirmMode)
        }
        LiquidGlassDialog(
            onDismissRequest = { pendingGeoConfirmMode = null },
            title = "确认切换地域访问策略？",
            darkSurface = isDark,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "确认切换",
                    destructive = true,
                    darkSurface = isDark,
                    onClick = {
                        pendingGeoConfirmMode = null
                        pendingUserGeoUpdate = true
                        onUpdateRelayGeoPolicy(confirmMode)
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = { pendingGeoConfirmMode = null },
                )
            },
        ) {
            Text(
                text = "即将切换为：$targetDetail\n切换该策略可能导致当前处于被拦截区域的手机/电脑立即无法连接中继，确定应用吗？",
                fontSize = 13.5.sp,
                lineHeight = 19.sp,
                color = colors.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun SettingsHubContent(
    uiSettings: AppUiSettings,
    importedRelayConfig: FfiRelayConfig?,
    displaySummary: String,
    controlSummary: String,
    networkSummary: String,
    androidHostSummary: String,
    appearanceSummary: String,
    accent: Color,
    isDark: Boolean,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
    onOpenSubPage: (SettingsSubPage) -> Unit,
    onOpenVpsConfig: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(14.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsLazyColumn"),
    ) {
        item {
            Text(
                text = "设置",
                color = colors.onBackground,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(horizontal = 2.dp, vertical = 4.dp),
            )
        }

        item {
            SegmentedOptionRow(
                options = listOf("跟随系统", "浅色", "深色"),
                selectedIndex = uiSettings.themeMode.id.coerceIn(0, 2),
                accent = accent,
                onSelect = { idx ->
                    onUpdateUiSettings { it.copy(themeMode = ThemeMode.fromId(idx)) }
                },
            )
        }

        item {
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingsCategoryRow(
                        icon = GlassIcons.Display,
                        badgeColor = Color(0xFF0A84FF),
                        title = "画面与画质",
                        summary = displaySummary,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsCategory_display"),
                        onClick = { onOpenSubPage(SettingsSubPage.DISPLAY_QUALITY) },
                    )
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(start = 64.dp, end = 16.dp),
                    )
                    SettingsCategoryRow(
                        icon = GlassIcons.Mouse,
                        badgeColor = Color(0xFF5E5CE6),
                        title = "操控与鼠标",
                        summary = controlSummary,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsCategory_control"),
                        onClick = { onOpenSubPage(SettingsSubPage.CONTROL_MOUSE) },
                    )
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(start = 64.dp, end = 16.dp),
                    )
                    SettingsCategoryRow(
                        icon = GlassIcons.Shield,
                        badgeColor = Color(0xFF30D158),
                        title = "网络与安全节点",
                        summary = networkSummary,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsCategory_network"),
                        onClick = { onOpenSubPage(SettingsSubPage.NETWORK_NODE) },
                    )
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(start = 64.dp, end = 16.dp),
                    )
                    SettingsCategoryRow(
                        icon = GlassIcons.Smartphone,
                        badgeColor = Color(0xFF34C759),
                        title = "本机作为被控端 (Root)",
                        summary = androidHostSummary,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsCategory_android_host"),
                        onClick = { onOpenSubPage(SettingsSubPage.ANDROID_HOST) },
                    )
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(start = 64.dp, end = 16.dp),
                    )
                    SettingsCategoryRow(
                        icon = GlassIcons.LiquidDrop,
                        badgeColor = Color(0xFF00B4D8),
                        title = "外观与液态玻璃",
                        summary = appearanceSummary,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsCategory_appearance"),
                        onClick = { onOpenSubPage(SettingsSubPage.APPEARANCE) },
                    )
                }
            }
        }

        item {
            ShellCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 14.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(
                        modifier = Modifier.weight(1f),
                        verticalArrangement = Arrangement.spacedBy(3.dp),
                    ) {
                        Text(
                            text = "当前私有节点",
                            color = colors.onSurface,
                            fontSize = 14.5.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        val relayHost = importedRelayConfig?.let { extractRelayHost(it.wssUrl) }
                        if (relayHost != null) {
                            BlurredSecretChip(
                                secretText = relayHost,
                                revealDurationSec = 5,
                                accent = accent,
                                textColor = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                            )
                        } else {
                            Text(
                                text = "未配置",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                    Spacer(Modifier.width(8.dp))
                    SmallActionPill(label = "修改", color = accent, onClick = onOpenVpsConfig)
                }
            }
        }
    }
}

@Composable
private fun SettingsCategoryRow(
    icon: ImageVector,
    badgeColor: Color,
    title: String,
    summary: String,
    isDark: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Row(
        modifier = modifier
            .fillMaxWidth()
            .heightIn(min = 64.dp)
            .liquidPressScale(pressedScale = 0.985f)
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Box(
            modifier = Modifier
                .size(34.dp)
                .clip(CategoryIconShape)
                .background(badgeColor.copy(alpha = if (isDark) 0.22f else 0.14f)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = badgeColor,
                modifier = Modifier.size(19.dp),
            )
        }
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 15.5.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = summary,
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Icon(
            imageVector = GlassIcons.ChevronRight,
            contentDescription = null,
            tint = colors.onSurfaceVariant.copy(alpha = 0.60f),
            modifier = Modifier.size(18.dp),
        )
    }
}

@Composable
private fun SettingsSubPageHeader(
    title: String,
    accent: Color,
    onBack: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(bottom = 4.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Row(
            modifier = Modifier
                .defaultMinSize(minHeight = 40.dp)
                .liquidPressScale(pressedScale = 0.96f)
                .clip(ContinuousCapsule)
                .clickable(onClick = onBack)
                .padding(end = 10.dp, top = 4.dp, bottom = 4.dp)
                .testTag("SettingsSubPageBack"),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = GlassIcons.ChevronLeft,
                contentDescription = "返回设置",
                tint = accent,
                modifier = Modifier.size(20.dp),
            )
            Text(
                text = "设置",
                color = accent,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
        }
        Text(
            text = title,
            color = colors.onBackground,
            fontSize = 26.sp,
            fontWeight = FontWeight.Bold,
            modifier = Modifier.padding(horizontal = 2.dp),
        )
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SettingsDisplayQualitySubPage(
    uiSettings: AppUiSettings,
    accent: Color,
    isDark: Boolean,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onBack: () -> Unit,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val previewModes = remember { listOf("standard", "hd", "ultra") }
    val previewIdx = resolveSegmentedIndex(previewModes, uiSettings.previewQuality, fallback = 1)
    val resModes = remember { listOf("native", "1080p", "720p") }
    val resIdx = resModes.indexOf(uiSettings.defaultResolutionMode).coerceAtLeast(0)
    val bitrateOptions = remember {
        listOf(
            8000 to "高清 8M",
            15000 to "超清 15M",
            25000 to "原画 25M",
            35000 to "极清 35M",
        )
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 8.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsSubPageLazyColumn"),
    ) {
        item {
            SettingsSubPageHeader(
                title = "画面与画质",
                accent = accent,
                onBack = onBack,
            )
        }

        item {
            SectionHeader("首页实时预览")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Text(
                        text = "缩略图清晰度",
                        color = colors.onSurface,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    SegmentedOptionRow(
                        options = listOf("标准 64K", "高清 256K", "极清"),
                        selectedIndex = previewIdx,
                        accent = accent,
                        onSelect = { idx ->
                            val q = previewModes.getOrElse(idx) { "hd" }
                            onUpdateUiSettings { it.copy(previewQuality = q) }
                        },
                    )
                    Text(
                        text = "升级 VPS 中继至 v1.0.9 后自动生效高清/极清预览；旧版中继将自动兼容回退至 64K",
                        color = colors.onSurfaceVariant,
                        fontSize = 11.5.sp,
                        lineHeight = 16.sp,
                    )
                    HorizontalDivider(color = colors.outlineVariant)
                    SettingSwitchRow(
                        title = "首页实时视频流预览",
                        summary = "开启后在 Wi-Fi 与移动网络下自动流式播放实时桌面（静态画面自动 0 流量），点击秒进全屏控制",
                        checked = uiSettings.enableHomeLiveVideoStream,
                        accent = accent,
                        icon = GlassIcons.Display,
                        onCheckedChange = { enabled ->
                            onUpdateUiSettings { it.copy(enableHomeLiveVideoStream = enabled) }
                        },
                    )
                }
            }
        }

        item {
            SectionHeader("默认投屏画面")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(
                            text = "默认分辨率",
                            color = colors.onSurface,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        SegmentedOptionRow(
                            options = listOf("原画跟随", "1080p", "720p"),
                            selectedIndex = resIdx,
                            accent = accent,
                            onSelect = { idx ->
                                val mode = resModes.getOrElse(idx) { "native" }
                                onUpdateUiSettings { it.copy(defaultResolutionMode = mode) }
                            },
                        )
                        Text(
                            text = "公网中继连接也将直接应用所选分辨率，不再强制降至 1000P",
                            color = colors.onSurfaceVariant,
                            fontSize = 11.5.sp,
                            lineHeight = 16.sp,
                        )
                    }

                    HorizontalDivider(color = colors.outlineVariant)

                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(
                            text = "默认清晰度与码率上限",
                            color = colors.onSurface,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        FlowRow(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            bitrateOptions.forEach { (kbps, label) ->
                                val selected = uiSettings.defaultBitrateKbps == kbps
                                CompactPresetChip(
                                    label = label,
                                    selected = selected,
                                    accent = accent,
                                    isDark = isDark,
                                    modifier = Modifier.testTag("DefaultBitrate_$kbps"),
                                    onClick = {
                                        onUpdateUiSettings { it.copy(defaultBitrateKbps = kbps) }
                                    },
                                )
                            }
                        }
                    }
                }
            }
        }

        item {
            SectionHeader("显示选项")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingSwitchRow(
                        title = "进入远控自动横屏",
                        summary = "连接桌面后自动旋转为全屏横屏，断开后自动还原",
                        checked = uiSettings.autoLandscape,
                        accent = accent,
                        icon = GlassIcons.ScreenRotate,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(autoLandscape = on) } },
                    )
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(horizontal = 16.dp),
                    )
                    SettingSwitchRow(
                        title = "左侧黑边网络统计",
                        summary = "在左侧安全区竖排显示时长、延迟、渲染帧率与码率",
                        checked = uiSettings.showConnectionHud,
                        accent = accent,
                        icon = GlassIcons.Gauge,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(showConnectionHud = on) } },
                    )
                }
            }
        }
    }
}

@Composable
private fun SettingsControlMouseSubPage(
    uiSettings: AppUiSettings,
    accent: Color,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onBack: () -> Unit,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val sensitivitySteps = remember { listOf(60, 100, 125, 160, 220) }
    val sensitivityIndex = remember(uiSettings.cursorSensitivity) {
        val current = (uiSettings.cursorSensitivity * 100f).roundToInt()
        sensitivitySteps.indices.minByOrNull { abs(sensitivitySteps[it] - current) } ?: 2
    }
    val scrollSteps = remember { listOf(60, 100, 150, 200) }
    val scrollIndex = remember(uiSettings.scrollSpeed) {
        val current = (uiSettings.scrollSpeed * 100f).roundToInt()
        scrollSteps.indices.minByOrNull { abs(scrollSteps[it] - current) } ?: 1
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 8.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsSubPageLazyColumn"),
    ) {
        item {
            SettingsSubPageHeader(
                title = "操控与鼠标",
                accent = accent,
                onBack = onBack,
            )
        }

        item {
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingSwitchRow(
                        title = "显示虚拟鼠标轮盘",
                        summary = "展开后支持刚性跟随拖动、左/右/中键与滚轮精细操作",
                        checked = uiSettings.showVirtualMouseWheel,
                        accent = accent,
                        icon = GlassIcons.Mouse,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(showVirtualMouseWheel = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Text(
                            text = "默认控制方案",
                            color = colors.onSurface,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        SegmentedOptionRow(
                            options = listOf("传统鼠标", "Win 触控"),
                            selectedIndex = if (uiSettings.defaultInputMode == InputMode.TRACKPAD) 0 else 1,
                            accent = accent,
                            onSelect = { idx ->
                                val mode = if (idx == 0) InputMode.TRACKPAD else InputMode.DIRECT_TOUCH
                                onUpdateUiSettings { it.copy(defaultInputMode = mode) }
                            },
                        )
                    }

                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SteppedSliderRow(
                        title = "触控板指针灵敏度",
                        valueLabel = String.format(Locale.US, "%.2fx", uiSettings.cursorSensitivity),
                        steps = sensitivitySteps,
                        selectedIndex = sensitivityIndex,
                        accent = accent,
                        stepLabel = {
                            if (it % 10 == 0) String.format(Locale.US, "%.1fx", it / 100f)
                            else String.format(Locale.US, "%.2fx", it / 100f)
                        },
                        trackTestTag = "SensitivitySliderTrack",
                        onStepSelected = { v -> onUpdateUiSettings { it.copy(cursorSensitivity = v / 100f) } },
                    )

                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SteppedSliderRow(
                        title = "双指滚轮速度",
                        valueLabel = String.format(Locale.US, "%.1fx", uiSettings.scrollSpeed),
                        steps = scrollSteps,
                        selectedIndex = scrollIndex,
                        accent = accent,
                        stepLabel = {
                            if (it % 10 == 0) String.format(Locale.US, "%.1fx", it / 100f)
                            else String.format(Locale.US, "%.2fx", it / 100f)
                        },
                        trackTestTag = "ScrollSpeedSliderTrack",
                        onStepSelected = { v -> onUpdateUiSettings { it.copy(scrollSpeed = v / 100f) } },
                    )

                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "自然滚动方向",
                        summary = "与手机滑动习惯一致；关闭则为传统鼠标滚轮方向",
                        checked = uiSettings.naturalScroll,
                        accent = accent,
                        icon = GlassIcons.ArrowUp,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(naturalScroll = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "放大画面时视野跟随光标",
                        summary = "双指放大后移动指针会自动平移视野边缘",
                        checked = uiSettings.zoomFollowsCursor,
                        accent = accent,
                        icon = GlassIcons.Zoom,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(zoomFollowsCursor = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "自动同步本机剪贴板",
                        summary = "连接与切回前台时自动推送普通文本至电脑（自动跳过敏感/密码及文件 URI）",
                        checked = uiSettings.autoClipboardSync,
                        accent = accent,
                        icon = GlassIcons.Link,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(autoClipboardSync = on) } },
                    )
                }
            }
        }
    }
}

@Composable
private fun SettingsNetworkNodeSubPage(
    p2pEnabled: Boolean,
    importedRelayConfig: FfiRelayConfig?,
    relayGeoPolicy: RelayGeoPolicyUiState,
    savedUnlockHostCount: Int,
    accent: Color,
    isDark: Boolean,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onBack: () -> Unit,
    onSelectNetworkMode: (Boolean) -> Unit,
    onRefreshRelayGeoPolicy: () -> Unit,
    onSelectGeoPolicy: (FfiGeoPolicyMode) -> Unit,
    onOpenVpsConfig: () -> Unit,
    onClearRelayUri: () -> Unit,
    onClearAllUnlockCredentials: () -> Unit,
    transportMode: FfiTransportMode = FfiTransportMode.AUTO,
    onSetTransportMode: (FfiTransportMode) -> Unit = {},
    fecMode: FfiFecMode = FfiFecMode.AUTO,
    onSelectFecMode: (FfiFecMode) -> Unit = {},
) {
    val colors = MaterialTheme.colorScheme
    var showConfirmClearRelay by remember { mutableStateOf(false) }
    var showConfirmWipeCredentials by remember { mutableStateOf(false) }
    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 8.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsSubPageLazyColumn"),
    ) {
        item {
            SettingsSubPageHeader(
                title = "网络与安全节点",
                accent = accent,
                onBack = onBack,
            )
        }

        item {
            SectionHeader("连接与传输方式")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = GlassIcons.NetworkDirect,
                            contentDescription = null,
                            tint = colors.onSurfaceVariant,
                            modifier = Modifier.size(18.dp),
                        )
                        Text(
                            text = "仅控制手机连接电脑时是否优先 P2P 直连，与下方 VPS 地域防火墙相互独立",
                            color = colors.onSurfaceVariant,
                            fontSize = 12.sp,
                            lineHeight = 17.sp,
                            modifier = Modifier.weight(1f),
                        )
                    }
                    SimplifiedNetworkModeOption(
                        title = "智能直连 (推荐)",
                        subtitle = "自动探测局域网 / IPv6 / IPv4 直连，失败无感回退零证书 0-RTT 中继",
                        selected = p2pEnabled,
                        accent = accent,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsNetworkModeDirect"),
                        onClick = { onSelectNetworkMode(true) },
                    )
                    SimplifiedNetworkModeOption(
                        title = "仅走中继",
                        subtitle = "跳过 P2P 探测，全程走单端口零证书 0-RTT 中继（9444 端口）",
                        selected = !p2pEnabled,
                        accent = accent,
                        isDark = isDark,
                        modifier = Modifier.testTag("SettingsNetworkModeRelay"),
                        onClick = { onSelectNetworkMode(false) },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(top = 4.dp))
                    Text(
                        text = "中继传输协议",
                        color = colors.onSurface,
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    val relayModes = remember { listOf(FfiTransportMode.AUTO, FfiTransportMode.NOISE_UDP) }
                    SegmentedOptionRow(
                        options = listOf("零证书 TCP (推荐)", "纯 UDP 0-RTT"),
                        selectedIndex = if (transportMode == FfiTransportMode.NOISE_UDP) 1 else 0,
                        accent = accent,
                        onSelect = { idx -> onSetTransportMode(relayModes.getOrElse(idx) { FfiTransportMode.AUTO }) },
                    )
                    Text(
                        text = "VLESS/代理环境下推荐零证书 TCP，避免 XUDP 丢包；旧服务端会自动无感回退 UDP",
                        color = colors.onSurfaceVariant,
                        fontSize = 11.5.sp,
                        lineHeight = 16.sp,
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(top = 4.dp))
                    Text(
                        text = "抗丢包 RS-FEC",
                        color = colors.onSurface,
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    val fecModes = remember { listOf(FfiFecMode.AUTO, FfiFecMode.ALWAYS, FfiFecMode.OFF) }
                    SegmentedOptionRow(
                        options = listOf("自动(推荐)", "始终开启", "关闭"),
                        selectedIndex = fecModes.indexOf(fecMode).coerceAtLeast(0),
                        accent = accent,
                        onSelect = { idx -> onSelectFecMode(fecModes.getOrElse(idx) { FfiFecMode.AUTO }) },
                    )
                    Text(
                        text = "自动模式在 VLESS/无丢包链路保持 0% 冗余开销，弱网检测到丢包时自动开启纠错",
                        color = colors.onSurfaceVariant,
                        fontSize = 11.5.sp,
                        lineHeight = 16.sp,
                    )
                }
            }
        }

        item {
            SectionHeader("私有 VPS 节点与安全凭据")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "当前私有 VPS 节点",
                                color = colors.onSurface,
                                fontSize = 14.5.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            val relayHost = importedRelayConfig?.let { extractRelayHost(it.wssUrl) }
                            if (relayHost != null) {
                                BlurredSecretChip(
                                    secretText = relayHost,
                                    revealDurationSec = 5,
                                    accent = accent,
                                    textColor = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                )
                            } else {
                                Text(
                                    text = "未配置",
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        Spacer(Modifier.width(8.dp))
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            SmallActionPill(label = "修改", color = accent, onClick = onOpenVpsConfig)
                            if (importedRelayConfig != null) {
                                SmallActionPill(
                                    label = "断开",
                                    color = colors.error,
                                    onClick = { showConfirmClearRelay = true },
                                )
                            }
                        }
                    }

                    HorizontalDivider(color = colors.outlineVariant)
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "本地加密解锁密码",
                                color = colors.onSurface,
                                fontSize = 14.5.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = if (savedUnlockHostCount > 0) {
                                    "已在本机硬件 Keystore 安全保存 $savedUnlockHostCount 台电脑的解锁密码（绝不上传服务器）"
                                } else {
                                    "连上处于锁屏状态的电脑时可一键设置并本地加密保存"
                                },
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                            )
                        }
                        if (savedUnlockHostCount > 0) {
                            Spacer(Modifier.width(8.dp))
                            SmallActionPill(
                                label = "清除",
                                color = colors.error,
                                onClick = { showConfirmWipeCredentials = true },
                            )
                        }
                    }
                }
            }
        }

        item {
            SectionHeader("VPS 中继地域防火墙 (GeoIP)")
            Spacer(Modifier.height(4.dp))
            RelayGeoPolicyCard(
                importedRelayConfig = importedRelayConfig,
                relayGeoPolicy = relayGeoPolicy,
                accent = accent,
                isDark = isDark,
                onRefresh = onRefreshRelayGeoPolicy,
                onSelectPolicy = onSelectGeoPolicy,
            )
        }
    }

    if (showConfirmClearRelay) {
        LiquidGlassDialog(
            onDismissRequest = { showConfirmClearRelay = false },
            title = "确认清除私有 VPS 节点？",
            darkSurface = isDark,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "确认清除",
                    destructive = true,
                    darkSurface = isDark,
                    onClick = {
                        showConfirmClearRelay = false
                        onClearRelayUri()
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = { showConfirmClearRelay = false },
                )
            },
        ) {
            Text(
                text = "清除后将断开当前中继配置，需重新填写域名或导入接入码才能发现主机与保持被控端在线。",
                fontSize = 13.sp,
                lineHeight = 18.sp,
                color = colors.onSurfaceVariant,
            )
        }
    }

    if (showConfirmWipeCredentials) {
        LiquidGlassDialog(
            onDismissRequest = { showConfirmWipeCredentials = false },
            title = "确认清除全部解锁密码？",
            darkSurface = isDark,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "全部清除",
                    destructive = true,
                    darkSurface = isDark,
                    onClick = {
                        showConfirmWipeCredentials = false
                        onClearAllUnlockCredentials()
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = { showConfirmWipeCredentials = false },
                )
            },
        ) {
            Text(
                text = "将从本机硬件 Keystore 永久删除全部 $savedUnlockHostCount 台电脑的一键解锁密码，此操作不可撤销。",
                fontSize = 13.sp,
                lineHeight = 18.sp,
                color = colors.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun SettingsAppearanceSubPage(
    uiSettings: AppUiSettings,
    accent: Color,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onBack: () -> Unit,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 8.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsSubPageLazyColumn"),
    ) {
        item {
            SettingsSubPageHeader(
                title = "外观与液态玻璃",
                accent = accent,
                onBack = onBack,
            )
        }

        item {
            SegmentedOptionRow(
                options = listOf("跟随系统", "浅色", "深色"),
                selectedIndex = uiSettings.themeMode.id.coerceIn(0, 2),
                accent = accent,
                onSelect = { idx ->
                    onUpdateUiSettings { it.copy(themeMode = ThemeMode.fromId(idx)) }
                },
            )
        }

        item {
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingSwitchRow(
                        title = "液态玻璃质感",
                        summary = "全界面（含投屏左右边栏与抽屉）启用半透明高光玻璃卡片与圆角",
                        checked = uiSettings.enableLiquidGlass,
                        accent = accent,
                        icon = GlassIcons.LiquidDrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableLiquidGlass = on) } },
                    )
                    if (uiSettings.enableLiquidGlass && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        HorizontalDivider(
                            color = colors.outlineVariant,
                            modifier = Modifier.padding(horizontal = 16.dp),
                        )
                        SettingSwitchRow(
                            title = "实时光学折射模糊",
                            summary = "悬浮胶囊底栏启用 AGSL 实时背景模糊与边缘折射高光",
                            checked = uiSettings.enableBlur,
                            accent = accent,
                            icon = GlassIcons.BlurLayers,
                            onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableBlur = on) } },
                        )
                    }
                    HorizontalDivider(
                        color = colors.outlineVariant,
                        modifier = Modifier.padding(horizontal = 16.dp),
                    )
                    SettingSwitchRow(
                        title = "悬浮胶囊底栏",
                        summary = "关闭后切换为贴底导航栏",
                        checked = uiSettings.enableFloatingBottomBar,
                        accent = accent,
                        icon = GlassIcons.FloatingDock,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableFloatingBottomBar = on) } },
                    )
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        HorizontalDivider(
                            color = colors.outlineVariant,
                            modifier = Modifier.padding(horizontal = 16.dp),
                        )
                        SettingSwitchRow(
                            title = "莫奈动态取色",
                            summary = "跟随壁纸主色；关闭则使用系统蓝",
                            checked = uiSettings.useMonet,
                            accent = accent,
                            icon = GlassIcons.Sparkles,
                            onCheckedChange = { on -> onUpdateUiSettings { it.copy(useMonet = on) } },
                        )
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SettingsAndroidHostSubPage(
    accent: Color,
    isDark: Boolean,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val colors = MaterialTheme.colorScheme
    val hostState by AndroidHostManager.state.collectAsState()
    var nameInput by remember(hostState.hostName) { mutableStateOf(hostState.hostName) }
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    val warnAmber = if (isDark) Color(0xFFFF9F0A) else Color(0xFFD97706)

    LaunchedEffect(Unit) {
        if (!hostState.rootChecked) {
            AndroidHostManager.checkRootAccess()
        }
    }

    val edgeModes = remember { listOf(720, 1080, 1440) }
    val edgeIdx = resolveSegmentedIndex(edgeModes, hostState.maxLongEdge, fallback = 1)
    val fpsModes = remember { listOf(30, 60) }
    val fpsIdx = resolveSegmentedIndex(fpsModes, hostState.targetFps, fallback = 1)
    val bitrateOptions = remember { listOf(3000 to "3M", 6000 to "6M", 10000 to "10M", 15000 to "15M") }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 8.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .testTag("SettingsSubPageLazyColumn"),
    ) {
        item {
            SettingsSubPageHeader(
                title = "本机作为被控端 (Root)",
                accent = accent,
                onBack = onBack,
            )
        }

        item {
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                            Text(
                                text = "Root 权限检测",
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            val rootLabel = when {
                                hostState.rootChecking -> "正在检测 su 授权..."
                                hostState.rootAvailable -> "已获取 Root 权限 (uid=0)"
                                hostState.rootChecked -> "未检测到 Root 权限"
                                else -> "尚未检测"
                            }
                            Text(
                                text = rootLabel,
                                color = when {
                                    hostState.rootAvailable -> okGreen
                                    hostState.rootChecked -> warnAmber
                                    else -> colors.onSurfaceVariant
                                },
                                fontSize = 12.sp,
                            )
                        }
                        SmallActionPill(
                            label = if (hostState.rootChecking) "检测中" else "重新检测",
                            color = accent,
                            onClick = { AndroidHostManager.checkRootAccess() },
                        )
                    }

                    HorizontalDivider(color = colors.outlineVariant)

                    SettingSwitchRow(
                        title = "开启本机被控端",
                        summary = "通过同一个 APK 将本机注册到 VPS 中继，供其他手机或电脑远控",
                        checked = hostState.enabled,
                        accent = okGreen,
                        icon = GlassIcons.Smartphone,
                        onCheckedChange = { enable ->
                            if (enable) {
                                AndroidHostManager.startHost(context)
                            } else {
                                AndroidHostManager.stopHost(context)
                            }
                        },
                    )

                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = "运行状态：${hostState.statusText}",
                            color = if (hostState.running) okGreen else colors.onSurfaceVariant,
                            fontSize = 12.5.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        hostState.roomId?.let { rid ->
                            BlurredSecretChip(
                                secretText = rid,
                                revealDurationSec = 5,
                                accent = accent,
                                textColor = colors.onSurfaceVariant,
                                fontSize = 11.5.sp,
                                copyValueOnTapWhenRevealed = rid,
                            )
                        }
                    }
                }
            }
        }

        item {
            SectionHeader("设备与启动")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        LiquidGlassTextField(
                            value = nameInput,
                            onValueChange = { nameInput = it.take(32) },
                            placeholder = Build.MODEL.orEmpty().ifBlank { "Android-Host" },
                            singleLine = true,
                            darkSurface = isDark,
                            modifier = Modifier.weight(1f),
                        )
                        SmallActionPill(
                            label = "保存名称",
                            color = accent,
                            onClick = {
                                val cleaned = nameInput.trim().ifBlank { Build.MODEL.orEmpty().ifBlank { "Android-Host" } }
                                AndroidHostManager.updatePrefs(context) { it.copy(hostName = cleaned) }
                                Toast.makeText(context, "已保存被控端名称：$cleaned", Toast.LENGTH_SHORT).show()
                            },
                        )
                    }
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "开机自动启动被控端",
                        summary = "适合作为长期在线热点机或备用机",
                        checked = hostState.bootAutostart,
                        accent = accent,
                        icon = GlassIcons.Power,
                        onCheckedChange = { on ->
                            AndroidHostManager.updatePrefs(context) { it.copy(bootAutostart = on) }
                        },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "远控接入时自动息屏",
                        summary = "保持虚拟屏推流的同时关闭物理屏幕背光省电",
                        checked = hostState.screenOffOnConnect,
                        accent = accent,
                        icon = GlassIcons.EyeSlash,
                        onCheckedChange = { on ->
                            AndroidHostManager.updatePrefs(context) { it.copy(screenOffOnConnect = on) }
                        },
                    )
                }
            }
        }

        item {
            SectionHeader("编码参数")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("最大长边分辨率", color = colors.onSurface, fontSize = 14.5.sp, fontWeight = FontWeight.Medium)
                        SegmentedOptionRow(
                            options = listOf("720p", "1080p", "1440p"),
                            selectedIndex = edgeIdx,
                            accent = accent,
                            onSelect = { idx ->
                                val v = edgeModes.getOrElse(idx) { 1080 }
                                AndroidHostManager.updatePrefs(context) { it.copy(maxLongEdge = v) }
                            },
                        )
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("目标帧率", color = colors.onSurface, fontSize = 14.5.sp, fontWeight = FontWeight.Medium)
                        SegmentedOptionRow(
                            options = listOf("30 FPS", "60 FPS"),
                            selectedIndex = fpsIdx,
                            accent = accent,
                            onSelect = { idx ->
                                val v = fpsModes.getOrElse(idx) { 60 }
                                AndroidHostManager.updatePrefs(context) { it.copy(targetFps = v) }
                            },
                        )
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("码率上限", color = colors.onSurface, fontSize = 14.5.sp, fontWeight = FontWeight.Medium)
                        FlowRow(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            bitrateOptions.forEach { (kbps, label) ->
                                CompactPresetChip(
                                    label = label,
                                    selected = hostState.bitrateKbps == kbps,
                                    accent = accent,
                                    isDark = isDark,
                                    onClick = {
                                        AndroidHostManager.updatePrefs(context) { it.copy(bitrateKbps = kbps) }
                                    },
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun CompactPresetChip(
    label: String,
    selected: Boolean,
    accent: Color,
    isDark: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val liquid = LocalEnableLiquidGlass.current
    val fill = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.92f)
        selected -> accent.copy(alpha = 0.14f)
        liquid -> if (isDark) Color.White.copy(alpha = 0.05f) else Color.Black.copy(alpha = 0.04f)
        else -> colors.surfaceContainerHigh
    }
    val borderColor = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.44f) else Color.Black.copy(alpha = 0.14f)
        selected -> accent.copy(alpha = 0.55f)
        else -> if (isDark) Color.White.copy(alpha = 0.12f) else Color.White.copy(alpha = 0.78f)
    }
    Surface(
        shape = GeoOptionShape,
        color = fill,
        shadowElevation = if (selected && !isDark) 2.dp else 0.dp,
        modifier = modifier
            .heightIn(min = 40.dp)
            .liquidPressScale(pressedScale = 0.96f)
            .border(if (selected) 1.dp else 0.75.dp, borderColor, GeoOptionShape)
            .clip(GeoOptionShape)
            .semantics { this.selected = selected }
            .clickable(role = Role.Tab, onClick = onClick),
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
        ) {
            Text(
                text = label,
                color = if (selected) colors.onSurface else colors.onSurfaceVariant,
                fontSize = 12.5.sp,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
            )
        }
    }
}

@Composable
private fun SimplifiedNetworkModeOption(
    title: String,
    subtitle: String,
    selected: Boolean,
    accent: Color,
    isDark: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val liquid = LocalEnableLiquidGlass.current
    val bgColor = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.13f) else Color.White.copy(alpha = 0.90f)
        selected -> accent.copy(alpha = 0.12f)
        liquid -> if (isDark) Color.White.copy(alpha = 0.045f) else Color.Black.copy(alpha = 0.03f)
        else -> colors.surfaceContainerHigh
    }
    val rimColor = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.42f) else Color.Black.copy(alpha = 0.14f)
        selected -> accent.copy(alpha = 0.55f)
        isDark -> Color.White.copy(alpha = 0.12f)
        else -> Color.White.copy(alpha = 0.78f)
    }
    Row(
        modifier = modifier
            .fillMaxWidth()
            .heightIn(min = 52.dp)
            .liquidPressScale(pressedScale = 0.97f)
            .clip(NetworkModeCardShape)
            .background(bgColor)
            .border(width = if (selected) 1.2.dp else 0.8.dp, color = rimColor, shape = NetworkModeCardShape)
            .semantics { this.selected = selected }
            .clickable(role = Role.RadioButton, onClick = onClick)
            .padding(horizontal = 14.dp, vertical = 11.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(
            imageVector = if (selected) GlassIcons.CheckCircle else GlassIcons.CircleOutline,
            contentDescription = null,
            tint = if (selected) accent else colors.onSurfaceVariant.copy(alpha = 0.70f),
            modifier = Modifier.size(19.dp),
        )
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 14.sp,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = subtitle,
                color = colors.onSurfaceVariant,
                fontSize = 11.5.sp,
                lineHeight = 16.sp,
            )
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RelayGeoPolicyCard(
    importedRelayConfig: FfiRelayConfig?,
    relayGeoPolicy: RelayGeoPolicyUiState,
    accent: Color,
    isDark: Boolean,
    onRefresh: () -> Unit,
    onSelectPolicy: (FfiGeoPolicyMode) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    val warnAmber = if (isDark) Color(0xFFFF9F0A) else Color(0xFFD97706)

    ShellCard(modifier = Modifier.testTag("RelayGeoPolicyCard")) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(
                        imageVector = GlassIcons.Shield,
                        contentDescription = null,
                        tint = colors.onSurfaceVariant,
                        modifier = Modifier.size(18.dp),
                    )
                    Text(
                        text = "VPS 服务端地域接入策略",
                        color = colors.onSurface,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    if (relayGeoPolicy.loading) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(14.dp),
                            strokeWidth = 2.dp,
                            color = accent,
                        )
                    }
                }
                if (importedRelayConfig != null) {
                    Box(
                        modifier = Modifier
                            .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                            .liquidPressScale(enabled = !relayGeoPolicy.loading)
                            .clip(CircleShape)
                            .clickable(enabled = !relayGeoPolicy.loading, onClick = onRefresh),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = GlassIcons.Refresh,
                            contentDescription = "刷新地域策略",
                            tint = colors.onSurfaceVariant,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }

            Text(
                text = "控制哪些地区的 IP 允许接入你的 VPS 中继服务器（服务端安全访问策略，与上方 P2P/中继模式完全独立）",
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                lineHeight = 17.sp,
            )

            if (importedRelayConfig == null) {
                Text(
                    text = "配置个人 VPS 接入码后，可查看并切换中继地域防火墙 (CN/海外)。",
                    color = colors.onSurfaceVariant,
                    fontSize = 12.5.sp,
                    lineHeight = 18.sp,
                )
            } else if (!relayGeoPolicy.supported) {
                Text(
                    text = "当前中继版本暂不支持或暂不可达，升级至 v1.0.0 中继后可在此管理",
                    color = colors.onSurfaceVariant,
                    fontSize = 12.5.sp,
                    lineHeight = 18.sp,
                )
                Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                    SmallActionPill(label = "重试", color = accent, onClick = onRefresh)
                }
            } else {
                val status = relayGeoPolicy.status
                if (status != null) {
                    val regionText = when (status.vpsRegion) {
                        FfiVpsRegion.CN -> "中国大陆节点"
                        FfiVpsRegion.OVERSEAS -> "海外节点"
                        FfiVpsRegion.LOCAL -> "本地节点"
                    }
                    val regionColor = when (status.vpsRegion) {
                        FfiVpsRegion.CN -> accent
                        FfiVpsRegion.OVERSEAS -> Color(0xFF0EA5E9)
                        FfiVpsRegion.LOCAL -> okGreen
                    }
                    val effectiveText = formatGeoEffectiveBadge(status.effective)
                    val effectiveColor = when (status.effective) {
                        FfiGeoPolicyMode.BLOCK_CN,
                        FfiGeoPolicyMode.BLOCK_NON_CN -> warnAmber
                        FfiGeoPolicyMode.ALLOW_ALL,
                        FfiGeoPolicyMode.AUTO -> okGreen
                    }

                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        GeoStatusBadge(text = regionText, color = regionColor)
                        GeoStatusBadge(text = "生效：$effectiveText", color = effectiveColor)
                    }

                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text(
                            text = "已拦截连接数: ${status.blockedCount}",
                            color = colors.onSurfaceVariant,
                            fontSize = 12.sp,
                        )
                        Text(
                            text = "内置 APNIC 规则: ${status.cnV4Ranges + status.cnV6Ranges} 条",
                            color = colors.onSurfaceVariant,
                            fontSize = 12.sp,
                        )
                    }

                    Text(
                        text = "仅中国大陆 IP 归类为 CN（港澳台按海外处理）；被拦截 IP 握手前静默丢弃",
                        color = colors.onSurfaceVariant.copy(alpha = 0.85f),
                        fontSize = 11.5.sp,
                        lineHeight = 16.sp,
                    )

                    val policyRows = remember {
                        listOf(
                            listOf(
                                FfiGeoPolicyMode.AUTO to "智能默认",
                                FfiGeoPolicyMode.BLOCK_CN to "仅限海外(拦CN)",
                            ),
                            listOf(
                                FfiGeoPolicyMode.BLOCK_NON_CN to "仅限大陆(拦海外)",
                                FfiGeoPolicyMode.ALLOW_ALL to "全部放行",
                            ),
                        )
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        policyRows.forEach { rowPairs ->
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                rowPairs.forEach { (mode, label) ->
                                    val isSelected = status.configured == mode
                                    GeoPolicyOptionButton(
                                        label = label,
                                        selected = isSelected,
                                        enabled = !relayGeoPolicy.loading,
                                        accent = accent,
                                        isDark = isDark,
                                        modifier = Modifier.weight(1f),
                                        onClick = { onSelectPolicy(mode) },
                                    )
                                }
                            }
                        }
                    }
                } else if (relayGeoPolicy.loading) {
                    Text(
                        text = "正在向中继节点查询地域策略...",
                        color = colors.onSurfaceVariant,
                        fontSize = 12.5.sp,
                    )
                }

                if (!relayGeoPolicy.error.isNullOrBlank()) {
                    Text(
                        text = relayGeoPolicy.error,
                        color = colors.error,
                        fontSize = 12.sp,
                        lineHeight = 17.sp,
                    )
                }
            }
        }
    }
}

@Composable
private fun GeoStatusBadge(
    text: String,
    color: Color,
) {
    val isDark = isInDarkTheme()
    val liquid = LocalEnableLiquidGlass.current
    val bg = when {
        liquid && isDark -> Color.White.copy(alpha = 0.09f)
        liquid -> Color.White.copy(alpha = 0.72f)
        else -> color.copy(alpha = 0.12f)
    }
    val rim = when {
        liquid && isDark -> Color.White.copy(alpha = 0.18f)
        liquid -> Color.White.copy(alpha = 0.90f)
        else -> Color.Transparent
    }
    Row(
        modifier = Modifier
            .clip(ContinuousCapsule)
            .background(bg)
            .border(if (liquid) 0.7.dp else 0.dp, rim, ContinuousCapsule)
            .padding(horizontal = 10.dp, vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(5.dp),
    ) {
        Box(
            modifier = Modifier
                .size(6.dp)
                .clip(CircleShape)
                .background(color),
        )
        Text(
            text = text,
            color = color,
            fontSize = 11.5.sp,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun GeoPolicyOptionButton(
    label: String,
    selected: Boolean,
    enabled: Boolean,
    accent: Color,
    isDark: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val liquid = LocalEnableLiquidGlass.current
    val fill = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.92f)
        selected -> colors.surfaceContainer
        liquid -> if (isDark) Color.White.copy(alpha = 0.05f) else Color.Black.copy(alpha = 0.04f)
        else -> colors.surfaceContainerHigh
    }
    val borderColor = when {
        selected && liquid -> if (isDark) Color.White.copy(alpha = 0.44f) else Color.Black.copy(alpha = 0.14f)
        selected -> accent.copy(alpha = 0.55f)
        else -> if (isDark) Color.White.copy(alpha = 0.12f) else Color.White.copy(alpha = 0.78f)
    }
    Surface(
        shape = GeoOptionShape,
        color = fill,
        shadowElevation = if (selected && !isDark) 2.dp else 0.dp,
        modifier = modifier
            .heightIn(min = 44.dp)
            .liquidPressScale(enabled = enabled, pressedScale = 0.96f)
            .border(if (selected) 1.dp else 0.75.dp, borderColor, GeoOptionShape)
            .clip(GeoOptionShape)
            .semantics { this.selected = selected }
            .clickable(enabled = enabled, role = Role.Tab, onClick = onClick),
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 8.dp),
        ) {
            Text(
                text = label,
                color = if (selected) colors.onSurface else colors.onSurfaceVariant,
                fontSize = 12.sp,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                textAlign = TextAlign.Center,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

private fun resolveTargetGeoEffective(
    mode: FfiGeoPolicyMode,
    vpsRegion: FfiVpsRegion?,
): FfiGeoPolicyMode = when (mode) {
    FfiGeoPolicyMode.AUTO -> when (vpsRegion) {
        FfiVpsRegion.OVERSEAS -> FfiGeoPolicyMode.BLOCK_CN
        FfiVpsRegion.CN -> FfiGeoPolicyMode.BLOCK_NON_CN
        FfiVpsRegion.LOCAL,
        null -> FfiGeoPolicyMode.ALLOW_ALL
    }
    else -> mode
}

private fun formatGeoEffectiveBadge(mode: FfiGeoPolicyMode): String = when (mode) {
    FfiGeoPolicyMode.AUTO -> "智能默认"
    FfiGeoPolicyMode.BLOCK_CN -> "拦截中国大陆 IP"
    FfiGeoPolicyMode.BLOCK_NON_CN -> "拦截海外 IP"
    FfiGeoPolicyMode.ALLOW_ALL -> "全部放行"
}
