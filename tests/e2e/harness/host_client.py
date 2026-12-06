"""Opaque-box local IPC/HTTP/CLI client for `host-daemon` / `host-cli`."""

from __future__ import annotations

import subprocess
from typing import Any

import httpx

from .config import E2EConfig
from .mock_target import LoopbackMockTarget


class HostClient:
    """Controls `host-daemon` pairing, device trust store, UI decoupling, display, and telemetry."""

    def __init__(self, config: E2EConfig, mock_target: LoopbackMockTarget | None = None) -> None:
        self.config = config
        self.mock_target = mock_target
        self.base_url = (
            mock_target.http_url
            if mock_target is not None
            else f"http://127.0.0.1:{config.host_ipc_port}"
        )

    def create_pairing(self, ttl_s: float = 300.0) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/host/pairing/create",
            json={"ttl_s": ttl_s},
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def list_devices(self) -> list[dict[str, Any]]:
        resp = httpx.get(f"{self.base_url}/host/devices", timeout=self.config.timeout_s)
        resp.raise_for_status()
        return list(resp.json().get("devices", []))

    def revoke_device(self, device_id: str) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/host/devices/revoke",
            json={"device_id": device_id},
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def get_state(self) -> dict[str, Any]:
        resp = httpx.get(f"{self.base_url}/host/state", timeout=self.config.timeout_s)
        resp.raise_for_status()
        return resp.json()

    def kill_ui_shell(self) -> dict[str, Any]:
        resp = httpx.post(f"{self.base_url}/host/ui/kill", json={}, timeout=self.config.timeout_s)
        resp.raise_for_status()
        return resp.json()

    def set_display(self, **kwargs: Any) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/host/display",
            json=kwargs,
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def set_capture_static(self, static_mode: bool) -> dict[str, Any]:
        resp = httpx.post(
            f"{self.base_url}/host/capture",
            json={"static_mode": static_mode},
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def run_host_cli(self, args: list[str]) -> subprocess.CompletedProcess[str]:
        exe = self.config.binaries.host_cli
        if exe is None:
            raise FileNotFoundError("host-cli binary not found")
        return subprocess.run(
            [str(exe), *args],
            capture_output=True,
            text=True,
            timeout=self.config.timeout_s,
            check=False,
        )
