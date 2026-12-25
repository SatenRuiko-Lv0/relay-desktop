package com.remotedesktop.client.ui

import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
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
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import com.remotedesktop.client.bridge.HostPreviewUiState
import com.remotedesktop.client.bridge.RelayGeoPolicyUiState
import com.remotedesktop.client.media.MediaPipeline
import androidx.compose.ui.graphics.ImageBitmap
import com.remotedesktop.client.host.AndroidHostManager
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassAmbientBackground
import com.remotedesktop.client.ui.liquid.ProvideSharedGravityLighting
import com.remotedesktop.client.ui.liquid.rememberSurfaceBackdrop
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableFloatingBottomBar
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import top.yukonga.miuix.kmp.blur.layerBackdrop
import top.yukonga.miuix.kmp.shader.isRenderEffectSupported
import uniffi.core_client_ffi.FfiFecMode
import uniffi.core_client_ffi.FfiGeoPolicyMode
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSystemAction
import uniffi.core_client_ffi.FfiTransportMode

private enum class RootTab(val label: String, val icon: ImageVector) {
    HOSTS("电脑", GlassIcons.Display),
    RECORDS("记录", GlassIcons.History),
    SETTINGS("设置", GlassIcons.Settings),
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
    savedRelayAddr: String? = null,
    savedRelayKeyUri: String? = null,
    onSaveRelayAddrAndKey: ((String, String) -> Unit)? = null,
    fecMode: FfiFecMode = FfiFecMode.AUTO,
    onSelectFecMode: (FfiFecMode) -> Unit = {},
    onRefreshOnlineHosts: () -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit,
    onConnectOnlineHostMonitor: (FfiOnlineHost, Int) -> Unit = { host, _ -> onConnectOnlineHost(host) },
    onConnectPairedHost: (String) -> Unit,
    onRemovePairedHost: (String) -> Unit,
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onClearHistory: () -> Unit,
    onDeleteHistoryEntry: (ConnectionHistoryEntry) -> Unit = {},
    onDismissError: () -> Unit,
    savedUnlockHostCount: Int = 0,
    onClearAllUnlockCredentials: () -> Unit = {},
    p2pEnabled: Boolean = true,
    onSelectNetworkMode: (Boolean) -> Unit = {},
    relayGeoPolicy: RelayGeoPolicyUiState = RelayGeoPolicyUiState(),
    onRefreshRelayGeoPolicy: () -> Unit = {},
    onUpdateRelayGeoPolicy: (FfiGeoPolicyMode) -> Unit = {},
    hostPreviews: Map<String, HostPreviewUiState> = emptyMap(),
    hostPrefs: Map<String, HostDevicePrefs> = emptyMap(),
    savedUnlockHostKeys: Set<String> = emptySet(),
    silentActionInProgress: Boolean = false,
    onUpdateHostPrefs: (String, (HostDevicePrefs) -> HostDevicePrefs) -> Unit = { _, _ -> },
    onSaveHostUnlockPassword: (String, String) -> Boolean = { _, _ -> false },
    onClearHostUnlockPassword: (String) -> Unit = {},
    onLoadHostUnlockPassword: (String) -> String? = { null },
    onExecuteHostPowerAction: (FfiOnlineHost, FfiSystemAction, (Boolean, String) -> Unit) -> Unit = { _, _, cb -> cb(false, "未就绪") },
    onStartDirectoryWatch: () -> Unit = {},
    onStopDirectoryWatch: () -> Unit = {},
    mediaPipeline: MediaPipeline? = null,
    livePreviewRoomId: String? = null,
    livePreviewDualAtlas: Boolean = false,
    livePreviewFirstFrame: Boolean = false,
    livePreviewVideoSize: Pair<Int, Int>? = null,
    knownHostMonitors: Map<String, List<Pair<Int, Int>>> = emptyMap(),
    livePreviewHostLocked: Boolean? = null,
    livePreviewIsDirect: Boolean? = null,
    onStartLivePreviewStream: (FfiOnlineHost, String, Boolean) -> Unit = { _, _, _ -> },
    onStopLivePreviewStream: () -> Unit = {},
    onPreparePreviewHandoff: (ImageBitmap?) -> Unit = {},
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val pagerState = rememberPagerState(initialPage = 0) { RootTab.entries.size }
    val enableFloatingBar = LocalEnableFloatingBottomBar.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val layoutDir = LocalLayoutDirection.current
    val density = LocalDensity.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val latestOnRefreshOnlineHosts by rememberUpdatedState(onRefreshOnlineHosts)
    val latestOnStartDirectoryWatch by rememberUpdatedState(onStartDirectoryWatch)
    val latestOnStopDirectoryWatch by rememberUpdatedState(onStopDirectoryWatch)
    val latestOnlineHosts by rememberUpdatedState(onlineHosts)
    val latestHostPrefs by rememberUpdatedState(hostPrefs)
    val latestEnableLiveStream by rememberUpdatedState(uiSettings.enableHomeLiveVideoStream)
    val latestPreviewQuality by rememberUpdatedState(uiSettings.previewQuality)
    val latestOnStartLivePreviewStream by rememberUpdatedState(onStartLivePreviewStream)
    val latestOnStopLivePreviewStream by rememberUpdatedState(onStopLivePreviewStream)
    val latestSilentActionInProgress by rememberUpdatedState(silentActionInProgress)
    val androidHostState by AndroidHostManager.state.collectAsState()
    val localHostRoomId = androidHostState.roomId
    val latestLocalHostRoomId by rememberUpdatedState(localHostRoomId)
    val tabs = remember { RootTab.entries.map { PillNavTab(it.label, it.icon) } }

