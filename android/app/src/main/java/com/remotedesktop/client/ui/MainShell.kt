package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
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
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AddLink
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material.icons.rounded.VpnKey
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.ui.liquid.ColorBackdrop
import com.remotedesktop.client.ui.liquid.FloatingBottomBar
import com.remotedesktop.client.ui.liquid.FloatingBottomBarItem
import com.remotedesktop.client.ui.liquid.LiquidGlassIconButton
import com.remotedesktop.client.ui.liquid.LiquidSteppedSlider
import com.remotedesktop.client.ui.liquid.LiquidToggle
import com.remotedesktop.client.ui.liquid.ProvideSharedGravityLighting
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableFloatingBottomBar
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.ThemeMode
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import top.yukonga.miuix.kmp.basic.Card
import top.yukonga.miuix.kmp.basic.HorizontalDivider
import top.yukonga.miuix.kmp.basic.Icon
import top.yukonga.miuix.kmp.basic.NavigationBar
import top.yukonga.miuix.kmp.basic.NavigationBarItem
import top.yukonga.miuix.kmp.basic.TabRow
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.blur.Backdrop
import top.yukonga.miuix.kmp.blur.LayerBackdrop
import top.yukonga.miuix.kmp.blur.layerBackdrop
import top.yukonga.miuix.kmp.blur.rememberLayerBackdrop
import top.yukonga.miuix.kmp.theme.MiuixTheme
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportMode
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.math.roundToInt

private enum class RootTab(val label: String, val icon: ImageVector) {
    HOSTS("电脑", Icons.Rounded.Computer),
    RECORDS("记录", Icons.Rounded.History),
    SETTINGS("设置", Icons.Rounded.Settings),
}

