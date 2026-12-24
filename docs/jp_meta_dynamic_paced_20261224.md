# jp-meta: per-publication Paced TWAP minutes and CDF publishers (2026-12-24 UTC)

- Manager release `20261224T081148Z`, commit `5c07142` (previously `230c9da`).
  Only `crypto-cta-manager-web.service` restarted, at 08:13:13. The live TOML,
  Nginx, `cta_monitor` and all Exec processes are unchanged.
- Additive schema applied first: `apply_paced_twap_order_schema.sql`,
  `apply_dynamic_paced_twap_schema.sql`, `apply_nominal_leverage_schema.sql`,
  `apply_share_roll_schema.sql`. The database dump, previous binaries, unit and
  TOML are in `backups/pre-dynamic-paced-20261224` on the host.
- The release archives only content changes and 300-second heartbeats, using
  account sets. The previous `cta_web` cannot read those records, so a rollback
  needs a reader that supports them; the RocksDB itself was not backed up.
- CDF publishers and candle collectors for `binance-futures` and `okex-futures`
  run from `~/paced_cdf/<venue>`, `mkt_signal` commit `ff397ecf`. Both venues
  reached n=20. Core and source-IP pins are in that repository's registers.

## Exec status

All 11 running Execs still use the 2026-12-06 binary, by operator instruction.
It has no `paced_twap` support and rejects unknown configuration fields. Do not
send `paced_twap_minutes`, or bind a Paced template, to an account on this host
until its `exec-pre-trade` is upgraded to `mkt_signal` `ff397ecf` or later.
