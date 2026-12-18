#!/usr/bin/env python3
"""Refresh crates/relay-server/assets/geo_cn_data.bin from official APNIC delegated stats.

Only Mainland China (ISO 3166-1 code `CN`, excluding HK/MO/TW) IPv4 and IPv6
allocated/assigned ranges are included, merged into sorted disjoint intervals
for O(log N) zero-allocation lookup inside relay-server.
"""

import ipaddress
import pathlib
import struct
import sys
import urllib.request

APNIC_URL = "https://ftp.apnic.net/apnic/stats/apnic/delegated-apnic-latest"


def merge_intervals(intervals):
    intervals.sort()
    merged = []
    for start, end in intervals:
        if merged and start <= merged[-1][1] + 1:
            if end > merged[-1][1]:
                merged[-1] = (merged[-1][0], end)
        else:
            merged.append((start, end))
    return merged


def main() -> int:
    repo_root = pathlib.Path(__file__).resolve().parent.parent
    out_path = repo_root / "crates" / "relay-server" / "assets" / "geo_cn_data.bin"
    out_path.parent.mkdir(parents=True, exist_ok=True)

    print(f"Downloading {APNIC_URL} ...")
    with urllib.request.urlopen(APNIC_URL, timeout=30) as resp:
        text = resp.read().decode("utf-8", errors="replace")

    v4, v6 = [], []
    for line in text.splitlines():
        if not line.startswith("apnic|CN|"):
            continue
        parts = line.strip().split("|")
        if len(parts) < 7 or parts[6] not in ("allocated", "assigned"):
            continue
        kind, start_s, val_s = parts[2], parts[3], parts[4]
        if kind == "ipv4":
            start = int(ipaddress.IPv4Address(start_s))
            end = start + int(val_s) - 1
            v4.append((start, end))
        elif kind == "ipv6":
            net = ipaddress.IPv6Network(f"{start_s}/{int(val_s)}", strict=False)
            v6.append((int(net.network_address), int(net.broadcast_address)))

    v4 = merge_intervals(v4)
    v6 = merge_intervals(v6)

    with open(out_path, "wb") as f:
        f.write(b"CNIP")
        f.write(struct.pack("<II", len(v4), len(v6)))
        for start, end in v4:
            f.write(struct.pack("<II", start, end))
        for start, end in v6:
            f.write(start.to_bytes(16, "little"))
            f.write(end.to_bytes(16, "little"))

    print(f"Wrote {out_path} ({out_path.stat().st_size} bytes; v4={len(v4)}, v6={len(v6)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
