"""Shared live-process stack orchestrator (`relay-server`, `sim-net`, `host-daemon`) and Android live helpers."""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

from .android_adb import AndroidInfraError
from .config import E2EConfig
from .crypto_proto import (
    ROLE_CLIENT,
    ROLE_HOST,
    RelayEndpointConfig,
    RelayPairingUri,
    WssDualClient,
)
from .host_client import HostClient
from .relay_client import RelayClient
from .sim_net_client import SimNetClient


def _allocate_spaced_ports(
    count: int = 7, host: str = "127.0.0.1", min_gap: int = 2
) -> list[int]:
    """Allocate `count` free TCP/UDP ports spaced by >= `min_gap` so `+1` UDP binds never collide."""
    if count <= 0:
        return []
    accepted_socks: list[socket.socket] = []
    rejected_socks: list[socket.socket] = []
    ports: list[int] = []
    try:
        attempts = 0
        max_attempts = max(250, count * 40)
        while len(ports) < count and attempts < max_attempts:
            attempts += 1
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                sock.bind((host, 0))
            except OSError:
                sock.close()
                continue
            port = int(sock.getsockname()[1])
            if any(abs(port - existing) < min_gap for existing in ports):
                rejected_socks.append(sock)
                continue
            udp_ok = True
            for probe_port in (port, port + 1):
                udp_sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                try:
                    udp_sock.bind((host, probe_port))
                except OSError:
                    udp_ok = False
                    break
                finally:
                    udp_sock.close()
            if not udp_ok:
                rejected_socks.append(sock)
                continue
            accepted_socks.append(sock)
            ports.append(port)
        if len(ports) < count:
            raise RuntimeError(f"Failed to allocate {count} spaced ports (got {len(ports)})")
        return ports
    finally:
        for s in (*accepted_socks, *rejected_socks):
            try:
                s.close()
            except OSError:
                pass


class LiveRelayClient(RelayClient):
    """RelayClient subclass with `bind_config=True` default on init and sim-net leg routing."""

    def __init__(
        self,
        config: E2EConfig,
        config_path: Path | None = None,
        *,
        via_sim_net: bool = True,
    ) -> None:
        super().__init__(config, mock_target=None, config_path=config_path)
        self.via_sim_net = via_sim_net
        self.default_room_id: str | None = None

    def init_live_relay(
        self, out_dir: Path, *, bind_config: bool = True
    ) -> subprocess.CompletedProcess[str]:
        return super().init_live_relay(out_dir, bind_config=bind_config)

    def make_wss_client(
        self,
        *,
        room_id: str | None = None,
        relay_token: str | None = None,
        conn_id: int = 1,
        role: int = ROLE_CLIENT,
        leg: str | None = None,
    ) -> WssDualClient:
        info = self.get_config()
        cfg = RelayEndpointConfig.from_uri(info["cfg_uri"])
        effective_leg = leg if leg is not None else ("leg_b" if self.via_sim_net else "direct")
        if effective_leg == "leg_a":
            wss_url = f"wss://127.0.0.1:{self.config.sim_net_a_port}/v1/connect"
        elif effective_leg == "leg_b":
            wss_url = f"wss://127.0.0.1:{self.config.sim_net_b_port}/v1/connect"
        elif effective_leg == "direct":
            wss_url = cfg.wss_url
        else:
            raise ValueError(f"Unsupported sim-net leg: {effective_leg!r}")
        return WssDualClient(
            wss_url=wss_url,
            room_id=room_id or self.default_room_id or info["room_id"],
            relay_token=relay_token if relay_token is not None else cfg.relay_token,
            conn_id=conn_id,
            tls_sha256=cfg.tls_sha256,
            allow_insecure_local=cfg.allow_insecure_local,
            role=role,
        )

    def host_ws_client(
        self,
        *,
        room_id: str | None = None,
        relay_token: str | None = None,
        conn_id: int = 1,
        leg: str | None = None,
    ) -> WssDualClient:
        return self.make_wss_client(
            room_id=room_id,
            relay_token=relay_token,
            conn_id=conn_id,
            role=ROLE_HOST,
            leg=leg,
        )


