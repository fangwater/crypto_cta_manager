#!/usr/bin/env python3
"""Public funding rates of months Binance has not published as files yet.

    python3 -I - LOCAL_IP SYMBOL:FROM_MS... < offline_recent_funding.py

Runs on the trading host because the offline hosts cannot reach the exchange.
Unsigned; writes nothing there; one slow request at a time, and the first
rejection ends the run so the address is never pushed into a ban.
"""
import http.client
import json
import re
import sys
import time

HOST = "fapi.binance.com"
SPACING_SECS = 3  # as the online Manager's own cache


def page(local_ip, symbol, from_ms):
    connection = http.client.HTTPSConnection(HOST, timeout=20, source_address=(local_ip, 0))
    try:
        connection.request("GET", f"/fapi/v1/fundingRate?symbol={symbol}&startTime={from_ms}&limit=1000")
        response = connection.getresponse()
        body = response.read()
    finally:
        connection.close()
    if response.status == 400 and json.loads(body).get("code") == -1121:
        return []  # no longer listed
    if response.status != 200:
        raise SystemExit(f"funding rates: HTTP {response.status} for {symbol}")
    rows = json.loads(body)
    if any(row["symbol"] != symbol or row["fundingTime"] < from_ms for row in rows):
        raise SystemExit(f"funding rates: unexpected rows for {symbol}")
    return rows


def main():
    local_ip, *wanted = sys.argv[1:]
    # Check everything before the first request.
    if not all(re.fullmatch(r"[0-9A-Z]+:[0-9]+", item) for item in wanted):
        raise SystemExit("funding rates: expected SYMBOL:FROM_MS")
    result = {}
    for index, item in enumerate(wanted):
        symbol, since = item.split(":")
        since = cursor = int(since)
        rows = []
        while True:
            if index or rows:
                time.sleep(SPACING_SECS)
            through = int(time.time() * 1000) - 60_000
            found = page(local_ip, symbol, cursor)
            rows += [[r["fundingTime"], float(r["fundingRate"]), float(r["markPrice"] or 0) or None]
                     for r in found]
            if len(found) < 1000:
                break
            cursor = found[-1]["fundingTime"] + 1
        result[symbol] = [since, max(through, rows[-1][0] if rows else 0), rows]
    json.dump(result, sys.stdout)


if __name__ == "__main__":
    main()
