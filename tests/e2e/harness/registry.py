"""Test case registry, suite discovery, 31-feature coverage accounting, and reporting."""

from __future__ import annotations

import fnmatch
import importlib.util
import json
import re
import sys
import time
import traceback
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

FEATURE_CATALOG: dict[int, str] = {
    1: "Wire Frame Header Codec",
    2: "Relay Handshake Codec",
    3: "Media Payload Codecs",
    4: "Control Payload Codecs",
    5: "Input & Sync Payloads",
    6: "Ephemeral Key Exchange & HKDF",
    7: "AEAD Framing & Replay Protection",
    8: "VPS Init & Onboarding CLI",
    9: "First-Time Pairing & Trust Binding",
    10: "relay_token Validation & Rotation",
    11: "Trusted Device List & Revocation",
    12: "Zero-Trust Dual-Channel Bridging",
    13: "Pluggable Transport Trait",
    14: "WssTransport (Dual WS)",
    15: "QuicTransport",
    16: "LanTransport & Discovery Probe",
    17: "AutoTransport & Modes",
    18: "core-client Session & Reconnect",
    19: "core-client-ffi (UniFFI)",
    20: "sim-net Multi-Node Weak-Net Proxy",
    21: "Decoupled host-daemon & Thin Shell",
    22: "Bounded Pipeline & Static Frame Skip",
    23: "ScreenCapturer Implementations",
    24: "VideoEncoder Implementations",
    25: "Active Frame-Dropping FlowController",
    26: "DisplayManager & Privacy Screen",
    27: "ControlDispatcher & Input Injection",
    28: "Android MediaPipeline",
    29: "Android LocalCursorOverlay",
    30: "Android TouchEngine & Viewport Zoom",
    31: "Android Floating Orb, Shortcut Bar & IME",
}

TIER_THRESHOLDS: dict[int, int] = {
    1: 155,  # >= 5 happy-path per feature (31 * 5)
    2: 155,  # >= 5 boundary/negative per feature (31 * 5)
    3: 31,   # >= 31 cross-feature pairwise combinations
    4: 16,   # >= 16 real-world scenarios (8 explicit + 8 domain)
}


@dataclass
class TestCase:
    """Opaque-box E2E test case metadata and callable.

    Supports both:
    - `TestCase(id, tier, feature_ids, name, description="", requires_live=False, run_fn=None)`
    - `TestCase(id, tier, feature_ids, name, requires_live, run_fn)` (6-arg positional contract)
    """

    __test__ = False

    id: str
    tier: int
    feature_ids: list[int]
    name: str
    description: str | bool = ""
    requires_live: Any = False
    run_fn: Callable[[Any], Any] | None = None
    tags: list[str] = field(default_factory=list)
    source_file: str = ""

    def __post_init__(self) -> None:
        # Support 6-arg positional contract: (id, tier, feature_ids, name, requires_live, run_fn)
        if isinstance(self.description, bool) and (
            callable(self.requires_live) or self.requires_live is None
        ):
            self.run_fn = self.requires_live
            self.requires_live = self.description
            self.description = ""
        else:
            self.requires_live = bool(self.requires_live)
            self.description = str(self.description)

        if self.tier not in (1, 2, 3, 4):
            raise ValueError(f"Invalid tier {self.tier} for test {self.id}; expected 1..4")
        if not self.feature_ids:
            raise ValueError(f"Test {self.id} must declare at least one feature_id in 1..31")
        for fid in self.feature_ids:
            if fid not in FEATURE_CATALOG:
                raise ValueError(f"Test {self.id} references unknown feature_id {fid}")
        self.feature_ids = [int(f) for f in self.feature_ids]


@dataclass
class TestResult:
    __test__ = False

    id: str
    tier: int
    feature_ids: list[int]
    name: str
    status: str  # "passed" | "failed" | "skipped" | "dry_run"
    duration_s: float
    message: str = ""
    traceback: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "tier": self.tier,
            "feature_ids": self.feature_ids,
            "name": self.name,
            "status": self.status,
            "duration_s": round(self.duration_s, 4),
            "message": self.message,
            "traceback": self.traceback,
        }


