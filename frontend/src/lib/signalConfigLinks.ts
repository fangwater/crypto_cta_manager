// Exec identities are stable; account labels and gateway slots can be reused.
const PREP_GROUP_BY_SOURCE: Readonly<Record<string, string>> = {
  binance_exec_rx01: 'prep01',
  binance_exec_rx03: 'prep02',
}

// Domestic paper accounts follow the instance that publishes to them on the
// public panel, split by kind (2026-12-17): linear-01 is cross-sectional/01,
// cn-02 is time-series/02. Linear members are
// `<group>-<product>`; native CTA members are `<group>-summary` for the
// primary product and `<group>-<product>-summary` for the others.
interface PaperPanel {
  /** `<kind>/<NN>` under /cta-cn-futures/. */
  instance: string
  group: string
  /** The product served by the panel's root page. */
  root: string
  members: 'product' | 'summary'
}
const PAPER_PANEL_BY_SOURCE: Readonly<Record<string, PaperPanel>> = {
  'cn-futures-paper01': { instance: 'cross-sectional/01', group: 'cn-futures-linear-01', root: 'rb', members: 'product' },
  'cn-futures-paper02': { instance: 'time-series/02', group: 'cn-futures-02', root: 'if', members: 'summary' },
}

function paperProduct(panel: PaperPanel, strategyName: string) {
  if (panel.members === 'summary' && strategyName === `${panel.group}-summary`) return panel.root
  const prefix = `${panel.group}-`
  const suffix = panel.members === 'summary' ? '-summary' : ''
  if (!strategyName.startsWith(prefix) || !strategyName.endsWith(suffix)) return undefined
  const product = strategyName.slice(prefix.length, strategyName.length - suffix.length)
  return /^[a-z]+$/.test(product) ? product : undefined
}

function paperSignalConfigPath(panel: PaperPanel, strategyName?: string) {
  const base = `/cta-cn-futures/${panel.instance}/`
  if (strategyName === undefined) return base
  const product = paperProduct(panel, strategyName)
  if (product === undefined) return undefined
  return product === panel.root ? base : `${base}products/${product}/`
}

export function accountSignalConfigPath(sourceId: string, strategyName?: string) {
  if (sourceId === 'sh_dev_chuangyuan01_ctp' && strategyName === undefined) {
    return '/cta-cn-futures/time-series/01/'
  }
  const paper = PAPER_PANEL_BY_SOURCE[sourceId]
  if (paper) return paperSignalConfigPath(paper, strategyName)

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
