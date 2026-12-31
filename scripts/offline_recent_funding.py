#!/usr/bin/env python3
"""Public funding rates of months Binance has not published as files yet.

    python3 -I - LOCAL_IP SYMBOL:FROM_MS... < offline_recent_funding.py

Symbols are URL-encoded, as some contracts have Chinese names.

Runs on the trading host because the offline hosts cannot reach the exchange.
Unsigned; writes nothing there. It pages through the whole market, about four
requests for each day, however many symbols are wanted; one slow request at a
time, and the first rejection ends the run so the address is never banned.
"""
import http.client
import json
import re
import sys
import time
import urllib.parse

HOST = "fapi.binance.com"
SPACING_SECS = 3  # as the online Manager's own cache
LIMIT = 1000


def page(local_ip, from_ms, through_ms):
    connection = http.client.HTTPSConnection(HOST, timeout=20, source_address=(local_ip, 0))
    try:
        connection.request(
            "GET", f"/fapi/v1/fundingRate?startTime={from_ms}&endTime={through_ms}&limit={LIMIT}")
        response = connection.getresponse()
        body = response.read()
    finally:
        connection.close()
    if response.status != 200:
        raise SystemExit(f"funding rates: HTTP {response.status}")
    return json.loads(body)


def collect(wanted, through_ms, get_page):
    """{symbol: [from, through, rows]}; pages overlap by their last timestamp."""
    found = {symbol: {} for symbol in wanted}
    cursor = min(wanted.values())
    while True:
        rows = get_page(cursor, through_ms)
        times = [row["fundingTime"] for row in rows]
        if times != sorted(times) or (times and not cursor <= times[0] <= times[-1] <= through_ms):
            raise SystemExit("funding rates: unexpected rows")
        for row in rows:
            if row["symbol"] in wanted and row["fundingTime"] >= wanted[row["symbol"]]:
                found[row["symbol"]][row["fundingTime"]] = [
                    row["fundingTime"], float(row["fundingRate"]), float(row["markPrice"] or 0) or None]
        if len(rows) < LIMIT:
            return {s: [wanted[s], through_ms, [r[t] for t in sorted(r)]] for s, r in found.items()}
        if times[-1] == cursor:
            raise SystemExit("funding rates: more settlements at once than fit in a page")
        cursor = times[-1]


def main():
    local_ip, *items = sys.argv[1:]
    # Check everything before the first request.
    if not items or not all(re.fullmatch(r"[0-9A-Z%]+:[0-9]+", item) for item in items):
        raise SystemExit("funding rates: expected SYMBOL:FROM_MS")
    wanted = {urllib.parse.unquote(s): int(ms) for s, ms in (item.split(":") for item in items)}
    requests = 0

    def get_page(from_ms, through_ms):
        nonlocal requests
        if requests:
            time.sleep(SPACING_SECS)
        requests += 1
        return page(local_ip, from_ms, through_ms)

    # A settlement of the last minute may not be listed yet.
    json.dump(collect(wanted, int(time.time() * 1000) - 60_000, get_page), sys.stdout)


if __name__ == "__main__":
    main()
