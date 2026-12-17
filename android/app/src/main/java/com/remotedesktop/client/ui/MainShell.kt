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
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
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
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.ui.liquid.LiquidGlassAmbientBackground
import com.remotedesktop.client.ui.liquid.LiquidGlassCard
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.rememberSurfaceBackdrop
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableFloatingBottomBar
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.ThemeMode
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import top.yukonga.miuix.kmp.blur.layerBackdrop
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportMode
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.math.abs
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
    savedUnlockHostCount: Int = 0,
    onClearAllUnlockCredentials: () -> Unit = {},
) {
    val scope = rememberCoroutineScope()
    val pagerState = rememberPagerState(initialPage = 0) { RootTab.entries.size }
    val enableFloatingBar = LocalEnableFloatingBottomBar.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val layoutDir = LocalLayoutDirection.current
    val density = LocalDensity.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val latestOnRefreshOnlineHosts by rememberUpdatedState(onRefreshOnlineHosts)
    val tabs = remember { RootTab.entries.map { PillNavTab(it.label, it.icon) } }

    var showVpsDialog by remember { mutableStateOf(false) }

    LaunchedEffect(lifecycleOwner, importedRelayConfig, pagerState.currentPage) {
        if (importedRelayConfig != null && pagerState.currentPage == 0) {
            lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
                latestOnRefreshOnlineHosts()
                while (true) {
                    delay(12_000L)
                    latestOnRefreshOnlineHosts()
                }
            }
        }
    }

    val safePadding = WindowInsets.navigationBars.union(WindowInsets.displayCutout).asPaddingValues()
    val statusTopInset = WindowInsets.statusBars.union(WindowInsets.displayCutout).asPaddingValues().calculateTopPadding()
    val startInset = safePadding.calculateLeftPadding(layoutDir)
    val endInset = safePadding.calculateRightPadding(layoutDir)
    val bottomInset = safePadding.calculateBottomPadding()
    val imeBottomDp = with(density) { WindowInsets.ime.getBottom(this).toDp() }
    val imeVisible = imeBottomDp > 0.dp
    val floatingBottomPadding = if (bottomInset > 0.dp) bottomInset + 10.dp else 18.dp
    val bottomBarClearance =
        if (enableFloatingBar) 60.dp + floatingBottomPadding + 14.dp else 80.dp + bottomInset
    val effectiveBottomBarClearance = if (imeVisible) 0.dp else bottomBarClearance
    val surfaceBg = MaterialTheme.colorScheme.surface
    val enableBlur = LocalEnableBlur.current
    val enableLiquidGlass = LocalEnableLiquidGlass.current
    val shellBackdrop = rememberSurfaceBackdrop(
        enableBlur = enableBlur && enableLiquidGlass,
        fillColor = surfaceBg,
    )

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(surfaceBg),
    ) {
        // Sibling backdrop capture layer (NEVER encloses the FloatingPillNavBar -> 0 RenderNode recursion!)
        Box(
            modifier = Modifier
                .fillMaxSize()
                .then(if (shellBackdrop != null) Modifier.layerBackdrop(shellBackdrop) else Modifier),
        ) {
            LiquidGlassAmbientBackground(
                isDark = isDark,
                accent = accent,
                modifier = Modifier.fillMaxSize(),
            )
            HorizontalPager(
                state = pagerState,
                beyondViewportPageCount = 1,
                modifier = Modifier
                    .fillMaxSize()
                    .imePadding(),
            ) { page ->
                when (page) {
                    0 -> HostsTabScreen(
                        topInset = statusTopInset,
                        startInset = startInset,
                        endInset = endInset,
                        bottomBarClearance = effectiveBottomBarClearance,
                        importedRelayConfig = importedRelayConfig,
                        onlineHosts = onlineHosts,
                        isDiscoveringHosts = isDiscoveringHosts,
                        pairedHosts = pairedHosts,
                        sessionState = sessionState,
                        statusMessage = statusMessage,
                        lastError = lastError,
                        onOpenVpsConfig = { showVpsDialog = true },
                        onPasteVpsKey = onSaveRelayUri,
                        onRefreshOnlineHosts = onRefreshOnlineHosts,
                        onConnectOnlineHost = onConnectOnlineHost,
                        onConnectPairedHost = onConnectPairedHost,
                        onRemovePairedHost = onRemovePairedHost,
                        onDismissError = onDismissError,
                    )

                    1 -> RecordsTabScreen(
                        deviceId = deviceId,
                        importedRelayConfig = importedRelayConfig,
                        connectionHistory = connectionHistory,
                        pairedHosts = pairedHosts,
                        topInset = statusTopInset,
                        startInset = startInset,
                        endInset = endInset,
                        bottomBarClearance = effectiveBottomBarClearance,
                        onConnectRoom = onConnectPairedHost,
                        onClearHistory = onClearHistory,
                        onImportLegacyUri = onImportLegacyUri,
                        onPairWithCode = onPairWithCode,
                    )

                    else -> SettingsTabScreen(
                        uiSettings = uiSettings,
                        transportMode = transportMode,
                        importedRelayConfig = importedRelayConfig,
                        topInset = statusTopInset,
                        startInset = startInset,
                        endInset = endInset,
                        bottomBarClearance = effectiveBottomBarClearance,
                        onUpdateUiSettings = onUpdateUiSettings,
                        onSetTransportMode = onSetTransportMode,
                        onOpenVpsConfig = { showVpsDialog = true },
                        onClearRelayUri = onClearRelayUri,
                        savedUnlockHostCount = savedUnlockHostCount,
                        onClearAllUnlockCredentials = onClearAllUnlockCredentials,
                    )
                }
            }
        }

        // Soft top veil so scrolled cards fade smoothly beneath the status bar icons
        if (statusTopInset > 0.dp) {
            Box(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .fillMaxWidth()
                    .height(statusTopInset + 14.dp)
                    .background(
                        Brush.verticalGradient(
                            0f to surfaceBg.copy(alpha = 0.94f),
                            0.65f to surfaceBg.copy(alpha = 0.72f),
                            1f to Color.Transparent,
                        )
                    ),
            )
        }

        if (!imeVisible) {
            if (enableFloatingBar) {
                Box(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .fillMaxWidth()
                        .height(bottomBarClearance + 18.dp)
                        .background(
                            Brush.verticalGradient(
                                0f to Color.Transparent,
                                0.45f to surfaceBg.copy(alpha = 0.78f),
                                1f to surfaceBg.copy(alpha = 0.96f),
                            )
                        ),
                )
                FloatingPillNavBar(
                    tabs = tabs,
                    selectedIndex = pagerState.currentPage,
                    pagePosition = pagerState.currentPage + pagerState.currentPageOffsetFraction,
                    accentColor = accent,
                    isDark = isDark,
                    backdrop = shellBackdrop,
                    onSelectTab = { idx ->
                        scope.launch { pagerState.animateScrollToPage(idx) }
                    },
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .padding(
                            start = startInset + 16.dp,
                            end = endInset + 16.dp,
                            bottom = floatingBottomPadding,
                        ),
                )
            } else {
                NavigationBar(
                    containerColor = MaterialTheme.colorScheme.surfaceContainer,
                    tonalElevation = 2.dp,
                    modifier = Modifier.align(Alignment.BottomCenter),
                ) {
                    RootTab.entries.forEachIndexed { idx, tab ->
                        val selected = pagerState.currentPage == idx
                        NavigationBarItem(
                            selected = selected,
                            onClick = { scope.launch { pagerState.animateScrollToPage(idx) } },
                            icon = { Icon(imageVector = tab.icon, contentDescription = tab.label) },
                            label = {
                                Text(
                                    text = tab.label,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            },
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
private fun ShellCard(
    modifier: Modifier = Modifier,
    cornerRadius: Dp = 22.dp,
    content: @Composable () -> Unit,
) {
    LiquidGlassCard(
        modifier = modifier.fillMaxWidth(),
        cornerRadius = cornerRadius,
    ) {
        content()
    }
}

@Composable
private fun SectionHeader(text: String) {
    Text(
        text = text,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        fontSize = 12.5.sp,
        fontWeight = FontWeight.SemiBold,
        modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
    )
}

@Composable
private fun HeaderIconButton(
    onClick: () -> Unit,
    contentDescription: String,
    content: @Composable () -> Unit,
) {
    val isDark = isInDarkTheme()
    val liquid = LocalEnableLiquidGlass.current
    val fill = if (liquid) {
        Brush.verticalGradient(
            if (isDark) listOf(Color(0xC2222C40), Color(0xA6141B29))
            else listOf(Color(0xE0FFFFFF), Color(0xBCF1F5FD)),
        )
    } else {
        val c = MaterialTheme.colorScheme.surfaceContainer
        Brush.verticalGradient(listOf(c, c))
    }
    val rim = if (isDark) Color.White.copy(alpha = if (liquid) 0.28f else 0.10f)
    else Color.White.copy(alpha = if (liquid) 0.92f else 0.10f)
    Box(
        modifier = Modifier
            .size(42.dp)
            .clip(CircleShape)
            .background(fill)
            .border(width = 0.9.dp, color = rim, shape = CircleShape)
            .semantics { this.contentDescription = contentDescription }
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        content()
    }
}

@Composable
private fun SegmentedOptionRow(
    options: List<String>,
    selectedIndex: Int,
    accent: Color,
    onSelect: (Int) -> Unit,
    modifier: Modifier = Modifier,
) {
    val trackShape = ContinuousRoundedRectangle(15.dp)
    val thumbShape = ContinuousRoundedRectangle(12.dp)
    val isDark = isInDarkTheme()
    val liquid = LocalEnableLiquidGlass.current
    val trackBg = if (liquid) {
        if (isDark) Color(0x99172030) else Color(0x88DCE6F7)
    } else {
        MaterialTheme.colorScheme.surfaceContainerHigh
    }
    val trackRim = if (isDark) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.78f)
    val selectedFill = if (liquid) {
        if (isDark) Color(0xD626344A) else Color(0xF5FFFFFF)
    } else {
        MaterialTheme.colorScheme.surfaceContainer
    }
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(trackShape)
            .background(trackBg)
            .border(0.8.dp, trackRim, trackShape)
            .padding(3.5.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        options.forEachIndexed { idx, label ->
            val isSelected = idx == selectedIndex
            Surface(
                shape = thumbShape,
                color = if (isSelected) selectedFill else Color.Transparent,
                shadowElevation = if (isSelected && !isDark) 2.dp else 0.dp,
                modifier = Modifier
                    .weight(1f)
                    .height(36.dp)
                    .then(
                        if (isSelected && liquid) {
                            Modifier.border(
                                0.8.dp,
                                Color.White.copy(alpha = if (isDark) 0.30f else 0.95f),
                                thumbShape,
                            )
                        } else {
                            Modifier
                        }
                    )
                    .clip(thumbShape)
                    .semantics { selected = isSelected }
                    .clickable(role = Role.Tab) { onSelect(idx) },
            ) {
                Box(
                    contentAlignment = Alignment.Center,
                    modifier = Modifier.padding(horizontal = 4.dp),
                ) {
                    Text(
                        text = label,
                        color = if (isSelected) accent else MaterialTheme.colorScheme.onSurfaceVariant,
                        fontSize = 12.5.sp,
                        fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

@Composable
private fun HostsTabScreen(
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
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
    val errRed = MaterialTheme.colorScheme.error
    val colors = MaterialTheme.colorScheme

    val onlineRoomIds = remember(onlineHosts) { onlineHosts.map { it.roomId }.toSet() }
    val offlinePaired = remember(pairedHosts, onlineRoomIds) {
        pairedHosts.filterNot { it.roomId in onlineRoomIds }
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(14.dp),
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
                        text = "我的电脑",
                        color = colors.onBackground,
                        fontSize = 28.sp,
                        fontWeight = FontWeight.Bold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = if (importedRelayConfig != null) {
                            "私有节点 · ${extractRelayHost(importedRelayConfig.wssUrl)}"
                        } else {
                            "Relay Desktop · 端到端加密远控"
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.5.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Spacer(Modifier.width(8.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (importedRelayConfig != null) {
                        HeaderIconButton(
                            onClick = onRefreshOnlineHosts,
                            contentDescription = "刷新在线电脑",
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
                                    tint = colors.onSurface,
                                    modifier = Modifier.size(20.dp),
                                )
                            }
                        }
                    }

                    HeaderIconButton(
                        onClick = onOpenVpsConfig,
                        contentDescription = "配置 VPS 接入码",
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

        if (!lastError.isNullOrBlank()) {
            item {
                val shape = RoundedCornerShape(16.dp)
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
                            .padding(start = 8.dp)
                            .size(20.dp)
                            .clickable(onClick = onDismissError),
                    )
                }
            }
        }

        if (importedRelayConfig == null) {
            item {
                ShellCard(cornerRadius = 22.dp) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(22.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(60.dp)
                                .clip(RoundedCornerShape(18.dp))
                                .background(Brush.linearGradient(listOf(accent, Color(0xFF5856D6)))),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Computer,
                                contentDescription = null,
                                tint = Color.White,
                                modifier = Modifier.size(32.dp),
                            )
                        }
                        Text(
                            text = "绑定个人 VPS 接入码",
                            color = colors.onSurface,
                            fontSize = 19.sp,
                            fontWeight = FontWeight.Bold,
                        )
                        Text(
                            text = "电脑端和手机端输入同一份长期有效的 VPS 接入码，即可自动发现你的所有在线电脑，一键横屏直控，无需每次输入过期配对码。",
                            color = colors.onSurfaceVariant,
                            fontSize = 13.sp,
                            lineHeight = 19.sp,
                        )
                        Spacer(Modifier.height(2.dp))
                        AccentPillButton(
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
                                        Toast.LENGTH_SHORT,
                                    ).show()
                                    onOpenVpsConfig()
                                }
                            },
                        )
                        AccentPillButton(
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
            item {
                ShellCard {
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
                                    color = colors.onSurface,
                                    fontSize = 14.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                                Text(
                                    text = statusMessage ?: extractRelayHost(importedRelayConfig.wssUrl),
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        SmallActionPill(
                            label = "切换节点",
                            color = accent,
                            onClick = onOpenVpsConfig,
                        )
                    }
                }
            }

            item {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "在线电脑 (${onlineHosts.size})",
                        color = colors.onSurfaceVariant,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    if (isDiscoveringHosts) {
                        Text(text = "扫描中...", color = accent, fontSize = 12.sp)
                    }
                }
            }

            if (onlineHosts.isEmpty()) {
                item {
                    ShellCard {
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
                                tint = colors.onSurfaceVariant.copy(alpha = 0.55f),
                                modifier = Modifier.size(38.dp),
                            )
                            Text(
                                text = "暂无在线电脑",
                                color = colors.onSurface,
                                fontSize = 16.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                text = "请在 Windows 电脑上打开 Relay Desktop 主机端，并填入同一份 VPS 接入码，上线后会自动出现在这里。",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.5.sp,
                                lineHeight = 18.sp,
                            )
                            Spacer(Modifier.height(4.dp))
                            AccentPillButton(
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

        if (offlinePaired.isNotEmpty()) {
            item { SectionHeader("已保存主机 (${offlinePaired.size})") }
            items(offlinePaired, key = { it.roomId }) { paired ->
                ShellCard {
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
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = extractRelayHost(paired.relayConfig.wssUrl),
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            SmallActionPill(
                                label = "连接",
                                color = accent,
                                onClick = { onConnectPairedHost(paired.roomId) },
                            )
                            Icon(
                                imageVector = Icons.Rounded.DeleteOutline,
                                contentDescription = "移除主机",
                                tint = colors.onSurfaceVariant,
                                modifier = Modifier
                                    .size(22.dp)
                                    .clickable { onRemovePairedHost(paired.roomId) },
                            )
                        }
                    }
                }
            }
        }

        if (sessionState is FfiSessionState.AuthRejected || sessionState is FfiSessionState.Failed) {
            item {
                Text(
                    text = "状态: ${sessionState::class.simpleName}",
                    color = colors.onSurfaceVariant,
                    fontSize = 11.5.sp,
                    modifier = Modifier.padding(horizontal = 6.dp),
                )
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
    val colors = MaterialTheme.colorScheme
    val badgeColor = if (host.inSession) warnAmber else okGreen
    val badgeLabel = if (host.inSession) {
        val by = host.activeClientName?.take(14)
        if (!by.isNullOrBlank()) "正在被 $by 控制" else "正在会话中"
    } else {
        "在线可连接"
    }

    ShellCard {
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
                        .size(46.dp)
                        .clip(RoundedCornerShape(14.dp))
                        .background(
                            Brush.linearGradient(
                                listOf(
                                    accent.copy(alpha = if (isDark) 0.28f else 0.16f),
                                    Color(0xFF5856D6).copy(alpha = if (isDark) 0.24f else 0.12f),
                                )
                            )
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.Computer,
                        contentDescription = null,
                        tint = accent,
                        modifier = Modifier.size(24.dp),
                    )
                }

                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = host.hostName,
                        color = colors.onSurface,
                        fontSize = 16.5.sp,
                        fontWeight = FontWeight.Bold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Spacer(Modifier.height(2.dp))
                    Text(
                        text = buildString {
                            if (host.width.toInt() > 0 && host.height.toInt() > 0) {
                                append("${host.width}×${host.height} · ${host.fps}Hz")
                            } else {
                                append("Windows 远程桌面")
                            }
                            append(" · E2EE")
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Row(
                    modifier = Modifier
                        .clip(CircleShape)
                        .background(badgeColor.copy(alpha = 0.14f))
                        .padding(horizontal = 9.dp, vertical = 4.dp),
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
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                    )
                }
            }

            AccentPillButton(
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
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onConnectRoom: (String) -> Unit,
    onClearHistory: () -> Unit,
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val colors = MaterialTheme.colorScheme
    var showLegacyPair by remember { mutableStateOf(false) }
    var legacyUriInput by remember { mutableStateOf("") }
    var legacyRoomId by remember { mutableStateOf("") }
    var legacyCode by remember { mutableStateOf("") }
    val timeFormat = remember { SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()) }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(14.dp),
        modifier = Modifier.fillMaxSize(),
    ) {
        item {
            Text(
                text = "设备与记录",
                color = colors.onBackground,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(horizontal = 2.dp, vertical = 4.dp),
            )
        }

        item {
            ShellCard {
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
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Spacer(Modifier.height(4.dp))
                            Text(
                                text = deviceId.ifBlank { "初始化中..." },
                                color = accent,
                                fontSize = 13.5.sp,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Spacer(Modifier.width(8.dp))
                        Row(
                            modifier = Modifier
                                .clip(CircleShape)
                                .background(accent.copy(alpha = 0.14f))
                                .clickable {
                                    if (deviceId.isNotBlank()) {
                                        copyToClipboard(context, "Device ID", deviceId)
                                        Toast.makeText(context, "已复制本机 Device ID", Toast.LENGTH_SHORT).show()
                                    }
                                }
                                .padding(horizontal = 12.dp, vertical = 7.dp),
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
                    Text(
                        text = "由本机 Ed25519 私钥唯一派生。在 Windows 主机端「设备与记录」中可实时审计本机连接次数，并随时拉黑或解封。",
                        color = colors.onSurfaceVariant,
                        fontSize = 12.sp,
                        lineHeight = 17.sp,
                    )
                }
            }
        }

        item {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = "最近连接记录",
                    color = colors.onSurfaceVariant,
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
            ShellCard {
                if (connectionHistory.isEmpty()) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(24.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "暂无远控连接记录",
                            color = colors.onSurfaceVariant,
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
                                        color = colors.onSurface,
                                        fontSize = 15.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        text = "Room: ${entry.roomId}",
                                        color = colors.onSurfaceVariant,
                                        fontSize = 11.5.sp,
                                        fontFamily = FontFamily.Monospace,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                Text(
                                    text = timeFormat.format(Date(entry.connectedAtMs)),
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                )
                            }
                            if (idx < connectionHistory.lastIndex) {
                                HorizontalDivider(
                                    color = colors.outlineVariant,
                                    modifier = Modifier.padding(horizontal = 16.dp),
                                )
                            }
                        }
                    }
                }
            }
        }

        item {
            ShellCard {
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
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = "当主机关闭「同 VPS 密钥免码直连」时使用",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                            )
                        }
                        Icon(
                            imageVector = if (showLegacyPair) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                            contentDescription = null,
                            tint = colors.onSurfaceVariant,
                        )
                    }
                    AnimatedVisibility(visible = showLegacyPair) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 16.dp, end = 16.dp, bottom = 16.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            HorizontalDivider(color = colors.outlineVariant)
                            OutlinedTextField(
                                value = legacyUriInput,
                                onValueChange = { legacyUriInput = it },
                                label = { Text("粘贴 rp-pair://v1/... 配对链接", fontSize = 12.sp) },
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            AccentPillButton(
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
                                AccentPillButton(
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
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onUpdateUiSettings: ((AppUiSettings) -> AppUiSettings) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onOpenVpsConfig: () -> Unit,
    onClearRelayUri: () -> Unit,
    savedUnlockHostCount: Int = 0,
    onClearAllUnlockCredentials: () -> Unit = {},
) {
    val accent = appleAccentColor()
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
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier.fillMaxSize(),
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
            SectionHeader("外观与液态玻璃")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingSwitchRow(
                        title = "液态玻璃质感",
                        summary = "全界面（含投屏左右边栏与抽屉）启用半透明高光玻璃卡片与圆角",
                        checked = uiSettings.enableLiquidGlass,
                        accent = accent,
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
                            onCheckedChange = { on -> onUpdateUiSettings { it.copy(useMonet = on) } },
                        )
                    }
                }
            }
        }

        item {
            SectionHeader("远控画面与触控体验")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingSwitchRow(
                        title = "进入远控自动横屏",
                        summary = "连接桌面后自动旋转为全屏横屏，断开后自动还原",
                        checked = uiSettings.autoLandscape,
                        accent = accent,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(autoLandscape = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "左侧黑边网络统计",
                        summary = "在左侧安全区竖排显示时长、延迟、渲染帧率与码率",
                        checked = uiSettings.showConnectionHud,
                        accent = accent,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(showConnectionHud = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "显示虚拟鼠标轮盘",
                        summary = "展开后支持刚性跟随拖动、左/右/中键与滚轮精细操作",
                        checked = uiSettings.showVirtualMouseWheel,
                        accent = accent,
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
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(naturalScroll = on) } },
                    )
                    HorizontalDivider(color = colors.outlineVariant, modifier = Modifier.padding(horizontal = 16.dp))
                    SettingSwitchRow(
                        title = "放大画面时视野跟随光标",
                        summary = "双指放大后移动指针会自动平移视野边缘",
                        checked = uiSettings.zoomFollowsCursor,
                        accent = accent,
                        onCheckedChange = { on -> onUpdateUiSettings { it.copy(zoomFollowsCursor = on) } },
                    )
                }
            }
        }

        item {
            SectionHeader("网络与私有 VPS 节点")
            Spacer(Modifier.height(4.dp))
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text(
                        text = "传输协议模式",
                        color = colors.onSurface,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    SegmentedOptionRow(
                        options = listOf("极速TCP", "智能", "WSS", "QUIC"),
                        selectedIndex = when (transportMode) {
                            FfiTransportMode.TCP_RELAY -> 0
                            FfiTransportMode.AUTO -> 1
                            FfiTransportMode.FORCE_WSS -> 2
                            FfiTransportMode.FORCE_QUIC -> 3
                        },
                        accent = accent,
                        onSelect = { idx ->
                            val mode = when (idx) {
                                0 -> FfiTransportMode.TCP_RELAY
                                1 -> FfiTransportMode.AUTO
                                2 -> FfiTransportMode.FORCE_WSS
                                else -> FfiTransportMode.FORCE_QUIC
                            }
                            onSetTransportMode(mode)
                        },
                    )
                    HorizontalDivider(color = colors.outlineVariant)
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
                            Text(
                                text = importedRelayConfig?.let { extractRelayHost(it.wssUrl) } ?: "未配置",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Spacer(Modifier.width(8.dp))
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            SmallActionPill(label = "修改", color = accent, onClick = onOpenVpsConfig)
                            if (importedRelayConfig != null) {
                                SmallActionPill(
                                    label = "断开",
                                    color = colors.error,
                                    onClick = onClearRelayUri,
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
                                onClick = onClearAllUnlockCredentials,
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun SteppedSliderRow(
    title: String,
    valueLabel: String,
    steps: List<Int>,
    selectedIndex: Int,
    accent: Color,
    stepLabel: (Int) -> String,
    trackTestTag: String,
    onStepSelected: (Int) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = valueLabel,
                color = accent,
                fontSize = 13.sp,
                fontWeight = FontWeight.Bold,
            )
        }
        Slider(
            value = selectedIndex.toFloat(),
            onValueChange = { raw ->
                val idx = raw.roundToInt().coerceIn(0, steps.lastIndex)
                if (idx != selectedIndex) {
                    onStepSelected(steps[idx])
                }
            },
            valueRange = 0f..steps.lastIndex.toFloat(),
            steps = (steps.size - 2).coerceAtLeast(0),
            colors = SliderDefaults.colors(
                thumbColor = accent,
                activeTrackColor = accent,
                inactiveTrackColor = colors.surfaceContainerHighest,
            ),
            modifier = Modifier
                .fillMaxWidth()
                .testTag(trackTestTag),
        )
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            steps.forEachIndexed { idx, value ->
                Text(
                    text = stepLabel(value),
                    color = if (idx == selectedIndex) accent else colors.onSurfaceVariant,
                    fontSize = 11.sp,
                    fontWeight = if (idx == selectedIndex) FontWeight.SemiBold else FontWeight.Normal,
                    modifier = Modifier.clickable { onStepSelected(value) },
                )
            }
        }
    }
}

@Composable
private fun SettingSwitchRow(
    title: String,
    summary: String,
    checked: Boolean,
    accent: Color,
    onCheckedChange: (Boolean) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onCheckedChange(!checked) }
            .padding(horizontal = 16.dp, vertical = 13.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = summary,
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                lineHeight = 16.sp,
            )
        }
        LiquidGlassSwitch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            accentColor = accent,
        )
    }
}

@Composable
private fun SmallActionPill(
    label: String,
    color: Color,
    onClick: () -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    Box(
        modifier = Modifier
            .clip(ContinuousCapsule)
            .background(color.copy(alpha = if (liquid) 0.16f else 0.14f))
            .border(
                width = if (liquid) 0.8.dp else 0.dp,
                color = if (liquid) color.copy(alpha = 0.35f) else Color.Transparent,
                shape = ContinuousCapsule,
            )
            .clickable(onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 7.dp),
    ) {
        Text(
            text = label,
            color = color,
            fontSize = 12.sp,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
        )
    }
}

@Composable
private fun AccentPillButton(
    label: String,
    icon: ImageVector,
    accent: Color,
    filled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val fg = if (filled) Color.White else accent
    val bgBrush = if (filled) {
        if (liquid) {
            Brush.verticalGradient(listOf(accent.copy(alpha = 0.96f), accent.copy(alpha = 0.80f)))
        } else {
            Brush.verticalGradient(listOf(accent, accent))
        }
    } else {
        Brush.verticalGradient(listOf(accent.copy(alpha = 0.16f), accent.copy(alpha = 0.10f)))
    }
    val rim = if (filled) Color.White.copy(alpha = 0.42f) else accent.copy(alpha = 0.32f)
    Row(
        modifier = modifier
            .clip(ContinuousCapsule)
            .background(bgBrush)
            .border(if (liquid) 0.9.dp else 0.dp, rim, ContinuousCapsule)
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
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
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
    val colors = MaterialTheme.colorScheme
    var text by remember(initialUri) { mutableStateOf(initialUri) }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = "个人 VPS 接入码",
                fontSize = 18.sp,
                fontWeight = FontWeight.Bold,
                color = colors.onSurface,
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = "输入 VPS 安装脚本输出的 rp-cfg://v1/... 接入码（长期有效，电脑与手机共用同一份即可自动发现彼此）。",
                    fontSize = 12.5.sp,
                    color = colors.onSurfaceVariant,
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
                            Text("清除节点", color = colors.error)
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
        wssUrl.substringAfter("://").substringBefore("/")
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
