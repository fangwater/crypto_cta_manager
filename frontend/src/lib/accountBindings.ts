import type { AccountBinding, AccountStudio } from '../types'

/** One account strategy may have settings in several markets. Never add shares. */
export function accountBindings(studios: AccountStudio[]) {
  const grouped = new Map<string, { binding_name: string; position_strategy_name: string; markets: AccountBinding[] }>()
  for (const studio of studios) for (const binding of studio.bindings) {
    const key = JSON.stringify([binding.binding_name, binding.position_strategy_name])
    const entry = grouped.get(key) ?? { binding_name: binding.binding_name, position_strategy_name: binding.position_strategy_name, markets: [] }
    entry.markets.push(binding)
    grouped.set(key, entry)
  }
  return [...grouped.values()].map(entry => ({
    ...entry,
    order_strategy_name: entry.markets.every(b => b.order_strategy_name === entry.markets[0].order_strategy_name) ? entry.markets[0].order_strategy_name : '按市场配置',
    shares: entry.markets.every(b => b.shares === entry.markets[0].shares) ? entry.markets[0].shares : null,
  }))
}

/** A lost POST reply permits a read, never a second write or a publish. */
export async function confirmAlgorithmChange(
  binding: AccountBinding,
  order: string,
  save: () => Promise<AccountStudio>,
  read: () => Promise<AccountStudio>,
) {
  const matches = (studio: AccountStudio) => studio.source_id === binding.source_id &&
    studio.bindings.some(row => row.source_id === binding.source_id &&
      row.binding_name === binding.binding_name && row.position_strategy_name === binding.position_strategy_name &&
      row.order_strategy_name === order && row.shares === binding.shares)
  try {
    const saved = await save()
    if (matches(saved)) return saved
  } catch (reason) {
    // A rejection (including an invalid token) must remain visible. For a
    // stopped binding a failed zero-target publish can follow a committed save.
    if (binding.shares === 0 || (reason instanceof Error && 'status' in reason && Number(reason.status) < 500)) throw reason
  }
  const latest = await read().catch(() => null)
  if (latest && matches(latest) && binding.shares > 0) return latest
  throw new Error('尚未确认算法变更，请刷新核对该账户的策略配置。')
}
