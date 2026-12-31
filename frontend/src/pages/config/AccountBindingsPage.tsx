import { confirmAlgorithmChange } from '../../lib/accountBindings'
import { TheoryMode } from '../../components/TheoryMode'
import { withTheoryMode } from '../../lib/navComparison'
import { estimatedFundingOnly } from '../../lib/executionGroups'
import { accountVenueLabel } from '../../lib/workspace'
import { CheckCircle2, Gauge, Layers3, LoaderCircle, Plus, Power, RotateCcw, Save, SlidersHorizontal, Trash2 } from 'lucide-react'
import { useCallback, useEffect, useMemo, useState } from 'react'
import {
  deleteAccountBinding,
  getAccountContractLeverage,
  getAccountExecOrderRateLimits,
  getAccountStudio,
  getDashboard,
  listPositionAccess,
  nativeEventId,
  publishAccountBinding,
  readdNativeStrategies,
  resumeNativeStrategies,
  retireNativeStrategies,
  saveAccountBinding,
  saveAccountContractLeverage,
  saveAccountExecOrderRateLimits,
  saveBindingShares,
  stopNativeStrategies,
} from '../../api'
import {
  ContractLeveragePanel,
  ContractLeverageToolbar,
  NativeContractRatesPanel,
} from '../../components/ContractLeveragePanel'
import { FundingSettingsPanel } from '../../components/FundingSettingsPanel'
import { PositionReportPanel } from '../../components/PositionReportPanel'
import { AccountFollowPanel } from '../../components/AccountFollowPanel'
import { BindingTargetPreview } from '../../components/BindingTargetPreview'
import { AccountStrategySharesHistory } from '../../components/AccountStrategySharesHistory'
import { ConfigShell } from '../../components/ConfigShell'
import { Alert } from '../../components/ui/Badge'
import { Button } from '../../components/ui/Button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../../components/ui/Card'
import { FieldHint, Input, Label, Select } from '../../components/ui/Field'
import { useConfigWrite } from '../../hooks/useConfigWrite'
import { useStrategyCatalog } from '../../hooks/useStrategyCatalog'
import { readSourceId, routes } from '../../lib/routes'
import { accountSignalConfigPath } from '../../lib/signalConfigLinks'
import { executionMarketLabel, executionSymbolPlaceholder, isNativeFuturesVenue, symbolMatchesExecMarket } from '../../format'
import type { AccountBinding, AccountStudio, DashboardSnapshot, ExecOrderRateLimits } from '../../types'

const MAX_EXEC_ORDER_RATE_LIMIT = 2_147_483_647

function parseExecOrderRateLimit(value: string) {
  if (!/^\d+$/.test(value.trim())) return null
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed <= MAX_EXEC_ORDER_RATE_LIMIT ? parsed : null
}

