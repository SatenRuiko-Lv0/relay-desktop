# Opaque-Box E2E Test Suite (`tests/e2e/`)

This directory contains the strictly opaque-box 4-tier End-to-End (E2E) test harness, protocol/crypto driver, standalone Rust QUIC/Postcard probe (`probe-rs`), self-test loopback contract target (`mock_target`), and unified test runner (`e2e_runner.py`).

## Design Rules (Opaque-Box Contract)

- **Zero internal `crates/` imports**: Tests interact exclusively through external boundaries:
  - Wire protocols: `RP\x01`/`RR\x01`, 20-byte Big-Endian inner headers, Mode A (`0x00`) & Mode B (`0x01`) ChaCha20-Poly1305 AEAD, X25519 + HKDF-SHA256 + Ed25519 2-RTT handshake, `rp-cfg://v1/...`, `rp-pair://v1/...`
  - Binaries & HTTP/IPC APIs: `relay-server`, `sim-net`, `host-daemon`, `host-cli`
  - Android Emulator: `adb`, `uiautomator`, `dumpsys media.codec`, `screencap` (`10.0.2.2 -> sim-net -> relay-server`)
- **Dual Execution Modes**:
  - `--mode self-test` (default): Launches `harness.mock_target.LoopbackMockTarget` (real TLS ECDSA P-256 WSS + HTTP control plane + protocol/crypto/FlowController/sim-net state machine) so all Tier 1–4 suites execute genuine protocol & crypto assertions without waiting on Implementation Track binaries. Tests marked `requires_live=True` are automatically marked `skipped` in `self-test` mode.
  - `--mode live`: Discovers compiled workspace binaries (`target/{release,debug}/`) and Android SDK (`adb`/`emulator`) and runs real end-to-end tests.

## Quick Commands

```powershell
# 1. Build & unit-test the standalone Rust probe (QUIC/WSS/Postcard/AEAD)
cargo test --manifest-path tests/e2e/probe-rs/Cargo.toml
cargo build --manifest-path tests/e2e/probe-rs/Cargo.toml

# 2. Run environment probe + 8 harness self-checks
python tests/e2e/e2e_runner.py --infra-check
python -m pytest tests/e2e/tests_infra_check.py -v

# 3. Discover & validate test suites (E2E-M2 / E2E-M3)
python tests/e2e/e2e_runner.py --list
python tests/e2e/e2e_runner.py --dry-run

# 4. Run suites in self-test or live mode with JSON + Markdown report
python tests/e2e/e2e_runner.py --tier all --mode self-test --report tests/e2e/.artifacts/report.json
python tests/e2e/e2e_runner.py --tier 4 --mode live --filter "T4-0*" --timeout 60
```

## Writing Tests for E2E-M2 & E2E-M3

Place test files under:
- `tests/e2e/suites/tier1/test_*.py` — Tier 1 happy-path tests (`>=5` per feature #1–#31, total `>=155`)
- `tests/e2e/suites/tier2/test_*.py` — Tier 2 boundary & negative tests (`>=5` per feature #1–#31, total `>=155`)
- `tests/e2e/suites/tier3/test_*.py` — Tier 3 cross-feature pairwise tests (`>=31`, 32 planned)
- `tests/e2e/suites/tier4/test_*.py` — Tier 4 real-world scenarios (`>=16`)

### Registration Contract

Every test module can register cases using either `@register_test(...)` or a module-level `TESTS = [TestCase(...)]` list:

```python
from harness.registry import TestCase, register_test

@register_test(
    test_id="T1-F01-01",
    tier=1,
    feature_ids=[1],
    name="20B Big-Endian header roundtrip",
)
def test_header_roundtrip(ctx):
    # `ctx` provides: ctx.config, ctx.process_mgr, ctx.mock_target,
    # ctx.sim_net, ctx.relay, ctx.host, ctx.android
    ...
```

Positional 6-arg `TestCase(id, tier, feature_ids, name, requires_live, run_fn)` and 7-arg keyword `TestCase(...)` are both supported.
