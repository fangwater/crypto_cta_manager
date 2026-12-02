import assert from 'node:assert/strict'
import test from 'node:test'
import { settlementSeries } from '../src/lib/settlementIncome.ts'

test('settlement curves keep each receipt in its own series at its posting time', () => {
  const days = [
    { posting_us: 2000, interest_cny: 2743.17, fee_rebate_cny: 1852.17 },
    { posting_us: 3000, interest_cny: -0.03, fee_rebate_cny: 0 },
  ]
  assert.deepEqual(settlementSeries('interest_cny', days, 1, 4), [[1, 0], [2, 2743.17], [3, 2743.14], [4, 2743.14]])
  assert.deepEqual(settlementSeries('fee_rebate_cny', days, 1, 2), [[1, 0], [2, 1852.17]])
  assert.deepEqual(settlementSeries('interest_cny', [], 1, 4), [])
})
