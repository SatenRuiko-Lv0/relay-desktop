"""Configuration, ephemeral port allocation, and tool/binary discovery."""

from __future__ import annotations

import os
import shutil
import socket
from dataclasses import dataclass, field
from pathlib import Path
from typing import Literal

RunMode = Literal["self-test", "live"]


def default_workspace_root() -> Path:
    """Return repository root derived from `tests/e2e/harness/config.py`."""
    return Path(__file__).resolve().parents[3]


def default_e2e_root() -> Path:
    """Return `tests/e2e/` root directory."""
    return Path(__file__).resolve().parents[1]


def allocate_free_ports(count: int = 1, host: str = "127.0.0.1") -> list[int]:
    """Allocate `count` distinct free ephemeral TCP/UDP-usable localhost ports."""
    if count <= 0:
        return []
    accepted_socks: list[socket.socket] = []
    rejected_socks: list[socket.socket] = []
    ports: list[int] = []
    try:
        attempts = 0
        max_attempts = max(120, count * 30)
        while len(ports) < count and attempts < max_attempts:
            attempts += 1
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                sock.bind((host, 0))
            except OSError:
                sock.close()
                continue
            port = int(sock.getsockname()[1])
            udp_sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                udp_sock.bind((host, port))
            except OSError:
                rejected_socks.append(sock)
                continue
            finally:
                udp_sock.close()
            accepted_socks.append(sock)
            ports.append(port)
        if len(ports) < count:
            raise RuntimeError(f"Failed to allocate {count} TCP/UDP ports (got {len(ports)})")
    finally:
        for sock in (*accepted_socks, *rejected_socks):
            try:
                sock.close()
            except OSError:
                pass
    return ports


def allocate_free_udp_ports(count: int = 1, host: str = "127.0.0.1") -> list[int]:
    """Allocate `count` distinct free UDP-bindable localhost ports (avoids Windows excluded ranges)."""
    if count <= 0:
        return []
    accepted_socks: list[socket.socket] = []
    ports: list[int] = []
    try:
        attempts = 0
        max_attempts = max(120, count * 30)
        while len(ports) < count and attempts < max_attempts:
            attempts += 1
            sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                sock.bind((host, 0))
            except OSError:
                sock.close()
                continue
            port = int(sock.getsockname()[1])
            accepted_socks.append(sock)
            ports.append(port)
        if len(ports) < count:
            raise RuntimeError(f"Failed to allocate {count} UDP ports (got {len(ports)})")
    finally:
        for sock in accepted_socks:
            try:
                sock.close()
            except OSError:
                pass
    return ports


@dataclass(frozen=True)
class BinaryPaths:
    relay_server: Path | None = None
    sim_net: Path | None = None
    host_daemon: Path | None = None
    host_cli: Path | None = None
    host_tray: Path | None = None
    probe_rs: Path | None = None

    def as_dict(self) -> dict[str, str | None]:
        return {
            "relay_server": str(self.relay_server) if self.relay_server else None,
            "sim_net": str(self.sim_net) if self.sim_net else None,
            "host_daemon": str(self.host_daemon) if self.host_daemon else None,
            "host_cli": str(self.host_cli) if self.host_cli else None,
            "host_tray": str(self.host_tray) if self.host_tray else None,
            "probe_rs": str(self.probe_rs) if self.probe_rs else None,
        }


@dataclass(frozen=True)
class AndroidToolPaths:
    sdk_root: Path | None = None
    adb: Path | None = None
    emulator: Path | None = None
    avdmanager: Path | None = None
    sdkmanager: Path | None = None
    java_home: Path | None = None
    java: Path | None = None
    openssl: Path | None = None

    def as_dict(self) -> dict[str, str | None]:
        return {
            "sdk_root": str(self.sdk_root) if self.sdk_root else None,
            "adb": str(self.adb) if self.adb else None,
            "emulator": str(self.emulator) if self.emulator else None,
            "avdmanager": str(self.avdmanager) if self.avdmanager else None,
            "sdkmanager": str(self.sdkmanager) if self.sdkmanager else None,
            "java_home": str(self.java_home) if self.java_home else None,
            "java": str(self.java) if self.java else None,
            "openssl": str(self.openssl) if self.openssl else None,
        }


def _find_exe(name: str, search_dirs: list[Path]) -> Path | None:
    exe_names = [f"{name}.exe", name] if os.name == "nt" else [name]
    for directory in search_dirs:
        if not directory or not directory.is_dir():
            continue
        for exe in exe_names:
            candidate = directory / exe
            if candidate.is_file():
                return candidate
    for exe in exe_names:
        found = shutil.which(exe)
        if found:
            return Path(found)
    return None


def discover_workspace_binaries(workspace_root: Path | None = None) -> BinaryPaths:
    """Discover compiled Rust binaries across CARGO_TARGET_DIR, target/{release,debug}, and PATH."""
    root = (workspace_root or default_workspace_root()).resolve()
    probe_root = root / "tests" / "e2e" / "probe-rs"

    search_dirs: list[Path] = []
    cargo_target_dir = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target_dir:
        ctd = Path(cargo_target_dir)
        search_dirs.extend([ctd / "release", ctd / "debug"])
    search_dirs.extend(
        [
            root / "target" / "release",
            root / "target" / "debug",
        ]
    )

    probe_dirs = [
        probe_root / "target" / "release",
        probe_root / "target" / "debug",
    ]
    if cargo_target_dir:
        ctd = Path(cargo_target_dir)
        probe_dirs.extend([ctd / "release", ctd / "debug"])

    return BinaryPaths(
        relay_server=_find_exe("relay-server", search_dirs),
        sim_net=_find_exe("sim-net", search_dirs),
        host_daemon=_find_exe("host-daemon", search_dirs),
        host_cli=_find_exe("host-cli", search_dirs),
        host_tray=_find_exe("host-tray", search_dirs),
        probe_rs=_find_exe("probe-rs", probe_dirs),
    )