@Composable
fun MainShell(
    deviceId: String,
    sessionState: FfiSessionState,
    transportMode: FfiTransportMode,
    savedRelayUri: String?,
    importedRelayConfig: FfiRelayConfig?,
    onlineHosts: List<FfiOnlineHost>,
    isDiscoveringHosts: Boolean,
    pairedHosts: List<FfiPairedHost>,
    connectionHistory: List<ConnectionHistoryEntry>,
    statusMessage: String?,
    lastError: String?,
    uiSettings: AppUiSettings,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
    onSaveRelayUri: (String) -> Unit,
    onClearRelayUri: () -> Unit,
    onRefreshOnlineHosts: () -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit,
    onConnectPairedHost: (String) -> Unit,
    onRemovePairedHost: (String) -> Unit,
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onClearHistory: () -> Unit,
    onDismissError: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    val pagerState = rememberPagerState(initialPage = 0) { RootTab.entries.size }
    val surfaceColor = MiuixTheme.colorScheme.surface
    val enableBlur = LocalEnableBlur.current
    val enableFloatingBar = LocalEnableFloatingBottomBar.current
    val enableLiquidGlass = LocalEnableLiquidGlass.current
    val captureBackdrop = enableLiquidGlass || enableBlur

    var showVpsDialog by remember { mutableStateOf(false) }

    val hostsBackdrop = if (captureBackdrop) {
        rememberLayerBackdrop {
            drawRect(surfaceColor)
            drawContent()
        }
    } else null
    val recordsBackdrop = if (captureBackdrop) {
        rememberLayerBackdrop {
            drawRect(surfaceColor)
            drawContent()
        }
    } else null
    val settingsBackdrop = if (captureBackdrop) {
        rememberLayerBackdrop {
            drawRect(surfaceColor)
            drawContent()
        }
    } else null

    val activeBackdrop = if (captureBackdrop) {
        when (pagerState.settledPage) {
            0 -> hostsBackdrop
            1 -> recordsBackdrop
            else -> settingsBackdrop
        }
    } else {
        null
    }

    // Periodically refresh online PCs while on the Hosts tab and VPS is configured
    LaunchedEffect(importedRelayConfig, pagerState.currentPage) {
        if (importedRelayConfig != null && pagerState.currentPage == 0) {
            onRefreshOnlineHosts()
            while (true) {
                delay(12_000L)
                onRefreshOnlineHosts()
            }
        }
    }

    val navBottomInset = WindowInsets.navigationBars.asPaddingValues().calculateBottomPadding()
    val floatingBottomPadding = if (navBottomInset > 0.dp) 8.dp + navBottomInset else 20.dp
    val bottomBarClearance =
        if (enableFloatingBar) 64.dp + floatingBottomPadding + 10.dp else 74.dp + navBottomInset

    ProvideSharedGravityLighting(enabled = enableLiquidGlass) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(MiuixTheme.colorScheme.surface),
        ) {
            HorizontalPager(
                state = pagerState,
                beyondViewportPageCount = 1,
                modifier = Modifier.fillMaxSize(),
            ) { page ->
                when (page) {
                    0 -> HostsTabScreen(
                        contentBackdrop = hostsBackdrop,
                        captureBackdrop = enableLiquidGlass || enableBlur,
                        bottomBarClearance = bottomBarClearance,
                        importedRelayConfig = importedRelayConfig,
                        onlineHosts = onlineHosts,
                        isDiscoveringHosts = isDiscoveringHosts,
                        pairedHosts = pairedHosts,
                        sessionState = sessionState,
                        statusMessage = statusMessage,
                        lastError = lastError,
                        onOpenVpsConfig = { showVpsDialog = true },
                        onPasteVpsKey = { uri -> onSaveRelayUri(uri) },
                        onRefreshOnlineHosts = onRefreshOnlineHosts,
                        onConnectOnlineHost = onConnectOnlineHost,
                        onConnectPairedHost = onConnectPairedHost,
                        onRemovePairedHost = onRemovePairedHost,
                        onDismissError = onDismissError,
                    )

                    1 -> Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .then(
                                if (captureBackdrop && recordsBackdrop != null) Modifier.layerBackdrop(recordsBackdrop)
                                else Modifier
                            ),
                    ) {
                        RecordsTabScreen(
                            deviceId = deviceId,
                            importedRelayConfig = importedRelayConfig,
                            connectionHistory = connectionHistory,
                            pairedHosts = pairedHosts,
                            bottomBarClearance = bottomBarClearance,
                            onConnectRoom = onConnectPairedHost,
                            onClearHistory = onClearHistory,
                            onImportLegacyUri = onImportLegacyUri,
                            onPairWithCode = onPairWithCode,
                        )
                    }

                    else -> Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .then(
                                if (captureBackdrop && settingsBackdrop != null) Modifier.layerBackdrop(settingsBackdrop)
                                else Modifier
                            ),
                    ) {
                        SettingsTabScreen(
                            uiSettings = uiSettings,
                            transportMode = transportMode,
                            importedRelayConfig = importedRelayConfig,
                            bottomBarClearance = bottomBarClearance,
                            onUpdateUiSettings = onUpdateUiSettings,
                            onSetTransportMode = onSetTransportMode,
                            onOpenVpsConfig = { showVpsDialog = true },
                            onClearRelayUri = onClearRelayUri,
                        )
                    }
                }
            }

            // Bottom Navigation: authentic iOS 26 Liquid Glass floating capsule bar (or classic Miuix bar)
            if (enableFloatingBar) {
                Box(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .padding(bottom = floatingBottomPadding),
                ) {
                    FloatingBottomBar(
                        selectedIndex = pagerState.currentPage,
                        onSelected = { idx ->
                            scope.launch { pagerState.animateScrollToPage(idx) }
                        },
                        backdrop = activeBackdrop,
                        tabsCount = RootTab.entries.size,
                        isGlassEnabled = enableLiquidGlass,
                    ) { activateTab ->
                        RootTab.entries.forEachIndexed { idx, tab ->
                            val selected = pagerState.currentPage == idx
                            FloatingBottomBarItem(
                                selected = selected,
                                onClick = { activateTab(idx) },
                                modifier = Modifier.defaultMinSize(minWidth = 84.dp),
                            ) {
                                Icon(
                                    imageVector = tab.icon,
                                    contentDescription = tab.label,
                                    modifier = Modifier.size(22.dp),
                                )
                                Text(
                                    text = tab.label,
                                    fontSize = 11.sp,
                                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            } else {
                NavigationBar(
                    modifier = Modifier.align(Alignment.BottomCenter),
                ) {
                    RootTab.entries.forEachIndexed { idx, tab ->
                        NavigationBarItem(
                            selected = pagerState.currentPage == idx,
                            onClick = { scope.launch { pagerState.animateScrollToPage(idx) } },
                            icon = tab.icon,
                            label = tab.label,
                        )
                    }
                }
            }
        }
    }

    if (showVpsDialog) {
        VpsKeyConfigDialog(
            initialUri = savedRelayUri.orEmpty(),
            onDismiss = { showVpsDialog = false },
            onSave = { uri ->
                onSaveRelayUri(uri)
                showVpsDialog = false
            },
            onClear = {
                onClearRelayUri()
                showVpsDialog = false
            },
        )
    }
}

@Composable
private fun HostsTabScreen(
    contentBackdrop: LayerBackdrop?,
    captureBackdrop: Boolean,
    bottomBarClearance: Dp,
    importedRelayConfig: FfiRelayConfig?,
    onlineHosts: List<FfiOnlineHost>,
    isDiscoveringHosts: Boolean,
    pairedHosts: List<FfiPairedHost>,
    sessionState: FfiSessionState,
    statusMessage: String?,
    lastError: String?,
    onOpenVpsConfig: () -> Unit,
    onPasteVpsKey: (String) -> Unit,
    onRefreshOnlineHosts: () -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit,
    onConnectPairedHost: (String) -> Unit,
    onRemovePairedHost: (String) -> Unit,
    onDismissError: () -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    val warnAmber = if (isDark) Color(0xFFFF9F0A) else Color(0xFFD97706)
    val errRed = if (isDark) Color(0xFFFF453A) else Color(0xFFDC2626)

    val onlineRoomIds = remember(onlineHosts) { onlineHosts.map { it.roomId }.toSet() }
    val offlinePaired = remember(pairedHosts, onlineRoomIds) {
        pairedHosts.filterNot { it.roomId in onlineRoomIds }
    }

    // Sibling layering: LazyColumn records `contentBackdrop`; floating Liquid Glass top buttons
    // sit ABOVE it as siblings so there is NEVER a RenderNode self-draw recursion cycle!
    Box(modifier = Modifier.fillMaxSize()) {
        LazyColumn(
            contentPadding = PaddingValues(
                start = 16.dp,
                end = 16.dp,
                top = 84.dp,
                bottom = bottomBarClearance + 24.dp,
            ),
            verticalArrangement = Arrangement.spacedBy(14.dp),
            modifier = Modifier
                .fillMaxSize()
                .then(if (captureBackdrop && contentBackdrop != null) Modifier.layerBackdrop(contentBackdrop) else Modifier)
                .statusBarsPadding(),
        ) {
            // Error Banner
        if (!lastError.isNullOrBlank()) {
            item {
                val shape = ContinuousRoundedRectangle(18.dp)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(shape)
                        .background(errRed.copy(alpha = if (isDark) 0.18f else 0.10f))
                        .border(1.dp, errRed.copy(alpha = 0.28f), shape)
                        .padding(horizontal = 14.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = lastError,
                        color = errRed,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.weight(1f),
                    )
                    Icon(
                        imageVector = Icons.Rounded.Close,
                        contentDescription = "关闭提示",
                        tint = errRed,
                        modifier = Modifier
                            .size(20.dp)
                            .clickable(onClick = onDismissError),
                    )
                }
            }
        }

        // Case 1: No VPS Key configured yet -> Clean Apple-style Hero Onboarding Card
        if (importedRelayConfig == null) {
            item {
                Card(
                    modifier = Modifier.fillMaxWidth(),
                    cornerRadius = 24.dp,
                ) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(22.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(64.dp)
                                .clip(ContinuousRoundedRectangle(20.dp))
                                .background(
                                    Brush.linearGradient(
                                        listOf(accent, Color(0xFF5856D6))
                                    )
                                ),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Computer,
                                contentDescription = null,
                                tint = Color.White,
                                modifier = Modifier.size(34.dp),
                            )
                        }
                        Text(
                            text = "绑定个人 VPS 接入码",
                            color = MiuixTheme.colorScheme.onSurface,
                            fontSize = 19.sp,
                            fontWeight = FontWeight.Bold,
                        )
                        Text(
                            text = "电脑端和手机端输入同一份长期有效的 VPS 接入码，即可自动发现你的所有在线电脑，一键横屏直控，无需每次输入过期配对码。",
                            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                            fontSize = 13.sp,
                            lineHeight = 19.sp,
                        )
                        Spacer(Modifier.height(4.dp))
                        GlassAccentButton(
                            label = "从剪贴板一键粘贴接入码",
                            icon = Icons.Rounded.ContentPaste,
                            accent = accent,
                            filled = true,
                            modifier = Modifier.fillMaxWidth(),
                            onClick = {
                                val clip = readClipboardText(context)?.trim().orEmpty()
                                if (clip.startsWith("rp-cfg://")) {
                                    onPasteVpsKey(clip)
                                } else {
                                    Toast.makeText(
                                        context,
                                        "剪贴板中没有检测到 rp-cfg:// 接入码，请手动输入",
                                        Toast.LENGTH_SHORT
                                    ).show()
                                    onOpenVpsConfig()
                                }
                            },
                        )
                        GlassAccentButton(
                            label = "手动输入 VPS 接入码",
                            icon = Icons.Rounded.VpnKey,
                            accent = accent,
                            filled = false,
                            modifier = Modifier.fillMaxWidth(),
                            onClick = onOpenVpsConfig,
                        )
                    }
                }
            }
        } else {
            // VPS Node Status Bar
            item {
                Card(
                    modifier = Modifier.fillMaxWidth(),
                    cornerRadius = 20.dp,
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                            modifier = Modifier.weight(1f),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(10.dp)
                                    .clip(CircleShape)
                                    .background(okGreen),
                            )
                            Column {
                                Text(
                                    text = "个人 VPS 已连接",
                                    color = MiuixTheme.colorScheme.onSurface,
                                    fontSize = 14.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                                Text(
                                    text = statusMessage ?: extractRelayHost(importedRelayConfig.wssUrl),
                                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        Box(
                            modifier = Modifier
                                .clip(ContinuousCapsule)
                                .background(accent.copy(alpha = 0.13f))
                                .clickable(onClick = onOpenVpsConfig)
                                .padding(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Text(
                                text = "切换节点",
                                color = accent,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                    }
                }
            }

            // Online Hosts Section
            item {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "在线电脑 (${onlineHosts.size})",
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    if (isDiscoveringHosts) {
                        Text(
                            text = "扫描中...",
                            color = accent,
                            fontSize = 12.sp,
                        )
                    }
                }
            }

            if (onlineHosts.isEmpty()) {
                item {
                    Card(
                        modifier = Modifier.fillMaxWidth(),
                        cornerRadius = 22.dp,
                    ) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 20.dp, vertical = 26.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Computer,
                                contentDescription = null,
                                tint = MiuixTheme.colorScheme.onSurfaceVariantSummary.copy(alpha = 0.55f),
                                modifier = Modifier.size(40.dp),
                            )
                            Text(
                                text = "暂无在线电脑",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 16.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                text = "请在 Windows 电脑上打开 Relay Desktop 主机端，并填入同一份 VPS 接入码，上线后会自动出现在这里。",
                                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                fontSize = 12.5.sp,
                                lineHeight = 18.sp,
                            )
                            Spacer(Modifier.height(4.dp))
                            GlassAccentButton(
                                label = "立即刷新",
                                icon = Icons.Rounded.Refresh,
                                accent = accent,
                                filled = false,
                                onClick = onRefreshOnlineHosts,
                            )
                        }
                    }
                }
            } else {
                items(onlineHosts, key = { it.roomId }) { host ->
                    OnlineHostCard(
                        host = host,
                        accent = accent,
                        okGreen = okGreen,
                        warnAmber = warnAmber,
                        isDark = isDark,
                        onConnect = { onConnectOnlineHost(host) },
                    )
                }
            }
        }

        // Offline / Legacy Paired Hosts (if any)
        if (offlinePaired.isNotEmpty()) {
            item {
                Text(
                    text = "已保存主机 (${offlinePaired.size})",
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.SemiBold,
                    modifier = Modifier.padding(horizontal = 4.dp, vertical = 2.dp),
                )
            }
            items(offlinePaired, key = { it.roomId }) { paired ->
                Card(
                    modifier = Modifier.fillMaxWidth(),
                    cornerRadius = 20.dp,
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = paired.roomId,
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = extractRelayHost(paired.relayConfig.wssUrl),
                                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                fontSize = 12.sp,
                            )
                        }
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Box(
                                modifier = Modifier
                                    .clip(ContinuousCapsule)
                                    .background(accent.copy(alpha = 0.14f))
                                    .clickable { onConnectPairedHost(paired.roomId) }
                                    .padding(horizontal = 14.dp, vertical = 8.dp),
                            ) {
                                Text(
                                    text = "连接",
                                    color = accent,
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                            }
                            Icon(
                                imageVector = Icons.Rounded.DeleteOutline,
                                contentDescription = "移除主机",
                                tint = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                modifier = Modifier
                                    .size(22.dp)
                                    .clickable { onRemovePairedHost(paired.roomId) },
                            )
                        }
                    }
                }
            }
        }

        // Subtle connection state footer if rejected/failed
        if (sessionState is FfiSessionState.AuthRejected || sessionState is FfiSessionState.Failed) {
            item {
                Text(
                    text = "状态: ${sessionState::class.simpleName}",
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    fontSize = 11.5.sp,
                    modifier = Modifier.padding(horizontal = 6.dp),
                )
            }
        }
        }

        // Floating Top Header (sibling OUTSIDE contentBackdrop -> real refraction, zero recursion!)
        Row(
            modifier = Modifier
                .align(Alignment.TopCenter)
                .fillMaxWidth()
                .background(
                    Brush.verticalGradient(
                        0f to MiuixTheme.colorScheme.surface.copy(alpha = 0.96f),
                        0.75f to MiuixTheme.colorScheme.surface.copy(alpha = 0.80f),
                        1f to Color.Transparent,
                    )
                )
                .statusBarsPadding()
                .padding(start = 18.dp, end = 16.dp, top = 12.dp, bottom = 14.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "我的电脑",
                    color = MiuixTheme.colorScheme.onBackground,
                    fontSize = 28.sp,
                    fontWeight = FontWeight.Bold,
                )
                Text(
                    text = if (importedRelayConfig != null) {
                        "私有节点 · ${extractRelayHost(importedRelayConfig.wssUrl)}"
                    } else {
                        "Relay Desktop · 端到端加密远控"
                    },
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    fontSize = 12.5.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                if (importedRelayConfig != null) {
                    LiquidGlassIconButton(
                        onClick = onRefreshOnlineHosts,
                        backdrop = if (captureBackdrop) contentBackdrop else null,
                        contentDescription = "刷新在线电脑",
                        size = 42.dp,
                    ) {
                        if (isDiscoveringHosts) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(18.dp),
                                strokeWidth = 2.dp,
                                color = accent,
                            )
                        } else {
                            Icon(
                                imageVector = Icons.Rounded.Refresh,
                                contentDescription = "刷新",
                                tint = MiuixTheme.colorScheme.onSurface,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    }
                }

                LiquidGlassIconButton(
                    onClick = onOpenVpsConfig,
                    backdrop = if (captureBackdrop) contentBackdrop else null,
                    contentDescription = "配置 VPS 接入码",
                    size = 42.dp,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.VpnKey,
                        contentDescription = "VPS 接入码",
                        tint = accent,
                        modifier = Modifier.size(20.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun OnlineHostCard(
    host: FfiOnlineHost,
    accent: Color,
    okGreen: Color,
    warnAmber: Color,
    isDark: Boolean,
    onConnect: () -> Unit,
) {
    val badgeColor = if (host.inSession) warnAmber else okGreen
    val badgeLabel = if (host.inSession) {
        val by = host.activeClientName?.take(14)
        if (!by.isNullOrBlank()) "正在被 $by 控制" else "正在会话中"
    } else {
        "在线可连接"
    }

    Card(
        modifier = Modifier.fillMaxWidth(),
        cornerRadius = 22.dp,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(48.dp)
                        .clip(ContinuousRoundedRectangle(15.dp))
                        .background(
                            Brush.linearGradient(
                                listOf(
                                    accent.copy(alpha = if (isDark) 0.30f else 0.18f),
                                    Color(0xFF5856D6).copy(alpha = if (isDark) 0.25f else 0.14f),
                                )
                            )
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.Computer,
                        contentDescription = null,
                        tint = accent,
                        modifier = Modifier.size(26.dp),
                    )
                }

                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = host.hostName,
                            color = MiuixTheme.colorScheme.onSurface,
                            fontSize = 17.sp,
                            fontWeight = FontWeight.Bold,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    Spacer(Modifier.height(3.dp))
                    Text(
                        text = buildString {
                            if (host.width.toInt() > 0 && host.height.toInt() > 0) {
                                append("${host.width}×${host.height} · ${host.fps}Hz")
                            } else {
                                append("Windows 远程桌面")
                            }
                            append(" · E2EE")
                        },
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                        fontSize = 12.5.sp,
                    )
                }

                Box(
                    modifier = Modifier
                        .clip(ContinuousCapsule)
                        .background(badgeColor.copy(alpha = 0.14f))
                        .padding(horizontal = 10.dp, vertical = 5.dp),
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(6.dp)
                                .clip(CircleShape)
                                .background(badgeColor),
                        )
                        Text(
                            text = badgeLabel,
                            color = badgeColor,
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                }
            }

            GlassAccentButton(
                label = "立即控制",
                icon = Icons.Rounded.PlayArrow,
                accent = accent,
                filled = true,
                modifier = Modifier.fillMaxWidth(),
                onClick = onConnect,
            )
        }
    }
}

