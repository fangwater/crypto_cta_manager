import { BookOpen, ChevronLeft, ChevronRight } from 'lucide-react'
import { useEffect, useMemo, useState, type ReactNode } from 'react'
import { getDashboard } from '../api'
import { AppShell } from '../components/AppShell'
import {
  ApiTable,
  CodeBlock,
  Endpoint,
  Note,
  SpecTable,
} from '../components/docs/DocsPrimitives'
import { cn } from '../lib/cn'

const EL01_GATEWAY = 'http://172.16.30.42:10041'
const JP_GATEWAY = 'http://13.115.227.29:4191'

const MANAGER_PATH = '/manager/api'
const CATALOG_PATH = `${MANAGER_PATH}/catalog`
const EXEC_PATH = '/exec_trade01/config/api'
const ACCOUNT_PATH = `${CATALOG_PATH}/accounts/binance_exec_trade01`

function currentGatewayOrigin() {
  if (typeof window === 'undefined') return EL01_GATEWAY
  const { protocol, hostname, port } = window.location
  if (!hostname) return EL01_GATEWAY
  const host = port ? `${hostname}:${port}` : hostname
  return `${protocol}//${host}`
}

function joinGateway(origin: string, path: string) {
  return `${origin.replace(/\/+$/, '')}${path.startsWith('/') ? path : `/${path}`}`
}

type ChapterId =
  | 'overview'
  | 'model'
  | 'bases'
  | 'catalog-position'
  | 'acquisition-cost'
  | 'target-signal'
  | 'catalog-order'
  | 'account-studio'
  | 'account-bind'
  | 'account-alloc'
  | 'account-publish'
  | 'exec-read'
  | 'exec-params'
  | 'errors'
  | 'client'

interface Chapter {
  id: ChapterId
  group: string
  title: string
  lead: string
  content: ReactNode
}

function FieldRows({
  rows,
}: {
  rows: Array<{ field: string; detail: ReactNode }>
}) {
  return (
    <SpecTable
      headers={['字段', '说明']}
      rows={rows.map((row) => [
        <code key="f" className="font-mono text-[12px]">
          {row.field}
        </code>,
        row.detail,
      ])}
    />
  )
}

function nativeFeeChapters(): Partial<Record<ChapterId, Chapter>> {
  const rates = `${MANAGER_PATH}/native/sources/{source_id}/rates`
  const acquisition = `${CATALOG_PATH}/acquisition-cost`
  return {
    'acquisition-cost': {
      id: 'acquisition-cost',
      group: '策略目录',
      title: '持仓成本',
      lead: '按同一合约的实际成交手数比较成交价格和参考成本。支持最近 30 天。',
      content: <>
        <Endpoint method="GET" path={acquisition} summary="按实际成交的原生交易日读取明确关联的参考信号及对应交易分钟" />
        <FieldRows rows={[
          { field: 'sourceIds / startMs / endMs', detail: '一个有查看权限的账户及查询起止时间。时间为 Unix 毫秒，包含两端。' },
          { field: 'rows[].execution_model / rows[].native_trading_minutes', detail: '参考可使用合约 TWAP 或 VWAP，窗口按原生交易时段计算。' },
          { field: 'by_offset / rows[].offset', detail: '保留开仓、平仓、平今和平昨，成交数量以手计。' },
          { field: 'actual_fee_quote / virtual_fee_quote', detail: '实际手续费取成交回报，理论手续费按对应开平、相同手数和参考成交额计算，单位为人民币。' },
          { field: 'price_shortfall_quote / after_fee_shortfall_quote', detail: '按买卖方向调整的价格差及费后差。缺少事实手续费或历史参考费率时费后差为空。' },
        ]} />
      </>,
    },
    'account-studio': {
      id: 'account-studio',
      group: '账户绑定',
      title: '合约手续费与保证金',
      lead: '从账户详情查询指定合约在所选时刻已观察到的柜台费率。',
      content: <>
        <Endpoint method="GET" path={rates} summary="读取有权限账户的合约手续费和多空保证金观察" />
        <FieldRows rows={[
          { field: 'venue / symbol / at_us', detail: '原生交易所、完整合约代码和查询时点。at_us 为 Unix 微秒。' },
          { field: 'rates.fees.open / close / close_today', detail: '开仓、平仓（含平昨）和平今的费率。费用 = 每手金额 × 手数 + 成交额费率 × 成交额。' },
          { field: 'rates.margin', detail: '同次账户观察返回的多空保证金率及每手金额。' },
          { field: 'rates', detail: '缺少该合约的历史观察时为空。费率可用于历史费用估算，已报告的成交手续费优先。' },
        ]} />
      </>,
    },
    client: {
      id: 'client',
      group: '附录',
      title: '客户端',
      lead: '合约费率和成本复盘可通过当前 Manager 的只读接口查询。',
      content: <>
        <ApiTable rows={[
          { method: 'GET', path: rates, summary: '按账户、交易所和原生合约查询柜台费率观察' },
          { method: 'GET', path: acquisition, summary: '按账户和时间查询实际与参考成本' },
        ]} />
        <Note>使用有该账户查看权限的 Manager 登录会话，保留原生合约代码的大小写和月份格式。</Note>
      </>,
    },
  }
}

