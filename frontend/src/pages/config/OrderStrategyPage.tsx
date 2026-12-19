import { LoaderCircle, Save, Trash2 } from 'lucide-react'
import { useState } from 'react'
import { deleteOrderStrategy, saveOrderStrategy } from '../../api'
import { useAuth } from '../../components/AuthGate'
import { ConfigShell } from '../../components/ConfigShell'
import { OrderParametersForm } from '../../components/OrderParametersForm'
import { StrategyPicker } from '../../components/StrategyPicker'
import { Alert } from '../../components/ui/Badge'
import { Button } from '../../components/ui/Button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../../components/ui/Card'
import { FieldHint, Input, Label } from '../../components/ui/Field'
import { useConfigWrite } from '../../hooks/useConfigWrite'
import { useStrategyCatalog } from '../../hooks/useStrategyCatalog'
import { formatPacedTwapMinutes } from '../../lib/executionTiming'
import { DEFAULT_ORDER_STRATEGY_NAME, orderParameterMeta } from '../../lib/orderParametersMeta'
import { emptyOrder } from '../../lib/strategyDefaults'
import type { CatalogOrderStrategy } from '../../types'

export function OrderStrategyPage() {
  const { user } = useAuth()
  const { orders, loading, error, reloadCatalog, applySavedOrder } = useStrategyCatalog()
  const { saving, error: writeError, notice, withWrite } = useConfigWrite()
  const [orderDraft, setOrderDraft] = useState<CatalogOrderStrategy | null>(null)
  const [experimentalToken, setExperimentalToken] = useState('')
  function selectOrder(order: CatalogOrderStrategy) {
    const url = new URL(window.location.href)
    if (order.strategy_name) url.searchParams.set('template', order.strategy_name)
    else url.searchParams.delete('template')
    window.history.replaceState(null, '', url)
    setOrderDraft(order)
    setExperimentalToken('')
  }
  const template = new URLSearchParams(window.location.search).get('template')
  const selectedOrder = orderDraft
    ?? orders.find((entry) => entry.strategy_name === template)
    ?? orders.find((entry) => entry.strategy_name === DEFAULT_ORDER_STRATEGY_NAME)
    ?? emptyOrder()
  const originalOrder = orders.find((entry) => entry.strategy_name === selectedOrder.strategy_name)
  const canEdit = !originalOrder || originalOrder.can_configure === true
  const owner = originalOrder ? (originalOrder.owner ?? '共享模板') : user?.username
  const isExperimental = ['pov', 'chase'].includes(selectedOrder.order_parameters.algorithm)

  return (
    <ConfigShell
      section="order"
      title="下单策略"
      description="维护 Exec 执行参数模板。命名建议 default_ 前缀；多条仓位策略可共用一条默认模板。"
      saving={saving}
      error={error ?? writeError}
      notice={notice}
    >
      {loading ? (
        <Card>
          <CardContent className="flex items-center justify-center gap-2 py-16 text-sm text-muted">
            <LoaderCircle size={18} className="animate-spin-slow" />
            正在加载下单策略
          </CardContent>
        </Card>
      ) : (
        <div className="grid gap-6 lg:grid-cols-[280px_minmax(0,1fr)]">
          <StrategyPicker
            title="模板库"
            emptyLabel="还没有下单策略。当前阶段通常只需一条 default 模板。"
            items={orders}
            selectedName={selectedOrder.strategy_name}
            onSelect={(name) => {
              const item = orders.find((entry) => entry.strategy_name === name)
              if (item && !saving) selectOrder(item)
            }}
            onCreate={() => {
              if (!saving) selectOrder(emptyOrder())
            }}
            allowCreate
            renderMeta={(name) => {
              const item = orders.find((entry) => entry.strategy_name === name)
              if (!item) return ''
              const algorithm = item.order_parameters.algorithm.toUpperCase()
              if (item.order_parameters.algorithm === 'paced_twap') {
                return `Paced TWAP · ${formatPacedTwapMinutes(item.order_parameters.twap_minutes)}`
              }
              if (item.order_parameters.algorithm === 'chase') {
                return `${algorithm} · 最小批次 ${item.order_parameters.chase.batch_floor_usdt} 报价币`
              }
              return `${algorithm} · ${orderParameterMeta.single_order_usdt.label} ${item.order_parameters.single_order_usdt} 报价币`
            }}
          />

          <Card className="min-w-0">
            <CardHeader>
              <CardTitle>编辑模板</CardTitle>
              <CardDescription>归属：{owner}。{canEdit ? '可配置执行参数。' : '仅归属用户和管理员可修改。'}</CardDescription>
            </CardHeader>
            <CardContent>
              <Alert tone="warning" className="mb-4">
                若两条模板参数完全相同，请合并为一条 default 模板，在账户组合里复用即可。
              </Alert>
              <form
                className="grid gap-4"
                onSubmit={(event) => {
                  event.preventDefault()
                  if (!canEdit || saving) return
                  void withWrite(async () => {
                    const saved = await saveOrderStrategy(selectedOrder, experimentalToken).catch((reason: unknown) => {
                      if (reason instanceof DOMException && reason.name === 'TimeoutError') {
                        throw new Error('保存超时，请刷新模板库核对结果。')
                      }
                      throw reason
                    })
                    applySavedOrder(saved)
                    selectOrder(saved)
                    return `已保存下单模板 ${saved.strategy_name}`
                  })
                }}
              >
                <Label>
                  模板名
                  <Input
                    disabled={saving}
                    value={selectedOrder.strategy_name}
                    placeholder={DEFAULT_ORDER_STRATEGY_NAME}
                    required
                    onChange={(event) =>
                      setOrderDraft({ ...selectedOrder, strategy_name: event.target.value })
                    }
                  />
                  <FieldHint>例如 {DEFAULT_ORDER_STRATEGY_NAME}，不要复用 CTA 仓位策略名。</FieldHint>
                </Label>
                <fieldset disabled={!canEdit || saving} className="grid min-w-0 gap-4">
                  <OrderParametersForm
                    value={selectedOrder.order_parameters}
                    onChange={(order_parameters) => setOrderDraft({ ...selectedOrder, order_parameters })}
                  />
                  {isExperimental && (
                    <Label>
                      实验算法 Token
                      <Input
                        type="password"
                        autoComplete="off"
                        value={experimentalToken}
                        onChange={(event) => setExperimentalToken(event.target.value)}
                        required
                      />
                      <FieldHint>保存 POV 或 Chase 参数时必须提供。</FieldHint>
                    </Label>
                  )}
                </fieldset>
                <div className="flex flex-wrap gap-2">
                  <Button type="submit" variant="primary" disabled={saving || !canEdit}>
                    <Save size={15} /> {saving ? '正在处理…' : '保存'}
                  </Button>
                  {selectedOrder.strategy_name && (
                    <Button
                      type="button"
                      variant="danger"
                      disabled={saving || !canEdit}
                      onClick={() =>
                        void withWrite(async () => {
                          await deleteOrderStrategy(selectedOrder.strategy_name)
                          selectOrder(emptyOrder())
                          await reloadCatalog()
                        })
                      }
                    >
                      <Trash2 size={15} /> 删除
                    </Button>
                  )}
                </div>
              </form>
            </CardContent>
          </Card>
        </div>
      )}
    </ConfigShell>
  )
}
