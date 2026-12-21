# Hub SQLite 运维

`hub_db.py` 适用于 Linux 单站点 Hub 和冷备节点，依赖 Python 3.10+（含 `sqlite3`）和支持本地文件锁、原子重命名及 `fsync` 的本地文件系统。以 Hub 数据库的属主执行。使用实际生效的 `hub.json` 中 `database` 指向的文件，配置中的相对路径以配置文件所在目录为基准。

先为快照准备独立的私有目录。脚本首次备份可创建末级目录，其父目录须已存在。快照包含设备目录、令牌哈希、审计及数据库中其他 Hub 状态，须按生产数据管理。脚本只处理显式指定的 SQLite 数据库和生成的快照清单。Hub 配置、密钥文件、环境变量、服务日志和 TLS 文件应由现有部署流程独立管理。

[RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

**RCU 托管实例** 使用 `rcu status --json` 确认目标机数据路径。本机模式读取 `rcremote-local.json`，数据库默认位于该实例下的 `state/hub.sqlite3`。原生模式按 `hub.json` 解析。离线恢复前先执行 `rcu stop ID`，确认进程退出。`rcu rollback` 只回滚部署版本和运行配置，数据库与密钥须单独恢复。[组织部署](../README.md) · [RCU 运维手册](https://github.com/RulerCor/RCU/blob/main/docs/deployment.md)

以下占位路径由运维者替换。命令从 `bins/hub/ops/` 目录执行。

```sh
DB=/srv/rcremote/state/hub.sqlite3
REPO=/srv/rcremote-snapshots
python3 hub_db.py --repository "$REPO" backup --database "$DB"
python3 hub_db.py --repository "$REPO" verify "$SNAPSHOT_ID"
python3 hub_db.py --repository "$REPO" prune --keep-days 14
```

`backup` 使用 SQLite Online Backup API，从只读连接读取包括已提交 WAL 事务在内的一致视图。它会检查 Hub 表结构、运行 `PRAGMA integrity_check`，再计算 SHA-256 和大小。完整快照以原子重命名发布，名称形如 `hub-20261212T120000Z-012345abcdef`。把命令输出的 ID 赋给 `SNAPSHOT_ID`。每个目录内有独立可读的 `hub.sqlite3` 和 `manifest.json`。不要直接复制运行中的数据库主文件或 WAL 文件。

`verify` 复查目录结构、大小、SHA-256、Hub 表结构和 SQLite 完整性。`prune` 按快照 UTC 时间清理过期且通过校验的快照，默认 14 天，始终保留至少一个最近验证通过的副本。无法校验的快照和中断留下的隐藏临时目录由运维者调查。保留清理与其他操作使用同一把仓库锁，请在成功备份和异机复制后调度清理，并给完整校验留出读盘时间。SQLite 备份默认限时 300 秒，可通过 `--timeout` 调整。校验和落盘时间另计。

## 冷备恢复

1. 隔离目标 Hub，停止服务，暂停自动重启和任何会打开同一数据库的 Hub 进程、CLI 或维护任务。恢复期间持续隔离。若准备提升备机，先确认旧主已隔离，避免两个 Hub 同时接受写入。
2. 运行 `verify`，从验证通过的快照中选定并确认恢复点。目标数据库目录须已存在，且目标 Hub 用户能在该目录创建文件。
3. 确认目标仍离线后执行以下命令。

   ```sh
   python3 hub_db.py --repository "$REPO" restore "$SNAPSHOT_ID" \
     --database "$DB" --confirm RESTORE-OFFLINE
   ```

4. 脚本会占用 Hub 的 `<database>.lock`，发现 WAL、SHM 或回滚日志时拒绝恢复。锁能阻止与持锁服务并行替换，服务启动和部分 CLI 在取锁前就可能打开数据库，所以必须先做第 1 步。发现 sidecar 时保留现场，让原实例完成正常 SQLite 恢复和干净关闭，再重新评估。不要删除锁文件来绕过冲突。
5. 脚本在目标文件系统上暂存并校验新数据库，然后原子替换目标。原数据库存在时，用私有文件 `.hub-rollback-*.sqlite3` 保存在同目录。如果原文件损坏到无法识别 Hub 表结构，保持停机并将损坏文件另行保存，再恢复到空路径。确认目标部署的配置和密钥来自受控渠道后，启动目标 Hub，检查健康端点及鉴权，再切换流量。若命令在替换或落盘阶段报错，保持停机，核实目标和回退文件再继续。

## 定期热备与异机副本

主机可部署本目录的 `rcrhub-backup.service` 与 `rcrhub-backup.timer`。先按实际部署调整服务用户和脚本路径，在 `/etc/rcremote/hub-backup.env` 中填写下列变量，将单元文件安装到系统的 systemd 单元目录，再执行 `systemctl daemon-reload` 和 `systemctl enable --now rcrhub-backup.timer`。定时器每五分钟执行一次 `cycle`，校验并发布新快照后才执行保留清理。仅在当前主节点启用备份定时器。

```ini
HUB_DATABASE=/srv/rcremote/state/hub.sqlite3
HUB_BACKUP_REPOSITORY=/srv/rcremote-snapshots
HUB_BACKUP_KEEP_DAYS=14
```

复用现有的认证文件传输任务，定期把主机最新的完整 `hub-…` 快照目录复制到备机私有的中转目录。复制成功后用 `import` 导入，再运行 `ready`。可在同一个传输任务末尾串联以下两条命令。导入会重新校验副本，在备机仓库内原子发布。同 ID、同内容可重复导入，同 ID、不同内容会被拒绝。每个集群分别配置来源和仓库。SHA-256 用于发现损坏，来源可信度由仓库访问控制及已认证的传输渠道保证。

```sh
python3 hub_db.py --repository "$STANDBY_REPO" import "$INCOMING_BUNDLE"
python3 hub_db.py --repository "$STANDBY_REPO" ready --database "$STANDBY_DB" --max-age 900
```

`ready` 校验最新快照的 SHA-256、完整性和新鲜度，尝试获得备机数据库锁，并检查 SQLite sidecar、暂存目录权限与可用空间。最新快照异常时直接报告未就绪。它不启动 Hub。部署时还需在备机确认 Hub 版本、配置和独立分发的密钥，使用备机配置执行 `rcrhub --check`，并核对备机的反向代理和 UDP 连通性。快照年龄从备份开始时刻计算，节点应保持 UTC 时钟同步。定期在备机运行 `prune` 管理已导入副本。

## 故障检测与防双主

在备机或独立监控点运行 `detect`，探测直接指向主机的 Hub HTTPS 健康地址。应使用独立于待切换入口的主机地址。`0` 表示主机曾返回有效健康响应，`3` 表示连续多次疑似不可用，`1` 表示探测结果不能使用。重定向、无效健康内容和 TLS 验证失败均不能作为主机失效证据。建议把 `3` 接入现有告警系统。探测和告警不会触发自动切换。

```sh
python3 hub_db.py detect --primary-health https://hub-primary.example.org/api/v1/health
```

计划故障切换时，先保持备机 Hub 停止，检查 `ready`，再执行 `promote`。命令会复测主机、校验并暂存最新快照，在替换备机数据库前要求独立隔离系统确认旧主已失去写入能力，且当前备机持有独占提升权。健康探测失败本身不足以确认隔离。

```sh
python3 hub_db.py --repository "$STANDBY_REPO" promote \
  --database "$STANDBY_DB" --max-age 900 \
  --primary-health https://hub-primary.example.org/api/v1/health \
  --cluster office --primary hub-a --standby hub-b \
  --fence-helper /usr/local/sbin/rcrhub-fence --confirm PROMOTE-FENCED
```

隔离程序由部署方接入具备独占仲裁能力的管理面，比如能关闭旧主电源、阻止旧主自动重启，并对并发提升申请做原子仲裁的控制服务。仓库提供调用和校验协议。以下是隔离程序必须满足的约定。

- 通过标准输入接收 JSON，字段为 `operation`、`cluster`、`primary`、`standby` 和随机 `attempt`。可执行文件及其父目录须受信任，脚本通过绝对路径直接执行。
- `acquire` 必须先在独立管理面为本次申请抢占集群的唯一提升权，并确认旧主已被实际隔离。只有另一节点无法获得并行提升权、旧主无法恢复写入时才能成功。
- `verify` 必须从权威管理面重新读取隔离和仲裁状态。两次调用各有 30 秒上限。成功时返回退出码 0，标准输出为仅包含原五个字段和 `"status":"fenced"` 的 JSON。字段必须与本次请求完全一致。其他情况一律拒绝替换。
- 隔离和提升授权须在命令返回后持续有效。脚本不会释放隔离，也不会启动 Hub 或修改路由。切换失败后保持两边停机或隔离，先在权威管理面核对状态再重试。旧主恢复前必须先从当前主同步并按受控流程重新加入。

提升成功后先在权威管理面确认隔离仍然有效，再启动备机 Hub、检查健康和鉴权、切换入口并转移备份定时器。通用 `restore` 仍用于已隔离节点的冷备恢复，集群故障切换使用带仲裁门槛的 `promote`。可恢复点以选定快照为准，运行中的会话、中继连接和进程内状态需要重新建立。

## 隔离测试

在 Linux 或 WSL 中进入本目录，运行 `python3 -B -m unittest -v test_hub_db`。测试自建临时 SQLite 主备库、回环健康端点和隔离程序替身。