function buildChapters(gateway: string, native: boolean): Chapter[] {
  const manager = joinGateway(gateway, MANAGER_PATH)
  const account = joinGateway(gateway, ACCOUNT_PATH)
  const chapters: Chapter[] = [
  {
    id: 'overview',
    group: '概念',
    title: '概述',
    lead: '策略是全局目录；账户只负责启用、份数和发布。Exec 前缀只表示落到哪台交易机。',
    content: (
      <>
        <p>配置与发送分三层，不要混：</p>
        <SpecTable
          headers={['层', '归属', '做什么']}
          rows={[
            [
              '策略目录',
              '全局，不挂账户',
              '维护仓位策略（原始 targets）和下单策略（执行参数）',
            ],
            [
              '账户绑定',
              'el01 trade01-04 / 预留 trade05',
              '启用哪些策略并配置份数；仓位更新后按份数自动写入该账户 Exec',
            ],
            [
              'Exec 运行时',
              '该账户 Redis',
              '只读查询；仓位由 Manager 长连接直接写 Redis 并回读确认，再 iceoryx notify，30s 轮询兜底',
            ],
          ]}
        />
        <ApiTable
          rows={[
            {
              method: 'POST',
              path: `${CATALOG_PATH}/position-strategies`,
              summary: '创建/更新仓位策略，并自动推送到全部活动绑定账户',
            },
            {
              method: 'POST',
              path: `${CATALOG_PATH}/order-strategies`,
              summary: '创建/更新下单策略（全局）',
            },
            {
              method: 'POST',
              path: `${ACCOUNT_PATH}/bindings/{name}/publish`,
              summary: '手工重推一个已有绑定；日常仓位更新不必再调',
            },
            {
              method: 'GET',
              path: `${EXEC_PATH}/strategy?name=...`,
              summary: '只读查看该账户运行时；不能 POST 改 Redis',
            },
            {
              method: 'GET',
              path: `${CATALOG_PATH}/acquisition-cost`,
              summary: '实际成交与账户对应理论均价的成本比较',
            },
          ]}
        />
        <Note tone="warn">
          el01 已部署 trade01–trade04，trade05 已配置但保持停机和禁用；jp-meta 仍仅启用 trade01。策略目录按主机独立。
        </Note>
      </>
    ),
  },
  {
    id: 'model',
    group: '概念',
    title: '数据模型',
    lead: '仓位策略与下单策略独立存在；账户通过绑定把二者组合，再用份数放大 target。',
    content: (
      <>
        <SpecTable
          headers={['对象', '关键字段', '说明']}
          rows={[
            [
              '仓位策略',
              <code>strategy_name / targets / symbol_order_strategy_overrides</code>,
              '全局模板。targets 是原始目标数量；每个 symbol 可选择命名下单策略模板。',
            ],
            [
              '下单策略',
              <code>strategy_name + algorithm 参数</code>,
              '全局模板，多账户可共用同一个 default_order。',
            ],
            [
              '账户',
              <code>source_id / alias</code>,
              'source_id 是稳定身份；alias 只改 Manager 展示名。交易所合约杠杆是独立保证金设置。',
            ],
            [
              '绑定',
              <code>position × order × shares</code>,
              '账户启用记录。Exec 策略名 = 仓位策略名。',
            ],
          ]}
        />
        <SpecTable
          headers={['量', '公式']}
          rows={[
            ['发布到 Exec 的 target', '仓位策略 qty × 该账户配置的份数'],
            ['signal', '原样发布，不随份数放大'],
          ]}
        />
        <Note>
          份数必须是非负数；发布数量 = 模板 qty × 份数。0 表示停止该账户绑定并清理仓位。
        </Note>
      </>
    ),
  },
  {
    id: 'bases',
    group: '概念',
    title: '基址',
    lead: 'el01 和 jp-meta 是两台独立物理机、两套独立栈。浏览器与脚本的 GET/POST 都走该环境 Nginx，不要打 loopback 18201 / 18161。',
    content: (
      <>
        <SpecTable
          headers={['环境', 'Nginx 入口', '说明']}
          rows={[
            [
              'el01',
              <code>{EL01_GATEWAY}</code>,
              'el_dev 把 172.16.30.42:10041 转到 Exec 机 loopback Nginx :10051',
            ],
            [
              'jp-meta',
              <code>{JP_GATEWAY}</code>,
              '公网直达主机系统 Nginx :4191；根路径不是 CTA',
            ],
          ]}
        />
        <p className="mt-6 text-[13px] font-medium text-ink">el01 · {EL01_GATEWAY}</p>
        <SpecTable
          headers={['用途', 'Nginx 地址']}
          rows={[
            ['浏览器 / Manager API', <code>{joinGateway(EL01_GATEWAY, MANAGER_PATH)}</code>],
            ['策略目录', <code>{joinGateway(EL01_GATEWAY, CATALOG_PATH)}</code>],
            ['trade01 Exec Config', <code>{joinGateway(EL01_GATEWAY, EXEC_PATH)}</code>],
            [
              '文档页',
              <a href="/manager/docs/">{joinGateway(EL01_GATEWAY, '/manager/docs/')}</a>,
            ],
          ]}
        />
        <p className="mt-6 text-[13px] font-medium text-ink">jp-meta · {JP_GATEWAY}</p>
        <SpecTable
          headers={['用途', 'Nginx 地址']}
          rows={[
            ['浏览器 / Manager API', <code>{joinGateway(JP_GATEWAY, MANAGER_PATH)}</code>],
            ['策略目录', <code>{joinGateway(JP_GATEWAY, CATALOG_PATH)}</code>],
            ['trade01 Exec Config', <code>{joinGateway(JP_GATEWAY, EXEC_PATH)}</code>],
            [
              '文档页',
              <a href="/manager/docs/">{joinGateway(JP_GATEWAY, '/manager/docs/')}</a>,
            ],
          ]}
        />
        <Note>
          当前页若从某一侧打开，下面 curl 示例会用该页 origin。jp-meta 必须是{' '}
          <code>{JP_GATEWAY}</code>，不要写成 el01 的 <code>:10041</code>。
        </Note>
        <Note tone="warn">
          不要打 <code>/config/</code>。没有账户前缀时无法区分 trade01 / trade02 / trade03 / trade04 / trade05。
          也不要直接打 <code>127.0.0.1:18201</code> 或 <code>:18161</code>。
        </Note>
      </>
    ),
  },
  {
    id: 'catalog-position',
    group: '策略目录',
    title: '仓位策略',
    lead: '全局接口，路径里没有账户 ID。',
    content: (
      <>
        <ApiTable
          rows={[
            {
              method: 'GET',
              path: `${CATALOG_PATH}/position-strategies`,
              summary: '列出当前用户可见的仓位策略，并返回 can_publish 目标编辑权限',
            },
            {
              method: 'POST',
              path: `${CATALOG_PATH}/position-strategies`,
              summary:
                '所有登录用户可创建私有策略；更新需管理员/创建者/被授权用户会话或推送 token，并自动推送到全部活动绑定账户',
            },
            {
              method: 'DELETE',
              path: `${CATALOG_PATH}/position-strategies/{name}`,
              summary: '删除模板；已有账户绑定需先删除',
            },
          ]}
        />
        <p className="text-sm text-subtle">
          不带后缀的 BTC、ETH 表示 USDT 现货交易对；BTCUSDT / BTCUSDC 表示对应本位的永续合约，BTCUSD 表示币本位永续。
          RapidX 账户和原生 OKX 统一账户允许一次推送现货和合约目标，例如 BTC=1、BTCUSDT=-1。策略盈亏按市场分别 FIFO 后合计。
          原生 OKX 现货使用统一账户全仓模式，能否借币遵循账户自动借币设置；RapidX 现货沿用账户的 SPOT / MARGIN 设置。
          其他原生 U 本位和币本位仍使用独立 Exec 部署，币本位只接受 USD。
          目标 qty 使用币数量，例如 BTCUSD 的 qty=0.01 表示 0.01 BTC；
          Exec 按标记价格和合约面值换算、按交易所步长取整。价格变化会改变持有合约对应的币数量。
        </p>
        <CodeBlock label="精简 POST body">{`{
  "strategy_name": "CTA_SK_C4V6PosT1_LXY_filter_Position",
  "targets": {
    "BTCUSDT": 0.004,
    "ETHUSDT": -0.016
  }
}`}</CodeBlock>
        <CodeBlock label="完整 POST body">{`{
  "strategy_name": "CTA_SK_C40V6PosT1_LXY_filter_Position",
  "targets": {
    "BTCUSDT": { "qty": -0.006, "signal": -1 },
    "ETHUSDT": { "qty": -0.54, "signal": 0 }
  },
  "symbol_order_strategy_overrides": {
    "BTCUSDT": "fast_order"
  },
  "paced_twap_minutes": 15
}`}</CodeBlock>
        <FieldRows
          rows={[
            { field: 'strategy_name', detail: '必填，全局唯一；写入 Redis 时原样使用' },
            {
              field: 'targets',
              detail: '品种 → 数量。精简写法是裸数字；完整写法是 { qty, signal }',
            },
            { field: 'qty', detail: '目标数量，可为 0 或负数；自动推送时按该账户份数放大' },
            {
              field: 'signal',
              detail: '可省略，默认 0。只允许 -2/-1/0/1/2。±1 表示该品种本轮全部用 taker',
            },
            {
              field: 'paced_twap_minutes',
              detail:
                '可省略，1–60 的整数。带上后，本次推送的合约目标全部改用 Paced TWAP 按该分钟数执行，优先于账户模板和 symbol 覆盖；现货仍按模板。每次推送都可更换，时长变化时未完成的量从本次推送起重新排期；不带则恢复模板算法',
            },
          ]}
        />
        <Note>
          日常推仓位用精简版即可：只传策略名和裸数字 qty。省略的 signal 按 0。
        </Note>
      </>
    ),
  },
  {
    id: 'acquisition-cost',
    group: '策略目录',
    title: '持仓成本',
    lead: '按需比较实际成交与理论执行基准：RapidX 提供理论3min_vwap、理论3min_twap 与理论瞬时taker 三个参考，其他账户保留五分钟 TWAP，仅支持最近 30 天。',
    content: (
      <>
        <Endpoint method="GET" path={`${CATALOG_PATH}/acquisition-cost`} summary="归档目标与 Binance 1m K 线生成虚拟价格，再与实际成交比较" />
        <FieldRows rows={[
          { field: 'startMs / endMs', detail: '最近 30 天内的查询区间；更早的数据不支持理论分析' },
          { field: 'sourceIds / strategyName', detail: '账户或策略筛选；省略策略则比较全部策略' },
          { field: 'reports / theoretical', detail: '成本 API 的 reports 和净值 API 的 theoretical 按参考返回数组；RapidX 三个参考、其他账户一个。净值差滑点 execution_slippage 按同一顺序返回。逐 delta 的 reference_prices 同时列出各参考价格' },
          { field: 'execution_model / execution_window_secs', detail: '按 Exec 后端识别：RapidX 返回 vwap3m / 180、twap3m / 180 和 instant_taker / 0；其他账户默认 twap5m / 300。启用分策略理论净值的账户返回 strategy_twap，窗口为本次计算使用的最长秒数，strategies 列出每个绑定的分钟数与净值贡献。历史按当前模板回算，拿仓成本参考保持原口径。多分钟窗口向上对齐完整分钟；instant_taker 取接收时间向下对齐整分钟的 open，在接收时刻计入理论成交' },
          { field: 'sample_prices / sample_quantity_weights', detail: '分别为三个或五个分钟价格及理论数量权重。RapidX 的 VWAP 按分钟成交量占比分配数量，均价为三分钟总成交额 ÷ 总成交币数量；TWAP 每分钟分配三分之一数量，均价为三根分钟均价的算术平均；其他账户在有成交分钟均分数量，保留五分钟全部无成交时的收盘价回退' },
          { field: 'price_shortfall_usdt', detail: '实际有符号成交数量 × (实际成交价 − 该账户的理论均价)' },
        ]} />
        <Note>分钟 K 线存入 Manager 自己的 RocksDB。已缓存的分钟不重复请求，其他币对按查询缺口向前补拉 24 小时。缺失 K 线明确显示覆盖不足。</Note>
      </>
    ),
  },
  {
    id: 'target-signal',
    group: '策略目录',
    title: 'qty 与 signal',
    lead: 'POST 可以用裸数字或 {qty, signal}。qty 写 clear 表示明确清仓，按份数缩放后仍保留 clear；普通数字 0 保留执行容差。下单策略可统一启用或关闭 signal 的执行语义。',
    content: (
      <>
        <CodeBlock label="发布到 Redis 的 targets">{`{
  "BTCUSDT": { "qty": -0.018, "signal": -1 },
  "ETHUSDT": { "qty": -1.62, "signal": 0 }
}`}</CodeBlock>
        <SpecTable
          headers={['signal', 'Exec 行为']}
          rows={[
            ['0 或省略', '默认：taker 转 maker'],
            ['+1 / -1', '开关启用时，该品种本轮全部用 taker，不再转 maker'],
            ['+2 / -2', '预留整数；当前按默认路径处理，直到 Exec 定义用途'],
          ]}
        />
        <Note>
          开关在“下单策略”模板中配置。关闭后归档仍保留原始 signal，但 Manager 写入 Exec Redis 前将其置为 0；份数只乘 qty。保存模板后在下一次仓位发布或手动重发时生效。
        </Note>
      </>
    ),
  },
  {
    id: 'catalog-order',
    group: '策略目录',
    title: '下单策略',
    lead: '同样是全局目录。浏览器主路径走这里，不要直接改 Exec 参数页。',
    content: (
      <>
        <ApiTable
          rows={[
            {
              method: 'GET',
              path: `${CATALOG_PATH}/order-strategies`,
              summary: '列出全部下单策略',
            },
            {
              method: 'POST',
              path: `${CATALOG_PATH}/order-strategies`,
              summary: '按 strategy_name upsert',
            },
            {
              method: 'DELETE',
              path: `${CATALOG_PATH}/order-strategies/{name}`,
              summary: '删除模板',
            },
          ]}
        />
        <CodeBlock label="POST body">{`{
  "strategy_name": "default_order",
  "order_parameters": {
    "algorithm": "batch",
    "single_order_usdt": 100.0,
    "orders_per_batch": 3,
    "max_batch": 20,
    "maker_price_anchor": "own_best",
    "tick_spacing": 1,
    "batch_interval_ms": 500,
    "maker_timeout_ms": 1000,
    "max_maker_requotes": 2,
    "target_tolerance_usdt": 10.0
  }
}`}</CodeBlock>
        <Note>
          登录用户均可维护下单策略模板，无需管理员或账户配置权限。下单策略是可复用的完整模板。账户 binding 选择默认模板；仓位策略可以通过
          symbol_order_strategy_overrides 为特定 symbol 选择另一条命名模板。max_batch 限制一次
          目标更新的预估批次数；Exec 按目标激活时的 mark price 计算动态单笔金额，并取该值与
          single_order_usdt 的较大者。algorithm 可选 batch、pov、chase、ctaker、grid、paced_twap。Paced TWAP 的 twap_minutes 可填任意正整数分钟，默认 5 分钟，1 小时填 60。CTaker 直接市价执行完整差额；POV 和 Chase
          参数在选择对应算法后由表单保存为完整配置。POV 和 Chase 属于实验算法，相关写请求必须携带
          <code>X-Experimental-Algorithm-Token</code>；浏览器页面通过密码输入框发送该请求头。
        </Note>
        <Note>
          Chase 使用独立参数：batch_floor_usdt、max_batch、max_open_batches。目标激活后按
          max(batch_floor_usdt, initial_delta_usdt / max_batch) 冻结批次金额，未成交挂单水位不超过
          max_open_batches 个批次。strategy_order_rate_limit_per_min 和 strategy_order_rate_limit_10s
          按实际 Chase 策略名汇总全部 symbol 的新单与 amend，0 关闭对应窗口；它们与账户 Exec
          限频同时生效，且不能由 symbol_overrides 覆盖。
        </Note>
      </>
    ),
  },
  {
    id: 'account-studio',
    group: '账户绑定',
    title: '账户参数与合约杠杆',
    lead: '账户 studio 保存策略绑定和份数；账户级 Exec 报单限频和合约杠杆在这里维护。',
    content: (
      <>
        <ApiTable
          rows={[
            {
              method: 'GET',
              path: `${ACCOUNT_PATH}`,
              summary: '读取本账户的策略绑定、份数与三项估算费率',
            },
            {
              method: 'PUT',
              path: `${ACCOUNT_PATH}/fee-rates`,
              summary: '更新三项费率；事实 NAV 重算，理论费率从后续信号起生效',
            },
            {
              method: 'GET',
              path: `${ACCOUNT_PATH}/exchange-fees?symbol=BTCUSDT`,
              summary: '查询该 symbol 的交易所实时 Maker/Taker；支持 Binance、OKX、Bybit 与 Bitget 统一账户',
            },
            {
              method: 'GET',
              path: `${ACCOUNT_PATH}/exec-order-rate-limits`,
              summary: '读取账户 Redis 中的 Exec 60 秒和 10 秒共享报单上限',
            },
            {
              method: 'PUT',
              path: `${ACCOUNT_PATH}/exec-order-rate-limits`,
              summary: '原子更新两个限频字段；不覆盖同一 Hash 的其他风控参数',
            },
            {
              method: 'GET',
              path: `${ACCOUNT_PATH}/contract-leverage?symbol=BTCUSDT`,
              summary: '查询该账户单个 symbol 的交易所当前合约杠杆；真相是交易所实时值',
            },
            {
              method: 'PUT',
              path: `${ACCOUNT_PATH}/contract-leverage`,
              summary: '按单个 symbol 调用交易所 setLeverage，不改 CTA 仓位，也不通知 pre-trade',
            },
          ]}
        />
        <CodeBlock label="curl">{`curl --noproxy '*' -sS \\
  '${account}'

curl --noproxy '*' -sS -X PUT \\
  '${account}/fee-rates' \\
  -H 'Content-Type: application/json' \\
  -d '{"maker_fee_rate":-0.00005,"taker_fee_rate":0.000146,"theoretical_twap_fee_rate":0.000048}'

curl --noproxy '*' -sS -X PUT \\
  '${account}/exec-order-rate-limits' \\
  -H 'Content-Type: application/json' \\
  -d '{"exec_order_rate_limit_per_min":400,"exec_order_rate_limit_10s":200}'

curl --noproxy '*' -sS \\
  '${account}/contract-leverage?symbol=BTCUSDT'

curl --noproxy '*' -sS -X PUT \\
  '${account}/contract-leverage' \\
  -H 'Content-Type: application/json' \\
  -d '{"symbol":"BTCUSDT","contract_leverage":5}'`}</CodeBlock>
        <FieldRows
          rows={[
            {
              field: 'maker_fee_rate / taker_fee_rate',
              detail: '任意有限小数；负数表示返佣。保存后立即重算 Manager NAV，不改交易',
            },
            {
              field: 'theoretical_twap_fee_rate',
              detail: '理论成交默认费率；省略时取本次 Maker/Taker 平均值，已归档目标保持发布时的费率',
            },
            {
              field: 'quote_fee_rates',
              detail: '可按 USDT、USDC、USD 单独设置 maker_fee_rate、taker_fee_rate、theoretical_twap_fee_rate。省略保留已有设置，空对象清除；未单独设置的报价币使用默认费率',
            },
            {
              field: 'exec_order_rate_limit_per_min / exec_order_rate_limit_10s',
              detail: '非负整数；0 关闭对应窗口。Batch、POV、Chase 新单和 Chase 改单共享额度',
            },
            {
              field: 'contract_leverage',
              detail: '交易所当前保证金杠杆。GET 读实时值；PUT 设置 1–125',
            },
            {
              field: 'recorded_contract_leverage',
              detail: '本地上次 PUT 的对照，可能为空；不以它为准',
            },
          ]}
        />
        <Note>
          报单限频写入该账户 pre_trade_risk_params Hash，Exec 最迟在下一次 60 秒参数刷新时加载。合约杠杆和实时手续费读该账户 Exec env.sh。Binance U 本位 STANDARD 走 fapi，币本位 STANDARD 走 dapi；UNIFIED 分别走 papi 的 um / cm；OKX 杠杆走 leverage-info / set-leverage，手续费走 trade-fee，并按合约 groupId 取 USDT 永续费率。OKX 返回的负费率会换成正的成本口径。非零目标发布前，Binance U 本位必须是 Standard 且打开多资产模式；币本位支持 Standard / Unified，OKX 必须是统一账户（acctLv 为 3 或 4）。jp-meta 若没有 env.sh，查询会 502。 Bybit、Bitget 统一账户当前支持 USDT 永续；账户总权益包含全部抵押资产，目标仓位仍按 Exec 市场隔离。Bybit 组合保证金模式没有固定逐合约杠杆。两家费率 API 不返回 VIP 等级，因此等级为空。
        </Note>
      </>
    ),
  },
  {
    id: 'account-bind',
    group: '账户绑定',
    title: '启用 / 停用',
    lead: '把全局仓位策略挂到本账户，并指定用哪套下单策略执行。',
    content: (
      <>
        <ApiTable
          rows={[
            {
              method: 'POST',
              path: `${ACCOUNT_PATH}/bindings`,
              summary: '启用；binding_name 通常等于仓位策略名',
            },
            {
              method: 'DELETE',
              path: `${ACCOUNT_PATH}/bindings/{name}`,
              summary: '只删除已为 0 份的本地绑定；Exec 零目标保持不变',
            },
          ]}
        />
        <CodeBlock label="POST body">{`{
  "binding_name": "CTA_SK_C40V6PosT1_LXY_filter_Position",
  "position_strategy_name": "CTA_SK_C40V6PosT1_LXY_filter_Position",
  "order_strategy_name": "default_order",
  "shares": 1
}`}</CodeBlock>
        <Note>
          正数份数的绑定可以直接更换 Batch/POV 与 Chase。手动发布后，Exec 先冻结旧算法并撤销该
          binding 的全部活动子单，等撤单和迟到成交完成对账，再把该 binding 的净仓分配转入新算法
          账本并启动新算法；交易所仓位不会先平掉。同一账户同一 symbol 若还有其他策略留在旧算法族，
          Manager 会拒绝切换。
          首次选择或重新启用 POV/Chase 时需要 <code>X-Experimental-Algorithm-Token</code>。
          停止策略或切回 Batch 不需要该 token。
        </Note>
      </>
    ),
  },
  {
    id: 'account-alloc',
    group: '账户绑定',
    title: '份数',
    lead: 'shares 是非负数；正数按比例发布，0 表示停止并清仓。',
    content: (
      <>
        <Endpoint
          method="PUT"
          path={`${ACCOUNT_PATH}/bindings/{name}/shares`}
          summary="设置该绑定的份数"
        />
        <CodeBlock label="body">{`{"shares": 0}`}</CodeBlock>
        <Note>
          正数份数在下一次仓位 POST 或手动重推时生效。设为 0 会立即以原策略名发布一次完整零目标，
          后续仓位 POST 跳过该绑定；平仓成交因此仍归属原策略，不进入 SYSTEM_POSITION_CLOSE。
          「账户概览」和「策略启用」页可查看实际账户的底层策略合计份数与长期变更记录。
          Virtual 按各层配比和账户倍率展开，同一实际策略的贡献相加；同账户同策略相邻变化不超过 1 分钟时合并，
          改回原合计份数则隐藏；记录时间为配置保存时间。
        </Note>
      </>
    ),
  },
  {
    id: 'account-publish',
    group: '账户绑定',
    title: '发布到 Exec',
    lead: '日常仓位更新会自动推到全部正数份数的绑定账户。这条接口只用于手工重推一个已有绑定。',
    content: (
      <>
        <Endpoint method="POST" path={`${ACCOUNT_PATH}/bindings/{name}/publish`} />
        <p>
          每次 <code>POST /catalog/position-strategies</code> 成功后，Manager
          找出所有正数份数的绑定账户，用各自 <code>qty × shares</code>、默认下单模板和 symbol
          覆盖模板拼成 Exec 标准 JSON，<code>signal</code> 不随份数放大，再由 Manager 自己的 Redis
          长连接写入该账户 key。连接断了会自动重连；写入后回读确认，再发 iceoryx
          notify。notify 只带策略名和 <code>updated_at_us</code>，不带仓位。
          <code>exec-pre-trade</code> 收到后立刻再读 Redis；notify 断了仍有 30s 轮询兜底。
          手工 publish 做的是同一件事，只作用于一个绑定。
        </p>
        <Note tone="warn">还没有绑定账户时，仓位 POST 只写目录，不会写 Redis。</Note>
      </>
    ),
  },
  {
    id: 'exec-read',
    group: 'Exec 运行时',
    title: '只读查询',
    lead: 'Exec Config 页面和脚本只能读 Redis。仓位与完整策略写入走 Manager publish；pre-trade 以 Redis 为真源，iceoryx 只负责立刻唤醒 reload。',
    content: (
      <ApiTable
        rows={[
          { method: 'GET', path: `${EXEC_PATH}/bootstrap`, summary: '账户 / venue / key 前缀' },
          { method: 'GET', path: `${EXEC_PATH}/strategies`, summary: '策略名单' },
          { method: 'GET', path: `${EXEC_PATH}/strategy?name=...`, summary: '单个策略运行时 JSON' },
        ]}
      />
    ),
  },
  {
    id: 'exec-params',
    group: 'Exec 运行时',
    title: '内部写口',
    lead: '这些接口只给 Manager 用。浏览器和脚本不要直接打。',
    content: (
      <>
        <Endpoint
          method="POST"
          path={`${EXEC_PATH}/strategy`}
          summary="Manager 在本机 loopback 调用；浏览器和脚本不要打这条"
        />
        <Endpoint
          method="POST"
          path={`${EXEC_PATH}/order-parameters`}
          summary="只改已存在策略的 9 个参数；带 targets 会被拒绝"
        />
        <Endpoint
          method="DELETE"
          path={`${EXEC_PATH}/strategy?name=...`}
          summary="请求移除策略"
        />
        <Note>
          浏览器和外部脚本只写 Manager 的 catalog 接口；由 Manager 写 Redis 并通知
          exec-pre-trade。参数更新走 loopback Exec Config 的 order-parameters。
        </Note>
      </>
    ),
  },
  {
    id: 'errors',
    group: '附录',
    title: '状态码',
    lead: '错误体形如 {"ok":false,"error":"..."}。',
    content: (
      <SpecTable
        headers={['HTTP', '含义']}
        rows={[
          ['200', '成功'],
          ['202', '删除已受理'],
          ['400', '字段缺失、策略不存在、份数为负数或非有限数、合约杠杆缺 symbol'],
          ['403', '缺少权限，或 POV/Chase 实验算法 token 无效'],
          ['404', '路径不存在或缺少账户前缀'],
          ['409', '参数乐观锁冲突'],
          ['502', '交易所/env.sh 不可用，或 Exec Config 不可达'],
        ]}
      />
    ),
  },
  {
    id: 'client',
    group: '附录',
    title: '客户端',
    lead: '仓位推送脚本从 Manager 下载，经 Nginx 写 catalog。',
    content: (
      <>
        <CodeBlock label="download">{`# el01
curl --noproxy '*' -fsS -o manager_publish_client.py ${joinGateway(EL01_GATEWAY, `${MANAGER_PATH}/manager_publish_client.py`)}
# jp-meta
curl --noproxy '*' -fsS -o manager_publish_client.py ${joinGateway(JP_GATEWAY, `${MANAGER_PATH}/manager_publish_client.py`)}`}</CodeBlock>
        <CodeBlock label="update">{`# el01 和 jp-meta 是两台独立物理机。必须显式选一边。
python3 manager_publish_client.py --target el01 put-position @cta.json
python3 manager_publish_client.py --target jp-meta put-position @cta.json
python3 manager_publish_client.py --target el01 get-contract-leverage binance_exec_trade01 BTCUSDT
python3 manager_publish_client.py --target jp-meta get-contract-leverage binance_exec_trade01 BTCUSDT
python3 manager_publish_client.py --target el01 set-contract-leverage binance_exec_trade01 BTCUSDT 5
python3 manager_publish_client.py --target jp-meta get-acquisition-cost`}</CodeBlock>
        <CodeBlock label="cta.json 精简版">{`{
  "strategy_name": "CTA_SK_C4V6PosT1_LXY_filter_Position",
  "targets": {
    "BTCUSDT": 0.004,
    "ETHUSDT": -0.016
  }
}`}</CodeBlock>
        <CodeBlock label="cta.json 完整版">{`{
  "strategy_name": "CTA_SK_C40V6PosT1_LXY_filter_Position",
  "targets": {
    "BTCUSDT": { "qty": -0.006, "signal": -1 },
    "ETHUSDT": { "qty": -0.54, "signal": 0 }
  }
}`}</CodeBlock>
        <CodeBlock label="python">{`#!/usr/bin/env python3
from urllib.request import Request, urlopen
import json

# 当前页所在环境的 Nginx。jp-meta 必须是 ${JP_GATEWAY}
MANAGER = "${manager}"

payload = {
    "strategy_name": "CTA_SK_C4V6PosT1_LXY_filter_Position",
    "targets": {
        "BTCUSDT": 0.004,
        "ETHUSDT": -0.016,
    },
}

def request(method, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = Request(MANAGER + path, data=data, headers=headers, method=method)
    with urlopen(req, timeout=5) as resp:
        raw = resp.read()
        return json.loads(raw) if raw else {"ok": True, "http_status": resp.status}

print(json.dumps(request("POST", "catalog/position-strategies", payload), ensure_ascii=False, indent=2))
`}</CodeBlock>
        <Note>
          标准库即可，不必先下载脚本。日常用精简 payload：只传策略名和裸数字 qty。一次 POST 后 Manager 按各绑定账户份数放大 qty，省略的 signal 按 0 写入 Redis。需要 taker-only 时用完整对象写 signal=±1。
        </Note>
        <Note>
          脚本只 POST Manager catalog；Redis 与 iceoryx 通知由 Manager 完成。el01 和 jp-meta 互不影响，必须用 --target 选一边。
        </Note>
        <Note>
          所有登录用户均可创建私有策略，创建时记录创建者；匿名请求或仅携带推送 token 不能创建不存在的策略。
          创建者自动拥有自己策略的配置权限，可管理策略授权；绑定还需要目标账户的配置权限。
          推送按策略门控：管理员、策略创建者、被授权用户的会话，或
          X-CTA-Publish-Token（脚本 --token / MANAGER_PUBLISH_TOKEN）任一满足即可推送。
          token 可以是该策略自己的 token，也可以是权限管理页维护的全局兜底 token（对所有策略生效）。
          未设置 token 的策略保持开放推送，兼容旧方式；策略创建者或管理员可在权限管理页设置、重置或清除该策略的 token，设置后开始鉴权。
          可见性与推送相互独立：新策略默认私有，仅管理员、创建者、获授权用户与推送管理者可见；管理员开启全员可见后，所有登录用户才可见。
        </Note>
      </>
    ),
  },
  ]
  const replacements = native ? nativeFeeChapters() : {}
  return chapters.map(chapter => replacements[chapter.id] ?? chapter)
}

