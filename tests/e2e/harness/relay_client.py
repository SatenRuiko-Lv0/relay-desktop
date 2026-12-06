"""Opaque-box client for `relay-server` CLI (`init`, `rotate-token`, `run`) and WSS/QUIC probing."""

from __future__ import annotations

import json
import re
import subprocess
import tomllib
from pathlib import Path
from typing import Any

import httpx

from .config import E2EConfig
from .crypto_proto import ROLE_CLIENT, RelayEndpointConfig, WssDualClient
from .mock_target import LoopbackMockTarget


class RelayClient:
    """Drives `relay-server` CLI, admin API, WSS dual-channel, and `probe-rs` QUIC/Postcard probes."""

    def __init__(
        self,
        config: E2EConfig,
        mock_target: LoopbackMockTarget | None = None,
        config_path: Path | None = None,
        admin_secret: str = "",
    ) -> None:
        self.config = config
        self.mock_target = mock_target
        self.config_path = config_path
        self.admin_secret = admin_secret
        self.base_url = (
            mock_target.http_url
            if mock_target is not None
            else f"http://127.0.0.1:{config.relay_admin_port}"
        )

    def load_admin_secret(self) -> str:
        if self.config_path is None or not self.config_path.is_file():
            raise FileNotFoundError(f"relay.toml not found at {self.config_path}")
        parsed = tomllib.loads(self.config_path.read_text(encoding="utf-8"))
        secret = str(parsed.get("admin_secret", ""))
        if not secret:
            raise RuntimeError(f"admin_secret missing in {self.config_path}")
        self.admin_secret = secret
        return secret

    def _admin_headers(self) -> dict[str, str]:
        if not self.admin_secret and self.config_path is not None and self.config_path.is_file():
            self.load_admin_secret()
        if not self.admin_secret:
            return {}
        return {
            "X-Admin-Secret": self.admin_secret,
            "Authorization": f"Bearer {self.admin_secret}",
        }

    def get_config(self) -> dict[str, Any]:
        resp = httpx.get(
            f"{self.base_url}/relay/config",
            headers=self._admin_headers(),
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def get_status(self) -> dict[str, Any]:
        resp = httpx.get(
            f"{self.base_url}/relay/status",
            headers=self._admin_headers(),
            timeout=self.config.timeout_s,
        )
        resp.raise_for_status()
        return resp.json()

    def rotate_token(
        self, new_token: str | None = None, kick_existing: bool = False
    ) -> dict[str, Any]:
        if self.config.mode == "self-test" or self.mock_target is not None:
            resp = httpx.post(
                f"{self.base_url}/relay/rotate-token",
                json={"new_token": new_token, "kick_existing": kick_existing},
                timeout=self.config.timeout_s,
            )
            resp.raise_for_status()
            return resp.json()

        exe = self.config.binaries.relay_server
        if exe is None:
            raise FileNotFoundError("relay-server binary not found for live rotate-token")
        if self.config_path is None:
            raise RuntimeError("RelayClient.config_path is required for live rotate-token")
        cmd = [
            str(exe),
            "rotate-token",
            "--config",
            str(self.config_path),
            "--admin-url",
            self.base_url,
        ]
        if new_token:
            cmd.extend(["--token", new_token])
        if kick_existing:
            cmd.append("--kick-existing")
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True, timeout=15)
        result: dict[str, Any] = {"ok": True, "stdout": proc.stdout, "stderr": proc.stderr}
        m = re.search(r"^relay_token:\s+(\S+)", proc.stdout, re.MULTILINE)
        if m:
            result["relay_token"] = m.group(1)
        elif new_token:
            result["relay_token"] = new_token
        return result

    def observed_records(self) -> list[dict[str, Any]]:
        resp = httpx.get(f"{self.base_url}/relay/observed", timeout=self.config.timeout_s)
        resp.raise_for_status()
        return list(resp.json().get("records", []))

    def make_wss_client(
        self,
        *,
        room_id: str | None = None,
        relay_token: str | None = None,
        conn_id: int = 1,
        role: int = ROLE_CLIENT,
    ) -> WssDualClient:
        info = self.get_config()
        cfg = RelayEndpointConfig.from_uri(info["cfg_uri"])
        return WssDualClient(
            wss_url=cfg.wss_url,
            room_id=room_id or info["room_id"],
            relay_token=relay_token if relay_token is not None else cfg.relay_token,
            conn_id=conn_id,
            tls_sha256=cfg.tls_sha256,
            allow_insecure_local=cfg.allow_insecure_local,
            role=role,
        )

    def run_probe_rs(self, args: list[str], timeout_s: float = 15.0) -> dict[str, Any]:
        exe = self.config.binaries.probe_rs
        if exe is None:
            raise FileNotFoundError(
                "probe-rs binary not built; run `cargo build --manifest-path tests/e2e/probe-rs/Cargo.toml`"
            )
        proc = subprocess.run(
            [str(exe), *args],
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=False,
        )
        stdout = proc.stdout.strip()
        stderr = proc.stderr.strip()
        if proc.returncode != 0:
            raise RuntimeError(f"probe-rs failed ({proc.returncode}): {stderr or stdout}")
        return json.loads(stdout)

    def init_live_relay(
        self, out_dir: Path, *, bind_config: bool = False
    ) -> subprocess.CompletedProcess[str]:
        exe = self.config.binaries.relay_server
        if exe is None:
            raise FileNotFoundError("relay-server binary not found for live init")
        out_dir.mkdir(parents=True, exist_ok=True)
        toml_path = out_dir / "relay.toml"
        proc = subprocess.run(
            [
                str(exe),
                "init",
                "--out",
                str(toml_path),
                "--listen",
                f"127.0.0.1:{self.config.relay_wss_port}",
                "--quic-listen",
                f"127.0.0.1:{self.config.relay_quic_port}",
                "--admin-listen",
                f"127.0.0.1:{self.config.relay_admin_port}",
            ],
            capture_output=True,
            text=True,
            check=True,
            timeout=20,
        )
        if bind_config or self.config_path == toml_path:
            self.config_path = toml_path
            self.load_admin_secret()
        return proc

    def build_run_cmd(self, config_path: Path | None = None) -> list[str]:
        exe = self.config.binaries.relay_server
        if exe is None:
            raise FileNotFoundError("relay-server binary not found for live run")
        cfg_path = config_path if config_path is not None else self.config_path
        if cfg_path is None:
            raise RuntimeError("config_path is required to build relay-server run command")
        return [
            str(exe),
            "run",
            "--config",
            str(cfg_path),
            "--wss-listen",
            f"127.0.0.1:{self.config.relay_wss_port}",
            "--quic-listen",
            f"127.0.0.1:{self.config.relay_quic_port}",
            "--admin-listen",
            f"127.0.0.1:{self.config.relay_admin_port}",
        ]
