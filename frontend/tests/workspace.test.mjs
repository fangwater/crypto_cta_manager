import assert from 'node:assert/strict'
import test from 'node:test'
import { nominalLeveragePair, overviewAmounts, overviewAlerts, isExternalOverview, nativeSourceStatus } from '../src/lib/accountOverview.ts'

import { isNativeFuturesVenue, liveAccountEquity, moneyWithUnit, quoteUnit } from '../src/format.ts'

test('dashboard equity uses the field and currency for the account market', () => {
  for (const venue of ['binance-futures', 'binance-coin-futures', 'okex-futures', 'spread']) {
    assert.equal(quoteUnit(isNativeFuturesVenue(venue)), '报价币')
    assert.equal(moneyWithUnit(liveAccountEquity({ venue, live_equity_usdt: 125.5 }), 'USDT'), '125.50 USDT')
    assert.equal(liveAccountEquity({ venue, live_equity_usdt: null, live_equity_quote: 500 }), null)
  }
  for (const venue of ['ctp', 'yida']) {
    const currency = quoteUnit(isNativeFuturesVenue(venue))
    assert.equal(moneyWithUnit(liveAccountEquity({ venue, live_equity_quote: 0 }), currency), '0.00 CNY')
    assert.equal(moneyWithUnit(liveAccountEquity({ venue, live_equity_usdt: 500 }), currency), '--')
  }
})

test('native sync and execution statuses remain distinct', () => {
  assert.equal(nativeSourceStatus({ collection_status: 'live', execution_status: 'quiet' }).label, '已同步')
  assert.deepEqual(nativeSourceStatus({ collection_status: 'live', execution_status: 'stopped' }), {
    label: '已停止', tone: 'neutral', title: '已同步',
  })
  assert.equal(nativeSourceStatus({ collection_status: 'live', execution_status: 'recovering' }).label, '对账中')
  assert.equal(nativeSourceStatus({ collection_status: 'loading' }).label, '同步中')
  assert.equal(nativeSourceStatus({ collection_status: 'stale' }).label, '同步延迟')
})

test('MM and remote CTA use external status while local CTA keeps its local rules', () => {
  const mm = { source_id: 'external:nav:bybit_mm_alpha', account_kind: 'mm', equity: 100, collection_status: 'live' }
  const exec = { source_id: 'external:sg:bybit_exec_trade01', account_kind: 'cta', equity: 200, collection_status: 'live' }
  assert.equal(isExternalOverview(mm), true)
  assert.equal(isExternalOverview(exec), true)
  assert.deepEqual(overviewAmounts([mm, exec], 'equity'), { value: 300, covered: 2 })
  assert.deepEqual(overviewAmounts([mm, { ...exec, collection_status: 'stale' }], 'equity'), { value: 100, covered: 1 })
  assert.equal(isExternalOverview({ source_id: 'bybit_exec_trade01', account_kind: 'cta' }), false)
})

test('filtered totals preserve losses and distinguish missing data from zero', () => {
  const rows = [{ equity: 100, today_profit: 5 }, { equity: 200, today_profit: -9 }]
  assert.deepEqual(overviewAmounts(rows, 'equity'), { value: 300, covered: 2 })
  assert.deepEqual(overviewAmounts(rows, 'today_profit'), { value: -4, covered: 2 })
  assert.deepEqual(overviewAmounts(rows.slice(1), 'today_profit'), { value: -9, covered: 1 })
  assert.deepEqual(overviewAmounts([{ equity: 0 }], 'equity'), { value: 0, covered: 1 })
  assert.deepEqual(overviewAmounts([{ equity: 100 }, { equity: null }], 'equity'), { value: 100, covered: 1 })
  assert.deepEqual(overviewAmounts([{ equity: NaN }], 'equity'), { value: null, covered: 0 })
})

test('previous native fund observations remain visible but cannot enter a current total', () => {
  const live = { source_id: 'ctp', quote_currency: 'CNY', funds_status: 'live', equity: 100 }
  const zero = { source_id: 'ctp-zero', quote_currency: 'CNY', funds_status: 'live', equity: 0 }
  const old = { ...live, funds_status: 'historical', equity: 200 }
  const usableOnly = { source_id: 'yida', funds_status: 'live', equity: null, usable_cash: 400, sdk_market_value: 700 }
  assert.deepEqual(overviewAmounts([live, zero], 'equity'), { value: 100, covered: 2 })
  assert.deepEqual(overviewAmounts([old], 'equity'), { value: null, covered: 0 })
  assert.deepEqual(overviewAmounts([live, old], 'equity'), { value: 100, covered: 1 })
  assert.deepEqual(overviewAmounts([live, usableOnly], 'equity'), { value: 100, covered: 1 })
})

test('unknown alert configuration or input does not mean zero alerts', () => {
  assert.deepEqual(overviewAlerts([{ leverage_alert: null }], 'leverage_alert'), { value: null, covered: 0 })
  assert.deepEqual(overviewAlerts([{ timeout_alert: false }, { timeout_alert: true }, { timeout_alert: null }], 'timeout_alert'), { value: 1, covered: 2 })
  assert.deepEqual(overviewAlerts([{ timeout_alert: false }], 'timeout_alert'), { value: 0, covered: 1 })
})

test('FR coverage excludes stale or unavailable balances', () => {
  const cta = { equity: 100, today_profit: 5 }
  const fr = { account_kind: 'fr', collection_status: 'live', equity: 200, today_profit: -9 }
  assert.deepEqual(overviewAmounts([cta, fr], 'equity'), { value: 300, covered: 2 })
  assert.deepEqual(overviewAmounts([cta, fr], 'today_profit'), { value: -4, covered: 2 })
  assert.deepEqual(overviewAmounts([cta, { ...fr, collection_status: 'historical' }], 'equity'), { value: 300, covered: 2 })
  for (const collection_status of ['stale', 'loading', 'unavailable']) {
    assert.deepEqual(overviewAmounts([cta, { ...fr, collection_status }], 'equity'), { value: 100, covered: 1 })
    assert.deepEqual(overviewAmounts([cta], 'equity'), { value: 100, covered: 1 })
  }
})

test('nominal leverage keeps actual first and unavailable values distinct from zero', () => {
  assert.equal(nominalLeveragePair(1.9823, 2), '1.98 / 2×')
  assert.equal(nominalLeveragePair(1.996, 2.507), '2 / 2.51×')
  assert.equal(nominalLeveragePair(1.5, 2.5), '1.5 / 2.5×')
  assert.equal(nominalLeveragePair(null, 2), '— / 2×')
  assert.equal(nominalLeveragePair(0, null), '0 / —×')
  assert.equal(nominalLeveragePair(undefined, null), '—')
})
