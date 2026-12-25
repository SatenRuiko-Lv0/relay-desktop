#!/usr/bin/env python3
"""Refresh crates/relay-server/assets/geo_cn_data.bin from official APNIC delegated stats.

Only Mainland China (ISO 3166-1 code `CN`, excluding HK/MO/TW) IPv4 and IPv6
allocated/assigned ranges are included, merged into sorted disjoint intervals
for O(log N) zero-allocation lookup inside relay-server.
"""

import ipaddress
import os
import pathlib
import struct
import sys
import tempfile
import urllib.request

APNIC_URL = "https://ftp.apnic.net/apnic/stats/apnic/delegated-apnic-latest"
MAX_DOWNLOAD_BYTES = 50 * 1024 * 1024
MIN_CN_V4_RANGES = 3000
MIN_CN_V6_RANGES = 1000


def merge_intervals(intervals):
    intervals.sort()
    merged = []
    for start, end in intervals:
        if start > end:
            raise ValueError(f"invalid interval start={start} > end={end}")
        if merged and start <= merged[-1][1] + 1:
            if end > merged[-1][1]:
                merged[-1] = (merged[-1][0], end)
        else:
            merged.append((start, end))
    return merged


def parse_apnic_cn(text: str):
    summary_v4 = None
    summary_v6 = None
    total_v4_records = 0
    total_v6_records = 0
    v4 = []
    v6 = []

    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split("|")
        if len(parts) < 6 or parts[0] != "apnic":
            continue
        if parts[1] == "*" and parts[5] == "summary":
            if parts[2] == "ipv4":
                summary_v4 = int(parts[4])
            elif parts[2] == "ipv6":
                summary_v6 = int(parts[4])
            continue
        if len(parts) < 7:
            continue
        kind = parts[2]
        if kind == "ipv4":
            total_v4_records += 1
        elif kind == "ipv6":
            total_v6_records += 1
        if parts[1] != "CN" or parts[6] not in ("allocated", "assigned"):
            continue
        start_s, val_s = parts[3], parts[4]
        if kind == "ipv4":
            start = int(ipaddress.IPv4Address(start_s))
            count = int(val_s)
            if count <= 0:
                raise ValueError(f"invalid IPv4 count {val_s} for {start_s}")
            end = start + count - 1
            if end > 0xFFFFFFFF:
                raise ValueError(f"IPv4 range overflows u32: {start_s}/{count}")
            v4.append((start, end))
        elif kind == "ipv6":
            prefix = int(val_s)
            if not (0 <= prefix <= 128):
                raise ValueError(f"invalid IPv6 prefix {val_s} for {start_s}")
            net = ipaddress.IPv6Network(f"{start_s}/{prefix}", strict=False)
            v6.append((int(net.network_address), int(net.broadcast_address)))

    if summary_v4 is not None and total_v4_records != summary_v4:
        raise ValueError(
            f"APNIC IPv4 summary mismatch: parsed {total_v4_records} records, summary says {summary_v4}"
        )
    if summary_v6 is not None and total_v6_records != summary_v6:
        raise ValueError(
            f"APNIC IPv6 summary mismatch: parsed {total_v6_records} records, summary says {summary_v6}"
        )

    v4_merged = merge_intervals(v4)
    v6_merged = merge_intervals(v6)
    if len(v4_merged) < MIN_CN_V4_RANGES:
        raise ValueError(
            f"CN IPv4 range count too small: {len(v4_merged)} < {MIN_CN_V4_RANGES}"
        )
    if len(v6_merged) < MIN_CN_V6_RANGES:
        raise ValueError(
            f"CN IPv6 range count too small: {len(v6_merged)} < {MIN_CN_V6_RANGES}"
        )
    return v4_merged, v6_merged


def write_cnip_atomic(out_path: pathlib.Path, v4, v6) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{out_path.name}.tmp.", dir=out_path.parent)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(b"CNIP")
            f.write(struct.pack("<II", len(v4), len(v6)))
            for start, end in v4:
                f.write(struct.pack("<II", start, end))
            for start, end in v6:
                f.write(start.to_bytes(16, "little"))
                f.write(end.to_bytes(16, "little"))
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, out_path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def main() -> int:
    if not APNIC_URL.startswith("https://"):
        raise ValueError("APNIC_URL must use https://")

    repo_root = pathlib.Path(__file__).resolve().parent.parent
    out_path = repo_root / "crates" / "relay-server" / "assets" / "geo_cn_data.bin"

    print(f"Downloading {APNIC_URL} ...")
    with urllib.request.urlopen(APNIC_URL, timeout=30) as resp:
        data = resp.read(MAX_DOWNLOAD_BYTES + 1)
    if len(data) > MAX_DOWNLOAD_BYTES:
        raise ValueError(f"APNIC response exceeded {MAX_DOWNLOAD_BYTES} bytes")
    text = data.decode("utf-8", errors="replace")

    v4, v6 = parse_apnic_cn(text)
    write_cnip_atomic(out_path, v4, v6)

    print(f"Wrote {out_path} ({out_path.stat().st_size} bytes; v4={len(v4)}, v6={len(v6)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
