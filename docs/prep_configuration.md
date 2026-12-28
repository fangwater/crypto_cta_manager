# Signal configuration navigation

Updated 2026-12-28 UTC.

The Manager account card, account overview and strategy binding cards expose a
“信号配置” link for accounts with configure access.

On jp-meta, `binance_exec_lgq_rx02_27` and its `cta-top6-bn-pos` binding open
`/cta/cta-top6/config/` on the current gateway. The panel requires configure
access to RX02, independently of Prep and Spread. It displays the six symbols,
factor contributions and publishing status. The Top6 process reloads the
publishing switch, notional per symbol and minimum adjustment amount. Pausing
publication leaves existing targets in effect. Use the binding's “停止并清仓”
action to send zero targets. The four stopped Prep03 bindings retain historical
identity and have no Top6 link.

The RX01 account (`binance_exec_rx01`) and its `cta-perp01-bn-pos` binding
open the read-only S41 monitor at `/cta/cta-perp01/config/`. Access requires
RX01 configure permission. The 18 coefficients are the arithmetic means of
each symbol's signed, volatility-scaled next-bar positions. The binding has zero
shares and no allocation.

RX03 (`binance_exec_rx03`) and its `cta-perp02-bn-pos` binding open
`/cta/cta-perp02/config/`. The page and signal data require RX03 configure
permission. Perp02 runs only the BTCUSDT (89), ETHUSDT (14) and SOLUSDT (37)
factor lists from Perp01, with the same signs, weights and bar timing. Its
market replay and signal files are independent. The RX03 binding has zero
shares and retains the `lgq_grid_prep_rx03` order template.

Both workers publish full strategy templates to the local Manager through
the jp-meta gateway. The initial template uses 1 USDT per unit of coefficient
per symbol and a zero adjustment threshold. Base quantity uses the close of
the latest completed bar at that symbol’s shortest factor interval. The
read-only panels show publication status and the latest acknowledgement.
Manager retains the templates and excludes zero-share bindings from Exec
delivery. Check the template sizing before increasing shares.

The cross-market Spread account `cta_cross_spread_rx01` remains separate.
Routing checks the stable source ID and exact strategy name.

## RX01 and RX03 retirement on 2026-12-28 UTC

| Account | Retired rule set | Combinations | Factor rows | Remaining bindings |
| --- | --- | ---: | ---: | --- |
| RX01 | Prep01, single pool | 4 | 259 | Perp01 at zero shares |
| RX03 | Prep02, top-5, top-20 and last-20 | 9 | 197 | Perp02 at zero shares |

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