def discover_android_tools() -> AndroidToolPaths:
    """Discover Android SDK, ADB, Emulator, Java JBR, and OpenSSL using env vars + Windows fallbacks."""
    sdk_candidates: list[Path] = []
    for env_key in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        val = os.environ.get(env_key)
        if val:
            sdk_candidates.append(Path(val))
    local_app_data = os.environ.get("LOCALAPPDATA")
    if local_app_data:
        sdk_candidates.append(Path(local_app_data) / "Android" / "Sdk")
    sdk_candidates.extend(
        [
            Path.home() / "AppData" / "Local" / "Android" / "Sdk",
            Path(r"C:\Android\Sdk"),
        ]
    )

    sdk_root: Path | None = None
    for cand in sdk_candidates:
        if cand.is_dir():
            sdk_root = cand
            break

    adb_dirs = [sdk_root / "platform-tools"] if sdk_root else []
    emu_dirs = [sdk_root / "emulator"] if sdk_root else []
    cmd_dirs = [sdk_root / "cmdline-tools" / "latest" / "bin"] if sdk_root else []

    adb = _find_exe("adb", adb_dirs)
    emulator = _find_exe("emulator", emu_dirs)

    avdmanager: Path | None = None
    sdkmanager: Path | None = None
    for d in cmd_dirs:
        if d.is_dir():
            for name in ("avdmanager.bat", "avdmanager"):
                if (d / name).is_file():
                    avdmanager = d / name
                    break
            for name in ("sdkmanager.bat", "sdkmanager"):
                if (d / name).is_file():
                    sdkmanager = d / name
                    break
    if avdmanager is None:
        w = shutil.which("avdmanager") or shutil.which("avdmanager.bat")
        avdmanager = Path(w) if w else None
    if sdkmanager is None:
        w = shutil.which("sdkmanager") or shutil.which("sdkmanager.bat")
        sdkmanager = Path(w) if w else None

    java_candidates: list[Path] = []
    if os.environ.get("JAVA_HOME"):
        java_candidates.append(Path(os.environ["JAVA_HOME"]))
    java_candidates.extend(
        [
            Path(r"D:\Program Files\Android\Android Studio\jbr"),
            Path(r"C:\Program Files\Android\Android Studio\jbr"),
        ]
    )
    java_home: Path | None = None
    for jc in java_candidates:
        if (jc / "bin" / ("java.exe" if os.name == "nt" else "java")).is_file():
            java_home = jc
            break
    java_bin = _find_exe("java", [java_home / "bin"] if java_home else [])

    openssl_dirs = [
        Path(r"D:\Program Files\Git\usr\bin"),
        Path(r"C:\Program Files\Git\usr\bin"),
    ]
    openssl_bin = _find_exe("openssl", openssl_dirs)

    return AndroidToolPaths(
        sdk_root=sdk_root,
        adb=adb,
        emulator=emulator,
        avdmanager=avdmanager,
        sdkmanager=sdkmanager,
        java_home=java_home,
        java=java_bin,
        openssl=openssl_bin,
    )


@dataclass
class E2EConfig:
    """Runtime configuration passed to E2E tests and client wrappers."""

    workspace_root: Path = field(default_factory=default_workspace_root)
    e2e_root: Path = field(default_factory=default_e2e_root)
    suites_dir: Path | None = None
    mode: RunMode = "self-test"
    timeout_s: float = 30.0
    quic_fallback_ms: int = 500
    reconnect_wait_s: float = 5.0
    avd_name: str = "rd_test"
    artifacts_dir: Path | None = None
    relay_wss_port: int = 0
    relay_quic_port: int = 0
    relay_admin_port: int = 0
    sim_net_a_port: int = 0
    sim_net_b_port: int = 0
    sim_net_ctrl_port: int = 0
    host_ipc_port: int = 0
    binaries: BinaryPaths = field(init=False)
    android: AndroidToolPaths = field(init=False)
    extra: dict[str, object] = field(default_factory=dict)

    def __post_init__(self) -> None:
        self.workspace_root = Path(self.workspace_root).resolve()
        self.e2e_root = Path(self.e2e_root).resolve()
        if self.suites_dir is None:
            self.suites_dir = self.e2e_root / "suites"
        else:
            self.suites_dir = Path(self.suites_dir).resolve()
        if self.artifacts_dir is None:
            self.artifacts_dir = self.e2e_root / ".artifacts"
        else:
            self.artifacts_dir = Path(self.artifacts_dir).resolve()
        self.artifacts_dir.mkdir(parents=True, exist_ok=True)
        self.binaries = discover_workspace_binaries(self.workspace_root)
        self.android = discover_android_tools()
        self.ensure_ports_allocated()

    def ensure_ports_allocated(self) -> None:
        port_fields = (
            "relay_wss_port",
            "relay_quic_port",
            "relay_admin_port",
            "sim_net_a_port",
            "sim_net_b_port",
            "sim_net_ctrl_port",
            "host_ipc_port",
        )
        missing = [f for f in port_fields if getattr(self, f) <= 0]
        if missing:
            allocated = allocate_free_ports(len(missing))
            for field_name, port in zip(missing, allocated):
                setattr(self, field_name, port)
