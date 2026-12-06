"""Opaque-box E2E test harness for the P2P low-latency remote desktop system."""

from .config import (
    AndroidToolPaths,
    BinaryPaths,
    E2EConfig,
    allocate_free_ports,
    discover_android_tools,
    discover_workspace_binaries,
)
from .process_mgr import ManagedProcess, ProcessManager
from .registry import (
    FEATURE_CATALOG,
    TIER_THRESHOLDS,
    TestCase,
    TestRegistry,
    TestResult,
    default_registry,
    register_test,
)

__all__ = [
    "AndroidToolPaths",
    "BinaryPaths",
    "E2EConfig",
    "FEATURE_CATALOG",
    "ManagedProcess",
    "ProcessManager",
    "TIER_THRESHOLDS",
    "TestCase",
    "TestRegistry",
    "TestResult",
    "allocate_free_ports",
    "default_registry",
    "discover_android_tools",
    "discover_workspace_binaries",
    "register_test",
]
