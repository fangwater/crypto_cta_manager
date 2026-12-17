import assert from 'node:assert/strict'
import test from 'node:test'
import { accountSignalConfigPath } from '../src/lib/signalConfigLinks.ts'

test('domestic paper accounts open the panel of the instance publishing to them', () => {
  assert.equal(accountSignalConfigPath('cn-futures-paper01'), '/cta-cn-futures/cross-sectional/01/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02'), '/cta-cn-futures/time-series/02/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-cross-sectional-01-chemical-ta'), '/cta-cn-futures/cross-sectional/01/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-cross-sectional-01-black-hc'), '/cta-cn-futures/cross-sectional/01/products/hc/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-cross-sectional-01-commodities-au'), '/cta-cn-futures/cross-sectional/01/products/au/')
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-cross-sectional-01-black-hc-extra'), undefined)
  // cn-02: the primary product's member is the group summary.
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-time-series-02-summary'), '/cta-cn-futures/time-series/02/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-time-series-02-lc-summary'), '/cta-cn-futures/time-series/02/products/lc/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-time-series-02-oi-summary'), '/cta-cn-futures/time-series/02/products/oi/')
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-time-series-02-lc'), undefined)
  // Another instance's strategy never links across panels.
  assert.equal(accountSignalConfigPath('cn-futures-paper02', 'cn-futures-cross-sectional-01-hc'), undefined)
  assert.equal(accountSignalConfigPath('cn-futures-paper01', 'cn-futures-time-series-02-lc-summary'), undefined)
  assert.equal(accountSignalConfigPath('sh_dev_chuangyuan01_ctp'), '/cta-cn-futures/time-series/01/')
  assert.equal(accountSignalConfigPath('sh_dev_chuangyuan01_ctp', 'cn-futures-time-series-01-oi-summary'), '/cta-cn-futures/time-series/01/products/oi/')
  assert.equal(accountSignalConfigPath('sh_dev_chuangyuan01_ctp', 'cn-futures-01-oi-summary'), undefined)
})
