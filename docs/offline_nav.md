# 离线净值系统（offline NAV）

与线上 Manager 相互独立的只读分析系统。线上主机只运行一次性导出命令；离线机保存
副本、下载公开行情并提供页面，不连接 Exec、PostgreSQL、Redis 或交易所账户接口。

## 搬运内容

净值只使用 Exec `uniform_orders` 中 `amount_update != 0` 的行。它们已包含价格、数量、
策略归属和 Maker/Taker 角色。订单生命周期行（零成交）、`order_updates`、
`trade_updates` 都不搬。仅搬 `trade_updates` 不够，它没有策略归属和归一后的历史修正。

另外必须携带：初始仓位快照、策略归属校正、账户费率、`uniform_orders_revision`。
`fills_without_role` 不为 0 时，说明有旧成交缺少角色，其手续费分类会与线上不同，需先处理。

导出总会扫描该账户的完整成交。离线机用 `held` 报出已有成交的条数和 SHA-256，若线上这段
前缀逐字节未变，只发送其后的新成交；历史有修正或迟到成交时自动改为全量。导入时校验行序、
条数和 SHA-256；截断、过期、数据库更换或成交减少的文件不会替换当前数据。

## 目录（crypto_nav_dev）

```text
/home/fanghaizhou/offline_nav_manager/
  bin/    offline_nav, offline_fetch_marks.py, start.sh
  data/   accounts/<source_id>/{current,gen-*}   history/<source_id>/   marks/<合约>/<UTC 日序号>.f64   funding/<合约>.json
  web/    离线前端        inbox/  导出文件        logs/
```

## 不留冗余

每个账户只保留当前一份副本：新数据完整导入并校验后切换，再删除旧的；传输文件用完即删。
成交按 Exec 唯一键存放，重复同步不会产生重复成交。行情按“合约＋日期”存放，所有账户共用。

## 自动同步

`scripts/offline_sync.sh` 在开发机运行，它本来就能登录两台主机，因此两台主机之间不需要
互设密钥。开发机 crontab 每 5 分钟运行一次，向离线机询问到期账户（`offline_nav due`），只同步
到期的；频率在页面“配置”中按账户设置，默认 6 小时，可暂停。失败 30 分钟后重试，离线机
保留上一份数据。带 SOURCE_ID 参数运行则立即同步，新账户首次加入也用这种方式。
日志为 `~/.local/state/offline-nav-sync/sync.log`。每次在 el01 以最低优先级只读扫描，约 40–60 秒一个账户；增量约 100 KB。新账户首次需下载
较多行情，离线机访问公开数据站较慢，可在开发机用同一脚本下载后 rsync `marks/`。

## 更早的历史

快照之前的成交来自币安官方导出（见 `offline_trade_export.md`），单独存放在
`data/history/<source_id>/`，不混入同步数据：

```bash
bin/offline_nav import-history --data $PWD/data --source SOURCE_ID --start 2025-11-01 \
  --opening-price BTCUSDT=109557.30 inbox/FILE.csv   # 文件首日（UTC）；期初有仓位的合约需给价格
```

- 币安原始 zip 留存一份于 `data/history/<source_id>.source.zip`（重新导出要占月度额度）。
- 期初仓位 = 线上快照仓位 − 导出成交净量；缺少价格时报错并指出合约。
- 查询跨过快照时，前段算到快照、后段从快照起算，再相加；线上那段的结果不变。
- 历史没有策略信息，整段计入“未归属成交”。CSV 中快照之后的行不使用。
- hxl 已导入 2025-11-01 至快照的 320,521 笔。重叠期（10-15 至 10-31）16 个合约的每小时
  净成交量与线上完全一致；线上多出的“未判定”成交是策略间内部对冲，未到交易所。

## 账号与配置

页面需要登录，所有账号权限相同。账号、按账户的同步频率和净值开始时间都在“配置”页修改，
保存在 `data/settings.json`（0600，密码只存 PBKDF2 哈希）；同步状态在 `data/sync/`。