const CHAPTER_IDS: ChapterId[] = [
  'overview',
  'model',
  'bases',
  'catalog-position',
  'acquisition-cost',
  'target-signal',
  'catalog-order',
  'account-studio',
  'account-bind',
  'account-alloc',
  'account-publish',
  'exec-read',
  'exec-params',
  'errors',
  'client',
]

function chapterFromHash(hash: string): ChapterId {
  const id = hash.replace(/^#/, '') as ChapterId
  return CHAPTER_IDS.includes(id) ? id : 'overview'
}

export function DocsPage() {
  const [activeId, setActiveId] = useState(() => chapterFromHash(window.location.hash))
  const [native, setNative] = useState<boolean | null>(null)
  const [loadError, setLoadError] = useState(false)
  const gateway = currentGatewayOrigin()
  const chapters = useMemo(() => native === null ? [] : buildChapters(gateway, native), [gateway, native])

  useEffect(() => {
    const controller = new AbortController()
    void getDashboard(controller.signal).then(dashboard => {
      if (!controller.signal.aborted) setNative(dashboard.report.valuation.startsWith('native_'))
    }).catch(() => {
      if (!controller.signal.aborted) setLoadError(true)
    })
    return () => controller.abort()
  }, [])

  useEffect(() => {
    const onHashChange = () => setActiveId(chapterFromHash(window.location.hash))
    window.addEventListener('hashchange', onHashChange)
    return () => window.removeEventListener('hashchange', onHashChange)
  }, [])

  const activeIndex = chapters.findIndex((chapter) => chapter.id === activeId)
  const active = chapters[activeIndex] ?? chapters[0]
  const previous = activeIndex > 0 ? chapters[activeIndex - 1] : null
  const next =
    activeIndex >= 0 && activeIndex < chapters.length - 1 ? chapters[activeIndex + 1] : null

  const groups = useMemo(() => {
    const seen: string[] = []
    for (const chapter of chapters) {
      if (!seen.includes(chapter.group)) seen.push(chapter.group)
    }
    return seen.map((group) => ({
      group,
      items: chapters.filter((chapter) => chapter.group === group),
    }))
  }, [chapters])

  function openChapter(id: ChapterId) {
    window.history.replaceState(null, '', `/manager/docs/#${id}`)
    setActiveId(id)
  }

  if (!active) {
    return <AppShell active="docs" title="文档" subtitle="读取账户环境" icon={BookOpen}>
      <p className="text-sm text-muted" role="status">{loadError ? '暂时无法读取账户环境，请刷新后重试。' : '正在读取账户环境…'}</p>
    </AppShell>
  }

  return (
    <AppShell
      active="docs"
      title="文档"
      subtitle="策略目录 · 账户绑定 · Exec 推送"
      icon={BookOpen}
      className="!max-w-none !px-0 !py-0"
    >
      <div className="min-h-[calc(100vh-3.75rem)] lg:grid lg:grid-cols-[220px_minmax(0,1fr)]">
        <aside className="border-b border-border bg-surface lg:sticky lg:top-[3.75rem] lg:h-[calc(100vh-3.75rem)] lg:overflow-y-auto lg:border-b-0 lg:border-r">
          <div className="px-4 py-4">
            <p className="text-[10px] font-semibold uppercase tracking-[0.18em] text-muted">API</p>
            <p className="mt-1 text-sm font-semibold text-ink">CTA Manager</p>
          </div>
          <nav className="space-y-5 px-2 pb-6">
            {groups.map((group) => (
              <section key={group.group}>
                <h2 className="px-3 text-[10px] font-semibold uppercase tracking-[0.16em] text-subtle">
                  {group.group}
                </h2>
                <ul className="mt-1.5 space-y-0.5">
                  {group.items.map((chapter) => (
                    <li key={chapter.id}>
                      <button
                        type="button"
                        className={cn(
                          'w-full rounded-md px-3 py-1.5 text-left text-[13px] transition-colors',
                          chapter.id === active.id
                            ? 'bg-ink text-white'
                            : 'text-muted hover:bg-canvas hover:text-ink',
                        )}
                        onClick={() => openChapter(chapter.id)}
                      >
                        {chapter.title}
                      </button>
                    </li>
                  ))}
                </ul>
              </section>
            ))}
          </nav>
        </aside>

        <div className="bg-[linear-gradient(180deg,#f7f8fa_0%,#ffffff_140px)]">
          <article className="mx-auto w-full max-w-3xl px-5 py-8 sm:px-8 lg:px-10 lg:py-10">
            <p className="text-[11px] font-medium tracking-[0.14em] text-muted">{active.group}</p>
            <h2 id="gitbook-title" className="mt-2 text-[1.75rem] font-semibold tracking-tight text-ink">
              {active.title}
            </h2>
            <p className="mt-3 text-[15px] leading-7 text-muted">{active.lead}</p>
            <div className="docs-prose mt-8 border-t border-border-soft pt-6">{active.content}</div>

            <nav className="mt-12 grid gap-3 border-t border-border-soft pt-6 sm:grid-cols-2">
              {previous ? (
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface px-4 py-3 text-left hover:bg-canvas"
                  onClick={() => openChapter(previous.id)}
                >
                  <span className="flex items-center gap-1 text-[11px] text-subtle">
                    <ChevronLeft size={13} /> 上一章
                  </span>
                  <span className="mt-1 block text-sm font-medium text-ink">{previous.title}</span>
                </button>
              ) : (
                <span />
              )}
              {next ? (
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface px-4 py-3 text-right hover:bg-canvas"
                  onClick={() => openChapter(next.id)}
                >
                  <span className="flex items-center justify-end gap-1 text-[11px] text-subtle">
                    下一章 <ChevronRight size={13} />
                  </span>
                  <span className="mt-1 block text-sm font-medium text-ink">{next.title}</span>
                </button>
              ) : null}
            </nav>
          </article>
        </div>
      </div>
    </AppShell>
  )
}
