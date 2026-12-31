#!/usr/bin/env python3
"""Download the minute closes and funding rates one offline account needs from
Binance's public files.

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
import urllib.parse
import urllib.request
import zipfile

BASE = "https://data.binance.vision/data/futures/um"
DAY_US = 86_400_000_000
HOUR_MS = 3_600_000
EPOCH = dt.date(1970, 1, 1)
# Some contracts have Chinese names; never a path separator, dot or space.
SYMBOL = re.compile(r"[^\W_a-z]+")
MAX_BYTES = 64 << 20
# A file still missing this long after its day or month will not appear anymore.
LATE_DAYS = 10


def download(url):
    """Body, or None when the file is not published."""
    url = urllib.parse.quote(url, safe=":/")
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


def fetch(url, parse=parse_days):
    body = download(url)
    if body is None:
        return None
    checksum = download(url + ".CHECKSUM")
    if checksum is None or hashlib.sha256(body).hexdigest() != checksum.split()[0].decode():
        raise RuntimeError(f"checksum mismatch: {url}")
    return parse(body)


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".next")
    temporary.write_bytes(data)
    os.replace(temporary, path)


def fetch_symbol(root, symbol, first, last):
    """Fill missing days in [first, last]; return days that are not published.

    Days known never to appear are kept in absent.json; delete it to ask again.
    """
    if not SYMBOL.fullmatch(symbol):
        raise RuntimeError(f"unsupported symbol {symbol!r}")
    folder = root / symbol
    record = folder / "absent.json"
    known = set(json.loads(record.read_text())) if record.is_file() else set()
    absent = {d for d in range(first, last + 1) if d in known}
    missing = [d for d in range(first, last + 1)
               if d not in known and not (folder / f"{d}.f64").is_file()]
    old = int(time.time() // 86_400) - LATE_DAYS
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
            days = fetch(f"{BASE}/monthly/klines/{symbol}/1m/{symbol}-1m-{month}.zip")
            save(days)
            if days is None and wanted[-1] < old:
                absent.update(wanted)
    for day in missing:
        if day in absent or (folder / f"{day}.f64").is_file():
            continue
        date = EPOCH + dt.timedelta(day)
        days = fetch(f"{BASE}/daily/klines/{symbol}/1m/{symbol}-1m-{date}.zip")
        save(days)
        if days is None:
            absent.add(day)
    gone = known | {day for day in absent if day < old}
    if gone != known:
        write(record, json.dumps(sorted(gone)).encode())
    return sorted(absent)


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


def numeric_rows(body):
    with zipfile.ZipFile(io.BytesIO(body)) as archive:
        (name,) = archive.namelist()
        text = archive.read(name).decode()
    return [row for row in csv.reader(io.StringIO(text)) if row and row[0].isdigit()]


def month_ms(year, month):
    year, month = year + (month - 1) // 12, (month - 1) % 12 + 1
    return int(dt.datetime(year, month, 1, tzinfo=dt.timezone.utc).timestamp() * 1000)


def merge_rates(old, new):
    """One row per settlement; regular settlements are at most one per hour."""
    rows = {row[0] // HOUR_MS: row for row in old}
    rows.update((row[0] // HOUR_MS, row) for row in new)
    for ts, rate, mark in rows.values():
        if not math.isfinite(rate) or (mark is not None and not (math.isfinite(mark) and mark > 0)):
            raise RuntimeError("invalid funding rate")
    return [rows[hour] for hour in sorted(rows)]


def fill_marks(symbol, rows):
    """Monthly mark-price files can lack whole days that exist as daily files."""
    days = {row[0] // (24 * HOUR_MS) for row in rows if row[2] is None}
    marks = {}
    for day in sorted(days):
        date = EPOCH + dt.timedelta(day)
        candles = fetch(f"{BASE}/daily/markPriceKlines/{symbol}/1h/{symbol}-1h-{date}.zip", numeric_rows)
        marks.update((int(row[0]) // HOUR_MS, float(row[1])) for row in candles or [])
    return [[ts, rate, marks.get(ts // HOUR_MS) if mark is None else mark] for ts, rate, mark in rows]


def fetch_funding(root, symbol, first_ms, end_ms):
    """Settled rates with the mark price at settlement, from complete months.

    Returns the time from which rates are still missing, or None. The mark at a
    settlement is the open of that hour's mark-price candle.
    """
    path = root / f"{symbol}.json"
    held = json.loads(path.read_text()) if path.is_file() else None
    first = dt.datetime.fromtimestamp(first_ms / 1000, dt.timezone.utc)
    begin = month_ms(first.year, first.month)
    later = None  # already held, but older rates are needed first
    if held is None or held["from_ms"] > begin:
        later = held
        held = {"from_ms": begin, "through_ms": begin - 1, "rows": []}
    # Older days were asked for when their month was fetched, and late files are rare.
    recent_ms = (time.time() - 31 * 86_400 - LATE_DAYS * 86_400) * 1000
    if any(row[2] is None and row[0] > recent_ms for row in held["rows"]):
        split = next(i for i, row in enumerate(held["rows"]) if row[0] > recent_ms)
        held["rows"] = held["rows"][:split] + fill_marks(symbol, held["rows"][split:])
        write(path, json.dumps(held).encode())
    at = dt.datetime.fromtimestamp((held["through_ms"] + 1) / 1000, dt.timezone.utc)
    year, month = at.year, at.month
    now_ms = time.time() * 1000
    while held["through_ms"] + 1 < end_ms and month_ms(year, month + 1) <= now_ms:
        name = f"{year}-{month:02}"
        rates = fetch(f"{BASE}/monthly/fundingRate/{symbol}/{symbol}-fundingRate-{name}.zip", numeric_rows)
        if rates is None:
            if month_ms(year, month + 1) > now_ms - LATE_DAYS * 24 * HOUR_MS:
                break
            rates = []  # not listed that month
        candles = rates and fetch(
            f"{BASE}/monthly/markPriceKlines/{symbol}/1h/{symbol}-1h-{name}.zip", numeric_rows)
        marks = {int(row[0]) // HOUR_MS: float(row[1]) for row in candles or []}
        held["rows"] = merge_rates(held["rows"], fill_marks(symbol, [
            [int(row[0]), float(row[2]), marks.get(int(row[0]) // HOUR_MS)] for row in rates]))
        year, month = (year, month + 1) if month < 12 else (year + 1, 1)
        held["through_ms"] = month_ms(year, month) - 1
        if later and later["from_ms"] <= held["through_ms"] + 1:
            held["rows"] = merge_rates(held["rows"], later["rows"])
            held["through_ms"] = max(held["through_ms"], later["through_ms"])
            at = dt.datetime.fromtimestamp((held["through_ms"] + 1) / 1000, dt.timezone.utc)
            year, month, later = at.year, at.month, None
        if later is None:
            write(path, json.dumps(held).encode())
    return held["through_ms"] + 1 if held["through_ms"] + 1 < end_ms else None


def merge_recent(root, recent):
    """Add the rates of months without a file yet: {symbol: [from, through, rows]}"""
    for symbol, (from_ms, through_ms, rows) in recent.items():
        if not SYMBOL.fullmatch(symbol):
            raise RuntimeError(f"unsupported symbol {symbol!r}")
        path = root / f"{symbol}.json"
        held = json.loads(path.read_text()) if path.is_file() else {
            "from_ms": from_ms, "through_ms": from_ms - 1, "rows": []}
        if from_ms > held["through_ms"] + 1:
            raise RuntimeError(f"gap in {symbol} funding rates")
        held["rows"] = merge_rates(held["rows"], rows)
        held["through_ms"] = max(held["through_ms"], through_ms)
        write(path, json.dumps(held).encode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("--recent-funding", action="store_true",
                        help="only merge offline_recent_funding.py output from standard input")
    args = parser.parse_args()
    funding = args.data / "funding"
    if args.recent_funding:
        merge_recent(funding, json.load(sys.stdin))
        return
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
        # The later opening, or the first fill, is never before the real cut.
        meta = account["meta"]
        cut = max(meta["snapshot_ts_us"] or 0,
                  (meta.get("strategy_opening") or {}).get("snapshot_ts_us", 0),
                  0 if meta["snapshot_ts_us"] or meta.get("strategy_opening")
                  else account["totals"]["first_fill_us"]) // DAY_US
        old = json.loads(history.read_text())
        closed = {s: ts // DAY_US for s, ts in old.get("closed", {}).items()}
        for s, day in start_days(old["totals"]["symbols"]).items():
            ranges[s] = (min(day, ranges.get(s, (day, 0))[0]),
                         last if s in first else closed.get(s, cut))
    with ThreadPoolExecutor(args.jobs) as pool:
        jobs = {s: pool.submit(fetch_symbol, root, s, *days) for s, days in sorted(ranges.items())}
        absent = {s: job.result() for s, job in jobs.items()}
    end, lagging = coverage_end(first, absent, last)
    write(root / "coverage" / args.source, str((end + 1) * DAY_US).encode())
    end_ms = (end + 1) * DAY_US // 1000
    with ThreadPoolExecutor(args.jobs) as pool:
        jobs = {s: pool.submit(fetch_funding, funding, s, day * DAY_US // 1000,
                               min(end_ms, (until + 1) * DAY_US // 1000))
                for s, (day, until) in sorted(ranges.items())}
        since = {s: job.result() for s, job in jobs.items()}
    # What only the exchange has so far; offline_sync.sh asks the trading host.
    pending = [f"{urllib.parse.quote(s)}:{ms}" for s, ms in since.items() if ms is not None]
    write(funding / f"{args.source}.pending", " ".join(pending).encode())
    print(json.dumps({
        "symbols": len(ranges),
        "complete_through": str(EPOCH + dt.timedelta(end)),
        "delisted_or_missing": lagging,
        "funding_pending": len(pending),
        "missing_days": {s: len(d) for s, d in absent.items() if d},
    }, ensure_ascii=False))


if __name__ == "__main__":
    main()
