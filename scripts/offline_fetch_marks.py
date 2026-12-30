#!/usr/bin/env python3
"""Download the minute closes one offline account needs from Binance's public files.

Uses data.binance.vision only: no API key, no exchange API request weight.
Each file is checked against its published SHA-256. Existing days are kept.
"""
import argparse
import array
from concurrent.futures import ThreadPoolExecutor
import csv
import datetime as dt
import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import sys
import time
import urllib.error
import urllib.request
import zipfile

BASE = "https://data.binance.vision/data/futures/um"
DAY_US = 86_400_000_000
EPOCH = dt.date(1970, 1, 1)
MAX_BYTES = 64 << 20


def download(url):
    """Body, or None when the file is not published."""
    for attempt in range(8):
        try:
            with urllib.request.urlopen(url, timeout=15) as response:
                body = response.read(MAX_BYTES + 1)
                if len(body) > MAX_BYTES:
                    raise RuntimeError(f"unexpectedly large file: {url}")
                return body
        except urllib.error.HTTPError as error:
            if error.code == 404:
                return None
            if attempt == 7:
                raise
        except (OSError, TimeoutError):
            if attempt == 7:
                raise
        time.sleep(min(2 ** attempt, 10))


def parse_days(body):
    """{utc day number: 1440 closes, NaN where the file has no candle}"""
    with zipfile.ZipFile(io.BytesIO(body)) as archive:
        (name,) = archive.namelist()
        text = archive.read(name).decode()
    days = {}
    for row in csv.reader(io.StringIO(text)):
        if not row or not row[0].isdigit():
            continue
        minute, rest = divmod(int(row[0]), 60_000)
        close = float(row[4])
        if rest or not math.isfinite(close) or close <= 0:
            raise RuntimeError("invalid candle")
        day, index = divmod(minute, 1440)
        days.setdefault(day, array.array("d", [math.nan]) * 1440)[index] = close
    return days


def fetch(url):
    body = download(url)
    if body is None:
        return None
    checksum = download(url + ".CHECKSUM")
    if checksum is None or hashlib.sha256(body).hexdigest() != checksum.split()[0].decode():
        raise RuntimeError(f"checksum mismatch: {url}")
    return parse_days(body)


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".next")
    temporary.write_bytes(data)
    os.replace(temporary, path)


def fetch_symbol(root, symbol, first, last):
    """Fill missing days in [first, last]; return days that are not published."""
    if not re.fullmatch(r"[0-9A-Z]+", symbol):
        raise RuntimeError(f"unsupported symbol {symbol!r}")
    folder = root / symbol
    missing = [d for d in range(first, last + 1) if not (folder / f"{d}.f64").is_file()]
    this_month = (EPOCH + dt.timedelta(last)).strftime("%Y-%m")
    months = {}
    for day in missing:
        months.setdefault((EPOCH + dt.timedelta(day)).strftime("%Y-%m"), []).append(day)

    def save(days):
        for day, closes in (days or {}).items():
            if sys.byteorder != "little":
                closes.byteswap()
            write(folder / f"{day}.f64", closes.tobytes())

    for month, wanted in months.items():
        if month != this_month and len(wanted) > 3:
            save(fetch(f"{BASE}/monthly/klines/{symbol}/1m/{symbol}-1m-{month}.zip"))
    absent = []
    for day in missing:
        if (folder / f"{day}.f64").is_file():
            continue
        date = EPOCH + dt.timedelta(day)
        days = fetch(f"{BASE}/daily/klines/{symbol}/1m/{symbol}-1m-{date}.zip")
        save(days)
        if days is None:
            absent.append(day)
    return absent


def coverage_end(first, absent, last):
    """Last day every trading symbol has, and the symbols that lack it.

    Files appear late and not always in day order, so a recent gap counts even
    when a later day exists. A symbol without files for over a week is delisted
    and must not hold the rest back; if it was still held, NAV reports the gap.
    """
    gone = {s: set(absent[s]) for s in first}
    newest = {s: next((d for d in range(last, day - 1, -1) if d not in gone[s]), None)
              for s, day in first.items()}
    newest = {s: day for s, day in newest.items() if day is not None}
    if not newest:
        raise SystemExit("no public candles were found")
    recent = max(newest.values()) - 7
    ends = {s: min([d - 1 for d in gone[s] if d > recent] + [last])
            for s, day in newest.items() if day >= recent}
    end = min(ends.values())
    return end, sorted(s for s in first if s not in ends)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--jobs", type=int, default=8)
    args = parser.parse_args()
    account = json.loads((args.data / "accounts" / args.source / "current/account.json").read_text())
    root = args.data / "marks"
    # Yesterday (UTC) is the newest day that can be complete.
    last = int(time.time() // 86_400) - 1
    # The valuation at the window start uses the preceding minute.
    def start_days(symbols):
        return {s: (ts - 60_000_000) // DAY_US for s, ts in symbols.items()}

    first = start_days(account["totals"]["symbols"])
    ranges = {s: (day, last) for s, day in first.items()}
    # Older exported trades need prices from their start up to the snapshot.
    history = args.data / "history" / args.source / "account.json"
    if history.is_file():
        cut = account["meta"]["snapshot_ts_us"] // DAY_US
        for s, day in start_days(json.loads(history.read_text())["totals"]["symbols"]).items():
            ranges[s] = (min(day, ranges.get(s, (day, 0))[0]), last if s in first else cut)
    with ThreadPoolExecutor(args.jobs) as pool:
        jobs = {s: pool.submit(fetch_symbol, root, s, *days) for s, days in sorted(ranges.items())}
        absent = {s: job.result() for s, job in jobs.items()}
    end, lagging = coverage_end(first, absent, last)
    write(root / "coverage" / args.source, str((end + 1) * DAY_US).encode())
    print(json.dumps({
        "symbols": len(ranges),
        "complete_through": str(EPOCH + dt.timedelta(end)),
        "delisted_or_missing": lagging,
        "missing_days": {s: len(d) for s, d in absent.items() if d},
    }, ensure_ascii=False))


if __name__ == "__main__":
    main()