@Composable
private fun RecordsTabScreen(
    deviceId: String,
    importedRelayConfig: FfiRelayConfig?,
    connectionHistory: List<ConnectionHistoryEntry>,
    pairedHosts: List<FfiPairedHost>,
    bottomBarClearance: Dp,
    onConnectRoom: (String) -> Unit,
    onClearHistory: () -> Unit,
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    var showLegacyPair by remember { mutableStateOf(false) }
    var legacyUriInput by remember { mutableStateOf("") }
    var legacyRoomId by remember { mutableStateOf("") }
    var legacyCode by remember { mutableStateOf("") }
    val timeFormat = remember { SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()) }

    LazyColumn(
        contentPadding = PaddingValues(
            start = 16.dp,
            end = 16.dp,
            top = 12.dp,
            bottom = bottomBarClearance + 24.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(14.dp),
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding(),
    ) {
        item {
            Text(
                text = "设备与记录",
                color = MiuixTheme.colorScheme.onBackground,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(horizontal = 2.dp, vertical = 4.dp),
            )
        }

        // Local Device Identity Card
        item {
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "本机安全标识 (Device ID)",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Spacer(Modifier.height(4.dp))
                            Text(
                                text = deviceId.ifBlank { "初始化中..." },
                                color = accent,
                                fontSize = 14.sp,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                            )
                        }
                        Box(
                            modifier = Modifier
                                .clip(ContinuousCapsule)
                                .background(accent.copy(alpha = 0.14f))
                                .clickable {
                                    if (deviceId.isNotBlank()) {
                                        copyToClipboard(context, "Device ID", deviceId)
                                        Toast.makeText(context, "已复制本机 Device ID", Toast.LENGTH_SHORT).show()
                                    }
                                }
                                .padding(horizontal = 12.dp, vertical = 7.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.ContentCopy,
                                    contentDescription = "复制",
                                    tint = accent,
                                    modifier = Modifier.size(15.dp),
                                )
                                Text("复制", color = accent, fontSize = 12.sp, fontWeight = FontWeight.SemiBold)
                            }
                        }
                    }
                    Text(
                        text = "由本机 Ed25519 私钥唯一派生。在 Windows 主机端「设备与记录」中可实时审计本机连接次数，并随时拉黑或解封。",
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                        fontSize = 12.sp,
                        lineHeight = 17.sp,
                    )
                }
            }
        }

        // Connection History Section
        item {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = "最近连接记录",
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                if (connectionHistory.isNotEmpty()) {
                    Text(
                        text = "清空",
                        color = accent,
                        fontSize = 12.5.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.clickable(onClick = onClearHistory),
                    )
                }
            }
        }

        item {
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                if (connectionHistory.isEmpty()) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(24.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "暂无远控连接记录",
                            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                            fontSize = 13.sp,
                        )
                    }
                } else {
                    Column(modifier = Modifier.fillMaxWidth()) {
                        val pairedRoomIds = remember(pairedHosts) { pairedHosts.map { it.roomId }.toSet() }
                        connectionHistory.forEachIndexed { idx, entry ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(enabled = entry.roomId in pairedRoomIds) {
                                        onConnectRoom(entry.roomId)
                                    }
                                    .padding(horizontal = 16.dp, vertical = 13.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = entry.hostName,
                                        color = MiuixTheme.colorScheme.onSurface,
                                        fontSize = 15.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        text = "Room: ${entry.roomId}",
                                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                        fontSize = 11.5.sp,
                                        fontFamily = FontFamily.Monospace,
                                    )
                                }
                                Text(
                                    text = timeFormat.format(Date(entry.connectedAtMs)),
                                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                    fontSize = 12.sp,
                                )
                            }
                            if (idx < connectionHistory.lastIndex) {
                                HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                            }
                        }
                    }
                }
            }
        }

        // Collapsible Legacy One-Time Pairing Fallback
        item {
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { showLegacyPair = !showLegacyPair }
                            .padding(horizontal = 16.dp, vertical = 15.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "传统一次性配对（备用）",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = "当主机关闭「同 VPS 密钥免码直连」时使用",
                                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                fontSize = 12.sp,
                            )
                        }
                        Icon(
                            imageVector = if (showLegacyPair) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                            contentDescription = null,
                            tint = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                        )
                    }
                    AnimatedVisibility(visible = showLegacyPair) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 16.dp, end = 16.dp, bottom = 16.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            HorizontalDivider()
                            OutlinedTextField(
                                value = legacyUriInput,
                                onValueChange = { legacyUriInput = it },
                                label = { Text("粘贴 rp-pair://v1/... 配对链接", fontSize = 12.sp) },
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            GlassAccentButton(
                                label = "导入配对链接并连接",
                                icon = Icons.Rounded.AddLink,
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
                                    OutlinedTextField(
                                        value = legacyRoomId,
                                        onValueChange = { legacyRoomId = it },
                                        label = { Text("Room ID", fontSize = 12.sp) },
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                    OutlinedTextField(
                                        value = legacyCode,
                                        onValueChange = { legacyCode = it.uppercase() },
                                        label = { Text("配对码", fontSize = 12.sp) },
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                }
                                GlassAccentButton(
                                    label = "使用配对码连接",
                                    icon = Icons.Rounded.PlayArrow,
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
}

@Composable
private fun SettingsTabScreen(
    uiSettings: AppUiSettings,
    transportMode: FfiTransportMode,
    importedRelayConfig: FfiRelayConfig?,
    bottomBarClearance: Dp,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onOpenVpsConfig: () -> Unit,
    onClearRelayUri: () -> Unit,
) {
    val accent = appleAccentColor()
    val cardColor = MiuixTheme.colorScheme.surfaceContainer
    val controlBackdrop = remember(cardColor) { ColorBackdrop(cardColor) }

    val sensitivitySteps = remember { listOf(60, 100, 125, 160, 220) }
    val nearestSensitivity = remember(uiSettings.cursorSensitivity) {
        val current = (uiSettings.cursorSensitivity * 100f).roundToInt()
        sensitivitySteps.minByOrNull { kotlin.math.abs(it - current) } ?: 125
    }
    val scrollSteps = remember { listOf(60, 100, 150, 200) }
    val nearestScroll = remember(uiSettings.scrollSpeed) {
        val current = (uiSettings.scrollSpeed * 100f).roundToInt()
        scrollSteps.minByOrNull { kotlin.math.abs(it - current) } ?: 100
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = 16.dp,
            end = 16.dp,
            top = 12.dp,
            bottom = bottomBarClearance + 24.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding(),
    ) {
        item {
            Text(
                text = "设置",
                color = MiuixTheme.colorScheme.onBackground,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(horizontal = 2.dp, vertical = 4.dp),
            )
        }

        // Theme Mode Segmented TabRow (Exact qp-glass pattern)
        item {
            TabRow(
                tabs = listOf("跟随系统", "浅色", "深色"),
                selectedTabIndex = uiSettings.themeMode.id.coerceIn(0, 2),
                onTabSelected = { idx ->
                    onUpdateUiSettings { it.copy(themeMode = ThemeMode.fromId(idx)) }
                },
            )
        }

        // Liquid Glass & Visual Effects Card
        item {
            Text(
                text = "界面与液态玻璃",
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
            )
            Spacer(Modifier.height(4.dp))
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    LiquidSwitchRow(
                        title = "iOS 26 液态玻璃折射",
                        summary = "启用 AGSL 实时光学折射、色散高光与果冻回弹",
                        checked = uiSettings.enableLiquidGlass,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableLiquidGlass = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "背景实时模糊",
                        summary = "底栏与悬浮组件透视下方画面",
                        checked = uiSettings.enableBlur,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableBlur = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "悬浮液态胶囊底栏",
                        summary = "关闭后切换为贴底导航栏",
                        checked = uiSettings.enableFloatingBottomBar,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(enableFloatingBottomBar = on) } },
                    )
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                        LiquidSwitchRow(
                            title = "莫奈动态取色",
                            summary = "跟随壁纸主色；关闭则使用 Apple 系统蓝",
                            checked = uiSettings.useMonet,
                            backdrop = controlBackdrop,
                            onCheckedChange = { on -> onUpdateUiSettings { it.copy(useMonet = on) } },
                        )
                    }
                }
            }
        }

        // Remote Desktop Orientation & Touch Controls Card
        item {
            Text(
                text = "远控画面与触控体验",
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
            )
            Spacer(Modifier.height(4.dp))
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    LiquidSwitchRow(
                        title = "进入远控自动横屏",
                        summary = "连接桌面后自动旋转为全屏横屏，断开后自动还原",
                        checked = uiSettings.autoLandscape,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(autoLandscape = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "左侧黑边网络统计",
                        summary = "仿网易 UU 远程风格，在左侧黑边竖排显示时长、延迟、帧率与码率，不遮挡桌面",
                        checked = uiSettings.showConnectionHud,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(showConnectionHud = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "鼠标模式显示虚拟鼠标轮盘",
                        summary = "仿无界趣连虚拟鼠标，展开后支持十字拖动、左/右/中键与滚轮精细操作",
                        checked = uiSettings.showVirtualMouseWheel,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(showVirtualMouseWheel = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Text(
                            text = "默认控制方案",
                            color = MiuixTheme.colorScheme.onSurface,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        TabRow(
                            tabs = listOf("传统鼠标", "Win 触控"),
                            selectedTabIndex = when (uiSettings.defaultInputMode) {
                                InputMode.TRACKPAD -> 0
                                InputMode.DIRECT_TOUCH -> 1
                            },
                            onTabSelected = { idx ->
                                val mode = if (idx == 0) InputMode.TRACKPAD else InputMode.DIRECT_TOUCH
                                onUpdateUiSettings { it.copy(defaultInputMode = mode) }
                            },
                        )
                    }

                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "触控板指针灵敏度",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = String.format(Locale.US, "%.2fx", uiSettings.cursorSensitivity),
                                color = accent,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Bold,
                            )
                        }
                        LiquidSteppedSlider(
                            steps = sensitivitySteps,
                            selectedValue = nearestSensitivity,
                            onValueSelected = { v ->
                                onUpdateUiSettings { it.copy(cursorSensitivity = v / 100f) }
                            },
                            backdrop = controlBackdrop,
                            stepLabel = { String.format(Locale.US, "%.1fx", it / 100f) },
                            trackTestTag = "SensitivitySliderTrack",
                        )
                    }

                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "双指滚轮速度",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = String.format(Locale.US, "%.1fx", uiSettings.scrollSpeed),
                                color = accent,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Bold,
                            )
                        }
                        LiquidSteppedSlider(
                            steps = scrollSteps,
                            selectedValue = nearestScroll,
                            onValueSelected = { v ->
                                onUpdateUiSettings { it.copy(scrollSpeed = v / 100f) }
                            },
                            backdrop = controlBackdrop,
                            stepLabel = { String.format(Locale.US, "%.1fx", it / 100f) },
                            trackTestTag = "ScrollSpeedSliderTrack",
                        )
                    }

                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "自然滚动方向",
                        summary = "与手机滑动习惯一致；关闭则为传统鼠标滚轮方向",
                        checked = uiSettings.naturalScroll,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(naturalScroll = on) } },
                    )
                    HorizontalDivider(modifier = Modifier.padding(horizontal = 16.dp))
                    LiquidSwitchRow(
                        title = "放大画面时视野跟随光标",
                        summary = "双指放大后移动指针会自动平移视野边缘",
                        checked = uiSettings.zoomFollowsCursor,
                        backdrop = controlBackdrop,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(zoomFollowsCursor = on) } },
                    )
                }
            }
        }

        // Network & VPS Node Card
        item {
            Text(
                text = "网络与私有 VPS 节点",
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
            )
            Spacer(Modifier.height(4.dp))
            Card(modifier = Modifier.fillMaxWidth(), cornerRadius = 22.dp) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text(
                        text = "传输协议模式",
                        color = MiuixTheme.colorScheme.onSurface,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    TabRow(
                        tabs = listOf("极速TCP", "智能", "WSS", "QUIC"),
                        selectedTabIndex = when (transportMode) {
                            FfiTransportMode.TCP_RELAY -> 0
                            FfiTransportMode.AUTO -> 1
                            FfiTransportMode.FORCE_WSS -> 2
                            FfiTransportMode.FORCE_QUIC -> 3
                        },
                        onTabSelected = { idx ->
                            val mode = when (idx) {
                                0 -> FfiTransportMode.TCP_RELAY
                                1 -> FfiTransportMode.AUTO
                                2 -> FfiTransportMode.FORCE_WSS
                                else -> FfiTransportMode.FORCE_QUIC
                            }
                            onSetTransportMode(mode)
                        },
                    )
                    HorizontalDivider()
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "当前私有 VPS 节点",
                                color = MiuixTheme.colorScheme.onSurface,
                                fontSize = 14.5.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = importedRelayConfig?.let { extractRelayHost(it.wssUrl) } ?: "未配置",
                                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                                fontSize = 12.sp,
                            )
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Box(
                                modifier = Modifier
                                    .clip(ContinuousCapsule)
                                    .background(accent.copy(alpha = 0.14f))
                                    .clickable(onClick = onOpenVpsConfig)
                                    .padding(horizontal = 12.dp, vertical = 7.dp),
                            ) {
                                Text("修改", color = accent, fontSize = 12.5.sp, fontWeight = FontWeight.SemiBold)
                            }
                            if (importedRelayConfig != null) {
                                Box(
                                    modifier = Modifier
                                        .clip(ContinuousCapsule)
                                        .background(Color(0xFFFF453A).copy(alpha = 0.14f))
                                        .clickable(onClick = onClearRelayUri)
                                        .padding(horizontal = 12.dp, vertical = 7.dp),
                                ) {
                                    Text(
                                        "断开",
                                        color = Color(0xFFFF453A),
                                        fontSize = 12.5.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun LiquidSwitchRow(
    title: String,
    summary: String,
    checked: Boolean,
    backdrop: Backdrop?,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onCheckedChange(!checked) }
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = MiuixTheme.colorScheme.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = summary,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                fontSize = 12.sp,
                lineHeight = 16.sp,
            )
        }
        LiquidToggle(
            checked = checked,
            onCheckedChange = onCheckedChange,
            backdrop = backdrop,
        )
    }
}

