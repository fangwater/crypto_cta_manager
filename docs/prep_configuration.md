# Signal configuration navigation

Updated 2026-12-28 UTC.

The Manager account card, account overview and strategy binding cards expose a
“信号配置” link for accounts with configure access.

## Perp strategy configuration on jp-meta

All three profiles use the same editable CTA 配置中心 and the same Perp
backend. A configure grant for the specific source is required for the page,
status, validation and writes. Routing requires the exact source and current
publisher. The historical numbered Perp entries have no editor.

| Account | Publisher | Symbols | Factors | Shares | Configuration |
| --- | --- | ---: | ---: | ---: | --- |
| RX01 | `cta-perp-s41-bn-pos` | 18 | 220 | 0 | `/cta/cta-perp-s41/config/` |
| RX02 | `cta-top6-bn-pos` | 6 | 117 | 1 | `/cta/cta-perp-top6/config/` |
| RX03 | `cta-perp-s41-btc-eth-sol-bnb-bn-pos` | 4 | 149 | 0 | `/cta/cta-perp-s41-btc-eth-sol-bnb/config/` |

RX02 retains its live Top6 ID, 1,000 USDT per symbol and 20 USDT adjustment
threshold. The two S41 portfolios use independent settings and persist
separate holdings, minutes, delivery records and edits. RX03 uses the same
BTC (89), ETH (14), SOL (37) and BNB (9) definitions as the full S41 book.
Each symbol averages its active, signed and volatility-scaled next-bar targets.
Each S41 template starts at 1 USDT per unit of coefficient per symbol with a
zero adjustment threshold, using the latest close at its shortest active
interval. Check the amount before increasing shares. Zero-share bindings
retain the Manager template without delivering a target to Exec.

The editor saves the current frequency's factor choices and signs. The switch,
notional and adjustment threshold apply across frequencies for this profile.
Pausing publication leaves the previous template in effect. Account shares
remain in Manager. Historical records retain their original identifiers.

The cross-market Spread account `cta_cross_spread_rx01` remains separate.
Routing checks the stable source ID and exact strategy name.

## RX01 and RX03 retirement on 2026-12-28 UTC

| Account | Retired rule set | Combinations | Factor rows | Remaining bindings |
| --- | --- | ---: | ---: | --- |
| RX01 | Prep01, single pool | 4 | 259 | Perp S41 at zero shares |
| RX03 | Prep02, top-5, top-20 and last-20 | 9 | 197 | Perp S41 (BTC, ETH, SOL, BNB) at zero shares |

The 13 combinations were archived before disabling publication. Saving zero
shares kept the original strategy names for the exit. RX01 used the existing
finite-requote grid for the exit. Two RX03 strategies used the zero-tolerance
CTaker template to reduce AXS and XRP below the grid tolerance. After Exec
reported no outstanding work, the remaining Binance USDT perpetual quantities
were closed on RapidX by explicit symbol. All 42 final reduce-only orders were
verified by order ID and filled quantity. Account-level closes have no inferred
strategy attribution.

Both accounts showed zero exchange positions, open orders and conditional
orders at 04:01 UTC. After reconfirming the result, the 13 stopped bindings
were removed. Historical targets and fills retain their original identities.
The private rule backup, checksum list and receipts are on jp-meta under
`~/crypto_cta_manager/maintenance-backups/rx01-rx03-prep-20261228T0327Z/`.
The two replacement strategies publish while both accounts remain at zero shares.

## Spread configuration

Spread uses `/cta/cta-prep-binance-futures/config/` with `?worker=cta-factor-spread` and hash
`okex-futures_binance-futures_<frequency>`. Its account button opens 1min;
the four `cta-spread01-okx-bn-<frequency>-pos` strategies open their own tabs.
Navigation uses the public combined account identity on both execution-market
views; neither execution source becomes a separate public account. There are
no Spread symbol pools. The shared helper is
`frontend/src/lib/signalConfigLinks.ts`.

The shared editor also manages Spread. Its Nginx authorization scope is
`binance_exec_rx01,binance_exec_rx03,okex_exec_trade01,binance_exec_spread01`,
requiring configure access to every affected account. The retired
`binance_exec_trade06` must not remain in that scope.
The editor uses the same Manager session as the account workspace. It requires
configure access to every account above, including on catalog reads; a separate
Delist login is unnecessary. Non-GET/HEAD requests require an explicit Origin
matching the gateway origin. Nginx overwrites the audit actor as
`manager_session`; the configuration journal retains the session fingerprint.
The status-only Manager verifier does not supply a username, so this marker
must not be presented as an identified human author.

On 2026-11-10, gateway release `cta_factor_config_auth_20261110T043440Z`
corrected the additional Delist gate that caused HTTP 401 after account-page
navigation. Real browser checks with a Manager-only session loaded all four
Spread tabs with 28/56/18/107 rules and read both worker catalogs with HTTP 200.
Anonymous access remained HTTP 401; an account without configure access and
missing/cross-origin writes were rejected with HTTP 403. Only the Nginx snippet
was replaced and gracefully reloaded. Manager, workers and trading processes
were not restarted; strategy files remained unchanged. Receipts are in the
mkt_signal repository's `artifacts/cta_factor_config_auth_20261110/`.

JP static release `spread_signal_config_links_20261110T042118Z` adds Spread
navigation to the account card, account overview and strategy binding cards.
It changes static assets only. The frontend build, 14 focused account tests,
mapping assertions and desktop/mobile browser checks passed. Browser checks
cover both execution-market selections, Prep regression links, hidden-account
isolation and all four exact Spread destinations. They used a temporary
Manager session and verified the existing Delist login requirement; they did
not authenticate or save the editor. Receipts are in
`artifacts/spread_signal_config_links_20261110/`.

JP static release `prep_config_links_20261103T103355Z` deployed UI commit
`5d70422024a486b9155688e4a5320ac0e0d5f208`. The frontend build and browser checks
passed for all six frequency links, account and binding buttons, mobile
visibility and hidden-user isolation. The gateway scope was corrected after
the browser check exposed an existing 403. Nginx syntax validation and graceful
reload passed; Manager, calculation and trading processes remained running.
No strategy settings or targets were changed.

Local receipts are under the Git-ignored
`artifacts/prep_config_links_20261103/`. Private remote rollback records are
under `~/crypto_cta_manager/maintenance-backups/prep_config_links_20261103T103355Z/`
and the matching `_gateway` directory. Upload staging and the local archive
were removed after successful verification.
