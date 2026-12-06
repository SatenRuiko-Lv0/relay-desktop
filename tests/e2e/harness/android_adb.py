"""Opaque-box Android Emulator (10.0.2.2) + ADB + UIAutomator + Pillow verification driver."""

from __future__ import annotations

import io
import os
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from PIL import Image
import psutil

from .config import E2EConfig


class AndroidInfraError(RuntimeError):
    """Raised in `live` mode when ADB, emulator, or AVD prerequisites are absent."""


@dataclass
class AdbResult:
    returncode: int
    stdout: str
    stderr: str


_NON_DEVICE_ADB_CMDS = {"devices", "start-server", "kill-server", "version", "help"}


class AndroidAdbDriver:
    """Wraps `adb.exe`, `emulator.exe`, UIAutomator, dumpsys, and screencap checks."""

    def __init__(self, config: E2EConfig, serial: str | None = None) -> None:
        self.config = config
        self.serial = serial
        self._emulator_proc: subprocess.Popen[str] | None = None
        self._booted_by_driver: bool = False
        self._installed_apks: dict[tuple[str | None, str], tuple[int, int]] = {}

    def _adb_env(self) -> dict[str, str]:
        env = os.environ.copy()
        if self.config.android.sdk_root:
            env.setdefault("ANDROID_HOME", str(self.config.android.sdk_root))
            env.setdefault("ANDROID_SDK_ROOT", str(self.config.android.sdk_root))
        if self.config.android.java_home:
            env.setdefault("JAVA_HOME", str(self.config.android.java_home))
        avd_name = self.config.avd_name
        home_avd_dir = Path.home() / ".android" / "avd"
        home_ini = home_avd_dir / f"{avd_name}.ini"
        if home_ini.is_file():
            cur_avd_dir_str = env.get("ANDROID_AVD_HOME")
            cur_ini = Path(cur_avd_dir_str) / f"{avd_name}.ini" if cur_avd_dir_str else None
            use_home = cur_ini is None or not cur_ini.is_file()
            if not use_home and cur_ini is not None:
                ini_txt = cur_ini.read_text(encoding="utf-8", errors="ignore")
                if "target=android-0" in ini_txt:
                    use_home = True
            if use_home and "target=android-0" not in home_ini.read_text(encoding="utf-8", errors="ignore"):
                env["ANDROID_AVD_HOME"] = str(home_avd_dir)
        return env

    def resolve_avd_serial(self, avd_name: str | None = None) -> str | None:
        """Find attached `emulator-*` serial matching `avd_name` (never touches MuMu/non-emulator devices)."""
        if self.config.mode == "self-test":
            self.serial = "emulator-5554"
            return self.serial
        if self.config.android.adb is None:
            raise AndroidInfraError("adb.exe not found in ANDROID_HOME or Windows SDK fallback")
        target = avd_name or self.config.avd_name
        if self.serial and self.serial.startswith("emulator-"):
            try:
                probe = subprocess.run(
                    [str(self.config.android.adb), "-s", self.serial, "emu", "avd", "name"],
                    capture_output=True,
                    text=True,
                    env=self._adb_env(),
                    timeout=10.0,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                probe = None
            if probe is not None and probe.returncode == 0:
                lines = [ln.strip() for ln in probe.stdout.splitlines() if ln.strip()]
                if lines and lines[0] == target:
                    return self.serial
        try:
            proc = subprocess.run(
                [str(self.config.android.adb), "devices"],
                capture_output=True,
                text=True,
                env=self._adb_env(),
                timeout=10.0,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return None
        for line in proc.stdout.splitlines()[1:]:
            line = line.strip()
            if not line or "\tdevice" not in line:
                continue
            dev = line.split("\t")[0].strip()
            if not dev.startswith("emulator-"):
                continue
            try:
                name_proc = subprocess.run(
                    [str(self.config.android.adb), "-s", dev, "emu", "avd", "name"],
                    capture_output=True,
                    text=True,
                    env=self._adb_env(),
                    timeout=10.0,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                continue
            if name_proc.returncode != 0:
                continue
            lines = [ln.strip() for ln in name_proc.stdout.splitlines() if ln.strip()]
            if lines and lines[0] == target:
                self.serial = dev
                return dev
        return None

    def _adb_cmd(self, args: list[str]) -> list[str]:
        if self.config.android.adb is None:
            raise AndroidInfraError("adb.exe not found in ANDROID_HOME or Windows SDK fallback")
        base = [str(self.config.android.adb)]
        is_device_cmd = bool(args) and args[0] not in _NON_DEVICE_ADB_CMDS
        if is_device_cmd:
            if self.config.mode == "live":
                if not self.serial:
                    self.resolve_avd_serial()
                if not self.serial:
                    raise AndroidInfraError(
                        f"No attached ADB emulator matched AVD {self.config.avd_name!r}; refusing bare adb command"
                    )
            if self.serial:
                base.extend(["-s", self.serial])
        base.extend(args)
        return base

    def run_adb(self, args: list[str], timeout_s: float = 20.0) -> AdbResult:
        if self.config.mode == "self-test":
            return AdbResult(returncode=0, stdout=f"self-test-adb: {' '.join(args)}", stderr="")
        proc = subprocess.run(
            self._adb_cmd(args),
            capture_output=True,
            text=True,
            env=self._adb_env(),
            timeout=timeout_s,
            check=False,
        )
        return AdbResult(proc.returncode, proc.stdout, proc.stderr)

    def list_devices(self) -> list[str]:
        if self.config.mode == "self-test":
            return ["emulator-5554 (self-test)"]
        res = self.run_adb(["devices"])
        devices: list[str] = []
        for line in res.stdout.splitlines()[1:]:
            line = line.strip()
            if line and "\tdevice" in line:
                devices.append(line.split("\t")[0])
        return devices

    def list_avds(self) -> list[str]:
        if self.config.android.emulator is None:
            return []
        proc = subprocess.run(
            [str(self.config.android.emulator), "-list-avds"],
            capture_output=True,
            text=True,
            env=self._adb_env(),
            timeout=10.0,
            check=False,
        )
        return [line.strip() for line in proc.stdout.splitlines() if line.strip()]

    def is_device_ready(self, *, attempts: int = 3, retry_sleep_s: float = 0.5) -> bool:
        if self.config.mode == "self-test":
            return True
        total = max(1, attempts)
        for idx in range(total):
            if not self.serial and self.resolve_avd_serial() is None:
                if idx + 1 < total:
                    time.sleep(retry_sleep_s)
                continue
            try:
                res = self.run_adb(["shell", "getprop", "sys.boot_completed"], timeout_s=10.0)
            except (subprocess.TimeoutExpired, AndroidInfraError):
                res = None
            if res is not None and res.returncode == 0 and res.stdout.strip() == "1":
                return True
            if idx + 1 < total:
                time.sleep(retry_sleep_s)
        return False

    def ensure_avd_ready(self, timeout_s: float = 90.0) -> str:
        """Ensure AVD `config.avd_name` is attached, booted, and targeted via `-s <serial>`."""
        if self.config.mode == "self-test":
            self.serial = "emulator-5554"
            return self.serial
        if (
            self.serial
            and (
                not self._booted_by_driver
                or (self._emulator_proc is not None and self._emulator_proc.poll() is None)
            )
            and self.is_device_ready()
        ):
            return self.serial
        target_avd = self.config.avd_name
        deadline = time.monotonic() + timeout_s
        serial = self.resolve_avd_serial(target_avd)
        if serial is None and self._emulator_proc is not None and self._emulator_proc.poll() is None:
            for _ in range(3):
                if (
                    self.serial
                    and self.serial.startswith("emulator-")
                    and self.config.android.adb is not None
                ):
                    try:
                        subprocess.run(
                            [str(self.config.android.adb), "-s", self.serial, "wait-for-device"],
                            capture_output=True,
                            text=True,
                            env=self._adb_env(),
                            timeout=5.0,
                            check=False,
                        )
                    except subprocess.TimeoutExpired:
                        pass
                serial = self.resolve_avd_serial(target_avd)
                if serial is not None:
                    break
                time.sleep(0.5)
        if serial is None:
            if self._booted_by_driver or self._emulator_proc is not None:
                self.teardown_emulator()
            if self.config.android.emulator is None:
                raise AndroidInfraError("emulator.exe not found in Android SDK")
            avds = self.list_avds()
            if target_avd not in avds:
                raise AndroidInfraError(f"AVD {target_avd!r} not found (available: {avds})")
            creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if os.name == "nt" else 0
            self._emulator_proc = subprocess.Popen(
                [
                    str(self.config.android.emulator),
                    "-avd",
                    target_avd,
                    "-no-window",
                    "-no-audio",
                    "-no-boot-anim",
                    "-no-snapshot-load",
                    "-no-snapshot-save",
                    "-gpu",
                    "swiftshader_indirect",
                ],
                env=self._adb_env(),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                stdin=subprocess.DEVNULL,
                text=True,
                creationflags=creationflags,
            )
            self._booted_by_driver = True
            while time.monotonic() < deadline:
                if self._emulator_proc.poll() is not None:
                    rc = self._emulator_proc.returncode
                    self.teardown_emulator()
                    raise AndroidInfraError(
                        f"emulator.exe exited early ({rc}) while booting AVD {target_avd!r}"
                    )
                serial = self.resolve_avd_serial(target_avd)
                if serial is not None:
                    break
                time.sleep(1.0)
            if serial is None:
                self.teardown_emulator()
                raise AndroidInfraError(
                    f"Timed out after {timeout_s}s waiting for AVD {target_avd!r} ADB attachment"
                )

        remaining = max(5.0, deadline - time.monotonic())
        if not self.wait_until_booted(timeout_s=remaining):
            if self._booted_by_driver:
                self.teardown_emulator()
            raise AndroidInfraError(
                f"AVD {target_avd!r} ({serial}) did not reach sys.boot_completed=1 within {timeout_s}s"
            )
        pm_deadline = min(deadline + 15.0, time.monotonic() + 15.0)
        while time.monotonic() < pm_deadline:
            pm_res = self.run_adb(["shell", "pm", "path", "android"], timeout_s=10.0)
            if pm_res.returncode == 0 and "package:" in pm_res.stdout:
                break
            time.sleep(0.5)
        return serial

    def teardown_emulator(self) -> None:
        """Kill the driver-booted AVD emulator cleanly without touching unrelated devices."""
        if not self._booted_by_driver and self._emulator_proc is None:
            return
        if self.serial and self.config.android.adb is not None:
            try:
                subprocess.run(
                    [str(self.config.android.adb), "-s", self.serial, "emu", "kill"],
                    capture_output=True,
                    text=True,
                    env=self._adb_env(),
                    timeout=10.0,
                    check=False,
                )
            except Exception:
                pass
        proc = self._emulator_proc
        if proc is not None and proc.poll() is None:
            try:
                parent = psutil.Process(proc.pid)
                children = parent.children(recursive=True)
                _, alive = psutil.wait_procs([*children, parent], timeout=8.0)
                for p in alive:
                    try:
                        p.terminate()
                    except psutil.Error:
                        pass
                _, still_alive = psutil.wait_procs(alive, timeout=3.0)
                for p in still_alive:
                    try:
                        p.kill()
                    except psutil.Error:
                        pass
            except psutil.NoSuchProcess:
                pass
            except Exception:
                try:
                    proc.terminate()
                    proc.wait(timeout=3.0)
                except Exception:
                    try:
                        proc.kill()
                    except Exception:
                        pass
        self._emulator_proc = None
        self._booted_by_driver = False
        self.serial = None
        self._installed_apks.clear()

    def install_apk(self, apk_path: Path) -> AdbResult:
        if self.config.mode == "self-test":
            return AdbResult(0, "Success (self-test)", "")
        if not apk_path.is_file():
            raise FileNotFoundError(f"APK not found: {apk_path}")
        st = apk_path.stat()
        key = (self.serial, str(apk_path.resolve()))
        sig = (st.st_mtime_ns, st.st_size)
        if self._installed_apks.get(key) == sig:
            return AdbResult(0, "Success (already installed)", "")
        res = self.run_adb(["install", "-r", "-g", str(apk_path)], timeout_s=60.0)
        if res.returncode == 0:
            self._installed_apks[key] = sig
        return res

    def launch_app(self, component: str, deep_link_uri: str | None = None) -> AdbResult:
        if deep_link_uri:
            return self.run_adb(
                [
                    "shell",
                    "am",
                    "start",
                    "-a",
                    "android.intent.action.VIEW",
                    "-d",
                    deep_link_uri,
                    component,
                ]
            )
        return self.run_adb(["shell", "am", "start", "-n", component])

    def tap(self, x: int, y: int) -> AdbResult:
        return self.run_adb(["shell", "input", "tap", str(x), str(y)])

    def swipe(self, x1: int, y1: int, x2: int, y2: int, duration_ms: int = 200) -> AdbResult:
        return self.run_adb(
            ["shell", "input", "swipe", str(x1), str(y1), str(x2), str(y2), str(duration_ms)]
        )

    def keyevent(self, keycode: int | str) -> AdbResult:
        return self.run_adb(["shell", "input", "keyevent", str(keycode)])

    def input_text(self, text: str) -> AdbResult:
        return self.run_adb(["shell", "input", "text", text])

    def dump_ui_xml(self) -> str:
        if self.config.mode == "self-test":
            return (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<hierarchy rotation="0">'
                '<node text="Connected" class="android.widget.TextView" />'
                '<node content-desc="RemoteSurfaceView" class="android.view.SurfaceView" />'
                '<node content-desc="LocalCursorOverlay" class="android.view.View" />'
                '<node content-desc="FloatingOrb" class="android.view.View" />'
                "</hierarchy>"
            )
        res = self.run_adb(["exec-out", "uiautomator", "dump", "/dev/tty"], timeout_s=15.0)
        raw = res.stdout or ""
        end_tag = "</hierarchy>"
        end_idx = raw.rfind(end_tag)
        if end_idx == -1:
            raise AndroidInfraError(
                f"uiautomator dump missing </hierarchy> (rc={res.returncode}): "
                f"stdout={raw[:200]!r} stderr={(res.stderr or '')[:200]!r}"
            )
        start_idx = raw.find("<?xml")
        if start_idx == -1:
            start_idx = raw.find("<hierarchy")
        if start_idx == -1 or start_idx > end_idx:
            raise AndroidInfraError(
                f"uiautomator dump missing XML root start (rc={res.returncode}): stdout={raw[:200]!r}"
            )
        return raw[start_idx : end_idx + len(end_tag)]

    def screencap_image(self) -> Image.Image:
        if self.config.mode == "self-test":
            # Synthetic multi-color bar frame verifying Pillow check
            img = Image.new("RGB", (64, 32))
            for x in range(64):
                color = (220, 40, 40) if x < 21 else ((40, 220, 40) if x < 42 else (40, 40, 220))
                for y in range(32):
                    img.putpixel((x, y), color)
            return img
        proc = subprocess.run(
            self._adb_cmd(["exec-out", "screencap", "-p"]),
            capture_output=True,
            env=self._adb_env(),
            timeout=15.0,
            check=True,
        )
        return Image.open(io.BytesIO(proc.stdout))

    def verify_non_black_frame(self, min_unique_colors: int = 3) -> dict[str, Any]:
        img = self.screencap_image().convert("RGB")
        extrema = img.getextrema()
        colors = img.getcolors(maxcolors=256)
        non_black = any(hi > 10 for _, hi in extrema)
        unique_count = len(colors) if colors is not None else 256
        return {
            "width": img.width,
            "height": img.height,
            "non_black": non_black,
            "unique_colors": unique_count,
            "passed": non_black and unique_count >= min_unique_colors,
        }

    def dumpsys_mediacodec_active(self) -> bool:
        if self.config.mode == "self-test":
            return True
        for svc in ("media.codec", "media.resource_manager"):
            try:
                res = self.run_adb(["shell", "dumpsys", svc], timeout_s=5.0)
            except subprocess.TimeoutExpired:
                continue
            text = res.stdout.lower()
            if any(tok in text for tok in ("avc", "h264", "c2.", "omx.")):
                return True
        return False

    def emulator_host_loopback(self) -> str:
        """Return Android Emulator host-loopback IP (`10.0.2.2`)."""
        return "10.0.2.2"

    def wait_until_booted(self, timeout_s: float = 60.0) -> bool:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if self.is_device_ready(attempts=1):
                return True
            time.sleep(1.0)
        return False