class TestRegistry:
    """Discovers, stores, filters, executes, and accounts coverage for TestCases."""

    __test__ = False

    def __init__(self) -> None:
        self._cases: dict[str, TestCase] = {}

    def clear(self) -> None:
        self._cases.clear()

    def register(self, case: TestCase) -> TestCase:
        if case.id in self._cases:
            raise ValueError(f"Duplicate test case ID: {case.id}")
        self._cases[case.id] = case
        return case

    def all_cases(self) -> list[TestCase]:
        return sorted(self._cases.values(), key=lambda c: (c.tier, c.id))

    def discover_suites(self, suites_dir: Path) -> int:
        """Recursively load `test_*.py` / `*_test.py` modules from `suites_dir`."""
        if not suites_dir.exists() or not suites_dir.is_dir():
            return 0

        loaded = 0
        py_files = sorted(
            p
            for p in suites_dir.rglob("*.py")
            if p.name != "__init__.py"
            and (p.name.startswith("test_") or p.name.endswith("_test.py"))
        )
        suites_parent = str(suites_dir.parent.resolve())
        if suites_parent not in sys.path:
            sys.path.insert(0, suites_parent)

        prev_active = _ACTIVE_REGISTRY[0]
        _ACTIVE_REGISTRY[0] = self
        try:
            for idx, file_path in enumerate(py_files):
                before_count = len(self._cases)
                mod_name = f"_e2e_suite_{idx}_{file_path.stem}"
                spec = importlib.util.spec_from_file_location(mod_name, file_path)
                if spec is None or spec.loader is None:
                    continue
                mod = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(mod)

                if hasattr(mod, "register_tests") and callable(mod.register_tests):
                    mod.register_tests(self)
                if hasattr(mod, "TESTS"):
                    for tc in getattr(mod, "TESTS"):
                        if isinstance(tc, TestCase) and tc.id not in self._cases:
                            self.register(tc)

                for tc in self._cases.values():
                    if not tc.source_file:
                        tc.source_file = str(file_path)
                loaded += len(self._cases) - before_count
        finally:
            _ACTIVE_REGISTRY[0] = prev_active
        return loaded

    def filter_cases(
        self,
        tier: int | str | None = None,
        pattern: str | None = None,
    ) -> list[TestCase]:
        cases = self.all_cases()
        if tier is not None and str(tier).lower() != "all":
            tier_num = int(tier)
            cases = [c for c in cases if c.tier == tier_num]

        if pattern:
            pat = pattern.strip()
            if pat:
                matched: list[TestCase] = []
                if pat.startswith("re:"):
                    raw_re = pat[3:]
                    try:
                        regex = re.compile(raw_re, re.IGNORECASE)
                    except re.error as exc:
                        raise ValueError(f"Invalid regex filter {pat!r}: {exc}") from exc
                    for c in cases:
                        targets = [
                            c.id,
                            c.name,
                            str(c.description),
                            f"tier{c.tier}",
                            *[f"F{fid}" for fid in c.feature_ids],
                            *[f"F{fid:02d}" for fid in c.feature_ids],
                            *c.tags,
                        ]
                        if any(regex.search(t) is not None for t in targets):
                            matched.append(c)
                elif "*" in pat or "?" in pat:
                    pat_low = pat.lower()
                    for c in cases:
                        glob_targets = [
                            c.id.lower(),
                            c.name.lower(),
                            *[f"f{fid}" for fid in c.feature_ids],
                            *[f"f{fid:02d}" for fid in c.feature_ids],
                            *[t.lower() for t in c.tags],
                        ]
                        if any(fnmatch.fnmatchcase(t, pat_low) for t in glob_targets):
                            matched.append(c)
                elif any(ch in pat for ch in ("^", "$", "|", "+", "(", "[")):
                    try:
                        regex = re.compile(pat, re.IGNORECASE)
                    except re.error as exc:
                        raise ValueError(f"Invalid regex filter {pat!r}: {exc}") from exc
                    for c in cases:
                        targets = [
                            c.id,
                            c.name,
                            str(c.description),
                            f"tier{c.tier}",
                            *[f"F{fid}" for fid in c.feature_ids],
                            *c.tags,
                        ]
                        if any(regex.search(t) is not None for t in targets):
                            matched.append(c)
                else:
                    pat_low = pat.lower()
                    token_re = re.compile(
                        rf"(?<![A-Za-z0-9]){re.escape(pat)}(?![A-Za-z0-9])",
                        re.IGNORECASE,
                    )
                    is_id_like = bool(re.search(r"[\d_-]", pat))
                    for c in cases:
                        exact_fids = {f"f{fid}" for fid in c.feature_ids} | {
                            f"f{fid:02d}" for fid in c.feature_ids
                        }
                        exact_tags = {t.lower() for t in c.tags} | {f"tier{c.tier}"}
                        if pat_low in exact_fids or pat_low in exact_tags:
                            matched.append(c)
                            continue
                        token_targets = [c.id, c.name, str(c.description), *c.tags]
                        if any(token_re.search(t) is not None for t in token_targets):
                            matched.append(c)
                            continue
                        if not is_id_like and (
                            pat_low in c.name.lower() or pat_low in str(c.description).lower()
                        ):
                            matched.append(c)
                cases = matched
        return cases

    def coverage_summary(self, cases: list[TestCase] | None = None) -> dict[str, Any]:
        target_cases = cases if cases is not None else self.all_cases()
        tier_counts = {t: 0 for t in (1, 2, 3, 4)}
        feature_tier_counts: dict[int, dict[int, int]] = {
            fid: {1: 0, 2: 0, 3: 0, 4: 0} for fid in FEATURE_CATALOG
        }
        for c in target_cases:
            tier_counts[c.tier] += 1
            for fid in c.feature_ids:
                feature_tier_counts[fid][c.tier] += 1

        gaps: list[str] = []
        for t, minimum in TIER_THRESHOLDS.items():
            if tier_counts[t] < minimum:
                gaps.append(f"Tier {t}: {tier_counts[t]} < {minimum}")
        for fid, counts in feature_tier_counts.items():
            if counts[1] < 5:
                gaps.append(f"Feature #{fid} ({FEATURE_CATALOG[fid]}) Tier 1: {counts[1]} < 5")
            if counts[2] < 5:
                gaps.append(f"Feature #{fid} ({FEATURE_CATALOG[fid]}) Tier 2: {counts[2]} < 5")

        return {
            "total_cases": len(target_cases),
            "tier_counts": {str(k): v for k, v in tier_counts.items()},
            "tier_thresholds": {str(k): v for k, v in TIER_THRESHOLDS.items()},
            "feature_tier_counts": {
                str(fid): {str(t): cnt for t, cnt in tmap.items()}
                for fid, tmap in feature_tier_counts.items()
            },
            "thresholds_met": len(gaps) == 0,
            "coverage_gaps": gaps,
        }

    def run_cases(
        self,
        cases: list[TestCase],
        ctx: Any,
        dry_run: bool = False,
        timeout_s: float | None = None,
        mode: str | None = None,
    ) -> list[TestResult]:
        effective_mode = mode
        if effective_mode is None and ctx is not None and hasattr(ctx, "config"):
            effective_mode = getattr(ctx.config, "mode", None)

        results: list[TestResult] = []
        for case in cases:
            start = time.perf_counter()
            if dry_run:
                results.append(
                    TestResult(
                        id=case.id,
                        tier=case.tier,
                        feature_ids=case.feature_ids,
                        name=case.name,
                        status="dry_run",
                        duration_s=0.0,
                        message="dry-run validated",
                    )
                )
                continue

            if effective_mode == "self-test" and case.requires_live:
                results.append(
                    TestResult(
                        id=case.id,
                        tier=case.tier,
                        feature_ids=case.feature_ids,
                        name=case.name,
                        status="skipped",
                        duration_s=0.0,
                        message="skipped in self-test mode (requires_live=True)",
                    )
                )
                continue

            if case.run_fn is None:
                results.append(
                    TestResult(
                        id=case.id,
                        tier=case.tier,
                        feature_ids=case.feature_ids,
                        name=case.name,
                        status="failed",
                        duration_s=time.perf_counter() - start,
                        message="TestCase has no run_fn",
                    )
                )
                continue

            try:
                case.run_fn(ctx)
                elapsed = time.perf_counter() - start
                if timeout_s is not None and elapsed > timeout_s:
                    results.append(
                        TestResult(
                            id=case.id,
                            tier=case.tier,
                            feature_ids=case.feature_ids,
                            name=case.name,
                            status="failed",
                            duration_s=elapsed,
                            message=f"Test exceeded timeout ({elapsed:.2f}s > {timeout_s:.2f}s)",
                        )
                    )
                else:
                    results.append(
                        TestResult(
                            id=case.id,
                            tier=case.tier,
                            feature_ids=case.feature_ids,
                            name=case.name,
                            status="passed",
                            duration_s=elapsed,
                            message="ok",
                        )
                    )
            except Exception as exc:
                results.append(
                    TestResult(
                        id=case.id,
                        tier=case.tier,
                        feature_ids=case.feature_ids,
                        name=case.name,
                        status="failed",
                        duration_s=time.perf_counter() - start,
                        message=str(exc),
                        traceback=traceback.format_exc(),
                    )
                )
        return results