class LiveStack:
    """Spawns isolated `relay-server` (+ optional `sim-net` + optional `host-daemon`) for `--mode live`."""

    def __init__(
        self,
        ctx: Any,
        *,
        mock_capture: bool = True,
        with_tray: bool = False,
        via_sim_net: bool = True,
        with_sim_net: bool = True,
        with_host: bool = True,
        input_mode: str | None = None,
        transport_mode: str | None = None,
        extra_host_args: list[str] | None = None,
    ) -> None:
        self.ctx = ctx
        self.mock_capture = mock_capture
        self.with_tray = with_tray
        self.via_sim_net = via_sim_net and with_sim_net
        self.with_sim_net = with_sim_net
        self.with_host = with_host
        self.input_mode = input_mode
        self.transport_mode = transport_mode
        self.extra_host_args = list(extra_host_args or [])
        ports = _allocate_spaced_ports(7, min_gap=2)
        self.cfg = E2EConfig(
            mode="live",
            timeout_s=ctx.config.timeout_s,
            artifacts_dir=ctx.config.artifacts_dir,
            avd_name=ctx.config.avd_name,
            relay_wss_port=ports[0],
            relay_quic_port=ports[1],
            relay_admin_port=ports[2],
            sim_net_a_port=ports[3],
            sim_net_b_port=ports[4],
            sim_net_ctrl_port=ports[5],
            host_ipc_port=ports[6],
        )
        self.tmp_dir = Path(tempfile.mkdtemp(prefix="rp_live_", dir=str(ctx.config.artifacts_dir)))
        self.relay = LiveRelayClient(
            self.cfg,
            config_path=self.tmp_dir / "relay.toml",
            via_sim_net=self.via_sim_net,
        )
        self.sim_net = SimNetClient(self.cfg)
        self.host = HostClient(self.cfg)
        self.procs: list[Any] = []
        self.tray_proc: Any = None
        self.relay_proc: Any = None
        self.sim_proc: Any = None
        self.host_proc: Any = None

    def __enter__(self) -> LiveStack:
        bins = self.ctx.config.binaries
        if bins.relay_server is None:
            raise RuntimeError("Live mode requires relay-server binary")
        if self.with_sim_net and bins.sim_net is None:
            raise RuntimeError("Live mode requires sim-net binary")
        if self.with_host and bins.host_daemon is None:
            raise RuntimeError("Live mode requires host-daemon binary")

        pm = self.ctx.process_mgr
        self.relay.init_live_relay(self.tmp_dir)
        relay_proc = pm.spawn(
            "live-relay",
            self.relay.build_run_cmd(self.tmp_dir / "relay.toml"),
        )
        self.relay_proc = relay_proc
        self.procs.append(relay_proc)
        pm.wait_for_http_ok(
            f"http://127.0.0.1:{self.cfg.relay_admin_port}/health",
            timeout_s=10.0,
            proc=relay_proc,
        )

        if self.with_sim_net:
            assert bins.sim_net is not None
            sim_proc = pm.spawn(
                "live-sim-net",
                [
                    str(bins.sim_net),
                    "--leg-a-listen",
                    f"127.0.0.1:{self.cfg.sim_net_a_port}",
                    "--leg-b-listen",
                    f"127.0.0.1:{self.cfg.sim_net_b_port}",
                    "--ctrl-listen",
                    f"127.0.0.1:{self.cfg.sim_net_ctrl_port}",
                    "--upstream-wss",
                    f"127.0.0.1:{self.cfg.relay_wss_port}",
                    "--upstream-quic",
                    f"127.0.0.1:{self.cfg.relay_quic_port}",
                ],
            )
            self.sim_proc = sim_proc
            self.procs.append(sim_proc)
            pm.wait_for_http_ok(
                f"http://127.0.0.1:{self.cfg.sim_net_ctrl_port}/sim-net/status",
                timeout_s=10.0,
                proc=sim_proc,
            )

        if self.with_host:
            assert bins.host_daemon is not None
            raw_cfg = self.relay.get_config()
            if self.via_sim_net:
                raw_ep = RelayEndpointConfig.from_uri(raw_cfg["cfg_uri"])
                host_ep = RelayEndpointConfig(
                    wss_url=f"wss://127.0.0.1:{self.cfg.sim_net_a_port}/v1/connect",
                    quic_addr=f"127.0.0.1:{self.cfg.sim_net_a_port + 1}",
                    relay_token=raw_ep.relay_token,
                    tls_sha256=raw_ep.tls_sha256,
                    allow_insecure_local=raw_ep.allow_insecure_local,
                )
                host_relay_cfg = host_ep.to_uri()
            else:
                host_relay_cfg = raw_cfg["cfg_uri"]

            host_cmd = [
                str(bins.host_daemon),
                "--ipc-listen",
                f"127.0.0.1:{self.cfg.host_ipc_port}",
                "--relay-cfg",
                host_relay_cfg,
                "--data-dir",
                str(self.tmp_dir / "host"),
            ]
            if self.mock_capture:
                host_cmd.append("--mock-capture")
            if self.input_mode:
                host_cmd.extend(["--input-mode", self.input_mode])
            if self.transport_mode:
                host_cmd.extend(["--transport-mode", self.transport_mode])
            if self.extra_host_args:
                host_cmd.extend(self.extra_host_args)
            host_proc = pm.spawn("live-host", host_cmd)
            self.host_proc = host_proc
            self.procs.append(host_proc)
            pm.wait_for_http_ok(
                f"http://127.0.0.1:{self.cfg.host_ipc_port}/host/state",
                timeout_s=10.0,
                proc=host_proc,
            )
            host_state = self.host.get_state()
            self.relay.default_room_id = host_state["room_id"]
            reg_deadline = time.monotonic() + 5.0
            while time.monotonic() < reg_deadline:
                try:
                    st = self.relay.get_status()
                    if st.get("stats", {}).get("active_rooms", 0) >= 1:
                        break
                except Exception:
                    pass
                time.sleep(0.05)

            if self.with_tray:
                if bins.host_tray is None:
                    raise RuntimeError("Live mode with_tray=True requires host-tray binary")
                tray_proc = pm.spawn(
                    "live-tray",
                    [
                        str(bins.host_tray),
                        "--ipc-url",
                        f"http://127.0.0.1:{self.cfg.host_ipc_port}",
                    ],
                )
                self.tray_proc = tray_proc
                self.procs.append(tray_proc)
                tray_deadline = time.monotonic() + 4.0
                while time.monotonic() < tray_deadline:
                    if not tray_proc.is_running():
                        raise RuntimeError(
                            f"host-tray exited early ({tray_proc.poll()}): {tray_proc.combined_output()}"
                        )
                    try:
                        hst = self.host.get_state()
                        if hst.get("ui_shell_pid") is not None:
                            break
                    except Exception:
                        pass
                    time.sleep(0.05)
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        for p in reversed(self.procs):
            try:
                self.ctx.process_mgr.terminate(p)
            except (OSError, RuntimeError):
                pass
        shutil.rmtree(self.tmp_dir, ignore_errors=True)


