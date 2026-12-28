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
})

test('RX03 opens Perp02 only for its account and matching strategy', () => {
  const source = 'binance_exec_rx03'
  const strategy = 'cta-perp02-bn-pos'
  const path = '/cta/cta-perp02/config/'
  assert.equal(accountSignalConfigPath(source), path)
  assert.equal(accountSignalConfigPath(source, strategy), path)
  for (const other of ['rx03', 'binance_exec_trade07', 'binance_exec_rx01', 'binance_exec_lgq_rx02_27', 'cta_cross_spread_rx01']) {
    assert.equal(accountSignalConfigPath(other, strategy), undefined)
  }
  for (const name of ['cta-perp01-bn-pos', 'cta-top6-bn-pos', 'cta-perp02-bn-pos-old']) {
    assert.equal(accountSignalConfigPath(source, name), undefined)
  }
})

test('RX01 shows Perp01 only and retired RX01/RX03 bindings have no editor', () => {
  const path = '/cta/cta-perp01/config/'
  const strategy = 'cta-perp01-bn-pos'
  assert.equal(accountSignalConfigPath('binance_exec_rx01'), path)
  assert.equal(accountSignalConfigPath('binance_exec_rx01', strategy), path)
  for (const source of ['binance_exec_rx03', 'binance_exec_trade06', 'binance_exec_lgq_rx02_27', 'cta_cross_spread_rx01']) {
    assert.equal(accountSignalConfigPath(source, strategy), undefined)
  }
  for (const period of ['1min', '5min', '15min', '1h']) {
    assert.equal(accountSignalConfigPath('binance_exec_rx01', `cta-prep01-bn-${period}-pos`), undefined)
    for (const pool of ['', 'top-5-', 'top-20-', 'last-20-']) {
      assert.equal(accountSignalConfigPath('binance_exec_rx03', `cta-${pool}prep02-bn-${period}-pos`), undefined)
    }
    assert.equal(accountSignalConfigPath('cta_cross_spread_rx01', `cta-spread01-okx-bn-${period}-pos`),
      `/cta/cta-prep-binance-futures/config/?worker=cta-factor-spread#okex-futures_binance-futures_${period}`)
  }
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