@dataclass(frozen=True)
class RunSummary:
    __test__ = False

    total: int
    passed: int
    failed: int
    skipped: int
    dry_run: int

    @classmethod
    def from_results(cls, results: list[TestResult]) -> RunSummary:
        return cls(
            total=len(results),
            passed=sum(1 for r in results if r.status == "passed"),
            failed=sum(1 for r in results if r.status == "failed"),
            skipped=sum(1 for r in results if r.status == "skipped"),
            dry_run=sum(1 for r in results if r.status == "dry_run"),
        )

    def to_dict(self) -> dict[str, int]:
        return {
            "total": self.total,
            "passed": self.passed,
            "failed": self.failed,
            "skipped": self.skipped,
            "dry_run": self.dry_run,
        }


def write_reports(
    results: list[TestResult],
    report_path: Path,
    coverage: dict[str, Any],
    mode: str,
) -> tuple[Path, Path]:
    """Write machine-readable JSON report and companion Markdown summary."""
    target = Path(report_path)
    if target.suffix.lower() == ".json":
        json_path = target
        md_path = target.with_suffix(".md")
    elif target.suffix.lower() == ".md":
        md_path = target
        json_path = target.with_suffix(".json")
    else:
        target.mkdir(parents=True, exist_ok=True)
        json_path = target / "report.json"
        md_path = target / "report.md"

    json_path.parent.mkdir(parents=True, exist_ok=True)

    counts = RunSummary.from_results(results).to_dict()
    payload = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "mode": mode,
        "summary": counts,
        "coverage": coverage,
        "results": [r.to_dict() for r in results],
    }
    json_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")

    lines = [
        "# E2E Test Run Report",
        "",
        f"- **Generated At**: `{payload['generated_at']}`",
        f"- **Mode**: `{mode}`",
        f"- **Total**: {counts['total']} | **Passed**: {counts['passed']} | "
        f"**Failed**: {counts['failed']} | **Skipped**: {counts['skipped']} | "
        f"**Dry-Run**: {counts['dry_run']}",
        "",
        "## Tier Coverage",
        "",
        "| Tier | Registered | Threshold |",
        "|------|------------|-----------|",
    ]
    for tier_key in ("1", "2", "3", "4"):
        lines.append(
            f"| Tier {tier_key} | {coverage['tier_counts'][tier_key]} | "
            f"{coverage['tier_thresholds'][tier_key]} |"
        )
    lines.extend(["", "## Test Results", "", "| ID | Tier | Features | Status | Duration (s) | Message |", "|---|---|---|---|---|---|"])
    for r in results:
        feats = ",".join(str(f) for f in r.feature_ids)
        msg = r.message.replace("\n", " ").replace("|", "\\|")[:120]
        lines.append(f"| `{r.id}` | {r.tier} | {feats} | {r.status} | {r.duration_s:.3f} | {msg} |")
    md_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return json_path, md_path


_GLOBAL_REGISTRY = TestRegistry()
_ACTIVE_REGISTRY: list[TestRegistry] = [_GLOBAL_REGISTRY]


def default_registry() -> TestRegistry:
    return _ACTIVE_REGISTRY[0]


def register_test(
    test_id: str,
    tier: int,
    feature_ids: list[int],
    name: str,
    description: str = "",
    requires_live: bool = False,
    tags: list[str] | None = None,
) -> Callable[[Callable[[Any], Any]], Callable[[Any], Any]]:
    """Decorator registering a test function into the active TestRegistry."""

    def decorator(fn: Callable[[Any], Any]) -> Callable[[Any], Any]:
        case = TestCase(
            id=test_id,
            tier=tier,
            feature_ids=feature_ids,
            name=name,
            description=description,
            requires_live=requires_live,
            run_fn=fn,
            tags=list(tags or []),
        )
        default_registry().register(case)
        return fn

    return decorator
