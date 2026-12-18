import assert from 'node:assert/strict'
import test from 'node:test'
import { clipToComparison, navComparisonEndUs } from '../src/lib/navComparison.ts'

const at = (h, m, s = 0) => Date.UTC(2026, 11, 10, h - 8, m, s) * 1_000 // Shanghai wall clock

// trade13, 1D window: actual NAV runs to "now" (14:56:03); the 5-minute
// theoretical reference only reaches its last complete window (14:52).
const actual = [
  { ts_us: at(14, 47), nav_change_after_fee_quote: 1_000 },
  { ts_us: at(14, 52), nav_change_after_fee_quote: 1_009.4 },
  { ts_us: at(14, 56, 3), nav_change_after_fee_quote: 1_243 },
]
const theoretical = { points: [
  { ts_us: at(14, 47), nav_change_after_fee_quote: 995 },
  { ts_us: at(14, 52), nav_change_after_fee_quote: 1_000 },
] }

test('the comparison ends at the last timestamp present in both series', () => {
  const end = navComparisonEndUs(actual, [theoretical])
  assert.equal(end, at(14, 52))
  const actualEnd = clipToComparison(actual, end).at(-1)
  const theoryEnd = clipToComparison(theoretical.points, end).at(-1)
  assert.equal(actualEnd.ts_us, theoryEnd.ts_us)
  // -9.4 quote at the shared timestamp instead of -243 against "now".
  assert.ok(Math.abs(theoryEnd.nav_change_after_fee_quote - actualEnd.nav_change_after_fee_quote + 9.4) < 1e-9)
})

test('several references share the earliest common endpoint', () => {
  const later = { points: [...theoretical.points, { ts_us: at(14, 56), nav_change_after_fee_quote: 1_200 }] }
  assert.equal(navComparisonEndUs([...actual, { ts_us: at(14, 56) }].sort((a, b) => a.ts_us - b.ts_us), [later, theoretical]), at(14, 52))
})

test('without a shared timestamp the actual series is cut at the reference end', () => {
  const sampled = [{ ts_us: at(14, 50) + 1 }, { ts_us: at(14, 56, 3) }]
  assert.equal(navComparisonEndUs(sampled, [{ points: [{ ts_us: at(14, 52) }] }]), at(14, 52))
  assert.deepEqual(clipToComparison(sampled, at(14, 52)), [{ ts_us: at(14, 50) + 1 }])
})

test('no visible or populated reference leaves the actual series untouched', () => {
  assert.equal(navComparisonEndUs(actual, []), null)
  assert.equal(navComparisonEndUs(actual, [{ points: [] }]), null)
  assert.deepEqual(clipToComparison(actual, null), actual)
})

test('strategy theory exposes a single line for each fee mode and sorted unique TWAP windows', async () => {
  const { strategyTheoryKey, strategyTwapWindows } = await import('../src/lib/navComparison.ts')
  assert.equal(strategyTheoryKey('before'), 'theoretical_nav_before_fee_quote')
  assert.equal(strategyTheoryKey('after'), 'theoretical_nav_after_fee_quote')
  assert.equal(strategyTwapWindows([{twap_minutes:[5]}, {twap_minutes:[5]}]), '5 分钟')
  assert.equal(strategyTwapWindows([{twap_minutes:[60,5]}, {twap_minutes:[60]}]), '5 / 60 分钟')
  assert.equal(strategyTwapWindows([{twap_minutes:[]}]), '')
})

test('pending daily theory retries the exact cached interval outside the pending 1D cache', async () => {
  const { overlayWindow } = await import('../src/lib/navComparison.ts')
  const report = { start_ts_us: at(10,5), end_ts_us: at(11,5) }
  assert.deepEqual(overlayWindow(true, report), {recentDay:false, startMs:at(10,5)/1000, endMs:at(11,5)/1000})
  assert.deepEqual(overlayWindow(false, report), {})
})

test('running TWAP corrects each minute and stops after the last window closes', async () => {
  const { overlayRetryMs } = await import('../src/lib/navComparison.ts')
  assert.equal(overlayRetryMs([{ loading: false, provisional_window_count: 2 }]), 60_000)
  assert.equal(overlayRetryMs([{ loading: true, provisional_window_count: 1 }]), 10_000)
  assert.equal(overlayRetryMs([{ loading: false, provisional_window_count: 0 }]), null)
  assert.equal(overlayRetryMs([{ loading: false }]), null)
})

test('theory switch invalidates only the selected account or parent and preserves other modes', async () => {
  const { withTheoryMode } = await import('../src/lib/navComparison.ts')
  const row = { source_id: 'a', strategy_twap_enabled: false, recent_day: { account_end_ms: 1 } }
  const other = { ...row, source_id: 'b' }
  const dashboard = { accounts: [row, other] }
  const changed = withTheoryMode(dashboard, 'a', true)
  assert.equal(changed.accounts[0].recent_day, undefined)
  assert.equal(changed.accounts[0].strategy_twap_enabled, true)
  assert.equal(changed.accounts[1], other)
  assert.equal(row.strategy_twap_enabled, false)
  const group = { accounts: [{ source_id: 'g', execution_sources: [row, other], recent_day: row.recent_day }] }
  const updated = withTheoryMode(group, 'b', true)
  assert.equal(updated.accounts[0].recent_day, undefined)
  assert.equal(updated.accounts[0].execution_sources[1].strategy_twap_enabled, true)
  assert.equal(updated.accounts[0].execution_sources[0], row)
})