- 净值开始时间为上海时间整点，净值从该时刻的 0 起算，更早的区间不再显示；数据本身不删。
- 密码至少 6 位（线上规则不变）。登录 7 天有效，重启服务或修改密码后需重新登录。
- 忘记密码：`echo 新密码 | bin/offline_nav set-password --data $PWD/data --user 账号`。
- 页面是 HTTP，密码在内网明文传输，不要把 18301 暴露到公网。

## 操作

```bash
# 1. el01：只读导出到标准输出，经 SSH 直接落到接收端（先加载主机数据库环境变量）
nice -n19 ionice -c3 offline_nav export --config config/cta-manager.toml --source SOURCE_ID
# 2. 离线机：导入、补行情；页面每 60 秒自动载入新数据
bin/offline_nav import --data $PWD/data inbox/FILE.jsonl.gz
python3 -I bin/offline_fetch_marks.py --data $PWD/data --source SOURCE_ID
bin/start.sh
# 3. 与线上 nav_rebuild 同格式的核对报告
bin/offline_nav report --data $PWD/data --source SOURCE_ID
```

前端：`npm run build:offline`，源码在 `frontend/offline/`，产物为 `frontend/dist-offline/`。
页面沿用线上净值页的版式、配色和样式文件（`src/nav-dashboard.css`、`src/index.css`），线上样式改动后重新构建即可同步。
线上前端的入口、源码和产物不受影响。

按操作员 2026-12-30 的要求，`start.sh` 监听 `0.0.0.0:18301`，内网地址为
`http://172.16.30.90:18301`，需要登录。
程序默认仍只监听回环地址。

## 口径

- 与线上同一套 FIFO、费率和分钟收盘估值代码；窗口起点归零。上海时间显示。
- 分钟价来自 `data.binance.vision`（校验 SHA-256），不占账户或交易 IP 的接口权重。
  文件隔天以上才发布，且不一定按日期顺序，所以净值截止到所有在交易币种都连续有数据的最后一个 UTC 日。
- 缺少仍有持仓的分钟价时直接报错，不用其他价格代替。
- 目前不含理论净值；资金费为估算；仅支持 Binance U 本位、没有策略期初快照的账户。

## 估算资金费

口径与线上估算相同：结算整点前的持仓 × 公开费率 × 结算标记价，正数为收入，按策略和合约拆分；不使用账号流水。
页面净值固定计入；已实现、浮动盈亏和接口中的净值各列都不含它。

- 完整月份：data.binance.vision 的 `fundingRate` 月文件，标记价取 1 小时标记价 K 线在结算整点的开盘价
  （与接口的 `markPrice` 抽查一致）；月文件缺少的日期（如 2026-06-29）改用日文件补。
- 当月还没有文件，且开发机和离线机连不上交易所，由 `scripts/offline_recent_funding.py` 在 el01 经
  `154.197.32.10`（线上 Manager 查询公开费率的同一地址）取：不签名，每 3 秒一个请求，每个合约约每天一次，
  遇到拒绝立即停止，不在 el01 留文件。
- 保存在 `data/funding/<合约>.json`，每次结算一行，重复获取会覆盖同一行。费率未取全的合约在页面列出，
  只计入已知部分。

2026-12-30 与线上保留的 dzynova 实际资金费核对（2026-09-24 至 11-04，13 个合约、1,430 笔）：全部对应，
实际 −653.99，估算 −654.00，逐笔误差绝对值合计 0.02。线上当前页面用的也是估算。

## 计算速度

一次查询按 6 小时检查点切成最多 128 段并行重放（`src/nav/segments.rs`，最多 64 线程），历史段与同步段也同时计算，再逐段累加。段尾恰为整点刻度，下一段从其后 1 微秒开始、用同一分钟估值，因此与单线程结果只差浮点误差；`parallel_pieces_equal_one_sequential_replay` 逐点核对。线上 Manager 的查询路径不使用它。

2026-12-30 实测（首字节）：hxl ALL 4.79 → 0.36 秒，dzynova ALL 5.56 → 0.40 秒；7D/30D 为 0.2–0.3 秒。六组新旧响应中时间相同的点最大差 6e-8；ALL 抽稀时有少量点（67、189 个）因并列极值选取了相邻时刻，汇总不变。重启后需约 15 秒载入两个账户。
