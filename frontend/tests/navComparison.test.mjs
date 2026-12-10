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
