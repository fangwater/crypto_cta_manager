# Signal archive de-duplication and el01 I/O reduction (2026-12-21)

Operator instruction on 2026-12-21: reduce Manager disk, I/O and memory use on
el01 without changing the publication frequency, archive repeated signals only
as heartbeats, store account parameters once, and clean up retained history.

## Findings on el01 (read-only, 2026-12-21)

- Root filesystem: 98 GiB, 20 GiB free before cleanup. Manager RocksDB 25 GiB:
  `position_updates` 15.2 GiB, `position_snapshots` 3.3 GiB, WAL 1.8 GiB.
- Seven strategies (`rbf_big/small/mid/top/mixed/tradfi`, `funding`) publish
  every ~3 s. A 599 s sample of the PostgreSQL latest-target mirror showed
  1,363 publications and 16 content changes: 98.8% were unchanged repeats.
  `rbf_mixed`, `rbf_tradfi` and `funding` have no bound account.
- Cold archival had not run since 2026-12-07: its busiest-core gate (75%) never
  passed because every el01 core is ~90% busy (22 `exec-pre-trade` ≈ 420%,
  `persist_manager` ≈ 137%, `cta_web` ≈ 61%). Hot storage held 74 days.
- Kline retention iterated the whole `klines_1m` CF hourly and fully compacted it
  (26.5 GB rewritten in 39 h for a 677 MB CF).
- `cta_source_symbols` (27 rows) received 8.47 M no-op updates.
- `cta_web` logged ~14 MB/h of per-publication INFO lines with ANSI escapes;
  they were >97% of `/var/log/syslog` lines.
- `cta_web` RSS ~7 GB: ~1.7 GB shared iceoryx mappings, ~0.8 GB RocksDB,
  ~5 GB heap; blocking-pool threads swung 84–236 every minute.

## Changes

| Area | Change |
|---|---|
| New publications | `PositionArchive::append_publication` archives only content changes and one heartbeat per 300 s per strategy. Exec/Redis/notify/PG unchanged. A skip only updates `position_current` without a WAL sync (same content as the last synced record). Viz factual snapshots are fetched only for archived publications. |
| Account parameters | Hot records reference a day-local, content-addressed `position_account_sets` entry (SHA-256 of an `AccountSet`). Per-record `AccountState` keeps the projection fetch time; projected targets are stored only when `target * quantity_multiplier * shares` is not bit-exact. Exports/cold stay self-contained (inline). A failed round-trip check stores inline accounts. Day retirement deletes sets with snapshots. |
| Retained history | `[archive.cold.history_rewrite]`: one-time, resumable rewrite with restore manifest and per-day compaction (below). |
| Cold archival | Worker thread at nice 19 + idle I/O class; el01 `max_cpu_percent = 100`, `max_records = 5000`. Cold waits while the rewrite is active. |
| Kline cache | Per-symbol range delete of expired minutes and compaction of only that range; nothing when nothing expired. |
| PostgreSQL | `cta_source_symbols` upsert skips unchanged rows (no update, no row lock). |
| RocksDB | Manager WAL flush threshold 2 GiB → 512 MiB. |
| Threads/memory | `max_blocking_threads = 128` (NAV replay permits are awaited from blocking threads, so a lower cap risks deadlock), 2 s keep-alive; `MALLOC_ARENA_MAX=4` in the units; one process-memory INFO line per refresh (RSS/swap/shmem, mallinfo2, kline cache counts). |
| Logs | Per-publication INFO lines → DEBUG (slow ≥1 s or failed requests stay INFO); no ANSI when not a terminal. |

## History rewrite

Order is oldest first from the retention floor to the head captured at start;
records newer than one hour wait. For each record the content fingerprint
(`publication_fingerprint`) is compared with the strategy's last kept record:

- Same content and less than 300 s after the kept record: candidate repeat. It
  is rebuilt from the kept record with its own key, `updated_at_us` and
  projection fetch times; only if `encode_targets` of the rebuilt record equals
  the original is it removed, together with its observation reference row.
- Otherwise it is kept and becomes the strategy's kept record; inline accounts
  are rewritten to an account set reference at the same key.

Each batch first appends the removed entries (key, kept key, `updated_at_us`,
fetch times, raw `position_observations` value) as one gzip member to
`<manifest_dir>/history-rewrite-<identity>-<start_us>.rmp.gz` and fsyncs it,
then atomically writes deletes, rewrites and the `position_history_rewrite`
checkpoint (including the manifest length). A restart truncates any manifest
tail beyond the checkpoint. Snapshot bodies are not deleted; they retire with
their Shanghai day. After each finished day the rewrite compacts that key range
of `position_updates` and `position_observations`.

Restore (only while the kept records are still retained):

```bash
# stop cta_web first; the command is idempotent
cta_position_archive restore-history-rewrite \
  --db /home/el01/crypto_cta_manager/db \
  --manifest /home/el01/crypto_cta_manager/history-rewrite/history-rewrite-....rmp.gz
```

## Rollout (el01)

1. Merge into the live TOML: `[archive.cold] max_cpu_percent = 100.0`,
   `[archive.cold.limits] max_records = 5000`, and
   `[archive.cold.history_rewrite]` from
   `deploy/position_archive/el01-progressive.example.toml`.
2. Add `Environment=MALLOC_ARENA_MAX=4` to the `cta_web` unit; reload systemd.
3. Deploy the binaries and restart only `cta_web`.
4. Verify: `kline-status`/health cold status shows `history_rewrite` progress;
   `position_updates` growth and `du db` decrease; no WARN for account-set
   round trips; unchanged Exec publication cadence; theoretical NAV and
   acquisition cost for fixed windows are unchanged.

jp-meta keeps its live configuration until separately reviewed; without
`history_rewrite` the binary still de-duplicates new publications and writes
account sets.
