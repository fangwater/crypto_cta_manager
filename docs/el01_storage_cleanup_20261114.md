# el01 Manager 存储清理，2026-11-14

操作员授权清理冗余备份、Nginx 历史日志和 RocksDB 旧运行日志。
本次维护于 15:35:57 UTC 完成，实际释放 5.535 GiB，根文件系统使用率
从 74% 降至 68%，可用空间从 24.881 GiB 增至 30.416 GiB。

| 范围 | 清理前 | 清理后 |
| --- | ---: | ---: |
| Manager `backups/` | 4.092 GiB | 1.058 GiB |
| Manager `nginx/` | 1.764 GiB | 0.520 MiB |
| Manager `db/` | 25.826 GiB | 24.838 GiB |

删除清单包含 5 份完整数据库旧备份、16 个旧 Manager 程序备份、220 个
早于本次维护七天的 `LOG.old.<数字>` 文件，以及轮转后的两个 Nginx 日志。
部分旧程序有其他硬链接，因此目录统计的下降量大于文件系统实际释放量。
全部删除均按记录了路径、inode、大小、时间和 SHA-256 的明确清单逐项执行。

el01 保留以下两个目录中的完整数据库备份和 Manager 回滚程序：

- `backups/nav-fill-20261113T143239Z/`
- `backups/nav-unified-20261113T160408Z/`

全部小型审计材料、配置备份及本日 trade15 的 Exec 回滚文件保留。
RocksDB 保留最近七天的 12 个旧运行日志和当前 `LOG`。
`position_updates` 信号历史、K 线、FIFO 检查点、WAL、SST、MANIFEST、
PostgreSQL 在线数据和所有 Exec RocksDB 均未执行删除或改写。

Nginx 采用改名轮转并向既有 master 发送 USR1 的方式重新打开日志。
确认 master 和 worker 已关闭旧日志后才归档，最终新日志正常写入。
Manager PID 2471569、Nginx master PID 3655127、PostgreSQL 主进程身份
及 CPU 绑定保持不变，Manager 和 Nginx 的 `NRestarts` 均为零。
104 个仍存续的受保护进程身份、CPU 绑定和 50 份配置哈希一致。
基线中另有三个 PostgreSQL 子进程在检查时已结束，其 PID 保存在结果文件，
未计入进程身份保持数量。通过既有 Nginx 的认证状态 GET 返回 HTTP 200。

243 个被删除文件先归档到 el_dev 的独立数据盘，压缩包完整性检查和逐文件
SHA-256 与 el01 原文件比对均通过后才删除。恢复包为：

```text
/mnt/Data/fanghz/crypto_cta_manager_archives/el01/cleanup-20261114T151831Z/removed-files.tar.gz
```

压缩包大小 1,220,753,249 字节，内容原始大小 6,212,542,270 字节；目录权限
0700，压缩包权限 0600。压缩包 SHA-256：

```text
bba3a06bfdccf40e56ab7a475c6c7a63dbf4c2a6b29e92161a873a0ffbb5bdf4
```

el_dev 同目录保留压缩包校验和及逐文件校验清单。el01 操作清单和验收结果：

```text
/home/el01/crypto_cta_manager/run/cleanup-20261114T151831Z/
```

本地操作脚本和脱敏结果：

```text
/home/fanghaizhou/artifacts/el01_manager_cleanup_20261114/
```

这是一次性清理；后续部署仍会按各部署操作产生新备份，本次没有新增自动清理任务。