    var showVpsDialog by remember { mutableStateOf(false) }

    LaunchedEffect(lastError, pagerState.currentPage) {
        if (!lastError.isNullOrBlank() && pagerState.currentPage != 0) {
            Toast.makeText(context, lastError, Toast.LENGTH_LONG).show()
        }
    }

    LaunchedEffect(lifecycleOwner, importedRelayConfig, pagerState.currentPage) {
        if (importedRelayConfig != null && pagerState.currentPage == 0) {
            lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
                latestOnRefreshOnlineHosts()
                latestOnStartDirectoryWatch()
                try {
                    awaitCancellation()
                } finally {
                    latestOnStopDirectoryWatch()
                }
            }
        }
    }

    LaunchedEffect(
        lifecycleOwner,
        importedRelayConfig,
        pagerState.currentPage,
    ) {
        if (importedRelayConfig != null && pagerState.currentPage == 0) {
            lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
                fun evaluateLivePreview() {
                    if (latestSilentActionInProgress) {
                        return
                    }
                    val allowed = queryDeviceAllowsHomeLiveVideoStream(context, latestEnableLiveStream)
                    val target = if (allowed) {
                        selectEligibleLivePreviewHost(
                            onlineHosts = latestOnlineHosts,
                            hostPrefs = latestHostPrefs,
                            excludeRoomId = latestLocalHostRoomId,
                        )
                    } else {
                        null
                    }
                    if (target != null) {
                        latestOnStartLivePreviewStream(target, latestPreviewQuality, !target.locked)
                    } else {
                        latestOnStopLivePreviewStream()
                    }
                }
                val watcher = launch {
                    snapshotFlow {
                        listOf<Any?>(
                            latestOnlineHosts,
                            latestHostPrefs,
                            latestLocalHostRoomId,
                            latestEnableLiveStream,
                            latestPreviewQuality,
                            latestSilentActionInProgress,
                        )
                    }.collect {
                        evaluateLivePreview()
                    }
                }
                try {
                    while (true) {
                        delay(15_000L)
                        evaluateLivePreview()
                    }
                } finally {
                    watcher.cancel()
                    latestOnStopLivePreviewStream()
                }
            }
        } else {
            latestOnStopLivePreviewStream()
        }
    }

    val safePadding = WindowInsets.navigationBars.union(WindowInsets.displayCutout).asPaddingValues()
    val statusTopInset = WindowInsets.statusBars.union(WindowInsets.displayCutout).asPaddingValues().calculateTopPadding()
    val startInset = safePadding.calculateLeftPadding(layoutDir)
    val endInset = safePadding.calculateRightPadding(layoutDir)
    val bottomInset = safePadding.calculateBottomPadding()
    val floatingBottomPadding = if (bottomInset > 0.dp) bottomInset + 10.dp else 18.dp
    val bottomBarClearance =
        if (enableFloatingBar) 66.dp + floatingBottomPadding + 14.dp else 80.dp + bottomInset
    val surfaceBg = MaterialTheme.colorScheme.surface
    val enableBlur = LocalEnableBlur.current
    val enableLiquidGlass = LocalEnableLiquidGlass.current
    val realBackdropEnabled = enableBlur && enableLiquidGlass
    val shellBackdrop = rememberSurfaceBackdrop(
        enableBlur = realBackdropEnabled,
        fillColor = surfaceBg,
    )
    val topVeilBrush = remember(surfaceBg) {
        Brush.verticalGradient(
            0f to surfaceBg.copy(alpha = 0.78f),
            0.70f to surfaceBg.copy(alpha = 0.42f),
            1f to Color.Transparent,
        )
    }

    ProvideSharedGravityLighting(enabled = realBackdropEnabled && isRenderEffectSupported()) {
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
                            bottomBarClearance = bottomBarClearance,
                            importedRelayConfig = importedRelayConfig,
                            onlineHosts = onlineHosts,
                            hostPreviews = hostPreviews,
                            hostPrefs = hostPrefs,
                            savedUnlockHostKeys = savedUnlockHostKeys,
                            silentActionInProgress = silentActionInProgress,
                            isDiscoveringHosts = isDiscoveringHosts,
                            pairedHosts = pairedHosts,
                            sessionState = sessionState,
                            statusMessage = statusMessage,
                            lastError = lastError,
                            onOpenVpsConfig = { showVpsDialog = true },
                            onPasteVpsKey = onSaveRelayUri,
                            onRefreshOnlineHosts = onRefreshOnlineHosts,
                            onConnectOnlineHost = onConnectOnlineHost,
                            onConnectOnlineHostMonitor = onConnectOnlineHostMonitor,
                            onConnectPairedHost = onConnectPairedHost,
                            onRemovePairedHost = onRemovePairedHost,
                            onUpdateHostPrefs = onUpdateHostPrefs,
                            onSaveHostUnlockPassword = onSaveHostUnlockPassword,
                            onClearHostUnlockPassword = onClearHostUnlockPassword,
                            onLoadHostUnlockPassword = onLoadHostUnlockPassword,
                            onExecuteHostPowerAction = onExecuteHostPowerAction,
                            onDismissError = onDismissError,
                            mediaPipeline = mediaPipeline,
                            livePreviewRoomId = livePreviewRoomId,
                            livePreviewDualAtlas = livePreviewDualAtlas,
                            livePreviewFirstFrame = livePreviewFirstFrame,
                            livePreviewVideoSize = livePreviewVideoSize,
                            knownHostMonitors = knownHostMonitors,
                            p2pEnabled = p2pEnabled,
                            livePreviewHostLocked = livePreviewHostLocked,
                            livePreviewIsDirect = livePreviewIsDirect,
                            localHostRoomId = localHostRoomId,
                            onPreparePreviewHandoff = onPreparePreviewHandoff,
                        )

                        1 -> RecordsTabScreen(
                            deviceId = deviceId,
                            importedRelayConfig = importedRelayConfig,
                            connectionHistory = connectionHistory,
                            pairedHosts = pairedHosts,
                            onlineHosts = onlineHosts,
                            hostPrefs = hostPrefs,
                            localHostRoomId = localHostRoomId,
                            topInset = statusTopInset,
                            startInset = startInset,
                            endInset = endInset,
                            bottomBarClearance = bottomBarClearance,
                            onConnectRoom = onConnectPairedHost,
                            onConnectOnlineHost = onConnectOnlineHost,
                            onClearHistory = onClearHistory,
                            onDeleteHistoryEntry = onDeleteHistoryEntry,
                            onImportLegacyUri = onImportLegacyUri,
                            onPairWithCode = onPairWithCode,
                        )

                        else -> SettingsTabScreen(
                            uiSettings = uiSettings,
                            importedRelayConfig = importedRelayConfig,
                            topInset = statusTopInset,
                            startInset = startInset,
                            endInset = endInset,
                            bottomBarClearance = bottomBarClearance,
                            onUpdateUiSettings = onUpdateUiSettings,
                            p2pEnabled = p2pEnabled,
                            onSelectNetworkMode = onSelectNetworkMode,
                            relayGeoPolicy = relayGeoPolicy,
                            onRefreshRelayGeoPolicy = onRefreshRelayGeoPolicy,
                            onUpdateRelayGeoPolicy = onUpdateRelayGeoPolicy,
                            onOpenVpsConfig = { showVpsDialog = true },
                            onClearRelayUri = {
                                onClearRelayUri()
                                AndroidHostManager.onRelayConfigUpdated(context)
                            },
                            savedUnlockHostCount = savedUnlockHostCount,
                            onClearAllUnlockCredentials = onClearAllUnlockCredentials,
                            transportMode = transportMode,
                            onSetTransportMode = onSetTransportMode,
                            fecMode = fecMode,
                            onSelectFecMode = onSelectFecMode,
                            isActiveTab = pagerState.currentPage == 2,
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
                        .background(topVeilBrush),
                )
            }

            MainShellBottomBar(
                tabs = tabs,
                selectedIndex = pagerState.currentPage,
                pagePositionProvider = { pagerState.currentPage + pagerState.currentPageOffsetFraction },
                enableFloatingBar = enableFloatingBar,
                accent = accent,
                isDark = isDark,
                backdrop = shellBackdrop,
                startInset = startInset,
                endInset = endInset,
                floatingBottomPadding = floatingBottomPadding,
                onSelectTab = { idx -> scope.launch { pagerState.animateScrollToPage(idx) } },
                modifier = Modifier.align(Alignment.BottomCenter),
            )
        }
    }

    if (showVpsDialog) {
        VpsKeyConfigDialog(
            initialUri = savedRelayUri.orEmpty(),
            initialAddr = savedRelayAddr.orEmpty(),
            initialKeyUri = savedRelayKeyUri.orEmpty(),
            onDismiss = { showVpsDialog = false },
            onSave = { uri ->
                onSaveRelayUri(uri)
                AndroidHostManager.onRelayConfigUpdated(context)
                showVpsDialog = false
            },
            onSaveAddrAndKey = onSaveRelayAddrAndKey?.let { cb ->
                { addr, key ->
                    cb(addr, key)
                    AndroidHostManager.onRelayConfigUpdated(context)
                    showVpsDialog = false
                }
            },
            onClear = {
                onClearRelayUri()
                AndroidHostManager.onRelayConfigUpdated(context)
                showVpsDialog = false
            },
        )
    }
}

