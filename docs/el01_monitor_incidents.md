# el01 alert verification and historical corrections

The trading monitor uses a process-local RocksDB secondary per active source.
Its scratch directories are under the Manager root in
`run/monitor-readers`. Only the monitor owns these readers. Each check catches
up and reads the required families together. A stale-order candidate surviving
the Viz comparison gets one more catch-up to check terminal reports.

For a suspicious unmatched report inside the newest-N order window, the
monitor also checks up to 20,000 earlier uniform rows, going back at most twice
the configured unmatched window. The upper bound excludes the oldest row
already counted. Quantity requires the same account, venue, symbol and side
plus a matching client order or explicit external order ID. Unresolved
shortfalls still alert. A bounded search cannot establish absence outside
that range.

On el01, overdue Paced strategies, stale orders and account position
discrepancies each share one incident per source and cause. Continuing
incidents repeat after 600 seconds. Recovery means
that the last affected member cleared. The independent filesystem watchdog
has its own process. The Manager FIFO handoff file is
`run/manager-ledger.json`. The ledger comparison requires a fresh scan after
the Exec positions settle and a discrepancy over 200 USDT for 900 seconds.
For ledger incidents the repeat interval is a minimum. The monitor keeps
unresolved items during active execution, missing coverage and delayed scans.
Repeat delivery requires a fresh comparable discrepancy from a different
Manager scan. A held item shows its last comparison time. Delivery failures
remain retryable. Ledger freshness, filesystem escalation and order alerts
have separate checks.

The standalone trading monitor on el01 uses these optional settings in
`config/cta-monitor.toml`, alongside the existing position exclusions.

```toml
[confirm_next_poll]
stale_orders = true
binance_futures_bbo = true
```

Both switches default to false. With these settings, an order inactivity
incident for the same account or a Binance USD-M BBO outage must still be
present on the next poll before the first alert. The extra wait on el01 is
one 10-second interval plus scan time. Rotating order IDs share the same
clock. The existing Paced recheck counts toward this wait. A condition
that clears before confirmation sends neither an alert nor a recovery.
The dry run still lists the first observation. Position checks, unmatched
fills, OKX feeds, ledger checks and the independent resource monitor keep
their own timing. Older monitor binaries reject this section, so restore the
previous sidecar together with the binary during rollback.

After a monitor restart the previous in-memory incident state is unavailable.
Verify repaired markets by replaying through the exact saved Viz timestamp,
then check the next successful dashboard refresh and the new monitor logs.
A single dry run cannot verify a condition with a 900-second grace period.
If one source changes during a scan, Manager retains the previous dashboard.
The incremental cursors for the entire refresh advance together on success,
so retrying includes the unpublished fills of earlier sources.

## One-time daily equity correction

After an execution owner corrects historical fills, verify its content revision
and account totals. Archive the affected Manager daily equity generation.
For an explicitly authorized same-day correction set
`CTA_EQUITY_REPAIR_ANCHOR` on the next Manager launch to
`<source_id>@<computed_at_ms>` from the latest saved anchor, then remove
the launch override. The worker waits for the normal equity, funding and
pricing checks and compares the old generation under the daily transaction
lock. A different source, a newer generation or an already completed correction
cannot trigger another same-day write. Check the daily reconstruction log,
the refreshed anchor time and the FIFO handoff against Exec. Immutable
observations and opening snapshots stay intact.

A confirmed shortfall remains under observation in that monitor process
until the matching cumulative fill is present or the configured unmatched
report horizon expires. Rolling past the newest-N boundary alone cannot
clear it. A database read failure preserves the prior alert. The monitor
does not persist its watch list across restarts.
