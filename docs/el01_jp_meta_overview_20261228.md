# el01 总览接入 jp-meta 账户与主机名单移除（2026-12-28）

## 可见范围

Crypto Manager 已移除 `dashboard.source_viewers` 和总览 provider 的
`viewer_usernames`。账户可见范围只由角色和数据库授权决定，在“权限管理”页
修改后无需重启。管理员可见全部账户；`grant_only_sources` 仍要求显式授权。
`/api/symbols` 改为必须登录。CN Manager 自己的 `source_viewers` 不受影响。

jp-meta：`fanghaizhou` 为管理员；`prc` 改为普通用户，仅对 trade01–04 有
configure 授权，不再看到 sbh 与 lgq 的账户，并担任 `rbf_big`、`rbf_small`
的发布管理者；`vicky` 对 sbh11、sbh12 有 view 授权；`lgq` 的 FR/MM 可见范围
改为 `cta_external_overview_viewers` 授权。

## el01 总览中的 jp-meta 账户

```text
el01 cta_web -> 127.0.0.1:18211 -> SSH 隧道 -> jp-meta 127.0.0.1:18201
             /api/integrations/account-overview（独立 Bearer token）
```

- jp-meta 的 `[dashboard.overview_export]` 只导出 `binance_exec_sbh11` 和
  `binance_exec_sbh12`。增加导出账户需修改该列表并重启 jp-meta `cta_web`。
- el01 的 `[[dashboard.external_overviews]]` provider 为 `jp-meta-cta`，账户身份
  为 `external:jp-meta-cta:<source_id>`。el01 与 jp-meta 的授权各自独立，
  el01 在“外部账户查看权限”中设置。
- 详情链接打开 jp-meta 的净值页，使用 jp-meta 自己的登录。
- 隧道单元为 `deploy/crypto_cta_manager/crypto-cta-jp-meta-overview-tunnel.service`，
  固定使用非默认出口 `154.197.32.10`。jp-meta 上该公钥只允许从此地址转发到
  `127.0.0.1:18201`，没有 shell。目标地址、token 和私钥仅保存在主机，权限 0600。
- el01 数据库已显式执行 `scripts/apply_external_overview_schema.sql`。
- 导出接口把 Exec 合约标签（如 `binance-futures`）转换为汇总约定的交易所名
  （`binance`）；原样导出会被接收端校验拒绝整份报告。
- el01 于同日执行 `scripts/apply_dynamic_paced_twap_schema.sql` 后升级到当前
  `main`；此前缺少 `paced_twap_minutes` 列会使新程序启动失败。el01 多数 Exec
  尚未验证支持按次指定的 Paced 分钟数，发布时不要填写。
- 两台主机时钟相差约 60 毫秒，接收端允许报告时间最多超前 5 秒，否则快速
  返回的报告会被当作未来数据拒绝，页面在实时与过期之间跳变。

隧道中断时，el01 保留最后一次成功的数据并标记过期，不影响本机账户、目标
发布或交易。
