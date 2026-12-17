import assert from 'node:assert/strict'
import test from 'node:test'
import { formatPacedTwapMinutes, maxEstimatedExecutionMs, pacedTwapSuggestions, validTwapMinutes } from '../src/lib/executionTiming.ts'

test('Paced TWAP accepts positive whole minutes beyond the suggestions', () => {
  for (const minutes of [...pacedTwapSuggestions, 1, 4, 97, 2_147_483_647]) {
    assert.equal(validTwapMinutes(minutes), true)
  }
  for (const invalid of [0, -1, 1.5, NaN, 2_147_483_648]) {
    assert.equal(validTwapMinutes(invalid), false)
  }
  assert.equal(formatPacedTwapMinutes(97), '97 分钟')
  assert.equal(maxEstimatedExecutionMs({ algorithm: 'paced_twap', twap_minutes: 97 }), 5_820_000)
})

test('Paced TWAP offers an hour and displays whole hours alongside minutes', () => {
  assert.ok(pacedTwapSuggestions.includes(60))
  assert.equal(formatPacedTwapMinutes(30), '30 分钟')
  assert.equal(formatPacedTwapMinutes(60), '1 小时（60 分钟）')
  assert.equal(formatPacedTwapMinutes(120), '2 小时（120 分钟）')
  assert.equal(maxEstimatedExecutionMs({ algorithm: 'paced_twap', twap_minutes: 60 }), 3_600_000)
})