test('only cold target indexing uses the prioritized 1D cache while waiting', async () => {
  const { initialTargetProgress, retryNavGateway } = await import('../src/lib/navComparison.ts')
  const cold = { ready: false, loading: true, processed_messages: 1324567 }
  assert.match(initialTargetProgress(cold), /1,324,567/)
  assert.equal(initialTargetProgress({ ...cold, ready: true }), null)
  assert.equal(initialTargetProgress({ ...cold, loading: false }), null)
  assert.equal(initialTargetProgress(), null)
  assert.equal(retryNavGateway(504, 0), true)
  assert.equal(retryNavGateway(502, 2), true)
  assert.equal(retryNavGateway(502, 3), false)
  assert.equal(retryNavGateway(403, 0), false)
})

test('a late aggregate cache cannot rewind the requested day or replace it with a cold snapshot', async () => {
  const { usableDayEnd, splitDayQuery } = await import('../src/lib/navComparison.ts')
  const now = at(18, 41) / 1000
  const old = at(18, 2) / 1000
  const fresh = at(18, 39) / 1000
  assert.equal(usableDayEnd(old, true, now), undefined)
  assert.equal(usableDayEnd(fresh, true, now, now), undefined)
  assert.equal(usableDayEnd(fresh, true, now, old), fresh)
  assert.equal(usableDayEnd(old, false, now), old)
  assert.equal(splitDayQuery(true, true, true, false), true)
  assert.equal(splitDayQuery(true, true, true, true), false)
  assert.equal(splitDayQuery(true, true, false, false), false)
  assert.equal(splitDayQuery(false, true, true, false), false)
  assert.equal(splitDayQuery(true, false, true, false), false)
})

test('a day preview requires one priced aggregate pair and cannot advance beyond the factual window', async () => {
  const { pairedDayThrough } = await import('../src/lib/navComparison.ts')
  const row = { execution_model: 'strategy_twap', loading: false, latest_point_ts_us: 90, points: [{ ts_us: 90 }] }
  assert.equal(pairedDayThrough([row], 100), 90)
  assert.equal(pairedDayThrough([row], 89), null)
  assert.equal(pairedDayThrough([{ ...row, loading: true }], 100), null)
  assert.equal(pairedDayThrough([{ ...row, points: [] }], 100), null)
  assert.equal(pairedDayThrough([{ ...row, execution_model: 'twap_5m' }], 100), null)
  assert.equal(pairedDayThrough([row, row], 100), null)
  assert.equal(pairedDayThrough([], 100), null)
})

test('automatic aggregate 1D windows share a cutoff within a minute', async () => {
  const { dayQueryEndMs } = await import('../src/lib/navComparison.ts')
  const minute = 1797594600000
  assert.equal(dayQueryEndMs(minute + 1, true), minute)
  assert.equal(dayQueryEndMs(minute + 59999, true), minute)
  assert.equal(dayQueryEndMs(minute + 60000, true), minute + 60000)
  assert.equal(dayQueryEndMs(minute + 59999, false), minute + 59999)
})

test('TWAP picker uses source and binding together and defaults to a comparable pair even at zero NAV', async () => {
  const { comparisonEntries, selectedBindings } = await import('../src/lib/strategyComparison.ts')
  const point = { ts_us: 100, nav_change_after_fee_quote: 0, nav_change_before_fee_quote: 3 }
  const row = { binding_name: 'alpha', points: [point], twap_minutes: [60] }
  const rows = [{ ...row, source_id: 'a' }, { ...row, source_id: 'b', actual_points: [point] }]
  const entries = comparisonEntries(rows, 'after')
  const [first, second] = entries
  assert.notEqual(first.key, second.key)
  assert.deepEqual([...selectedBindings(entries, null)], [second.key])
  assert.equal(first.actual, null)
  assert.equal(first.gap, null)
  assert.equal(second.gap, 0)
  const selected = new Set([first.key])
  assert.deepEqual(selectedBindings(comparisonEntries(rows, 'before'), selected), selected)
  assert.equal(entries.filter(item => selected.has(item.key))[0].colorIndex, first.colorIndex)
  assert.deepEqual(selectedBindings(entries, new Set()), new Set())
  assert.deepEqual([...selectedBindings([second], selected)], [second.key])
  assert.deepEqual([...selectedBindings([first], null)], [first.key])
  assert.equal(selectedBindings([], null).size, 0)
})

test('opening windows describe unchanged holdings without implying trades or manufacturing theoretical PnL', async () => {
  const { comparisonEntries, selectedBindings, strategyWindowLabel } = await import('../src/lib/strategyComparison.ts')
  const { strategyTwapWindows } = await import('../src/lib/navComparison.ts')
  const point = { ts_us: 99, nav_change_after_fee_quote: -0.01, estimated_trading_fee_quote: 0 }
  const held = { source_id: 's', binding_name: 'held', twap_minutes: [], opening_twap_minutes: [5, 60], points: [point], actual_points: [point] }
  const residual = { ...held, binding_name: 'residual', points: [], opening_twap_minutes: [] }
  assert.equal(strategyWindowLabel(held), '5 / 60 分钟 · 区间内未调仓')
  assert.equal(strategyWindowLabel({ ...held, opening_twap_minutes: undefined }), '时长未知 · 区间内未调仓')
  assert.equal(strategyWindowLabel(residual), '仅实际净值')
  assert.equal(strategyTwapWindows([held, residual]), '')
  const entries = comparisonEntries([residual, held], 'after')
  assert.equal(entries[0].actual, -0.01)
  assert.equal(entries[0].actualFee, 0)
  assert.equal(entries[0].theory, null)
  assert.equal(entries[0].theoryFee, null)
  assert.equal(entries[0].gap, null)
  assert.deepEqual([...selectedBindings(entries, null)], [entries[1].key])
})
