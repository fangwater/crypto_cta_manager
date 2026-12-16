export function normalizePath(pathname: string) {
  return pathname.replace(/\/+$/, '') || '/'
}

export function readSourceId() {
  return new URLSearchParams(window.location.search).get('source')?.trim() || ''
}

export const routes = {
  workspace: '/manager/workspace/',
  navMonitor: '/manager/net-value/',
  accounts: '/manager/accounts/',
  execViz: (groupId: string) => `/manager/exec/?group=${encodeURIComponent(groupId)}`,
  account: (sourceId: string, section?: 'contract-fees') =>
    `/manager/account/?source=${encodeURIComponent(sourceId)}${section ? `#${section}` : ''}`,
  nav: (sourceId?: string) =>
    sourceId ? `/manager/?source=${encodeURIComponent(sourceId)}` : '/manager/',
  executionCost: (sourceId?: string) =>
    sourceId
      ? `/manager/acquisition-cost/?source=${encodeURIComponent(sourceId)}`
      : '/manager/acquisition-cost/',
  configPosition: '/manager/config/position/',
  configNominalLeverage: '/manager/config/strategy-amounts/',
  configOrder: '/manager/config/order/',
  virtualAccounts: '/manager/virtual/',
  autoEarn: '/manager/auto-earn/',
  configBindings: (sourceId?: string) =>
    sourceId
      ? `/manager/config/bindings/?source=${encodeURIComponent(sourceId)}`
      : '/manager/config/bindings/',
  docs: '/manager/docs/',
  admin: '/manager/admin/',
} as const

export type ConfigSection = 'position' | 'nominal-leverage' | 'order' | 'bindings' | 'virtual'

export const configNav: Array<{
  id: ConfigSection
  href: string
  label: string
  hint: string
}> = [
  {
    id: 'position',
    href: routes.configPosition,
    label: '仓位策略',
    hint: '每份策略的原始目标仓位',
  },
  {
    id: 'nominal-leverage',
    href: routes.configNominalLeverage,
    label: '策略金额',
    hint: '设置每份金额、目标名义杠杆率与自动滚仓',
  },
  {
    id: 'order',
    href: routes.configOrder,
    label: '下单策略',
    hint: '执行算法参数模板',
  },
  { id: 'virtual', href: routes.virtualAccounts, label: 'Virtual 账户', hint: '管理供实际账户跟随的策略组合' },
  {
    id: 'bindings',
    href: routes.configBindings(),
    label: '策略启用',
    hint: '为策略选择执行算法并发布',
  },
]
