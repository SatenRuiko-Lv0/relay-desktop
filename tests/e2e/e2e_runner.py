#!/usr/bin/env python3
"""Unified CLI runner for the opaque-box 4-tier E2E test suite."""

from __future__ import annotations

import argparse
import importlib.util
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

E2E_DIR = Path(__file__).resolve().parent
if str(E2E_DIR) not in sys.path:
    sys.path.insert(0, str(E2E_DIR))

from harness.android_adb import AndroidAdbDriver  # noqa: E402
from harness.config import E2EConfig  # noqa: E402
from harness.host_client import HostClient  # noqa: E402
from harness.mock_target import LoopbackMockTarget  # noqa: E402
from harness.process_mgr import ProcessManager  # noqa: E402
from harness.registry import RunSummary, TestRegistry, write_reports  # noqa: E402
from harness.relay_client import RelayClient  # noqa: E402
from harness.sim_net_client import SimNetClient  # noqa: E402


@dataclass
class E2ERunContext:
    """Shared context injected into each TestCase `run_fn(ctx)`."""

    config: E2EConfig
    process_mgr: ProcessManager
    mock_target: LoopbackMockTarget | None
    sim_net: SimNetClient
    relay: RelayClient
    host: HostClient
    android: AndroidAdbDriver


def build_probe_rs(e2e_dir: Path) -> int:
    manifest = e2e_dir / "probe-rs" / "Cargo.toml"
    print(f"[build-probe] Building {manifest} ...")
    proc = subprocess.run(
        ["cargo", "build", "--manifest-path", str(manifest)],
        check=False,
    )
    return proc.returncode


def print_env_probe(cfg: E2EConfig) -> None:
    print("=== E2E Infrastructure Environment Probe ===")
    print(f"Workspace root : {cfg.workspace_root}")
    print(f"Python         : {sys.version.split()[0]} ({sys.executable})")
    bins = cfg.binaries.as_dict()
    print("Binaries:")
    for name, val in bins.items():
        status = val if val else "NOT BUILT (ok for self-test; required for live)"
        print(f"  - {name:12s}: {status}")
    and_tools = cfg.android.as_dict()
    print("Android & TLS Tools:")
    for name, val in and_tools.items():
        status = val if val else "MISSING"
        print(f"  - {name:12s}: {status}")