@Composable
private fun GlassAccentButton(
    label: String,
    icon: ImageVector,
    accent: Color,
    filled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val bg = if (filled) accent else accent.copy(alpha = 0.13f)
    val fg = if (filled) Color.White else accent
    Row(
        modifier = modifier
            .clip(ContinuousCapsule)
            .background(bg)
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = fg,
            modifier = Modifier.size(18.dp),
        )
        Spacer(Modifier.width(7.dp))
        Text(
            text = label,
            color = fg,
            fontSize = 14.sp,
            fontWeight = FontWeight.SemiBold,
        )
    }
}

@Composable
private fun VpsKeyConfigDialog(
    initialUri: String,
    onDismiss: () -> Unit,
    onSave: (String) -> Unit,
    onClear: () -> Unit,
) {
    val context = LocalContext.current
    var text by remember(initialUri) { mutableStateOf(initialUri) }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = "个人 VPS 接入码",
                fontSize = 18.sp,
                fontWeight = FontWeight.Bold,
                color = MiuixTheme.colorScheme.onSurface,
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = "输入 VPS 安装脚本输出的 rp-cfg://v1/... 接入码（长期有效，电脑与手机共用同一份即可自动发现彼此）。",
                    fontSize = 12.5.sp,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    lineHeight = 18.sp,
                )
                OutlinedTextField(
                    value = text,
                    onValueChange = { text = it },
                    placeholder = { Text("rp-cfg://v1/...", fontSize = 12.sp) },
                    maxLines = 4,
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(
                        onClick = {
                            val clip = readClipboardText(context)?.trim().orEmpty()
                            if (clip.isNotBlank()) text = clip
                        },
                    ) {
                        Text("从剪贴板粘贴")
                    }
                    if (initialUri.isNotBlank()) {
                        TextButton(onClick = onClear) {
                            Text("清除节点", color = Color(0xFFFF453A))
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    if (text.trim().isNotBlank()) {
                        onSave(text.trim())
                    }
                },
            ) {
                Text("保存并发现主机", fontWeight = FontWeight.Bold)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消")
            }
        },
    )
}

private fun extractRelayHost(wssUrl: String): String {
    return runCatching {
        val noScheme = wssUrl.substringAfter("://")
        noScheme.substringBefore("/")
    }.getOrDefault(wssUrl)
}

private fun readClipboardText(context: Context): String? {
    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return null
    val clip = cm.primaryClip ?: return null
    if (clip.itemCount <= 0) return null
    return clip.getItemAt(0)?.coerceToText(context)?.toString()
}

private fun copyToClipboard(context: Context, label: String, text: String) {
    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
    cm.setPrimaryClip(ClipData.newPlainText(label, text))
}
