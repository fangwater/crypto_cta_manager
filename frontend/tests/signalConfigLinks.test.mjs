import assert from 'node:assert/strict'
import test from 'node:test'
import { accountSignalConfigPath } from '../src/lib/signalConfigLinks.ts'

test('RX02 opens Top6 from the account and its active binding only', () => {
  const source = 'binance_exec_lgq_rx02_27'
  const path = '/cta/cta-top6/config/'
  assert.equal(accountSignalConfigPath(source), path)
  assert.equal(accountSignalConfigPath(source, 'cta-top6-bn-pos'), path)
  for (const interval of ['1min', '5min', '15min', '1h']) {
    assert.equal(accountSignalConfigPath(source, `cta-prep03-bn-${interval}-pos`), undefined)
  }
  for (const other of ['rx02', 'binance_exec_trade05', 'binance_exec_trade08', 'binance_exec_rx01']) {
    assert.equal(accountSignalConfigPath(other, 'cta-top6-bn-pos'), undefined)
  }
  assert.equal(accountSignalConfigPath('binance_exec_rx03', 'cta-prep02-bn-5min-pos'),
    '/cta/cta-prep-binance-futures/config/?worker=cta-prep-binance-futures#prep02_binance-futures_5min')
})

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
