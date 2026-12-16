import assert from 'node:assert/strict'
import test from 'node:test'
import { accountSignalConfigPath } from '../src/lib/signalConfigLinks.ts'

test('domestic paper accounts open their linear instance panel', () => {
  assert.equal(accountSignalConfigPath('cn-futures-paper01'), '/cta-cn-futures/02/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02'), '/cta-cn-futures/03/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-linear-01-rb'), '/cta-cn-futures/02/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-linear-01-hc'), '/cta-cn-futures/02/products/hc/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-linear-02-jm'), '/cta-cn-futures/03/products/jm/')
  // Another instance's strategy never links across panels.
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-linear-01-hc'), undefined)
  assert.equal(accountSignalConfigPath('sh_dev_chuangyuan01_ctp'), '/cta-cn-futures/')
})
