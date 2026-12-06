"""Opaque-box HTTP/CLI client for `sim-net` runtime impairment control."""

from __future__ import annotations

from typing import Any

import httpx

from .config import E2EConfig
from .mock_target import LoopbackMockTarget


class SimNetClient:
    """Controls `sim-net` topologies and runtime impairments in `live` or `self-test` mode."""

    def __init__(self, config: E2EConfig, mock_target: LoopbackMockTarget | None = None) -> None:
        self.config = config
        self.mock_target = mock_target
        self.base_url = (
            mock_target.http_url
            if mock_target is not None
            else f"http://127.0.0.1:{config.sim_net_ctrl_port}"
        )

    def status(self) -> dict[str, Any]:
        resp = httpx.get(f"{self.base_url}/sim-net/status", timeout=self.config.timeout_s)
        resp.raise_for_status()
        return resp.json()

    def set_preset(self, preset: str) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/sim-net/preset",
            json={"preset": preset},
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def set_impairment(
        self,
        leg: str = "leg_a",
        *,
        rtt_ms: float | None = None,
        jitter_ms: float | None = None,
        bandwidth_kbps: int | None = None,
        loss_pct: float | None = None,
        udp_block: bool | None = None,
        link_cut: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"leg": leg}
        for key, val in (
            ("rtt_ms", rtt_ms),
            ("jitter_ms", jitter_ms),
            ("bandwidth_kbps", bandwidth_kbps),
            ("loss_pct", loss_pct),
            ("udp_block", udp_block),
            ("link_cut", link_cut),
        ):
            if val is not None:
                payload[key] = val
        resp = httpx.post(
            f"{self.base_url}/sim-net/config",
            json=payload,
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def inject_link_cut(self, duration_s: float = 3.0) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/sim-net/cut",
            json={"duration_s": duration_s},
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def probe_udp(self) -> dict[str, Any]:
        resp = httpx.get(f"{self.base_url}/sim-net/udp-probe", timeout=self.config.timeout_s)
        resp.raise_for_status()
        return resp.json()