def run_infra_check(cfg: E2EConfig, verbose: bool = False) -> int:
    print_env_probe(cfg)
    check_file = E2E_DIR / "tests_infra_check.py"
    if not check_file.is_file():
        print(f"[ERROR] Missing {check_file}", file=sys.stderr)
        return 1
    spec = importlib.util.spec_from_file_location("tests_infra_check", check_file)
    if spec is None or spec.loader is None:
        print(f"[ERROR] Could not load {check_file}", file=sys.stderr)
        return 1
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return int(mod.run_all_checks(cfg, verbose=verbose))


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="e2e_runner.py",
        description="Opaque-box 4-tier E2E test runner for the P2P remote desktop system.",
    )
    parser.add_argument(
        "--tier",
        choices=["1", "2", "3", "4", "all"],
        default="all",
        help="Select test tier to list/run (default: all)",
    )
    parser.add_argument("--list", action="store_true", help="List matching test cases and exit")
    parser.add_argument("--filter", default=None, help="Glob, substring, or regex filter on ID/name/feature")
    parser.add_argument("--dry-run", action="store_true", help="Validate discovery and metadata without executing tests")
    parser.add_argument(
        "--mode",
        choices=["self-test", "live"],
        default="self-test",
        help="Execution mode: self-test (loopback mock_target) or live (real binaries + emulator)",
    )
    parser.add_argument("--report", type=Path, default=None, help="Path (dir or .json/.md) to write test reports")
    parser.add_argument("--timeout", type=float, default=30.0, help="Per-test soft timeout in seconds")
    parser.add_argument("--infra-check", action="store_true", help="Probe environment and run harness self-checks")
    parser.add_argument("--build-probe", action="store_true", help="Build standalone tests/e2e/probe-rs crate")
    parser.add_argument("--suites-dir", type=Path, default=None, help="Override suites directory")
    parser.add_argument("--verbose", action="store_true", help="Verbose output")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.build_probe:
        rc = build_probe_rs(E2E_DIR)
        if rc != 0:
            return rc

    cfg = E2EConfig(
        mode=args.mode,
        timeout_s=args.timeout,
        suites_dir=args.suites_dir or (E2E_DIR / "suites"),
    )

    if args.infra_check:
        return run_infra_check(cfg, verbose=args.verbose)

    registry = TestRegistry()
    assert cfg.suites_dir is not None
    registry.discover_suites(cfg.suites_dir)

    tier_arg: int | str | None = None if args.tier == "all" else int(args.tier)
    selected = registry.filter_cases(tier=tier_arg, pattern=args.filter)
    coverage = registry.coverage_summary(registry.all_cases())

    if args.list:
        print(f"Discovered {len(selected)} test(s) (total registered: {len(registry.all_cases())}):")
        for tc in selected:
            feats = ",".join(f"F{f}" for f in tc.feature_ids)
            live_tag = " [LIVE]" if tc.requires_live else ""
            print(f"  - {tc.id} [T{tc.tier}] [{feats}]{live_tag}: {tc.name}")
        return 0

    if args.dry_run:
        print(
            f"[dry-run] Selected {len(selected)} test(s) across tier={args.tier} "
            f"(mode={args.mode}, filter={args.filter!r})"
        )
        results = registry.run_cases(selected, ctx=None, dry_run=True)
        if args.report:
            jpath, mpath = write_reports(results, args.report, coverage, args.mode)
            print(f"[dry-run] Wrote reports: {jpath}, {mpath}")
        return 0

    if not selected:
        print(
            f"[ERROR] No tests matched tier={args.tier}, filter={args.filter!r} "
            f"under {cfg.suites_dir}.",
            file=sys.stderr,
        )
        return 1

    if args.mode == "live":
        missing: list[str] = []
        if cfg.binaries.relay_server is None:
            missing.append("relay-server")
        if cfg.binaries.sim_net is None:
            missing.append("sim-net")
        if cfg.binaries.host_daemon is None:
            missing.append("host-daemon")
        if cfg.binaries.probe_rs is None:
            missing.append("probe-rs")
        if cfg.binaries.host_tray is None:
            missing.append("host-tray")
        if missing:
            print(
                f"[ERROR] --mode live requires compiled workspace binaries not found: {', '.join(missing)}",
                file=sys.stderr,
            )
            return 2

    mock_target: LoopbackMockTarget | None = None
    android_driver: AndroidAdbDriver | None = None
    with ProcessManager(log_dir=cfg.artifacts_dir / "logs") as pm:
        try:
            LoopbackMockTarget.set_live_mode_guard(args.mode == "live")
            if args.mode == "self-test":
                mock_target = LoopbackMockTarget().start()
            android_driver = AndroidAdbDriver(cfg)
            needs_android_avd = args.mode == "live" and any(
                "android" in c.tags
                or (
                    "no_android_avd" not in c.tags
                    and any(fid in (28, 29, 30, 31) for fid in c.feature_ids)
                )
                for c in selected
            )
            if needs_android_avd:
                android_driver.ensure_avd_ready(timeout_s=90.0)
            ctx = E2ERunContext(
                config=cfg,
                process_mgr=pm,
                mock_target=mock_target,
                sim_net=SimNetClient(cfg, mock_target=mock_target),
                relay=RelayClient(cfg, mock_target=mock_target),
                host=HostClient(cfg, mock_target=mock_target),
                android=android_driver,
            )
            results = registry.run_cases(
                selected, ctx=ctx, dry_run=False, timeout_s=args.timeout, mode=args.mode
            )
        finally:
            if args.mode == "live" and android_driver is not None:
                try:
                    android_driver.teardown_emulator()
                except Exception:
                    pass
            LoopbackMockTarget.set_live_mode_guard(False)
            if mock_target is not None:
                mock_target.stop()

    summary = RunSummary.from_results(results)
    for r in results:
        if args.verbose or r.status == "failed":
            print(f"[{r.status.upper()}] {r.id} ({r.duration_s:.3f}s): {r.message}")
            if r.traceback and args.verbose:
                print(r.traceback)

    print(
        f"Summary: {summary.passed}/{summary.total} passed, {summary.failed} failed, "
        f"{summary.skipped} skipped (mode={args.mode})"
    )
    if args.report:
        jpath, mpath = write_reports(results, args.report, coverage, args.mode)
        print(f"Wrote reports: {jpath}, {mpath}")

    return 0 if (summary.failed == 0 and (summary.passed > 0 or summary.skipped > 0)) else 1


if __name__ == "__main__":
    raise SystemExit(main())
