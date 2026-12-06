"""Managed subprocess spawning, readiness probing, log capture, and process-tree teardown."""

from __future__ import annotations

import atexit
import os
import re
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Mapping, Sequence

import psutil


@dataclass
class ManagedProcess:
    """Handle to a managed subprocess with ring-buffered stdout/stderr logs."""

    name: str
    command: list[str]
    popen: subprocess.Popen[str]
    log_path: Path | None = None
    stdout_lines: deque[str] = field(default_factory=lambda: deque(maxlen=2000))
    stderr_lines: deque[str] = field(default_factory=lambda: deque(maxlen=2000))
    _threads: list[threading.Thread] = field(default_factory=list)
    _lock: threading.Lock = field(default_factory=threading.Lock)

    @property
    def pid(self) -> int:
        return self.popen.pid

    def poll(self) -> int | None:
        return self.popen.poll()

    def is_running(self) -> bool:
        return self.popen.poll() is None

    def combined_output(self) -> str:
        with self._lock:
            return "\n".join([*self.stdout_lines, *self.stderr_lines])


class ProcessManager:
    """Spawns subprocesses in isolated process groups and guarantees tree teardown."""

    def __init__(self, log_dir: Path | None = None) -> None:
        self.log_dir = Path(log_dir) if log_dir else None
        if self.log_dir:
            self.log_dir.mkdir(parents=True, exist_ok=True)
        self._processes: list[ManagedProcess] = []
        self._closed = False
        atexit.register(self.teardown_all)

    def __enter__(self) -> ProcessManager:
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.teardown_all()

    def spawn(
        self,
        name: str,
        command: Sequence[str | os.PathLike[str]],
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> ManagedProcess:
        cmd_list = [str(c) for c in command]
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)

        creationflags = 0
        if os.name == "nt":
            creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)

        popen = subprocess.Popen(
            cmd_list,
            cwd=str(cwd) if cwd else None,
            env=merged_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            creationflags=creationflags,
        )

        log_path = (self.log_dir / f"{name}_{popen.pid}.log") if self.log_dir else None
        mp = ManagedProcess(name=name, command=cmd_list, popen=popen, log_path=log_path)

        def _pump(stream: object, target: deque[str], label: str) -> None:
            if stream is None:
                return
            try:
                for line in iter(stream.readline, ""):  # type: ignore[attr-defined]
                    stripped = line.rstrip("\r\n")
                    with mp._lock:
                        target.append(stripped)
                        if log_path is not None:
                            with log_path.open("a", encoding="utf-8") as fh:
                                fh.write(f"[{label}] {stripped}\n")
            except Exception:
                pass
            finally:
                try:
                    stream.close()  # type: ignore[attr-defined]
                except Exception:
                    pass

        t_out = threading.Thread(target=_pump, args=(popen.stdout, mp.stdout_lines, "OUT"), daemon=True)
        t_err = threading.Thread(target=_pump, args=(popen.stderr, mp.stderr_lines, "ERR"), daemon=True)
        t_out.start()
        t_err.start()
        mp._threads = [t_out, t_err]

        self._processes.append(mp)
        return mp

    def wait_for_port(
        self,
        host: str,
        port: int,
        timeout_s: float = 10.0,
        proc: ManagedProcess | None = None,
    ) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if proc is not None and not proc.is_running():
                raise RuntimeError(
                    f"Process {proc.name} exited early ({proc.poll()}) while waiting for {host}:{port}.\n"
                    f"Logs:\n{proc.combined_output()}"
                )
            try:
                with socket.create_connection((host, port), timeout=0.25):
                    return
            except OSError:
                time.sleep(0.05)
        raise TimeoutError(f"Timed out after {timeout_s}s waiting for TCP {host}:{port}")

    def wait_for_http_ok(
        self,
        url: str,
        timeout_s: float = 10.0,
        proc: ManagedProcess | None = None,
    ) -> str:
        deadline = time.monotonic() + timeout_s
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            if proc is not None and not proc.is_running():
                raise RuntimeError(
                    f"Process {proc.name} exited early ({proc.poll()}) while polling {url}.\n"
                    f"Logs:\n{proc.combined_output()}"
                )
            try:
                with urllib.request.urlopen(url, timeout=0.5) as resp:
                    if 200 <= resp.status < 300:
                        return resp.read().decode("utf-8", errors="replace")
            except (urllib.error.URLError, OSError) as exc:
                last_err = exc
            time.sleep(0.05)
        raise TimeoutError(f"Timed out after {timeout_s}s waiting for HTTP {url}: {last_err}")

    def wait_for_log_pattern(
        self,
        proc: ManagedProcess,
        pattern: str | re.Pattern[str],
        timeout_s: float = 10.0,
    ) -> re.Match[str]:
        compiled = re.compile(pattern) if isinstance(pattern, str) else pattern
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            output = proc.combined_output()
            m = compiled.search(output)
            if m:
                return m
            if not proc.is_running():
                # Give reader threads a brief moment to flush remaining lines
                time.sleep(0.05)
                output = proc.combined_output()
                m = compiled.search(output)
                if m:
                    return m
                raise RuntimeError(
                    f"Process {proc.name} exited ({proc.poll()}) before pattern {compiled.pattern!r} matched.\n"
                    f"Logs:\n{output}"
                )
            time.sleep(0.05)
        raise TimeoutError(
            f"Timed out after {timeout_s}s waiting for pattern {compiled.pattern!r} in {proc.name}"
        )

    def terminate(self, proc: ManagedProcess, grace_s: float = 3.0) -> int | None:
        if proc.poll() is not None:
            return proc.poll()

        try:
            parent = psutil.Process(proc.pid)
            children = parent.children(recursive=True)
            for child in children:
                try:
                    child.terminate()
                except psutil.Error:
                    pass
            parent.terminate()
            _, alive = psutil.wait_procs([*children, parent], timeout=grace_s)
            for p in alive:
                try:
                    p.kill()
                except psutil.Error:
                    pass
            psutil.wait_procs(alive, timeout=1.0)
        except psutil.NoSuchProcess:
            pass
        except Exception:
            if os.name == "nt":
                subprocess.run(
                    ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
            else:
                proc.popen.kill()

        try:
            proc.popen.wait(timeout=1.0)
        except Exception:
            pass
        for t in proc._threads:
            t.join(timeout=0.5)
        return proc.poll()

    def teardown_all(self) -> None:
        if self._closed:
            return
        self._closed = True
        for proc in reversed(self._processes):
            try:
                self.terminate(proc)
            except Exception:
                pass
        self._processes.clear()
