import assert from 'node:assert/strict'
import test from 'node:test'
import { accountBindings, confirmAlgorithmChange } from '../src/lib/accountBindings.ts'
const binding = (source_id, overrides = {}) => ({source_id, binding_name:'spread', position_strategy_name:'spread-pos', order_strategy_name:'maker', shares:1, updated_at_us:1, ...overrides})
const studio = (...bindings) => ({bindings})

test('same strategy in two markets is one account strategy; shares are never summed', () => {
  const rows = accountBindings([studio(binding('okx')), studio(binding('bn'))])
  assert.equal(rows.length, 1)
  assert.equal(rows[0].shares, 1)
  assert.equal(rows[0].markets.length, 2)
  assert.deepEqual(rows[0].markets.map(b => b.source_id), ['okx', 'bn'])
})
test('different market parameters stay explicit inside the same account strategy', () => {
  const rows = accountBindings([studio(binding('okx')), studio(binding('bn', {shares:2,order_strategy_name:'taker'}))])
  assert.equal(rows.length, 1)
  assert.equal(rows[0].shares, null)
  assert.equal(rows[0].order_strategy_name, '按市场配置')
  assert.deepEqual(rows[0].markets.map(b => [b.order_strategy_name, b.shares]), [['maker',1],['taker',2]])
})
test('distinct strategies and absent market bindings retain their factual scope', () => {
  const rows = accountBindings([studio(binding('okx')), studio(binding('bn',{binding_name:'another',position_strategy_name:'another-pos'}))])
  assert.equal(rows.length, 2)
  assert(rows.every(b => b.markets.length === 1))
  assert.equal(accountBindings([]).length, 0)
})

const current = binding('bn')
const changed = { ...current, order_strategy_name: 'paced' }
const response = { source_id: 'bn', bindings: [changed] }

test('confirmed algorithm uses the binding response without reloading the catalog', async () => {
  const result = await confirmAlgorithmChange(current, 'paced', async () => response, () => assert.fail('unexpected read'))
  assert.equal(result, response)
})

test('lost acknowledgement reads back exactly once without repeating a write', async () => {
  let writes = 0, reads = 0
  const result = await confirmAlgorithmChange(current, 'paced', async () => {
    writes++
    throw new Error('timeout')
  }, async () => { reads++; return response })
  assert.equal(result, response)
  assert.deepEqual([writes, reads], [1, 1])
})

test('stale or unrelated rows cannot confirm a save', async () => {
  for (const stale of [
    { ...response, source_id: 'other' },
    ...[current, ...[{ source_id: 'other' }, { position_strategy_name: 'other' }, { binding_name: 'spread-pos' }, { shares: 2 }]
      .map(fields => ({ ...changed, ...fields }))].map(row => ({ ...response, bindings: [row] })),
  ]) {
    await assert.rejects(confirmAlgorithmChange(current, 'paced', async () => stale, async () => stale), /尚未确认/)
  }
})

test('permissions and failed stop publishes stay visible even if the catalog was changed', async () => {
  for (const [shares, status] of [[1, 403], [0, 502]]) {
    const failure = Object.assign(new Error('rejected'), { status })
    await assert.rejects(confirmAlgorithmChange({ ...current, shares }, 'paced',
      async () => { throw failure }, () => assert.fail('unexpected read')), failure)
  }
})
