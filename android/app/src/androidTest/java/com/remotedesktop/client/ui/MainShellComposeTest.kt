package com.remotedesktop.client.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeRight
import androidx.compose.ui.test.swipeUp
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(AndroidJUnit4::class)
class MainShellComposeTest {

    @get:Rule
    val composeRule = createComposeRule()

    @Test
    fun settingsTabScrollsSmoothlyOverTogglesAndSlidersAndSwitchesTabs() {
        var uiSettings by mutableStateOf(AppUiSettings())
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = true,
            ) {
                MainShell(
                    deviceId = "DEV-INSTR-01",
                    sessionState = FfiSessionState.Disconnected,
                    transportMode = transportMode,
                    savedRelayUri = null,
                    importedRelayConfig = null,
                    onlineHosts = emptyList(),
                    isDiscoveringHosts = false,
                    pairedHosts = emptyList(),
                    connectionHistory = emptyList(),
                    statusMessage = null,
                    lastError = null,
                    uiSettings = uiSettings,
                    onUpdateUiSettings = { block -> uiSettings = block(uiSettings) },
                    onSaveRelayUri = {},
                    onClearRelayUri = {},
                    onRefreshOnlineHosts = {},
                    onConnectOnlineHost = {},
                    onConnectPairedHost = {},
                    onRemovePairedHost = {},
                    onImportLegacyUri = {},
                    onPairWithCode = { _, _, _, _ -> },
                    onSetTransportMode = { transportMode = it },
                    onClearHistory = {},
                    onDismissError = {},
                )
            }
        }

        // Switch tabs via FloatingPillNavBar
        composeRule.onNode(hasContentDescription("记录") and hasClickAction()).performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("设备与记录").assertIsDisplayed()

        composeRule.onNode(hasContentDescription("设置") and hasClickAction()).performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("外观与导航").assertIsDisplayed()

        val initialFloatingBar = uiSettings.enableFloatingBottomBar
        val initialSensitivity = uiSettings.cursorSensitivity

        // Vertical swipe starting directly on Role.Switch must scroll strictly upward without toggling
        val anchorBefore = composeRule.onNodeWithText("外观与导航").fetchSemanticsNode().boundsInRoot.top
        composeRule.onAllNodes(
            SemanticsMatcher.expectValue(SemanticsProperties.Role, Role.Switch),
            useUnmergedTree = true,
        )
            .onFirst()
            .performTouchInput {
                swipeUp(startY = centerY, endY = centerY - 360f)
            }
        composeRule.waitForIdle()
        val anchorAfter = composeRule.onNodeWithText("外观与导航").fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Vertical swipe over Switch must strictly scroll LazyColumn upward ($anchorAfter < $anchorBefore)",
            anchorAfter < anchorBefore,
        )
        assertEquals(initialFloatingBar, uiSettings.enableFloatingBottomBar)

        // Vertical swipe directly on LiquidSteppedSlider track scrolls strictly upward without mutating sensitivity
        composeRule.onNodeWithText("触控板指针灵敏度").performScrollTo().assertIsDisplayed()
        val sliderTrack = composeRule.onNodeWithTag("SensitivitySliderTrack")
        sliderTrack.performScrollTo().assertIsDisplayed()
        val sliderTopBefore = sliderTrack.fetchSemanticsNode().boundsInRoot.top
        sliderTrack.performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 360f)
        }
        composeRule.waitForIdle()
        val sliderTopAfter = composeRule.onNodeWithTag("SensitivitySliderTrack").fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Vertical swipe over LiquidSteppedSlider must strictly scroll LazyColumn upward ($sliderTopAfter < $sliderTopBefore)",
            sliderTopAfter < sliderTopBefore,
        )
        assertEquals(initialSensitivity, uiSettings.cursorSensitivity, 1e-4f)

        // Horizontal drag on LiquidSteppedSlider track updates sensitivity cleanly
        val trackForHorizontal = composeRule.onNodeWithTag("SensitivitySliderTrack")
        trackForHorizontal.performScrollTo().assertIsDisplayed()
        trackForHorizontal.performTouchInput {
            swipeRight(startX = centerX, endX = right - 12f)
        }
        composeRule.waitForIdle()
        assertTrue(uiSettings.cursorSensitivity > initialSensitivity)

        // Bottom card stays above FloatingBottomBar without clipping
        val netNode = composeRule.onNodeWithText("网络与私有 VPS 节点")
        netNode.performScrollTo().assertIsDisplayed()
        assertTrue(netNode.fetchSemanticsNode().boundsInRoot.bottom > 0f)
    }
}