@Composable
private fun MainShellBottomBar(
    tabs: List<PillNavTab>,
    selectedIndex: Int,
    pagePositionProvider: () -> Float,
    enableFloatingBar: Boolean,
    accent: Color,
    isDark: Boolean,
    backdrop: top.yukonga.miuix.kmp.blur.LayerBackdrop?,
    startInset: Dp,
    endInset: Dp,
    floatingBottomPadding: Dp,
    onSelectTab: (Int) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val imeVisible = WindowInsets.ime.getBottom(density) > 0
    if (imeVisible) return
    if (enableFloatingBar) {
        FloatingPillNavBar(
            tabs = tabs,
            selectedIndex = selectedIndex,
            pagePositionProvider = pagePositionProvider,
            accentColor = accent,
            isDark = isDark,
            backdrop = backdrop,
            onSelectTab = onSelectTab,
            modifier = modifier.padding(
                start = startInset + 16.dp,
                end = endInset + 16.dp,
                bottom = floatingBottomPadding,
            ),
        )
    } else {
        NavigationBar(
            containerColor = MaterialTheme.colorScheme.surfaceContainer,
            tonalElevation = 2.dp,
            modifier = modifier,
        ) {
            RootTab.entries.forEachIndexed { idx, tab ->
                val selected = selectedIndex == idx
                NavigationBarItem(
                    selected = selected,
                    onClick = { onSelectTab(idx) },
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
