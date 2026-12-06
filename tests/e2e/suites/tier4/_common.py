"""Shared non-test helpers for Tier 4 real-world scenario tests (`T4-01` .. `T4-16`)."""

from __future__ import annotations

from typing import Any

from harness.android_adb import AndroidInfraError
from suites.tier3._common import (
    BoundedChannel,
    LiveRelayClient,
    LiveStack,
    LocalCursorCacheModel,
    PinchZoomViewport,
    StaticSkipEncoder,
    build_emulator_pair_uri,
    connect_authenticated_session,
    dump_ui_xml_retry,
    find_android_apk,
    find_ui_node_center,
    generate_color_bar_frame,
    launch_and_wait_android_ready,
    next_conn_id,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    recv_until_idr,
    reset_sim_net,
    restore_display_defaults,
    run_async,
    wait_android_stream_ready,
    wait_host_state,
    wait_link_cut_clear,
    wait_ui_node_center,
)

__all__ = [
    "BoundedChannel",
    "LiveRelayClient",
    "LiveStack",
    "LocalCursorCacheModel",
    "PinchZoomViewport",
    "StaticSkipEncoder",
    "build_emulator_pair_uri",
    "connect_authenticated_session",
    "dump_ui_xml_retry",
    "find_android_apk",
    "find_ui_node_center",
    "generate_color_bar_frame",
    "launch_and_wait_android_ready",
    "next_conn_id",
    "open_external_bridge",
    "pair_device",
    "recv_matching_control",
    "recv_until_idr",
    "require_live_android_device",
    "reset_sim_net",
    "restore_display_defaults",
    "run_async",
    "wait_android_stream_ready",
    "wait_host_state",
    "wait_link_cut_clear",
    "wait_ui_node_center",
]


def require_live_android_device(ctx: Any) -> None:
    """Verify a live Android emulator/device is attached and booted."""
    if ctx.android.is_device_ready():
        return
    devices = ctx.android.list_devices()
    if not devices:
        raise AndroidInfraError(
            f"No attached ADB devices/emulators found (expected AVD {ctx.config.avd_name!r})"
        )
    raise AndroidInfraError("ADB device found but sys.boot_completed != 1")
