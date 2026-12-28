import assert from 'node:assert/strict'
import test from 'node:test'
import { accountSignalConfigPath } from '../src/lib/signalConfigLinks.ts'

test('Perp configuration follows the exact source and active strategy', () => {
  const mappings = [
    ['binance_exec_rx01', 'cta-perp-s41-bn-pos', 's41'],
    ['binance_exec_lgq_rx02_27', 'cta-top6-bn-pos', 'top6'],
    ['binance_exec_rx03', 'cta-perp-s41-btc-eth-sol-bnb-bn-pos', 's41-btc-eth-sol-bnb'],
  ]
  for (const [source, strategy, profile] of mappings) {
    const path = `/cta/cta-perp-${profile}/config/`
    assert.equal(accountSignalConfigPath(source), path)
    assert.equal(accountSignalConfigPath(source, strategy), path)
    for (const [other, cross] of mappings) {
      if (other !== source) assert.equal(accountSignalConfigPath(source, cross), undefined)
    }
    for (const retired of ['cta-perp01-bn-pos', 'cta-perp02-bn-pos', strategy + '-old']) {
      assert.equal(accountSignalConfigPath(source, retired), undefined)
    }
    for (const other of ['rx02', 'binance_exec_trade05', 'binance_exec_trade06', 'binance_exec_trade07', 'cta_cross_spread_rx01']) {
      assert.equal(accountSignalConfigPath(other, strategy), undefined)
    }
  }
})

test('retired Prep and Spread keep their historical routing boundaries', () => {
  for (const period of ['1min', '5min', '15min', '1h']) {
    assert.equal(accountSignalConfigPath('binance_exec_lgq_rx02_27', `cta-prep03-bn-${period}-pos`), undefined)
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
