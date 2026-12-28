// Exec identities are stable; account labels and gateway slots can be reused.
const PREP_GROUP_BY_SOURCE: Readonly<Record<string, string>> = {
  binance_exec_rx01: 'prep01',
  binance_exec_rx03: 'prep02',
}

// Domestic accounts follow the instance that publishes to them on the public
// panel /cta-cn-futures/<kind>/<NN>/. Cross-sectional members are
// `<group>-<portfolio>-<product>` (one group per portfolio); time-series
// members are `<group>-summary` for the primary product and
// `<group>-<product>-summary` for the others.
interface PaperPanel {
  /** `<kind>/<NN>` under /cta-cn-futures/. */
  instance: string
  group: string
  /** The product served by the panel's root page. */
  root: string
  members: 'product' | 'summary'
}
const PAPER_PANEL_BY_SOURCE: Readonly<Record<string, PaperPanel>> = {
  sh_dev_chuangyuan01_ctp: { instance: 'time-series/01', group: 'cn-futures-time-series-01', root: 'sn', members: 'summary' },
  'cn-futures-paper01': { instance: 'cross-sectional/01', group: 'cn-futures-cross-sectional-01', root: 'ta', members: 'product' },
  'cn-futures-paper02': { instance: 'time-series/02', group: 'cn-futures-time-series-02', root: 'if', members: 'summary' },
}

function paperProduct(panel: PaperPanel, strategyName: string) {
  if (panel.members === 'summary' && strategyName === `${panel.group}-summary`) return panel.root
  const prefix = `${panel.group}-`
  const suffix = panel.members === 'summary' ? '-summary' : ''
  if (!strategyName.startsWith(prefix) || !strategyName.endsWith(suffix)) return undefined
  const rest = strategyName.slice(prefix.length, strategyName.length - suffix.length)
  // A cross-sectional member names its portfolio before the product.
  const match = panel.members === 'product' ? /^(?:[a-z0-9]+-)?([a-z]+)$/.exec(rest) : /^([a-z]+)$/.exec(rest)
  return match?.[1]
}

function paperSignalConfigPath(panel: PaperPanel, strategyName?: string) {
  const base = `/cta-cn-futures/${panel.instance}/`
  if (strategyName === undefined) return base
  const product = paperProduct(panel, strategyName)
  if (product === undefined) return undefined
  return product === panel.root ? base : `${base}products/${product}/`
}

export function accountSignalConfigPath(sourceId: string, strategyName?: string) {
  const paper = PAPER_PANEL_BY_SOURCE[sourceId]
  if (paper) return paperSignalConfigPath(paper, strategyName)

  if (sourceId === 'binance_exec_lgq_rx02_27') {
    // Stopped Prep03 bindings remain visible for their execution history.
    if (strategyName !== undefined && strategyName !== 'cta-top6-bn-pos') return undefined
    return '/cta/cta-top6/config/'
  }

  if (sourceId === 'cta_cross_spread_rx01') {
    let interval = '1min'
    if (strategyName !== undefined) {
      const match = /^cta-spread01-okx-bn-(1min|5min|15min|1h)-pos$/.exec(strategyName)
      if (!match) return undefined
      interval = match[1]
    }
    return `/cta/cta-prep-binance-futures/config/?worker=cta-factor-spread#okex-futures_binance-futures_${interval}`
  }

  const group = PREP_GROUP_BY_SOURCE[sourceId]
  if (!group) return undefined

  let interval = '1min'
  if (strategyName !== undefined) {
    const match = /^cta-(prep01|prep02)-bn-(1min|5min|15min)-pos$/.exec(strategyName)
    if (!match || match[1] !== group) return undefined
    interval = match[2]
  }
  const combination = `${group === 'prep01' ? '' : `${group}_`}binance-futures_${interval}`
  return `/cta/cta-prep-binance-futures/config/?worker=cta-prep-binance-futures#${combination}`
}
