# Linux 托管中继删除

独立的 Linux systemd 节点可以接入 Hub 的「删除节点并清空记录」。管理员确认后，节点等待所有托管和独立房间清空，再启动本机卸载服务。卸载服务只操作该节点的部署目录、专属日志和 systemd 单元。

以下示例以节点 ID `shanghai-1` 为例。Hub、中继命令和服务文件使用相同的 ID。

| 路径 | 内容 |
| --- | --- |
| `/var/lib/rcrrelay-nodes/shanghai-1/` | 中继可执行文件、运行数据和更新暂存文件。 |
| `/etc/rcrrelay-nodes/shanghai-1/` | `managed.key`、`removal.json` 和该节点其余配置。 |
| `/var/log/rcrrelay-nodes/shanghai-1/` | 可选的节点专属日志。 |
| `/usr/local/libexec/rcrrelay/shanghai-1/` | 以 root 所有、可执行方式安装的 `decommission.py`。 |

部署目录的上级由 root 所有，禁止组和其他用户写入。配置目录和卸载脚本由 root 所有。中继账户需能执行脚本、读取节点密钥和写入运行目录，供托管更新使用。把节点的日志和轮转文件集中在专属日志目录，便于一并清理。共享系统日志、云平台快照和部署目录以外的备份按各自的保留策略处理。

使用 systemd `DynamicUser=yes` 时，可设置 `StateDirectory=rcrrelay-shanghai-1` 和 `LogsDirectory=rcrrelay-shanghai-1`。用 `/var/lib/rcrrelay-shanghai-1/` 作为程序和密钥的路径，配置目录中的 `managed.key` 可链接到这份密钥。卸载程序会清理目录入口及 systemd 私有目录中的节点数据和日志。

```json
{"hub":"https://remote.example.org"}
```

既有节点迁移到这套目录时，从原节点复制其托管密钥并保留原 UDP 入口。将节点服务安装为 `/etc/systemd/system/rcrrelay-shanghai-1.service`，使用专属运行目录并在启动参数中添加钩子。

```ini
[Unit]
ConditionPathExists=!/usr/local/libexec/rcrrelay/shanghai-1/pending.json

[Service]
RuntimeDirectory=rcrrelay-shanghai-1
RuntimeDirectoryMode=0750
ExecStart=/var/lib/rcrrelay-nodes/shanghai-1/rcrrelay --managed --port 9100 --public-address relay.example.org:9100 --key-file /etc/rcrrelay-nodes/shanghai-1/managed.key --update-hub https://remote.example.org --node-id shanghai-1 --decommission-hook /usr/local/libexec/rcrrelay/shanghai-1/decommission.py
```

在 `/etc/systemd/system/rcrrelay-remove-shanghai-1.path` 中配置触发器。

```ini
[Path]
PathExists=/run/rcrrelay-shanghai-1/removal-job
PathExists=/usr/local/libexec/rcrrelay/shanghai-1/pending.json
Unit=rcrrelay-remove-shanghai-1.service

[Install]
WantedBy=multi-user.target
```

在 `/etc/systemd/system/rcrrelay-remove-shanghai-1.service` 中配置卸载服务。root 辅助进程向 Hub 认领任务后保存私有回执，再清理专属目录和节点服务。网络中断或主机重启时，触发器会继续未完成的清理。Hub 确认后，辅助进程移除触发器、自身服务和回执。

```ini
[Service]
Type=simple
ExecStart=/usr/local/libexec/rcrrelay/shanghai-1/decommission.py --worker
Restart=on-failure
RestartSec=15
```

执行 `systemctl daemon-reload`，再执行 `systemctl enable --now rcrrelay-remove-shanghai-1.path`。按节点服务的既有流程启动中继。节点开始轮询后，面板会启用删除按钮。
