package com.remotedesktop.client.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportMode

internal fun formatSessionState(state: FfiSessionState): String = when (state) {
    is FfiSessionState.Disconnected -> "Disconnected"
    is FfiSessionState.Connecting -> "Connecting..."
    is FfiSessionState.WaitingForPeer -> "Waiting for Peer..."
    is FfiSessionState.Authenticating -> "Authenticating..."
    is FfiSessionState.Pairing -> "Pairing..."
    is FfiSessionState.Connected -> "Connected (${state.transport})"
    is FfiSessionState.Reconnecting -> "Reconnecting (attempt ${state.attempt})"
    is FfiSessionState.AuthRejected -> "Auth Rejected: ${state.reason}"
    is FfiSessionState.Replaced -> "Replaced by New Session"
    is FfiSessionState.Failed -> "Failed: ${state.reason}"
}

@Composable
fun PairingOnboardingScreen(
    deviceId: String,
    sessionState: FfiSessionState,
    transportMode: FfiTransportMode,
    pairedHosts: List<FfiPairedHost>,
    importedRelayConfig: FfiRelayConfig?,
    statusMessage: String?,
    lastError: String?,
    onImportUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
    onConnectHost: (String) -> Unit,
    onRemoveHost: (String) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onDismissError: () -> Unit,
) {
    var uriInput by remember { mutableStateOf("") }
    var wssUrl by remember { mutableStateOf("wss://10.0.2.2:9443/v1/connect") }
    var quicAddr by remember { mutableStateOf("10.0.2.2:9444") }
    var relayToken by remember { mutableStateOf("") }
    var allowInsecureLocal by remember { mutableStateOf(false) }
    var roomId by remember { mutableStateOf("") }
    var pairingCode by remember { mutableStateOf("") }
    var deviceName by remember { mutableStateOf("Android Client") }

    LaunchedEffect(importedRelayConfig) {
        if (importedRelayConfig != null) {
            wssUrl = importedRelayConfig.wssUrl
            quicAddr = importedRelayConfig.quicAddr.orEmpty()
            relayToken = importedRelayConfig.relayToken
            allowInsecureLocal = importedRelayConfig.allowInsecureLocal
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(Color(0xFF0B0F17))
            .systemBarsPadding()
            .padding(16.dp)
            .verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Text(
            text = "Remote Desktop",
            color = Color.White,
            fontSize = 24.sp,
            fontWeight = FontWeight.Bold,
        )

        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF131A26)),
            shape = RoundedCornerShape(14.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text("Device ID", color = Color(0xFF9CA3AF), fontSize = 12.sp)
                Text(
                    text = deviceId.ifEmpty { "Initializing..." },
                    color = Color(0xFF60A5FA),
                    fontFamily = FontFamily.Monospace,
                    fontSize = 15.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Text("State: ${formatSessionState(sessionState)}", color = Color(0xFFD1D5DB), fontSize = 12.sp)
                if (!statusMessage.isNullOrBlank()) {
                    Text(statusMessage, color = Color(0xFF34D399), fontSize = 12.sp)
                }
                if (!lastError.isNullOrBlank()) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = lastError,
                            color = Color(0xFFF87171),
                            fontSize = 12.sp,
                            modifier = Modifier.weight(1f),
                        )
                        OutlinedButton(onClick = onDismissError) {
                            Text("Clear", fontSize = 11.sp)
                        }
                    }
                }
            }
        }

        // Transport Mode Selector
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF131A26)),
            shape = RoundedCornerShape(14.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("Transport Mode", color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    FfiTransportMode.entries.forEach { mode ->
                        FilterChip(
                            selected = transportMode == mode,
                            onClick = { onSetTransportMode(mode) },
                            label = {
                                Text(
                                    when (mode) {
                                        FfiTransportMode.TCP_RELAY -> "TcpRelay"
                                        FfiTransportMode.AUTO -> "Auto"
                                        FfiTransportMode.FORCE_WSS -> "ForceWss"
                                        FfiTransportMode.FORCE_QUIC -> "ForceQuic"
                                    }
                                )
                            },
                        )
                    }
                }
            }
        }

        // Import rp-cfg:// or rp-pair:// URI
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF131A26)),
            shape = RoundedCornerShape(14.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text("Import Config / Pairing URI", color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
                OutlinedTextField(
                    value = uriInput,
                    onValueChange = { uriInput = it },
                    label = { Text("rp-cfg://v1/... or rp-pair://v1/...") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Button(
                    onClick = { onImportUri(uriInput) },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("Import / Pair")
                }
            }
        }

        // Manual Pairing Code
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF131A26)),
            shape = RoundedCornerShape(14.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("Pair with Code", color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
                OutlinedTextField(
                    value = wssUrl,
                    onValueChange = { wssUrl = it },
                    label = { Text("Relay WSS URL") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = quicAddr,
                    onValueChange = { quicAddr = it },
                    label = { Text("Relay QUIC Addr (optional)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = relayToken,
                    onValueChange = { relayToken = it },
                    label = { Text("Relay Token") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text("Allow Insecure Local", color = Color(0xFFD1D5DB), fontSize = 13.sp)
                    Switch(checked = allowInsecureLocal, onCheckedChange = { allowInsecureLocal = it })
                }
                OutlinedTextField(
                    value = roomId,
                    onValueChange = { roomId = it },
                    label = { Text("Room ID") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = pairingCode,
                    onValueChange = { pairingCode = it.uppercase() },
                    label = { Text("Pairing Code (6-8 chars)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = deviceName,
                    onValueChange = { deviceName = it },
                    label = { Text("Device Name") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Button(
                    onClick = {
                        val cfg = FfiRelayConfig(
                            wssUrl = wssUrl.trim(),
                            quicAddr = quicAddr.trim().takeIf { it.isNotEmpty() },
                            relayToken = relayToken.trim(),
                            tlsSha256 = importedRelayConfig?.tlsSha256,
                            allowInsecureLocal = allowInsecureLocal,
                        )
                        onPairWithCode(cfg, roomId, pairingCode, deviceName)
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("Pair & Connect")
                }
            }
        }

        // Paired Hosts
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF131A26)),
            shape = RoundedCornerShape(14.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("Paired Hosts (${pairedHosts.size})", color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
                if (pairedHosts.isEmpty()) {
                    Text("No paired hosts yet.", color = Color(0xFF9CA3AF), fontSize = 12.sp)
                } else {
                    pairedHosts.forEach { host ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(Color(0xFF1E293B), RoundedCornerShape(10.dp))
                                .padding(horizontal = 12.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = host.roomId,
                                    color = Color.White,
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.SemiBold,
                                    fontSize = 13.sp,
                                )
                                Text(
                                    text = host.relayConfig.wssUrl,
                                    color = Color(0xFF9CA3AF),
                                    fontSize = 11.sp,
                                )
                            }
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                IconButton(onClick = { onConnectHost(host.roomId) }) {
                                    Icon(Icons.Default.PlayArrow, contentDescription = "Connect", tint = Color(0xFF34D399))
                                }
                                IconButton(onClick = { onRemoveHost(host.roomId) }) {
                                    Icon(Icons.Default.Delete, contentDescription = "Delete", tint = Color(0xFFF87171))
                                }
                            }
                        }
                    }
                }
            }
        }

        Spacer(Modifier.height(24.dp))
    }
}