def find_android_apk(ctx: Any) -> Path:
    """Locate the built Android debug APK for `--mode live` emulator tests."""
    env_apk = os.environ.get("ANDROID_TEST_APK")
    candidates = []
    if env_apk:
        candidates.append(Path(env_apk))
    root = ctx.config.workspace_root
    candidates.extend(
        [
            root / "android" / "app" / "build" / "outputs" / "apk" / "debug" / "app-debug.apk",
            root / "android" / "app" / "build" / "outputs" / "apk" / "release" / "app-release.apk",
        ]
    )
    for p in candidates:
        if p.is_file():
            return p
    raise AndroidInfraError(
        "Android APK not found; checked: " + ", ".join(str(c) for c in candidates)
    )


def build_emulator_pair_uri(stack: LiveStack) -> str:
    """Create a host pairing URI rewritten for Android Emulator (`10.0.2.2 -> sim_net_b_port` or relay)."""
    p_info = stack.host.create_pairing()
    pair_uri = RelayPairingUri.from_uri(p_info["pair_uri"])
    if stack.via_sim_net:
        wss_port = stack.cfg.sim_net_b_port
        quic_port = stack.cfg.sim_net_b_port + 1
    else:
        wss_port = stack.cfg.relay_wss_port
        quic_port = stack.cfg.relay_quic_port
    emu_cfg = RelayEndpointConfig(
        wss_url=f"wss://10.0.2.2:{wss_port}/v1/connect",
        quic_addr=f"10.0.2.2:{quic_port}",
        relay_token=pair_uri.relay_config.relay_token,
        tls_sha256=pair_uri.relay_config.tls_sha256,
        allow_insecure_local=pair_uri.relay_config.allow_insecure_local,
    )
    return RelayPairingUri(
        room_id=pair_uri.room_id,
        pairing_code=pair_uri.pairing_code,
        host_id_pub=pair_uri.host_id_pub,
        relay_config=emu_cfg,
    ).to_uri()


def _extract_ui_summary(ui_xml: str, *, max_items: int = 25, max_chars: int = 500) -> str:
    """Extract ordered unique non-empty `text` and `content-desc` values from UIAutomator XML."""
    if not ui_xml:
        return ""
    try:
        root = ET.fromstring(ui_xml)
    except ET.ParseError:
        return ui_xml[:400]
    items: list[str] = []
    seen: set[str] = set()
    for node in root.iter("node"):
        for attr in ("text", "content-desc"):
            val = (node.attrib.get(attr) or "").strip()
            if val and val not in seen:
                seen.add(val)
                items.append(val)
                if len(items) >= max_items:
                    break
        if len(items) >= max_items:
            break
    if not items:
        return ui_xml[:400]
    summary = " | ".join(items)
    if len(summary) > max_chars:
        return summary[: max_chars - 3] + "..."
    return summary


