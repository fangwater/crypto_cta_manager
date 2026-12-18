import { useCallback, useEffect, useRef, useState } from 'react'
import { Layers3, Plus, RefreshCw, Save, Trash2, Users } from 'lucide-react'
import { createVirtualAccount, deleteVirtualAccount, listVirtualAccounts, listVirtualGrantees, saveVirtualAccount, saveVirtualGrants } from '../api'
import { useAuth } from '../components/AuthGate'
import { AppShell, PageIntro } from '../components/AppShell'
import { routes } from '../lib/routes'
import { timestampUs } from '../format'
import { cn } from '../lib/cn'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../components/ui/Card'
import { Button } from '../components/ui/Button'
import { FieldHint, Input, Label, Select } from '../components/ui/Field'
import { Alert, Badge } from '../components/ui/Badge'
import { useConfigWrite } from '../hooks/useConfigWrite'
import { useStrategyCatalog } from '../hooks/useStrategyCatalog'
import { canAddVirtualChild, composeVirtual } from '../lib/virtualComposition'
import type { VirtualAccount, VirtualBinding, VirtualChild } from '../types'

export function VirtualAccountsPage() {
  const { user } = useAuth()
  const { positions, orders, loading, error: catalogError } = useStrategyCatalog()
  const { withWrite, saving, error: writeError, notice, setError, setNotice } = useConfigWrite()
  const [accounts, setAccounts] = useState<VirtualAccount[]>([])
  const [selected, setSelected] = useState('')
  const [name, setName] = useState('')
  const [bindings, setBindings] = useState<VirtualBinding[]>([])
  const [children, setChildren] = useState<VirtualChild[]>([])
  const [childInputs, setChildInputs] = useState<Record<string, string>>({})
  const [readError, setReadError] = useState<string | null>(null)
  const [reading, setReading] = useState(true)
  const [shareInputs, setShareInputs] = useState<Record<string, string>>({})
  const [query, setQuery] = useState('')
  const [strategyToAdd, setStrategyToAdd] = useState('')
  const [grantees, setGrantees] = useState<{ user_id: number; username: string }[]>([])
  const [grantUserIds, setGrantUserIds] = useState<number[]>([])
  const initialized = useRef(false)

  const openAccount = useCallback((account?: VirtualAccount) => {
    setSelected(account?.virtual_id ?? '')
    setName(account?.name ?? '')
    setChildren(account?.children.map(child => ({ ...child })) ?? [])
    setChildInputs(Object.fromEntries((account?.children ?? []).map(child => [child.virtual_id, String(child.multiplier)])))
    setBindings(account?.bindings.map((binding) => ({ ...binding })) ?? [])
    setShareInputs(Object.fromEntries((account?.bindings ?? []).map((binding) => [binding.binding_name, String(binding.shares)])))
    setStrategyToAdd('')
  }, [])
  const reload = useCallback(async (signal?: AbortSignal) => {
    const next = await listVirtualAccounts(signal)
    setAccounts(next)
    setReadError(null)
    if (!initialized.current) {
      initialized.current = true
      openAccount(next[0])
    }
  }, [openAccount])
  useEffect(() => {
    const controller = new AbortController()
    const load = () => reload(controller.signal).catch((reason: unknown) => {
      if (reason instanceof DOMException && reason.name === 'AbortError') return
      setReadError(reason instanceof Error ? reason.message : String(reason))
    }).finally(() => setReading(false))
    void load()
    void listVirtualGrantees(controller.signal).then(setGrantees).catch((reason: unknown) => {
      if (!(reason instanceof DOMException && reason.name === 'AbortError')) setReadError(reason instanceof Error ? reason.message : String(reason))
    })
    const timer = window.setInterval(() => void load(), 10000)
    return () => { controller.abort(); window.clearInterval(timer) }
  }, [reload])

  function select(id: string) {
    openAccount(accounts.find((account) => account.virtual_id === id))
    setError(null)
    setNotice(null)
  }
  const available = positions.filter((position) => !bindings.some((binding) => binding.position_strategy_name === position.strategy_name))
  const validShare = (binding: VirtualBinding) => {
    const value = shareInputs[binding.binding_name] ?? String(binding.shares)
    return value.trim() !== '' && Number.isFinite(Number(value)) && Number(value) >= 0
  }
  const validChild = (child: VirtualChild) => {
    const value = childInputs[child.virtual_id] ?? String(child.multiplier)
    return value.trim() !== '' && Number.isFinite(Number(value)) && Number(value) >= 0
  }
  const validShares = bindings.every(validShare) && children.every(validChild)
  const availableChildren = accounts.filter(account => !children.some(child => child.virtual_id === account.virtual_id)
    && canAddVirtualChild(accounts, selected, account.virtual_id))
  const selectedAccount = accounts.find((account) => account.virtual_id === selected)
  const canEdit = !selected || selectedAccount?.can_configure === true
  const serverGrantIds = selectedAccount?.managers.map((manager) => manager.user_id).sort((a, b) => a - b).join(',') ?? ''
  useEffect(() => { setGrantUserIds(serverGrantIds ? serverGrantIds.split(',').map(Number) : []) }, [selected, serverGrantIds])
  const grantsDirty = [...grantUserIds].sort((a, b) => a - b).join(',') !== serverGrantIds
  const nextBindings = bindings.map((binding) => ({ ...binding, shares: Number(shareInputs[binding.binding_name] ?? binding.shares) }))
  const nextChildren = children.map(child => ({ ...child, multiplier: Number(childInputs[child.virtual_id] ?? child.multiplier) }))
  let composition: VirtualBinding[] = []
  let compositionError: string | null = null
  try {
    if (children.some(child => accounts.some(account => account.virtual_id === child.virtual_id)
      && !canAddVirtualChild(accounts, selected, child.virtual_id))) throw new Error('子 Virtual 引用会形成循环')
    composition = composeVirtual(nextBindings, nextChildren, accounts)
  } catch (reason) { compositionError = reason instanceof Error ? reason.message : String(reason) }
  const totalShares = composition.reduce((sum, binding) => sum + binding.shares, 0)
  const dirty = selectedAccount
    ? name.trim() !== selectedAccount.name || JSON.stringify(nextBindings) !== JSON.stringify(selectedAccount.bindings) || JSON.stringify(nextChildren) !== JSON.stringify(selectedAccount.children)
    : !!name.trim() || bindings.length > 0 || children.length > 0
  const filtered = accounts.filter((account) => `${account.name} ${account.virtual_id}`.toLowerCase().includes(query.trim().toLowerCase()))
  const followerCount = new Set(accounts.flatMap((account) => account.followers.map((follower) => follower.source_id))).size
  const locked = !canEdit || saving || loading || reading

  return <AppShell active="virtual" title="Virtual 账户" subtitle="策略组合管理工作台" icon={Layers3}>
    <PageIntro eyebrow="Virtual Accounts" title="Virtual 账户管理" description="组合仓位策略与子 Virtual，在实际账户的策略启用页设置跟随倍率。" actions={<div className="flex flex-wrap gap-2">
      <Button type="button" disabled={saving || reading} onClick={() => void withWrite(async () => { await reload(); return '列表与同步状态已刷新。' })}><RefreshCw size={15} /> 刷新</Button>
      <Button type="button" variant="primary" disabled={saving || reading} onClick={() => select('')}><Plus size={15} /> 新建账户</Button>
    </div>} />
    {(readError ?? catalogError ?? writeError) && <Alert className="mb-4" tone="error">{readError ?? catalogError ?? writeError}</Alert>}
    {notice && <Alert className="mb-4" tone="success">{notice}</Alert>}
    {!canEdit && <p className="mb-4 text-sm text-muted">当前组合仅可查看，可向创建者申请管理授权。你也可以新建自己的 Virtual 账户。</p>}

    <div className="grid items-start gap-5 lg:grid-cols-[260px_minmax(0,1fr)]">
      <Card className="min-w-0">
        <CardHeader>
          <CardTitle className="flex items-center justify-between gap-2">账户列表<Badge>{reading ? '…' : accounts.length}</Badge></CardTitle>
          <CardDescription>{reading ? '正在加载账户' : `${accounts.length} 个 Virtual · ${followerCount} 个跟随账户`}</CardDescription>
        </CardHeader>
        <CardContent className="space-y-3">
          <Input aria-label="搜索 Virtual 账户" placeholder="搜索编号或别名" value={query} onChange={(event) => setQuery(event.target.value)} />
          <div className="max-h-64 space-y-2 overflow-y-auto lg:max-h-[36rem]">
            {reading ? <p className="py-4 text-sm text-muted">正在加载…</p> : filtered.length === 0 ? <p className="py-4 text-sm text-muted">{accounts.length ? '没有匹配的账户。' : '暂无账户，点击「新建账户」创建。'}</p> : filtered.map((account) => <button type="button" key={account.virtual_id} disabled={saving} onClick={() => select(account.virtual_id)} aria-pressed={selected === account.virtual_id}
              className={cn('w-full min-w-0 rounded-xl border p-3 text-left transition-colors', selected === account.virtual_id ? 'border-brand-ring bg-brand-soft' : 'border-border hover:bg-canvas')}>
              <span className="block break-all font-mono text-xs text-muted">{account.virtual_id}</span>
              <span className="mt-1 block truncate text-sm font-semibold text-ink" title={account.name}>{account.name}</span>
              <span className="mt-2 block text-xs text-muted">展开 {account.expanded_bindings.length} 条策略 · {account.children.length} 个子 Virtual</span>
            </button>)}
          </div>
        </CardContent>
      </Card>

      <div className="min-w-0 space-y-5">
        <Card className="min-w-0">
          <CardHeader>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <CardTitle className="min-w-0 break-words">{selectedAccount ? selectedAccount.name : '新建 Virtual 账户'}</CardTitle>
              {canEdit && <Badge tone={dirty ? 'warning' : 'neutral'}>{selected ? dirty ? '有未保存修改' : '已保存' : '新建草稿'}</Badge>}
            </div>
            <CardDescription>添加仓位策略或子 Virtual，设置每份组合的份数与配比。</CardDescription>
          </CardHeader>
          <CardContent>
            <form onSubmit={(event) => {
              event.preventDefault()
              if (locked || !name.trim() || !validShares || compositionError) return
              void withWrite(async () => {
                const saved = selected
                  ? await saveVirtualAccount(selected, name.trim(), nextBindings, nextChildren)
                  : await createVirtualAccount(name.trim(), nextBindings, nextChildren)
                setAccounts(await listVirtualAccounts())
                openAccount(saved)
                return '组合已保存，跟随账户将自动同步。'
              })
            }}>
              <fieldset disabled={locked} className="min-w-0 space-y-6">
                <div className="grid gap-4 sm:grid-cols-[minmax(0,180px)_minmax(0,1fr)]">
                  <div className="min-w-0 space-y-1.5">
                    <p className="text-xs font-medium text-muted">账户编号</p>
                    <p className="flex min-h-9 items-center break-all font-mono text-sm text-ink">{selected || '保存后自动分配'}</p>
                    <FieldHint>{selected ? '编号固定，别名可修改。' : '按 virtual01、virtual02 顺序分配。'}</FieldHint>
                  </div>
                  <Label className="min-w-0">别名<Input value={name} placeholder="例如：趋势组合" maxLength={200} onChange={(event) => setName(event.target.value)} required /><FieldHint>显示在账户列表和跟随选项中。</FieldHint></Label>
                </div>

                <div className="space-y-3 border-t border-border-soft pt-5">
                  <div className="flex flex-wrap items-center gap-2"><h4 className="text-sm font-semibold text-ink">策略组合</h4><Badge>{bindings.length} 条策略 · {children.length} 个子 Virtual</Badge></div>
                  <FieldHint>底层份数 × 各层子 Virtual 配比 × 实际账户跟随倍率。配比按填写值相乘，设为 0 可暂停对应贡献。</FieldHint>
                  {bindings.length === 0 && children.length === 0 ? <div className="rounded-xl border border-dashed border-border bg-canvas/50 px-4 py-6 text-center">
                    <p className="text-sm font-medium text-muted">尚未添加策略或子 Virtual</p>
                    <p className="mt-1 text-xs text-subtle">从下方选择仓位策略或 Virtual 账户，添加到组合中。</p>
                  </div> : bindings.map((binding, index) => <div key={binding.binding_name} className="min-w-0 rounded-xl border border-border bg-canvas/30 p-4">
                    <div className="mb-4 flex items-start justify-between gap-3">
                      <div className="min-w-0">
                        <p className="text-xs text-muted">仓位策略</p>
                        <p className="mt-1 break-all text-sm font-semibold text-ink">{binding.position_strategy_name}</p>
                        {binding.binding_name !== binding.position_strategy_name && <p className="mt-1 break-all text-xs text-subtle">发布名：{binding.binding_name}</p>}
                      </div>
                      {canEdit && <Button type="button" variant="ghost" size="sm" className="shrink-0" aria-label={`移除 ${binding.position_strategy_name}`} onClick={() => setBindings((old) => old.filter((_, i) => i !== index))}><Trash2 size={14} /> 移除</Button>}
                    </div>
                    <div className="grid items-start gap-3 sm:grid-cols-[minmax(0,1fr)_9rem]">
                      <Label className="min-w-0">下单模板<Select className="min-w-0" value={binding.order_strategy_name} onChange={(event) => setBindings((old) => old.map((item, i) => i === index ? { ...item, order_strategy_name: event.target.value } : item))}>
                        {!orders.some((order) => order.strategy_name === binding.order_strategy_name) && <option value={binding.order_strategy_name}>{binding.order_strategy_name}</option>}
                        {orders.map((order) => <option key={order.strategy_name} value={order.strategy_name}>{order.strategy_name} ({order.order_parameters.algorithm.toUpperCase()})</option>)}
                      </Select></Label>
                      <Label className="min-w-0">Virtual 份数<Input inputMode="decimal" aria-invalid={!validShare(binding)} value={shareInputs[binding.binding_name] ?? String(binding.shares)} onChange={(event) => setShareInputs((old) => ({ ...old, [binding.binding_name]: event.target.value }))} />{!validShare(binding) && <FieldHint className="text-danger">请输入不小于 0 的数字。</FieldHint>}</Label>
                    </div>
                  </div>)}
                  {children.map((child) => {
                    const account = accounts.find(account => account.virtual_id === child.virtual_id)
                    return <div key={child.virtual_id} className="min-w-0 rounded-xl border border-border bg-canvas/30 p-4">
                      <div className="flex items-start justify-between gap-3">
                        <div className="min-w-0">
                          <p className="text-xs text-muted">子 Virtual · {child.virtual_id}</p>
                          <p className="mt-1 break-all text-sm font-semibold text-ink">{account?.name ?? '不可见或已删除'}</p>
                          <FieldHint>沿用子 Virtual 的仓位策略和下单模板，修改子组合后自动更新。</FieldHint>
                        </div>
                        {canEdit && <Button type="button" variant="ghost" size="sm" className="shrink-0" aria-label={`移除 ${child.virtual_id}`} onClick={() => setChildren(old => old.filter(item => item.virtual_id !== child.virtual_id))}><Trash2 size={14} /> 移除</Button>}
                      </div>
                      <Label className="mt-3 max-w-xs">子 Virtual 配比<Input inputMode="decimal" aria-invalid={!validChild(child)} value={childInputs[child.virtual_id] ?? String(child.multiplier)} onChange={event => setChildInputs(old => ({ ...old, [child.virtual_id]: event.target.value }))} />{!validChild(child) && <FieldHint className="text-danger">请输入不小于 0 的数字。</FieldHint>}</Label>
                    </div>
                  })}
                  {canEdit && <div className="flex flex-col items-stretch gap-3 rounded-xl bg-canvas p-3 sm:flex-row sm:items-end">
                    <Label className="min-w-0 flex-1">添加仓位策略或 Virtual<Select className="min-w-0" value={strategyToAdd} onChange={(event) => setStrategyToAdd(event.target.value)} disabled={(!orders.length || !available.length) && !availableChildren.length}>
                      <option value="">选择仓位策略或子 Virtual</option>
                      {orders.length > 0 && available.length > 0 && <optgroup label="仓位策略">{available.map((position) => <option key={position.strategy_name} value={`strategy:${position.strategy_name}`}>{position.strategy_name}</option>)}</optgroup>}
                      {availableChildren.length > 0 && <optgroup label="Virtual 账户">{availableChildren.map(account => <option key={account.virtual_id} value={`virtual:${account.virtual_id}`}>{account.virtual_id} · {account.name}</option>)}</optgroup>}
                    </Select></Label>
                    <Button type="button" className="shrink-0" disabled={!strategyToAdd} onClick={() => {
                      if (strategyToAdd.startsWith('virtual:')) {
                        const id = strategyToAdd.slice('virtual:'.length)
                        if (!availableChildren.some(account => account.virtual_id === id)) return
                        setChildren(old => [...old, { virtual_id: id, multiplier: 1 }])
                        setChildInputs(old => ({ ...old, [id]: '1' }))
                      } else {
                        const strategy = strategyToAdd.slice('strategy:'.length)
                        if (!orders[0] || !available.some(position => position.strategy_name === strategy)) return
                        setBindings(old => [...old, { binding_name: strategy, position_strategy_name: strategy, order_strategy_name: orders[0].strategy_name, shares: 1 }])
                        setShareInputs(old => ({ ...old, [strategy]: '1' }))
                      }
                      setStrategyToAdd('')
                    }}><Plus size={15} /> 添加</Button>
                  </div>}
                </div>

                <div className="space-y-3 border-t border-border-soft pt-5">
                  <h4 className="text-sm font-semibold text-ink">每份组合展开预览</h4>
                  {compositionError ? <Alert tone="error">{compositionError}</Alert> : !validShares ? <Alert tone="error">请填写有效份数与配比。</Alert> : composition.length === 0 ? <FieldHint>当前组合没有底层策略。</FieldHint> : <div className="overflow-x-auto"><table className="w-full text-left text-xs">
                    <thead className="text-muted"><tr><th className="p-2">发布名 / 仓位策略</th><th className="p-2">下单模板</th><th className="p-2 text-right">合计份数</th></tr></thead>
                    <tbody>{composition.map(binding => <tr key={binding.binding_name} className="border-t border-border-soft"><td className="break-all p-2">{binding.binding_name}{binding.position_strategy_name !== binding.binding_name && <span className="block text-muted">{binding.position_strategy_name}</span>}</td><td className="break-all p-2">{binding.order_strategy_name}</td><td className="p-2 text-right tabular-nums">{binding.shares}</td></tr>)}</tbody>
                    <tfoot>
                      <tr className="border-t border-border font-semibold text-ink">
                        <th scope="row" colSpan={2} className="p-2">所有策略份数合计</th>
                        <td className="p-2 text-right tabular-nums">{Number.isFinite(totalShares) ? Number(totalShares.toPrecision(15)) : '超出有效范围'}</td>
                      </tr>
                    </tfoot>
                  </table></div>}
                  <FieldHint>相同发布名的贡献相加，仓位策略和下单模板必须一致；实际账户再乘自己的跟随倍率。</FieldHint>
                </div>

                {selectedAccount && (selectedAccount.bindings.length > 0 || selectedAccount.children.length > 0) && bindings.length === 0 && children.length === 0 && <Alert tone="warning">保存空组合将移除此 Virtual 的全部策略贡献，其他 Virtual 的贡献保留。</Alert>}
                <FieldHint>保存后沿上层 Virtual 更新全部实际跟随账户。移除某项时撤掉其贡献，其他贡献保留。</FieldHint>
                {canEdit && <div className="flex flex-col gap-3 border-t border-border-soft pt-4 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between">
                  <div className="flex flex-wrap gap-2">
                    <Button type="submit" variant="primary" disabled={!name.trim() || !validShares || !!compositionError || (!!selected && !dirty)}><Save size={15} /> {saving ? '正在保存…' : selected ? '保存并同步' : '创建账户'}</Button>
                    <Button type="button" disabled={!dirty && !!selected} onClick={() => select(selected || accounts[0]?.virtual_id || '')}>{selected ? '撤销修改' : '取消新建'}</Button>
                  </div>
                  {selectedAccount && <Button type="button" variant="danger" disabled={selectedAccount.followers.length > 0 || selectedAccount.parents.length > 0} title={selectedAccount.parents.length ? '请先从上层 Virtual 中移除此引用' : selectedAccount.followers.length ? '请先从跟随账户中移除此 Virtual' : undefined} onClick={() => void withWrite(async () => {
                    await deleteVirtualAccount(selected)
                    const next = await listVirtualAccounts()
                    setAccounts(next)
                    openAccount(next[0])
                    return 'Virtual 账户已删除。'
                  })}><Trash2 size={15} /> 删除账户</Button>}
                </div>}
              </fieldset>
            </form>
          </CardContent>
        </Card>

        {selectedAccount && <Card className="min-w-0">
          <CardHeader>
            <CardTitle>管理授权</CardTitle>
            <CardDescription>创建者：{selectedAccount.owner_username ?? '管理员维护'}{selectedAccount.created_by_user_id === user.user_id ? '（你）' : ''}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            <FieldHint>获授权用户可修改和删除此 Virtual。创建者与管理员可以授予或撤销管理权限；实际账户和仓位策略仍使用各自的权限。</FieldHint>
            {selectedAccount.can_manage_grants ? <>
              <div className="grid gap-2 sm:grid-cols-2">
                {grantees.filter((grantee) => grantee.user_id !== selectedAccount.created_by_user_id).map((grantee) => <label key={grantee.user_id} className="flex min-w-0 items-center gap-3 rounded-lg border border-border px-3 py-2 text-sm">
                  <input type="checkbox" disabled={saving} checked={grantUserIds.includes(grantee.user_id)} onChange={(event) => setGrantUserIds((ids) => event.target.checked ? [...ids, grantee.user_id] : ids.filter((id) => id !== grantee.user_id))} />
                  <span className="break-all">{grantee.username}</span>
                </label>)}
              </div>
              <Button type="button" disabled={saving || !grantsDirty} onClick={() => void withWrite(async () => {
                await saveVirtualGrants(selectedAccount.virtual_id, grantUserIds)
                await reload()
                return '管理授权已保存。'
              })}><Save size={15} /> 保存授权</Button>
            </> : <p className="text-sm text-muted">获授权用户：{selectedAccount.managers.map((manager) => manager.username).join('、') || '暂无'}</p>}
          </CardContent>
        </Card>}

        {selectedAccount && <Card className="min-w-0">
          <CardHeader>
            <CardTitle className="flex items-center gap-2"><Users size={16} /> 直接跟随账户<Badge>{selectedAccount.followers.length}</Badge></CardTitle>
            <CardDescription>组合更新：{timestampUs(selectedAccount.updated_at_us)} · 同步状态每 10 秒刷新</CardDescription>
          </CardHeader>
          <CardContent>
            {selectedAccount.parents.length > 0 && <p className="mb-3 text-sm text-muted">上层 Virtual：{selectedAccount.parents.join('、')}。子组合修改会同步到跟随这些上层组合的实际账户。</p>}
            {selectedAccount.followers.length === 0 ? <p className="text-sm leading-relaxed text-muted">暂无直接跟随账户。可由上层 Virtual 引用，也可在实际账户的策略启用页选择跟随。</p> : <div className="grid gap-3 xl:grid-cols-2">{selectedAccount.followers.map((follower) => <div key={follower.source_id} className="min-w-0 rounded-xl border border-border p-4">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <a href={routes.configBindings(follower.source_id)} className="min-w-0 break-all text-sm font-medium text-brand">{follower.account || follower.source_id} →</a>
                <Badge tone={follower.pending_publishes.length ? 'warning' : 'success'}>{follower.pending_publishes.length ? `待同步 ${follower.pending_publishes.length} 条` : '已同步'}</Badge>
              </div>
              <p className="mt-2 text-sm text-muted">跟随倍率：{follower.multiplier}x</p>
              {follower.pending_publishes.map((pending) => <p key={pending.binding_name} className="mt-1 break-words text-xs text-muted">{pending.binding_name}：{pending.error ?? '等待发布'}</p>)}
            </div>)}</div>}
            {selectedAccount.followers.length > 0 && canEdit && <FieldHint className="mt-3">删除此 Virtual 账户前，请先从以上跟随账户中移除此 Virtual。</FieldHint>}
          </CardContent>
        </Card>}
      </div>
    </div>
  </AppShell>
}
