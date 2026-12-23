package com.remotedesktop.client.input

import kotlin.math.abs
import kotlin.math.pow

/**
 * Shared density-independent wheel scroll accumulator and framerate-independent inertia math.
 *
 * Used across the right sidebar scroll strip and radial virtual mouse scroll petal so wheel gain
 * matches cleanly across DPIs (`density`), 60 Hz vs 120 Hz/144 Hz panels produce equivalent fling
 * travel, and pausing a finger before lifting suppresses accidental tail inertia.
 */
object WheelScrollIntegrator {
    const val DEFAULT_STEP_DP = 13f
    const val DEFAULT_NOTCH_DELTA = 120
    const val MAX_WHEEL_DELTA = 600
    const val DEFAULT_BASE_DECAY_60HZ = 0.86f
    const val MIN_INERTIA_VEL_DP_PER_SEC = 45f
    const val MAX_INERTIA_VEL_DP_PER_SEC = 1100f
    const val PAUSE_CANCEL_MS = 60L

    fun stepPxForDensity(density: Float, stepDp: Float = DEFAULT_STEP_DP): Float {
        val safeDensity = if (density.isFinite() && density > 0f) density else 1f
        val safeStepDp = if (stepDp.isFinite() && stepDp > 0f) stepDp else DEFAULT_STEP_DP
        return (safeStepDp * safeDensity).coerceAtLeast(1f)
    }

    /**
     * Converts pixel drag delta [dyPx] into Windows mouse wheel delta (`120` = 1 classic detent).
     * Returns `(wheelDeltaToEmit, nextResidualPx)`.
     */
    fun accumulate(
        prevAccumPx: Float,
        dyPx: Float,
        stepPx: Float,
        naturalScroll: Boolean = true,
        scrollSpeed: Float = 1.0f,
        notchDelta: Int = DEFAULT_NOTCH_DELTA,
    ): Pair<Short, Float> {
        val safePrev = if (prevAccumPx.isFinite()) prevAccumPx else 0f
        if (!dyPx.isFinite() || !stepPx.isFinite() || stepPx <= 0f || !scrollSpeed.isFinite()) {
            return 0.toShort() to safePrev
        }
        val dir = if (naturalScroll) 1f else -1f
        val safeSpeed = scrollSpeed.coerceIn(0.4f, 3.5f)
        val total = safePrev + dyPx * dir * safeSpeed
        val notches = (total / stepPx).toInt()
        if (notches == 0) return 0.toShort() to total
        val rem = total - notches * stepPx
        val wheel = (notches * notchDelta).coerceIn(-MAX_WHEEL_DELTA, MAX_WHEEL_DELTA).toShort()
        return wheel to rem
    }

    /** Exponential velocity decay normalized to 60 Hz (`vel * base^((dtSec) * 60)`). */
    fun decayVelocity(
        velocityPxPerSec: Float,
        dtSec: Float,
        baseDecayPer60Hz: Float = DEFAULT_BASE_DECAY_60HZ,
    ): Float {
        if (!velocityPxPerSec.isFinite() || !dtSec.isFinite() || dtSec <= 0f) return velocityPxPerSec
        val safeDt = dtSec.coerceIn(0.001f, 0.05f)
        val safeBase = baseDecayPer60Hz.coerceIn(0.05f, 0.999f)
        return velocityPxPerSec * safeBase.pow(safeDt * 60f)
    }

    /** Suppresses accidental inertial fling whenever the pointer rested for `>= maxPauseMs`. */
    fun shouldLaunchInertia(
        velocityPxPerSec: Float,
        pauseBeforeReleaseMs: Long,
        density: Float = 1f,
        minVelDpPerSec: Float = MIN_INERTIA_VEL_DP_PER_SEC,
        maxPauseMs: Long = PAUSE_CANCEL_MS,
    ): Boolean {
        if (!velocityPxPerSec.isFinite() || pauseBeforeReleaseMs >= maxPauseMs) return false
        val safeDensity = if (density.isFinite() && density > 0f) density else 1f
        return abs(velocityPxPerSec) >= minVelDpPerSec * safeDensity
    }
}
