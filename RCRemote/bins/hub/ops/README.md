# Hub SQLite 运维

`hub_db.py` 适用于 Linux 单站点 Hub 和冷备节点，依赖 Python 3.10+（含 `sqlite3`）和支持本地文件锁、原子重命名及 `fsync` 的本地文件系统。以 Hub 数据库的属主执行。使用实际生效的 `hub.json` 中 `database` 指向的文件，配置中的相对路径以配置文件所在目录为基准。

先为快照准备独立的私有目录。脚本首次备份可创建末级目录，其父目录须已存在。快照包含设备目录、令牌哈希、审计及数据库中其他 Hub 状态，须按生产数据管理。脚本只处理显式指定的 SQLite 数据库和生成的快照清单。Hub 配置、密钥文件、环境变量、服务日志和 TLS 文件应由现有部署流程独立管理。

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

## 异机副本与 HA 边界

将已发布快照目录通过受控链路复制到备机的私有快照仓库。先复制到未发布的临时目录，再在同一文件系统内移动到正式名称，随后在备机复验。定期核对最近的可恢复点和允许的数据丢失窗口。SHA-256 用于发现损坏，来源可信度由访问控制和传输渠道保证。

本方案提供 SQLite 一致快照和人工冷备提升。恢复点以所选快照为准，运行中的会话、中继连接和进程内状态需要重新建立。
