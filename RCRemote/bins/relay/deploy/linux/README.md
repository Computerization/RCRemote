# Linux 托管中继删除

[RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

**RCU 管理的中继** 由 CORE 负责进程和程序文件。先在组织服务确认房间已清空并移除调度，再执行 `rcu stop ID` 和 `rcu remove ID`。实例数据与 `relay.key` 仍会保留，请单独按组织策略处理。下文的卸载服务仅适用于独立 systemd 部署，不要在同一实例上混用。[组织配置](../../../hub/README.md) · [RCU 部署手册](https://github.com/RulerCor/RCU/blob/main/docs/deployment.md)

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

## v1.8.51 转发调优

Linux 默认使用单线程 `recvmmsg(MSG_WAITFORONE)` 和 `sendmmsg(MSG_DONTWAIT)`，不等待凑批。按需在中继服务的 systemd override `[Service]` 中添加 `Environment=RCR_RELAY_MBPS=200` 等设置，空闲时重启生效。无需更改全局 sysctl。

| 环境变量 | 默认值 | 含义 |
| --- | ---: | --- |
| `RCR_RELAY_MBPS` | 200 | 计算接收缓冲的带宽参考值，不改变 Hub 授权额度 |
| `RCR_RELAY_RCVBUF` | 自动 | SO_RCVBUF 请求字节数，65536–4194304；受内核上限和双倍记账影响 |
| `RCR_RELAY_QUEUE_MS` | 6 | 计算缓冲的目标时长、分片发送过期时间及拥塞反馈阈值，不是端到端保证 |
| `RCR_RELAY_BATCH` | 16 | 每批最多 1–64 个包 |
| `RCR_RELAY_WORKERS` | 1 | 1 直接发送，2–8 按会话分配发送线程；多线程存在拷贝和调度成本，先在多会话负载下对照测试 |
| `RCR_RELAY_SHARD_PACKETS` | 256 | 每个发送分片最多 16–512 个待发包；队满或过期计入发送错误 |
| `RCR_RELAY_BURST_MS` | 400 | 令牌桶突发上限 10–400 ms，保留 256 KiB 下限。按近期排队及丢包收缩、逐步恢复；反向保留额度计入总量 |

Hub 的转发丢包率仅涵盖中继本机内核溢出和发送错误，不等于公网丢包率。限速另计。CPU 为进程用量，每个繁忙核心为 100%。队列值是近期接收排队峰值。仅新探测请求返回签名指标；老节点未上报时不加分也不扣分。Windows 暂不采集 Linux 内核和进程指标。

高级路径评估：GSO/GRO 可在 Linux 回环合并等长同目的数据，但混合房间、不同长度报文仍需逐个保留鉴权与限速边界；io_uring 需要兼容不同内核和容器策略；XDP/eBPF 需要额外权限、网卡支持及状态同步。本版本不依赖这些能力，不加载内核程序。