export function AccountBindingsPage() {
  const initialSource = readSourceId()
  const { positions, orders, loading: catalogLoading, error: catalogError, reloadCatalog } =
    useStrategyCatalog()
  const { saving, error: writeError, notice, withWrite, setError: setWriteError, setNotice } = useConfigWrite()
  const [dashboard, setDashboard] = useState<DashboardSnapshot | null>(null)
  const [bindableStrategies, setBindableStrategies] = useState<Set<string>>(new Set())
  const [studio, setStudio] = useState<AccountStudio | null>(null)
  const [execOrderRateLimits, setExecOrderRateLimits] = useState<ExecOrderRateLimits | null>(null)
  const [execOrderRateLimitPerMin, setExecOrderRateLimitPerMin] = useState('')
  const [execOrderRateLimit10s, setExecOrderRateLimit10s] = useState('')
  const [change, setChange] = useState<{
    source: string; binding: string; order: string; status: 'pending' | 'saved' | 'error'; message: string
  } | null>(null)
  const [shareDrafts, setShareDrafts] = useState<Record<string, string>>({})
  const [sourceId, setSourceId] = useState(initialSource)
  const [contractSymbol, setContractSymbol] = useState('')
  const [contractLeverage, setContractLeverage] = useState('5')
  const [queriedContractLeverage, setQueriedContractLeverage] = useState<string | null>(null)
  const [newPosition, setNewPosition] = useState('')
  const [newOrder, setNewOrder] = useState('')
  const [newShares, setNewShares] = useState('1')
  const [experimentalToken, setExperimentalToken] = useState('')
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)

  const publicAccounts = useMemo(() => (dashboard?.accounts ?? []).filter(a =>
    a.enabled && a.access_level === 'configure' && (a.configurable || a.kind === 'paper' || isNativeFuturesVenue(a.venue))
  ), [dashboard])
  const accounts = useMemo(() => publicAccounts.flatMap(a => a.execution_sources?.length ? a.execution_sources : [a]), [publicAccounts])
  const selectedPublicAccount = publicAccounts.find(a => a.source_id === sourceId || a.execution_sources?.some(leg => leg.source_id === sourceId))


  const boundNames = useMemo(
    () => new Set((studio?.bindings ?? []).map((binding) => binding.position_strategy_name)),
    [studio],
  )
  const following = studio?.configuration.mode === 'follow'
  const selectedAccount = accounts.find((account) => account.source_id === sourceId)
  const native = isNativeFuturesVenue(selectedAccount?.venue)
  const bindingEditsDisabled = native || !studio || studio.source_id !== sourceId || following || (studio?.pending_publishes.length ?? 0) > 0

  // New bindings require strategy configure permission; the access list is
  // already filtered to configurable strategies for non-admin sessions.
  const availablePositions = useMemo(
    () =>
      positions.filter(
        (item) => !boundNames.has(item.strategy_name) && bindableStrategies.has(item.strategy_name)
          && !!selectedAccount && (selectedAccount.target_proxy_enabled || Object.keys(item.targets).every((symbol) => symbolMatchesExecMarket(selectedAccount.venue, symbol))),
      ),
    [boundNames, positions, bindableStrategies, selectedAccount],
  )
  const parsedNewShares = Number(newShares)
  const validNewShares =
    newShares.trim() !== '' && Number.isFinite(parsedNewShares) && parsedNewShares >= 0
  const parsedExecOrderRateLimitPerMin = parseExecOrderRateLimit(execOrderRateLimitPerMin)
  const parsedExecOrderRateLimit10s = parseExecOrderRateLimit(execOrderRateLimit10s)
  const validExecOrderRateLimits =
    parsedExecOrderRateLimitPerMin !== null && parsedExecOrderRateLimit10s !== null
  const execOrderRateLimitsChanged =
    validExecOrderRateLimits &&
    execOrderRateLimits !== null &&
    (parsedExecOrderRateLimitPerMin !== execOrderRateLimits.exec_order_rate_limit_per_min ||
      parsedExecOrderRateLimit10s !== execOrderRateLimits.exec_order_rate_limit_10s)

  useEffect(() => {
    const controller = new AbortController()
    Promise.all([getDashboard(controller.signal), listPositionAccess(controller.signal)])
      .then(([snapshot, access]) => {
        setDashboard(snapshot)
        setBindableStrategies(new Set(access.map((item) => item.strategy_name)))
        setError(null)
      })
      .catch((reason: unknown) => {
        if (reason instanceof DOMException && reason.name === 'AbortError') return
        setError(reason instanceof Error ? reason.message : String(reason))
      })
      .finally(() => setLoading(false))
    return () => controller.abort()
  }, [])

  useEffect(() => {
    if (!accounts.length) return
    if (!accounts.some((account) => account.source_id === sourceId)) {
      setSourceId(accounts.find(a => a.source_id === initialSource)?.source_id || dashboard?.accounts?.find(a => a.source_id === initialSource)?.execution_sources?.[0]?.source_id || accounts[0].source_id)
    }
  }, [accounts, dashboard, initialSource, sourceId])

  useEffect(() => {
    if (!selectedPublicAccount || !accounts.some(a => a.source_id === sourceId)) return
    window.history.replaceState({}, '', routes.configBindings(selectedPublicAccount.source_id))
  }, [accounts, selectedPublicAccount, sourceId])

  useEffect(() => {
    if (newPosition) return
    if (availablePositions[0]) setNewPosition(availablePositions[0].strategy_name)
  }, [availablePositions, newPosition])

  useEffect(() => {
    if (newOrder) return
    if (orders[0]) setNewOrder(orders[0].strategy_name)
  }, [newOrder, orders])

  const applyStudio = useCallback((next: AccountStudio) => {
    setStudio(next)
    setShareDrafts(
      Object.fromEntries(next.bindings.map((binding) => [binding.binding_name, String(binding.shares)])),
    )
  }, [])

  const applyExecOrderRateLimits = useCallback((next: ExecOrderRateLimits) => {
    setExecOrderRateLimits(next)
    setExecOrderRateLimitPerMin(String(next.exec_order_rate_limit_per_min))
    setExecOrderRateLimit10s(String(next.exec_order_rate_limit_10s))
  }, [])

  const loadStudio = useCallback(async (nextSourceId: string, signal?: AbortSignal) => {
    const next = await getAccountStudio(nextSourceId, signal)
    applyStudio(next)
    return next
  }, [applyStudio])

  useEffect(() => {
    setChange(null)
    setWriteError(null)
    setNotice(null)
  }, [sourceId, setNotice, setWriteError])

  useEffect(() => {
    if (!sourceId) {
      setStudio(null)
      setExecOrderRateLimits(null)
      setExecOrderRateLimitPerMin('')
      setExecOrderRateLimit10s('')
      setQueriedContractLeverage(null)
      return
    }
    if (!accounts.some(account => account.source_id === sourceId)) return
    setStudio(null)
    setExecOrderRateLimits(null)
    setQueriedContractLeverage(null)
    if (native) {
      setExecOrderRateLimitPerMin('')
      setExecOrderRateLimit10s('')
    }
    const controller = new AbortController()
    Promise.all([
      loadStudio(sourceId, controller.signal),
      native ? Promise.resolve(null) : getAccountExecOrderRateLimits(sourceId, controller.signal),
    ])
      .then(([, limits]) => {
        if (limits) applyExecOrderRateLimits(limits)
        setError(null)
      })
      .catch((reason: unknown) => {
        if (reason instanceof DOMException && reason.name === 'AbortError') return
        setError(reason instanceof Error ? reason.message : String(reason))
      })
    return () => controller.abort()
  }, [accounts, applyExecOrderRateLimits, loadStudio, native, sourceId])

  // CN netting members follow crypto bindings: stop sends zero targets now and
  // 恢复 lifts it; a stopped member can be deleted at once (Exec closes what it
  // still holds) and added back later under the same name.
  const nativeMembersEditable = native && !!studio && studio.source_id === sourceId && !!studio.native_netting
  const nativeActionLabel = { stop: '停止并清仓', resume: '恢复', retire: '删除配置', readd: '重新启用' } as const

  async function changeNativeMember(
    name: string,
    strategyGroup: string | null | undefined,
    action: 'stop' | 'resume' | 'retire' | 'readd',
  ) {
    if (!studio?.native_netting || !strategyGroup) throw new Error('策略归因账本暂不可用，请刷新后重试。')
    const change = {
      event_id: nativeEventId(action),
      expected_revision: studio.native_netting.revision,
      strategy_group: strategyGroup,
      members: [name],
      note: `${nativeActionLabel[action]} ${name}（策略启用页）`,
    }
    if (action === 'stop') await stopNativeStrategies(sourceId, change)
    else if (action === 'resume') await resumeNativeStrategies(sourceId, change)
    else if (action === 'retire') await retireNativeStrategies(sourceId, change)
    else await readdNativeStrategies(sourceId, change)
    await loadStudio(sourceId)
    await reloadCatalog()
  }

  async function changeAlgorithm(binding: AccountBinding, order: string) {
    if (saving || binding.source_id !== sourceId || binding.order_strategy_name === order) return
    const key = { source: sourceId, binding: binding.binding_name, order }
    setChange({ ...key, status: 'pending', message: `正在保存 ${order}…` })
    await withWrite(async () => {
      try {
        const next = await confirmAlgorithmChange(binding, order,
          () => saveAccountBinding(sourceId, binding.binding_name, binding.position_strategy_name,
            order, binding.shares, experimentalToken, AbortSignal.timeout(15_000)),
          () => getAccountStudio(sourceId, AbortSignal.timeout(5_000)),
        )
        // Keep unsaved share edits separate from the confirmed binding.
        setStudio(next)
        setShareDrafts(current => Object.fromEntries(next.bindings.map(row => {
          const draft = current[row.binding_name]
          const previous = studio?.bindings.find(item => item.binding_name === row.binding_name)
          const edited = draft != null && draft !== String(previous?.shares)
          return [row.binding_name, edited ? draft : String(row.shares)]
        })))
        setExperimentalToken('')
        const message = binding.shares === 0
          ? `已保存 ${order}，策略仍为停用状态`
          : `已保存 ${order}，下次信号将使用该算法。重新发布会立即推送当前目标。`
        setChange({ ...key, status: 'saved', message })
        return message
      } catch (reason) {
        const message = reason instanceof Error ? reason.message : String(reason)
        setChange({ ...key, status: 'error', message })
        throw reason
      }
    })
  }

  async function bindExecution(
    positionStrategyName: string,
    orderStrategyName: string,
    shares: number,
  ) {
    const next = await saveAccountBinding(
      sourceId,
      positionStrategyName,
      positionStrategyName,
      orderStrategyName,
      shares,
      experimentalToken,
    )
    applyStudio(next)
  }

  return (
    <ConfigShell
      section="bindings"
      title="策略启用"
      description="把仓位策略挂到本账户，指定执行算法后发布。策略名与仓位策略名相同。"
      saving={saving}
      error={error ?? catalogError ?? writeError}
      notice={notice}
    >
      <Alert tone="warning" className="mb-2">
        <strong className="font-medium">逻辑说明：</strong>
        先在「仓位策略」里定义目标仓位 → 在「下单策略」里维护执行算法模板（如 default_order）→
        在这里为每条策略配置份数。
        {selectedAccount?.target_proxy_enabled
          ? ' 当前账户启用了 Bybit 过滤与单位换算：发布数量 = 原始 qty × 合约单位系数 × 份数；不支持的 symbol 会被过滤。'
          : ` 发布数量 = 原始 qty × 份数。${selectedAccount ? ` 当前账户只管理${executionMarketLabel(selectedAccount.venue)}合约，新增绑定只列出对应市场的仓位策略。` : ''}`}
      </Alert>

      {loading || catalogLoading ? (
        <Card>
          <CardContent className="flex items-center justify-center gap-2 py-16 text-sm text-muted">
            <LoaderCircle size={18} className="animate-spin-slow" />
            正在加载
          </CardContent>
        </Card>
      ) : accounts.length === 0 ? (
        <Alert tone="warning">当前没有可配置的账户。</Alert>
      ) : (
        <div className="space-y-6">
          <Card>
            <CardContent className="grid gap-4 pt-5 md:grid-cols-2">
              <Label className="max-w-xl">
                账户
                <Select
                  disabled={saving}
                  value={selectedPublicAccount?.source_id ?? ''}
                  onChange={event => {
                    const next = publicAccounts.find(a => a.source_id === event.target.value)
                    if (next) setSourceId(next.execution_sources?.[0]?.source_id ?? next.source_id)
                  }}
                >
                  {publicAccounts.map(entry => <option key={entry.source_id} value={entry.source_id}>{entry.account}</option>)}
                </Select>
              </Label>
              {!!selectedPublicAccount?.execution_sources?.length && <Label>交易市场
                <Select aria-label="交易市场" disabled={saving} value={sourceId} onChange={event => setSourceId(event.target.value)}>
                  {selectedPublicAccount.execution_sources.map(leg => <option key={leg.source_id} value={leg.source_id}>{accountVenueLabel(leg.venue)}</option>)}
                </Select>
              </Label>}
              {studio?.configuration?.mode !== 'follow' && <Label className="max-w-xl">
                实验算法 Token
                <Input
                  type="password"
                  autoComplete="off"
                  value={experimentalToken}
                  disabled={native}
                  onChange={(event) => setExperimentalToken(event.target.value)}
                />
                <FieldHint>首次启用、切换或重新启用 POV/Chase 时使用。</FieldHint>
              </Label>}
              {selectedAccount?.strategy_twap_enabled != null && <div className="md:col-span-2">
                <TheoryMode key={selectedAccount.source_id} account={selectedAccount} onChange={(id, enabled) =>
                  setDashboard(current => withTheoryMode(current, id, enabled))} />
              </div>}
            </CardContent>
          </Card>
          {!native && !selectedPublicAccount?.execution_sources?.length && !estimatedFundingOnly(sourceId) && <FundingSettingsPanel key={sourceId} sourceId={sourceId} />}
          {!native && sourceId && <PositionReportPanel key={`report-${sourceId}`} sourceId={sourceId} />}
          <fieldset className="contents" disabled={native || saving} onSubmitCapture={native ? event => {
            event.preventDefault()
            event.stopPropagation()
          } : undefined}>
            <AccountFollowPanel sourceId={sourceId} studio={studio} onChange={applyStudio} />
          </fieldset>
          <AccountStrategySharesHistory key={sourceId} sourceId={sourceId} revision={studio} />
          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2">
                <Gauge size={16} /> 账户 Exec 报单限频
              </CardTitle>
              <CardDescription>
                Batch、POV、Chase 新单和 Chase 改单共享账户额度。
              </CardDescription>
            </CardHeader>
            <CardContent>
              <form
                className="grid max-w-2xl items-end gap-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto]"
                onSubmit={(event) => {
                  event.preventDefault()
                  if (native || !validExecOrderRateLimits) return
                  void withWrite(async () => {
                    const next = await saveAccountExecOrderRateLimits(
                      sourceId,
                      parsedExecOrderRateLimitPerMin,
                      parsedExecOrderRateLimit10s,
                    )
                    applyExecOrderRateLimits(next)
                    return `已更新账户报单限频：60 秒 ${next.exec_order_rate_limit_per_min}，10 秒 ${next.exec_order_rate_limit_10s}`
                  })
                }}
              >
                <Label>
                  60 秒请求上限
                  <Input
                    type="number"
                    inputMode="numeric"
                    min="0"
                    max={MAX_EXEC_ORDER_RATE_LIMIT}
                    step="1"
                    value={execOrderRateLimitPerMin}
                    disabled={native}
                    onChange={(event) => setExecOrderRateLimitPerMin(event.target.value)}
                  />
                </Label>
                <Label>
                  10 秒请求上限
                  <Input
                    type="number"
                    inputMode="numeric"
                    min="0"
                    max={MAX_EXEC_ORDER_RATE_LIMIT}
                    step="1"
                    value={execOrderRateLimit10s}
                    disabled={native}
                    onChange={(event) => setExecOrderRateLimit10s(event.target.value)}
                  />
                </Label>
                <Button
                  type="submit"
                  variant="primary"
                  disabled={native || saving || !execOrderRateLimitsChanged}
                >
                  <Save size={15} /> 保存
                </Button>
                <FieldHint className="sm:col-span-3">
                  {native ? '此账户暂无可查询的报单限频数据。' : '0 表示关闭对应窗口；保存后由 Exec 风控参数热加载，最长约 60 秒生效。'}
                </FieldHint>
              </form>
            </CardContent>
          </Card>
          {native ? <NativeContractRatesPanel key={sourceId} sourceId={sourceId} disabled={saving} /> : <ContractLeveragePanel
            toolbar={
              <ContractLeverageToolbar
                symbolPlaceholder={executionSymbolPlaceholder(selectedAccount?.venue ?? '')}
                symbol={contractSymbol}
                contractLeverage={contractLeverage}
                queriedLeverage={queriedContractLeverage}
                saving={saving}
                onSymbolChange={(value) => {
                  setContractSymbol(value)
                  setQueriedContractLeverage(null)
                }}
                onContractLeverageChange={setContractLeverage}
                onQuery={() =>
                  void withWrite(async () => {
                    const next = await getAccountContractLeverage(sourceId, contractSymbol)
                    setContractSymbol(next.symbol)
                    setContractLeverage(String(next.contract_leverage))
                    setQueriedContractLeverage(String(next.contract_leverage))
                    const recorded =
                      next.recorded_contract_leverage == null
                        ? '本地无上次设置'
                        : `本地上次设置 ${next.recorded_contract_leverage}x`
                    return `交易所 ${next.symbol} 当前合约杠杆 ${next.contract_leverage}x（${recorded}）`
                  })
                }
                onSave={() =>
                  void withWrite(async () => {
                    const next = await saveAccountContractLeverage(
                      sourceId,
                      contractSymbol,
                      Number(contractLeverage),
                    )
                    setContractSymbol(next.symbol)
                    setContractLeverage(String(next.contract_leverage))
                    setQueriedContractLeverage(String(next.contract_leverage))
                    return `已将 ${next.symbol} 合约杠杆设为 ${next.contract_leverage}x`
                  })
                }
              />
            }
          />}

          {!bindingEditsDisabled && <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2">
                <Plus size={16} /> 启用新策略
              </CardTitle>
              <CardDescription>选择一条尚未在本账户启用的仓位策略，并指定执行算法。</CardDescription>
            </CardHeader>
            <CardContent>
              {availablePositions.length === 0 ? (
                <p className="text-sm text-muted">
                  所有仓位策略都已启用。如需新增，请先在
                  <a href={routes.configPosition} className="mx-1 font-medium text-brand">
                    仓位策略
                  </a>
                  页创建。
                </p>
              ) : (
                <form
                  className="grid gap-4 md:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)_7.5rem_auto]"
                  onSubmit={(event) => {
                    event.preventDefault()
                    void withWrite(async () => {
                      await bindExecution(newPosition, newOrder, parsedNewShares)
                      setNewPosition('')
                      setNewShares('1')
                      setExperimentalToken('')
                    })
                  }}
                >
                  <Label>
                    仓位策略
                    <Select value={newPosition} onChange={(event) => setNewPosition(event.target.value)}>
                      {availablePositions.map((item) => (
                        <option key={item.strategy_name} value={item.strategy_name}>
                          {item.strategy_name}
                        </option>
                      ))}
                    </Select>
                    <FieldHint>策略的执行名称；仓位更新后按这个名字自动同步。</FieldHint>
                  </Label>
                  <Label>
                    执行算法
                    <Select value={newOrder} onChange={(event) => setNewOrder(event.target.value)}>
                      {orders.map((item) => (
                        <option key={item.strategy_name} value={item.strategy_name}>
                          {item.strategy_name} ({item.order_parameters.algorithm.toUpperCase()})
                        </option>
                      ))}
                    </Select>
                    <FieldHint>通常选 default_order，多条策略可共用。</FieldHint>
                  </Label>
                  <Label>
                    份数
                    <Input
                      value={newShares}
                      inputMode="decimal"
                      onChange={(event) => setNewShares(event.target.value)}
                    />
                    <FieldHint>0 表示保持停用，不自动发布</FieldHint>
                  </Label>
                  <Button
                    type="submit"
                    variant="primary"
                    className="md:self-end"
                    disabled={saving || !newPosition || !newOrder || !validNewShares}
                  >
                    <Plus size={15} /> 启用
                  </Button>
                </form>
              )}
            </CardContent>
          </Card>}

          <div className="space-y-4">
            <div className="flex items-center gap-2 text-sm font-medium text-ink">
              <Layers3 size={16} className="text-brand" />
              策略配置
            </div>
            {(studio?.bindings ?? []).length === 0 ? (
              <Card>
                <CardContent className="py-12 text-center text-sm text-muted">
                  本账户还没有启用的策略。请在上方添加。
                </CardContent>
              </Card>
            ) : (
              (studio?.bindings ?? []).map((binding) => {
                const update = change?.source === sourceId && change.binding === binding.binding_name ? change : null
                const pending = update?.status === 'pending'
                const shareDraft = shareDrafts[binding.binding_name] ?? String(binding.shares)
                const parsedShares = Number(shareDraft)
                const validShares =
                  shareDraft.trim() !== '' && Number.isFinite(parsedShares) && parsedShares >= 0
                const sharesChanged = validShares && parsedShares !== binding.shares
                const signalConfigPath = accountSignalConfigPath(selectedPublicAccount?.source_id ?? sourceId, binding.position_strategy_name)
                const stopped = native ? !!binding.native_stopped : binding.shares === 0
                return <Card key={binding.binding_name}>
                  <CardContent className="space-y-4 pt-5">
                    <div className="flex flex-wrap items-start justify-between gap-3">
                      <div>
                        <p className="text-base font-semibold text-ink">{binding.position_strategy_name}</p>
                        <p className="mt-1 flex items-center gap-1.5 text-sm text-muted">
                          <SlidersHorizontal size={14} />
                          {pending ? '正在切换至 ' + update.order : '执行算法 ' + (binding.order_strategy_name || '模板不可见')}
                        </p>
                      </div>
                      <span
                        className={
                          stopped
                            ? 'rounded-full bg-slate-100 px-3 py-1 text-sm font-semibold text-subtle'
                            : 'rounded-full bg-brand-soft px-3 py-1 text-sm font-semibold text-brand'
                        }
                      >
                        {native ? (stopped ? '已停止' : '手数归因') : binding.shares === 0 ? '已停止' : `${binding.shares} 份`}
                      </span>
                    </div>
                    <div className="flex flex-wrap items-end gap-3">
                      {!bindingEditsDisabled && <>
                        <Label className="min-w-[200px] flex-1">
                          更换执行算法
                          <Select
                            disabled={saving}
                            aria-busy={pending}
                            value={pending ? update.order : binding.order_strategy_name}
                            onChange={(event) => void changeAlgorithm(binding, event.currentTarget.value)}
                          >
                            {!orders.some(item => item.strategy_name === binding.order_strategy_name) && (
                              <option value={binding.order_strategy_name} disabled>{binding.order_strategy_name || '模板不可见'}</option>
                            )}
                            {orders.map((item) => (
                              <option key={item.strategy_name} value={item.strategy_name}>
                                {item.strategy_name} ({item.order_parameters.algorithm.toUpperCase()})
                              </option>
                            ))}
                          </Select>
                          {update && (update.status !== 'saved' || update.order === binding.order_strategy_name) && (
                            <span role={update.status === 'error' ? 'alert' : 'status'}
                              className={update.status === 'error' ? 'text-danger' : 'text-muted'}>
                              {update.message}
                            </span>
                          )}
                        </Label>
                        <Label className="w-32">
                          份数
                          <Input
                            inputMode="decimal"
                            value={shareDraft}
                            onChange={(event) =>
                              setShareDrafts((current) => ({
                                ...current,
                                [binding.binding_name]: event.target.value,
                              }))
                            }
                          />
                        </Label>
                        <div className="flex flex-wrap gap-2">
                          <Button
                            type="button"
                            variant="secondary"
                            disabled={saving || !sharesChanged}
                            onClick={() =>
                              void withWrite(async () => {
                                const next = await saveBindingShares(
                                  sourceId,
                                  binding.binding_name,
                                  parsedShares,
                                  experimentalToken,
                                )
                                applyStudio(next)
                                setExperimentalToken('')
                                return parsedShares === 0
                                  ? `已停止 ${binding.binding_name}；零目标已发送，后续仓位更新将跳过此账户绑定`
                                  : `已将 ${binding.binding_name} 设为 ${parsedShares} 份；下次仓位更新或手动重推生效`
                              })
                            }
                          >
                            {parsedShares === 0 ? <Power size={15} /> : <Save size={15} />}
                            {parsedShares === 0 ? '停止并清仓' : '保存份数'}
                          </Button>
                        </div>
                      </>}
                      <div className="flex flex-wrap gap-2">
                        {signalConfigPath && (
                          <a href={signalConfigPath} className="inline-flex items-center gap-2 rounded-md border border-border px-3 py-2 text-sm font-medium text-ink hover:bg-canvas">
                            <SlidersHorizontal size={15} /> 信号配置
                          </a>
                        )}
                        <Button
                          type="button"
                          variant="primary"
                          disabled={native || saving || (studio?.pending_publishes.length ?? 0) > 0}
                          onClick={() =>
                            void withWrite(async () => {
                              await publishAccountBinding(sourceId, binding.binding_name)
                            })
                          }
                        >
                          <CheckCircle2 size={15} />
                          {binding.shares === 0 ? '重推清仓目标' : '重新发布'}
                        </Button>
                        {!bindingEditsDisabled && binding.shares > 0 && parsedShares !== 0 && (
                          <Button
                            type="button"
                            variant="ghost"
                            disabled={saving}
                            onClick={() =>
                              void withWrite(async () => {
                                const next = await saveBindingShares(sourceId, binding.binding_name, 0)
                                applyStudio(next)
                                return `已停止 ${binding.binding_name}；零目标已发送，平仓成交继续归属原策略`
                              })
                            }
                          >
                            <Power size={15} /> 停止并清仓
                          </Button>
                        )}
                        {!bindingEditsDisabled && binding.shares === 0 && (
                          <Button
                            type="button"
                            variant="ghost"
                            disabled={saving}
                            onClick={() =>
                              void withWrite(async () => {
                                await deleteAccountBinding(sourceId, binding.binding_name)
                                const next = await getAccountStudio(sourceId)
                                applyStudio(next)
                                return `已删除 ${binding.binding_name} 的策略绑定；当前清仓目标保持不变`
                              })
                            }
                          >
                            <Trash2 size={15} /> 删除配置
                          </Button>
                        )}
                        {nativeMembersEditable && !stopped && (
                          <Button
                            type="button"
                            variant="ghost"
                            disabled={saving}
                            onClick={() =>
                              void withWrite(async () => {
                                await changeNativeMember(binding.position_strategy_name, binding.strategy_group, 'stop')
                                return `已停止 ${binding.binding_name}；零目标已发送，平仓成交继续归属原策略`
                              })
                            }
                          >
                            <Power size={15} /> 停止并清仓
                          </Button>
                        )}
                        {nativeMembersEditable && stopped && (
                          <Button
                            type="button"
                            variant="ghost"
                            disabled={saving}
                            onClick={() =>
                              void withWrite(async () => {
                                await changeNativeMember(binding.position_strategy_name, binding.strategy_group, 'resume')
                                return `已恢复 ${binding.binding_name}；最新提交的目标已重新发送`
                              })
                            }
                          >
                            <RotateCcw size={15} /> 恢复
                          </Button>
                        )}
                        {nativeMembersEditable && stopped && (
                          <Button
                            type="button"
                            variant="ghost"
                            disabled={saving}
                            onClick={() =>
                              void withWrite(async () => {
                                await changeNativeMember(binding.position_strategy_name, binding.strategy_group, 'retire')
                                return `已删除 ${binding.binding_name} 的策略配置；剩余持仓由 Exec 清仓，历史净值保留`
                              })
                            }
                          >
                            <Trash2 size={15} /> 删除配置
                          </Button>
                        )}
                      </div>
                    </div>
                    <BindingTargetPreview key={`${sourceId}:${binding.binding_name}:${binding.updated_at_us}:${positions.find((p) => p.strategy_name === binding.position_strategy_name)?.updated_at_us}`} sourceId={sourceId} bindingName={binding.binding_name} />
                  </CardContent>
                </Card>
              })
            )}
            {nativeMembersEditable && (studio?.native_netting?.deleted ?? []).length > 0 && (
              <Card>
                <CardHeader>
                  <CardTitle>已删除的策略</CardTitle>
                  <CardDescription>重新启用后按原名字加回原分组，目标从 0 开始，等待下一次推送。</CardDescription>
                </CardHeader>
                <CardContent className="space-y-2">
                  {(studio?.native_netting?.deleted ?? []).map((member) => (
                    <div key={member.position_strategy_name} className="flex flex-wrap items-center justify-between gap-3">
                      <span className="text-sm text-ink">{member.position_strategy_name}</span>
                      <Button
                        type="button"
                        variant="ghost"
                        disabled={saving || !member.strategy_group}
                        onClick={() =>
                          void withWrite(async () => {
                            await changeNativeMember(member.position_strategy_name, member.strategy_group, 'readd')
                            return `已重新启用 ${member.position_strategy_name}`
                          })
                        }
                      >
                        <RotateCcw size={15} /> 重新启用
                      </Button>
                    </div>
                  ))}
                </CardContent>
              </Card>
            )}
          </div>
        </div>
      )}
    </ConfigShell>
  )
}