def wait_android_stream_ready(
    ctx: Any, *, timeout_s: float = 40.0, stack: LiveStack | None = None
) -> None:
    """Poll Android UIAutomator, MediaCodec dumpsys, and screencap until active non-black stream renders."""
    deadline = time.monotonic() + timeout_s
    last_ui = ""
    last_ui_err = ""
    last_codec = False
    last_frame: dict[str, Any] = {}
    while time.monotonic() < deadline:
        try:
            last_ui = ctx.android.dump_ui_xml()
            last_ui_err = ""
        except AndroidInfraError as exc:
            last_ui_err = str(exc)
        if "RemoteSurfaceView" in last_ui and "Connected" in last_ui:
            last_codec = ctx.android.dumpsys_mediacodec_active()
            if last_codec:
                try:
                    last_frame = ctx.android.verify_non_black_frame(min_unique_colors=3)
                except (subprocess.CalledProcessError, AndroidInfraError, OSError, ValueError):
                    last_frame = {}
                if last_frame.get("passed"):
                    return
        time.sleep(0.5)
    ui_summary = _extract_ui_summary(last_ui)
    logcat_tail = ""
    if getattr(ctx.config, "mode", None) == "live" and getattr(ctx.android, "serial", None):
        try:
            lc = ctx.android.run_adb(["logcat", "-d", "-t", "80"], timeout_s=5.0)
            lines = [ln for ln in (lc.stdout or "").splitlines() if ln.strip()]
            logcat_tail = "\n".join(lines[-25:])
            if len(logcat_tail) > 1200:
                logcat_tail = logcat_tail[-1200:]
        except Exception as exc:
            logcat_tail = f"<logcat failed: {exc}>"
    relay_summary: Any = None
    sim_summary: Any = None
    if stack is not None:
        try:
            relay_summary = stack.relay.get_status()
        except Exception as exc:
            relay_summary = f"<relay status failed: {exc}>"
        if getattr(stack, "with_sim_net", False):
            try:
                sim_summary = stack.sim_net.status()
            except Exception as exc:
                sim_summary = f"<sim_net status failed: {exc}>"
    raise TimeoutError(
        f"Android stream not ready within {timeout_s}s: "
        f"has_surface={'RemoteSurfaceView' in last_ui}, connected={'Connected' in last_ui}, "
        f"codec={last_codec}, frame={last_frame}, ui_err={last_ui_err!r}, "
        f"ui_summary={ui_summary!r}, relay_status={relay_summary!r}, "
        f"sim_net_status={sim_summary!r}, logcat_tail={logcat_tail!r}"
    )


def launch_and_wait_android_ready(
    ctx: Any, stack: LiveStack, *, timeout_s: float = 45.0
) -> str:
    """Ensure AVD `rd_test` is booted, install APK, force-stop, launch with `10.0.2.2`, wait for render."""
    ctx.android.ensure_avd_ready(timeout_s=90.0)
    apk_path = find_android_apk(ctx)
    inst = ctx.android.install_apk(apk_path)
    assert inst.returncode == 0, inst.stderr
    ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
    stop_deadline = time.monotonic() + 5.0
    while time.monotonic() < stop_deadline:
        pid_res = ctx.android.run_adb(["shell", "pidof", "com.remotedesktop.client"], timeout_s=5.0)
        if not pid_res.stdout.strip():
            break
        time.sleep(0.1)
    standby_deadline = time.monotonic() + 3.0
    while time.monotonic() < standby_deadline:
        try:
            st = stack.relay.get_status()
            if st.get("stats", {}).get("active_rooms", 0) >= 1:
                break
        except Exception:
            pass
        time.sleep(0.05)
    emu_pair_uri = build_emulator_pair_uri(stack)
    launch = ctx.android.launch_app("com.remotedesktop.client/.MainActivity", deep_link_uri=emu_pair_uri)
    launch_out = (launch.stdout or "") + (launch.stderr or "")
    assert launch.returncode == 0, f"am start failed ({launch.returncode}): {launch_out}"
    assert "Error:" not in launch_out, f"am start reported error: {launch_out}"
    wait_android_stream_ready(ctx, timeout_s=timeout_s, stack=stack)
    return emu_pair_uri
