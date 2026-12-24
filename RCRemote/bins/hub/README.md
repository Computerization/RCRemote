# RCRemote 组织自部署

组织部署独立的 rcrhub，并按网络覆盖和带宽需求部署托管中继。配置身份签发方后，主控和被控端可用已有的 GitHub 登录和组织接入码加入。已接入的 Windows 设备随客户端保持在线，获准的主控可从首页设备列表直接连接。组织服务负责授权、在线目录和线路调度。画面、输入、声音和文件沿端到端连接，通过直连或者组织中继传输。

[RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

## 通过 RCU 管理

RCU CORE 管理版本、运行状态和部署方案。RCRemote 的组织 Hub 负责设备授权、在线目录与线路调度。两个服务各自使用独立的配置与管理入口。

- 本机试用时执行 `rcu up` 和 `rcu install rcremote-hub`。在管理台填入启用 Device Flow 的 GitHub OAuth Client ID 与管理员数字 ID，再启动。默认监听 `127.0.0.1:9800`，在实例目录的 `keys/` 生成密钥，使用 `state/hub.sqlite3`。`rcremote-local.json` 由 CORE 生成。
- 正式组织配置使用 `rcu install rcremote-hub --as org mode=native`。按下文准备 `hub.json`、数据库目录、管理员密钥、加入密钥及中继密钥，放在 `data/org/` 并核对相对路径，再执行 `rcu start org`。不要让两个服务同时读写同一数据库。
- 使用 `rcu install rcremote-relay --as edge managed=managed` 准备组织中继。按实际网络填写 `host` 和 `port` 后再启动。通过安全通道把实例目录中的 `relay.key` 配置到组织服务。每个实例仅指定一个进程管理器和升级来源。

[RCU 部署手册](https://github.com/RulerCor/RCU/blob/main/docs/deployment.md) · [模块描述](https://github.com/Computerization/RCRemote/blob/main/rcu.json) · [数据库维护](ops/README.md)

## 部署组织服务

1. 在 GitHub 创建自己的 OAuth App，开启 **Device Flow**，记录 Client ID。服务端请求设备授权码，并读取 GitHub 数字用户 ID 和用户名。每个组织共用一个 OAuth App。[GitHub OAuth 应用设置](https://github.com/settings/developers)
2. 下载服务器平台对应的 `rcrhub` 和 `rcrrelay`，也可从源码运行 `cargo build --release --locked -p rcrhub -p rcrrelay`。复制示例为 `hub.json`，替换域名、OAuth Client ID 和 GitHub 数字用户 ID。创建数据库父目录和密钥目录，为 `admin_key_file` 和 `join_key_file` 分别生成 32 位十六进制随机密钥，例如执行两次 `openssl rand -hex 16` 并分别保存。限制这些目录的读写权限。[发行包](https://github.com/Computerization/RCRemote/releases/latest) · [示例配置](hub.example.json)
3. 在各机房启动托管中继。首次启动会生成该节点的密钥文件。通过管理通道把同一份密钥复制到组织服务对应的 `key_file`。开放中继 UDP 端口，保持节点与组织服务的时钟同步。

   ```sh
   rcrrelay --managed --port 9100 --public-address shanghai-relay.example.org:9100 \
     --max-rooms 12 --key-file shanghai-1.key
   ```

4. 在组织服务同机配置 HTTPS 反向代理。证书须受客户端系统信任，直接填 IP 时证书需包含该 IP。以下是 Caddy 配置示例。

   ```caddyfile
   remote.example.org {
       reverse_proxy 127.0.0.1:9800
   }
   ```

5. 执行 `rcrhub --config hub.json --check` 校验配置，再执行 `rcrhub --config hub.json` 启动。用 systemd 或 Windows 服务管理工具托管进程。访问 HTTPS 地址的 `GET /api/v1/health`，返回 `ok` 时代理已连到组织服务。
6. 执行 `rcrhub --config hub.json --join-code https://remote.example.org` 生成一串接入码，发给组织成员。成员在客户端右上角打开「接入组织服务」并粘贴接入码。登录后在首页选择在线设备。使用设备连接码的个人用户可以保持匿名。

### 复用 GitHub 登录

Hub 可以同时作为身份签发方和组织服务。以下配置以同机部署为例。拆分部署时，组织侧将 `identity.origin` 写成自己的 HTTPS 地址，将 `identity.issuer` 写成可信的签发方地址。两侧的反向代理需保留外部 Host，地址与接入码中的 HTTPS 源一致。

```json
"identity": {
  "origin": "https://remote.example.org",
  "github_client_id": "YOURGITHUBOAUTHAPPCLIENTID",
  "issuer": "https://remote.example.org"
}
```

将受管理客户端的 `RCR_ACCOUNT_ISSUER` 环境变量设为签发方的 HTTPS 源后重新打开客户端。自行构建时也可通过同名构建变量预设。成员第一次在 GitHub 确认后，客户端保存个人登录。加入组织时，客户端向签发方取得限时、单次使用且与目标组织地址绑定的票据。组织仍独立验证接入码、账号准入和停用状态，再签发组织会话。已有组织会话继续使用。早期版本只保存了资料，本机首次迁移到新流程时需重新完成一次授权。未配置身份签发方的部署可沿用旧流程。

### Windows 登录前在线状态

可选服务 `RCRemoteBootPresence` 由 Windows 服务控制管理器在登录前启动。它通过组织 Hub 报告在线，同账号设备列表显示「系统在线，等待 Windows 登录」。用户签入后，桌面客户端负责正常的桌面会话。管理员需要先在 Windows 客户端接入组织一次，随后从管理面板获取该设备 ID。

1. 为该设备单独生成 128 位随机值，编码为 32 位十六进制，前缀加上 `rcr-boot-`。将完整字符串的 SHA-256（64 位十六进制）作为键，将设备 ID 作为值，填入 Hub 配置的 `boot_presence` 对象。重载 Hub 后生效。
2. 获取 [服务部署脚本](../../installer/boot-presence.ps1) 和可信版本的桌面安装包。在管理员 PowerShell 中运行，使用发布清单第三行的桌面程序 SHA-256。按提示输入步骤 1 的完整在线凭证。

   ```powershell
   .\boot-presence.ps1 -ExePath $installedExe -Sha256 $verifiedExecutableHash -HubUrl https://remote.example.org
   ```

3. 升级服务使用 `-Action Upgrade` 并提供新版桌面程序及摘要。移除服务使用 `-Action Uninstall`，同时从 Hub 配置移除该设备的在线凭证。普通桌面客户端通过独立的安装更新流程维护。

### 在托管节点上同时开放独立中继

为独立入口分配另一个公网 UDP 端口和密钥文件，并放行该端口。

```sh
rcrrelay --managed --port 9100 --public-address relay.example.org:9100 \
  --key-file managed.key --max-rooms 12 \
  --personal-port 9101 --personal-address relay.example.org:9101 \
  --personal-key-file personal.key
```

组织服务使用 `managed.key`。独立入口启动时输出 `RCR-NODE:…`，将它交给需要登记到独立入口的 Windows 被控端。两个入口分别限制房间数。组织调度只统计托管端口的用量，部署在同一条网络上时，请为独立入口预留带宽。可用 `--quiet-invite` 避免将接入码写入服务日志。

## 组织管理面板

Windows 和 macOS 客户端会在账号菜单和组织服务页为在线的组织管理员显示管理入口。管理操作在 RCRemote 内进行，首次打开后按界面提示完成独立的 GitHub 管理授权。

管理员可以打开组织 HTTPS 地址下的 `/api/v1/admin/console`，例如 `https://remote.example.org/api/v1/admin/console`。使用组织接入码完成 GitHub 登录后，Hub 会检查该账号的管理权限。也可使用 `admin_key_file` 内容恢复访问。主动锁定面板会撤销当前的短期管理令牌。

- **中继节点**分别显示在线状态与接入状态。使用 Hub 到节点的认证 UDP 往返探测，展示当前 RTT、近一分钟的失败率和最近响应时间。「运行详情」还显示探测地址、平均和最低 RTT、相邻响应的 RTT 变化、预留带宽及房间计数。可暂停分配新会话、恢复接入、修改带宽与地区，或选择 GitHub 正式版本安排空闲时更新。
- **用户与设备**按页显示记录。可搜索名称或 ID，筛选角色、在线状态、访问状态或过期设备，并从用户跳转到其设备列表。管理员可调整普通成员与 VIP、停用或恢复用户的组织访问。停用会结束该用户的组织会话。恢复后仍有效的设备授权可继续使用。组织所有者由 Hub 配置指定。
- **会话与审计**显示会话的两端、线路、码率和连接时长。可断开单个会话或某台设备的全部组织会话，也可单独撤销设备授权。管理操作可在最近 200 条审计中查看。
- **组织策略**可修改带宽准入阈值、预留余量、码率预设和 VIP 名单。新的带宽申请使用新配置。Owner 与普通成员的组织级码率上限由 `hub.json` 设置。

节点和策略编辑保存为 SQLite 中的覆盖项，Hub 重启后继续生效。新增节点的地址、独立密钥、OAuth 和代理配置从 `hub.json` 与部署环境设置。

### 删除节点并清空记录

在节点卡片底部选择「删除节点并清空记录」，连续确认两次。Hub 随即停止向节点分配新会话。正在运行的托管和独立会话结束后，中继通知本机卸载服务清理。节点回报清理完成后，Hub 清除该节点的运行记录及更新记录，并从分配目录中移除它。

节点须使用新版独立中继，并在启动时配置 `--decommission-hook`、`--update-hub` 和 `--node-id`。钩子由部署者安装，接收一个固定格式的任务 ID。Linux systemd 可使用 [随仓库提供的卸载辅助脚本](../relay/deploy/linux/README.md)。部署在共享服务器上的多个节点应使用独立目录与独立服务。

Hub 保存旧节点凭据的指纹，防止重启后从 `hub.json` 恢复已移除的节点。删除完成后，可在一次配置维护中从 `hub.json` 移除静态条目，再删除对应的 Hub 侧密钥文件。复用相同节点 ID 时，请配置新密钥。

## 出口地区识别

桌面客户端和中继对组织 Hub 的请求跳过系统 HTTP 代理。远程会话和节点探测使用 UDP。启用出口地区识别后，Hub 使用 HTTPS 入口观察到的公网出口 IP，在本地 MMDB 查询国家或地区。手动配置的设备地区优先，缺少可用地区时按实测延迟排序。全局 VPN 或透明代理可能改变可见的出口地区。

在 Hub 配置中加入以下可选配置，并把数据库放入 Hub 可读的目录。支持 MaxMind GeoIP2、GeoLite2 及 DB-IP Lite 的 Country 和 City MMDB。使用 DB-IP Lite 时，数据来源为 [IP Geolocation by DB-IP](https://db-ip.com/)。

```json
"egress_location": {
  "database": "geoip/country.mmdb",
  "trust_loopback_proxy": true
}
```

由直接接收客户端连接的同机 HTTPS 代理覆盖请求头。Caddy 示例中的 `remote_host` 是当前连接的对端地址。启用前执行 `rcrhub --config hub.json --check`。

```caddyfile
reverse_proxy 127.0.0.1:9800 {
    header_up X-RCRemote-Client-IP {remote_host}
}
```

## 中继节点配置

| 字段 | 管理员填写的值 |
| --- | --- |
| `id` | 唯一节点 ID，使用字母、数字和连字符。客户端连接、托管更新和运维命令一直使用该 ID。 |
| `address` | 两端实际连入的 DNS 名称或 IP 与 UDP 端口。 |
| `country`、`region`、`city` | ISO 两字母国家代码、组织定义的地区代码、实际机房城市。例如 `CN`、`CN-EAST`、上海。客户端地区使用同一套地区代码。 |
| `display` | 可选的节点展示配置。`city_en` 填写英文城市名。`sequence` 是 `1`–`65535` 的同城编号。`name_zh` 和 `name_en` 可分别覆盖完整的中文和英文名称。每项名称最多 64 个字符。 |
| `display.large_region` | 可选的大区代码。最多 32 个字母、数字或连字符，大小写等价。内置名称包括 `EAST-ASIA`、`SOUTHEAST-ASIA`、`SOUTH-ASIA`、`CENTRAL-ASIA`、`WEST-ASIA`、`EUROPE`、`NORTH-AMERICA`、`LATIN-AMERICA`、`AFRICA`、`OCEANIA`、`APAC` 和 `ASIA`。组织自定义大区显示其代码。 |
| `ingress_mbps`、`egress_mbps` | 节点可用于本服务的持续入站和出站带宽，单位 Mbps。填写扣除其他业务后的可持续值。 |
| `capacity` | 节点等待与活跃会话的总上限。调度使用此值与节点实际 `--max-rooms` 中的较小值。 |
| `probe_address` | 可选。组织服务到节点的探测地址。客户端始终测实际接入地址。 |
| `priority`、`enabled` | 分数相同优先选择较小的优先级数字。设 `enabled: false` 禁止分配。修改配置后重启组织服务生效。 |
| `allow_updates` | 允许组织服务向该节点下发独立中继更新。默认 `false`，修改后重启组织服务生效。 |
| `key_file` | 节点密钥文件。各节点分别使用独立密钥。 |

节点默认显示城市加编号，例如「上海1」或「Shanghai 1」。组内优先使用显式编号，其次采用节点 ID 末尾的正整数。同城节点没有编号或编号相同时，客户端按稳定 ID 顺序分配可用编号。建议为同一城市的每个节点指定不同的 `sequence`，以便增减节点时保持名称稳定。旧配置仍可使用。常见城市自带中英文名称，其他城市可填写 `city_en`。

手动选点先按大区、再按国家或地区分组。省略大区时，客户端按常见国家代码匹配大区。可在客户端组织资料里填写设备所在的地区代码，例如 `CN-EAST`，或 ISO 两字母代码，例如 `CN`。列表按同地区、同国家或地区、同大区的顺序优先显示，之后比较当前设备测到的中继往返延迟。设备地区留空时，优先使用 Hub 提供的出口地区，随后使用实测延迟。

调度先尝试被控端公布的局域网地址和已有公网映射的地址。直连不可用时，筛掉不健康、任一端探测不可达或带宽与会话数不足的节点。同等降档条件下，剩余节点按两端探测耗时、占用率和转发质量排序。缺少测量时优先同地区，其次同国家。公网直连需要被控端具备可达公网地址或端口映射。

管理员接口 `GET /api/v1/admin/relays` 的 `relays[].probe.metrics` 和管理面板显示最近一次认证探测的转发指标。旧节点未上报、探测失败或样本已满 15 秒时，该字段为 `null`，调度沿用原评分。自动选择时，排队时间每满 1 ms 加 1 ms（最多 100 ms），内核丢包与发送错误合计每满 100 ppm 加 1 ms（最多 200 ms），CPU 超过 80% 的部分每个百分点加 2 ms（最多 40 ms）。合计值 `penalty_ms` 仅用于排序，不是实测 RTT，不影响手动指定、带宽准入或已有会话。每秒包数及累计内核丢包、发送错误、限流次数仅供诊断。

直连不限码率。组织中继按会话所选码率预留额度，额外计入 `headroom_percent` 指定的流量余量。节点占用率以预留带宽除以上下行带宽中的较小值计算。等待建立和正在转发的会话均计入。达到 `admission_percent` 或本次预留会使占用超过该阈值时，停止分配新会话。阈值默认 95%。Hub 同时检查节点的会话数上限，断开后释放额度。带宽不足时，默认拒绝本次申请。管理员可启用 `allow_reduced_bitrate` 来允许降档。Owner 选择「不限」时，`unlimited_share_percent` 决定目标预留份额。

会话菜单可以自动选中继，也可以按节点选择。自动选点在可选节点中综合两端延迟和负载。手动选点列表显示节点占用率和当前客户端到节点的 UDP 往返延迟（ms）。v1.8.5 Hub 会说明手动选点失败的原因。v1.8.5 客户端在码率改动后自动申请所需额度。候选线路验证通过后才释放原线路。自 v1.8.9 起，同节点切换按旧线路与候选线路中较大的额度预留带宽，两条线路各占一个房间。切换到其他节点时，两个节点分别预留各自的额度。服务端签发限时、房间专用的登记凭据。自动模式下，建立会话失败时继续尝试其他节点。已连接会话意外中断时，客户端尝试重连一次。

## 托管中继更新

在 Hub 配置中为节点设置 `allow_updates: true`。启动支持托管更新的 `rcrrelay` 时，在现有参数中加入 `--update-hub https://remote.example.org --node-id shanghai-1`。节点以自己的托管密钥作为 Bearer 凭据，向 `POST /api/v1/relay/update/{node}` 上报版本和平台。排队前需收到该节点的首次更新轮询。

托管更新从 v1.8.2 起支持 Windows x64 和 Linux x64、ARM64、ARMv7 独立中继。先手动升级旧版组织服务和中继。每个节点使用自己的可执行文件，运行账户需要能在该目录写入新版和备份。同机部署可使用环回 HTTP 地址，例如 `http://127.0.0.1:9800`。其他部署使用 HTTPS。

在组织服务本机使用同一份配置和 SQLite 数据库执行以下命令。将 `X.Y.Z` 替换为高于节点已安装版本的正式版本号。

```sh
rcrhub --config hub.json --relay-update shanghai-1 X.Y.Z
rcrhub --config hub.json --relay-updates
rcrhub --config hub.json --cancel-relay-update shanghai-1
```

也可通过 HTTPS 调用管理 API，使用通过管理登录获得的短期令牌或恢复密钥作为 Bearer 凭据。

| 请求 | 用途 |
| --- | --- |
| `GET /api/v1/admin/relay-versions` | 读取 GitHub 正式版本目录，包含托管更新所需的发行包和校验清单。 |
| `POST /api/v1/admin/relay-updates/{node}` | 以 `application/json` 提交 `{"version":"X.Y.Z"}`，返回排队记录。 |
| `GET /api/v1/admin/relay-updates` | 列出各节点最近一次更新及最后上报的已安装版本。 |
| `DELETE /api/v1/admin/relay-updates/{node}` | 取消尚在排队或等待空闲的更新，成功时返回 HTTP 204。 |

排队时 Hub 读取 RCRemote 正式发布中的 `rcrrelay-sha256.txt`，按节点上报的平台选取文件的 SHA-256 和大小。该清单随正式发布由 CI 生成。更新指令只包含任务 ID、目标版本、SHA-256 和文件大小。中继自行从 RCRemote 官方发布下载并校验对应文件。[RCRemote Releases](https://github.com/Computerization/RCRemote/releases)

每个节点保留最近一次更新，Hub 重启后继续处理队列。中继等待托管入口和同一进程内的独立入口空闲后安装，等待期间仍可获得组织分配。替换时会留下旧版可执行文件作为备份。节点上报目标版本或更高版本时，Hub 将更新标为 `completed`。`failed` 状态可查看节点上报的原因并重新排队。取消会停止后续轮询下发，已经开始安装的更新可能仍会完成。

## 带宽与画质策略

普通成员的中继码率最多 30 Mbps。顶层 `max_session_mbps` 可进一步降低该限额，旧配置超过 30 的值按 30 处理。把 VIP 的 GitHub 数字 ID 加入 `relay_policy.accounts.vip_github_users`，即可开放最高 100 Mbps。把唯一 Owner 的 GitHub 数字 ID 写入 `relay_policy.accounts.owner_github_user`，即可开放「不限码率」和协议范围内的自定义。所有会话仍按节点余量分配。客户端根据账户权限显示 `relay_policy.accounts.presets_kbps` 中适用的档位，调整数值后自动应用。

在 `relay_policy.scheduling` 中可配置节点准入阈值 `admission_percent`、预留余量 `headroom_percent`、Owner 不限档默认申请的节点带宽占比 `unlimited_share_percent`、负载权重 `load_weight_ms` 以及缺少实测时的估计延迟。`allow_reduced_bitrate` 默认关闭。开启后，节点可按剩余容量分配较低的额度，下限为 `min_session_kbps`。修改后重启服务。

「控制中心 → 画质」提供均衡、省流和清晰优先。发送端按带宽、排队和发送耗时调整更新频率、色彩和压缩。静止画面沿用差分检测。拥塞时保留当前分辨率，未发送的旧帧可被更新帧替换。主控可在「屏幕与分辨率」手动切换被控屏幕的分辨率。

管理员可通过 `relay_policy.media` 为组织中继会话下发画质策略。Windows 被控端也可在数据目录放置 `media-policy.json`，供没有收到组织画质策略的新会话读取。两处使用相同字段，省略字段沿用默认值。

| 字段 | 用途 |
| --- | --- |
| `enabled` | 开关自适应画质。 |
| `sample_ms`、`downgrade_percent`、`recover_percent`、`recover_windows` | 采样窗口、降档和恢复阈值、连续满足恢复条件的窗口数。 |
| `max_frame_age_ms` | 待发画面更新间隔及普通画面流的基准截止时间，单位毫秒。QUIC 会根据 RTT 调整。 |
| `keyframe_deadline_ms` | 关键帧允许的发送时间，同时限制普通画面流的最长等待。默认 4000 ms。 |
| `dense_tiles_percent` | 变化块占比超过此阈值时使用整帧编码。 |
| `balanced`、`data_saver`、`sharp` | 档位数组。每档包含码率门槛 `min_kbps`、帧率上限 `max_fps`、16 位色开关 `standard_color`，以及可选的 `tile_zlib_level` 和 `full_zlib_level`。帧率或压缩级别为 0 时沿用当前目标。码率门槛从高到低排列，最后一档为 0。旧配置中的 `max_edge` 可继续读取，v1.7.0 开始保留采集分辨率。 |

运行 `rcrhub --config hub.json --check` 可验证策略和节点配置。[示例配置](hub.example.json)

## 权限与运维

- `github_users` 限定组织成员。设置 `allow_any_github_user: true` 后，任何 GitHub 账号都可按组织接入流程登录。配置了 `join_key_file` 的组织仍要求有效接入码。
- 配置 `join_key_file` 后，服务只为携带有效组织接入码的请求发起 GitHub 授权。轮换接入密钥并重启服务后，旧码无法发起新的登录。已有设备授权可用 `--revoke` 单独撤销。自 v1.6.3 起支持带密钥的接入码。
- `same_account_connections` 控制同账号免码连接。跨账号授权写入 `access_rules`，例如 `{"controller": 12345678, "host_owner": 87654321}`。可用 `controller_device`、`host_device` 设备 ID 收窄权限。被控端需单独允许管理员授权的其他账号。
- `rcrhub --config hub.json --devices` 查看已登记设备。`--revoke DEVICE_ID` 撤销设备。`--audit` 读取最近 200 条审计事件，其中含设备 ID、选用节点和连接结果。
- 可选的 `admin_key_file` 保存独立生成的 32 位十六进制随机密钥，作为恢复凭据。管理 API 接受 `Authorization: Bearer <短期管理令牌>` 或 `Authorization: Bearer <管理员密钥>`。例如 `GET /api/v1/admin/relays` 可查看机房、配置带宽与容量、节点版本、健康状态、活跃和预留会话。仅需直连时可将 `relays` 配置为空数组。
- SQLite 保留设备登记、凭据哈希、审计和中继更新。在线状态与线路分配保存在进程内。可使用 SQLite 在线备份，另行保护配置和节点密钥。重启组织服务会触发设备重新登记，受影响的会话需要重新建立连接。一个数据库对应一个运行中的组织服务进程。

### GitHub 管理员配置

在 `hub.json` 顶层加入 `admin_github_users`。以下片段使用占位 ID，合并时保留已有的其他配置项。

```json
{
  "admin_github_users": [12345678],
  "relay_policy": {
    "accounts": {
      "owner_github_user": 87654321
    }
  }
}
```

管理员名单与组织接入规则独立。管理员和 Owner 需要在管理面板完成一次独立的 GitHub 授权。Hub 按验证出的 GitHub 数字 ID 授予 30 分钟的管理令牌，令牌仅保存在 Hub 内存中。管理登录不会登记远控设备。桌面的组织会话只用于同步和判断是否显示管理入口。面板主动锁定时会撤销其管理令牌，Hub 重启也会清除管理会话。普通成员和 VIP 是带宽档位。管理面板的用户列表会单独标记由配置授予的管理权限，账号当前是否停用仍由访问状态显示。

管理员名单和 Owner 由 Hub 配置控制，调整后重启 Hub 生效。面板的策略接口只接受可在线调整的带宽配置，账号管理接口会拒绝 Owner 的角色或状态变更。GitHub 管理员也不能通过账号或策略接口给自己授予 VIP。已审计的 GitHub 管理操作以 `github:<数字 ID>` 记录操作者。

## 传输路线

组织服务的登录与设备目录使用 HTTPS。远控会话走 UDP + QUIC，优先尝试局域网或已开放的公网 UDP 地址，连不上时改用可达的组织中继。两端使用临时 X25519 公钥协商单次会话密钥，以此校验当前 TLS 会话。画面在被控端压缩后加密，托管中继只转发 UDP 密文。

每次画面更新使用独立 QUIC 流，超期后停止重传，通过关键帧恢复。按键、剪贴板和文件通过可靠的控制流传输。需要网络允许 UDP 才能建立会话。双向 NAT 打洞和会话内迁移尚待实现。

## 组织性能诊断

升级 Hub 和需要参与的客户端后，管理员进入控制台的「组织性能诊断」，选择「收集性能诊断」并确认。默认关闭，开关保存在本组织的 SQLite 数据库中。开启前请向成员说明采集目的、范围和保留时间。成员可在两种界面的「设置 → 拒绝上传性能诊断」随时退出。此选择保存在本机，优先于组织开关。无需更新中继。

- 性能统计覆盖已经建立的组织会话。主控和被控端分别采样，按线路在内存汇总约 10 秒，随已认证的组织同步发送，最多每次 4 条。很短的连接可能不会形成性能样本。
- 诊断字段为平台、客户端版本、主控或被控角色、直连或中继、H.264 或差分、目标 FPS、窗口平均 FPS、QUIC RTT（ms）、视频载荷码率（kbps）、丢弃数。被控统计发送和替换或发送失败的帧；主控统计解码输出和被替换或无效的帧。两端口径不同，不要相加作为网络丢包率。静止桌面帧率低并不一定是性能故障。RTT 不是输入到显示的端到端耗时。
- 性能汇总使用临时线路 ID 在内存中验证会话归属。v1.8.58 起，「组织性能诊断 → 设备诊断」使用已认证的设备 ID 关联该设备的编解码探测结果和日志记录。日志包括错误、信息和调试级别，保留时间、代码位置、静态模板、次数及允许的诊断数值。屏幕、按键、剪贴板、文件内容和日志动态文本不进入上传数据。独立的系统服务、安装器、Hub 和中继日志仍由各自环境管理。
- 设备日志经同一认证连接发送。短暂断线期间可以在内存中缓冲，退出进程会清除缓冲，关闭组织诊断、主动退出组织或本机拒绝上传也会清除。队列满时会统计省略条数。管理员可用 `GET /api/v1/admin/telemetry/codecs?device=设备名称` 和 `GET /api/v1/admin/telemetry/logs?device=设备名称` 查询近期记录。
- 新版 Hub 和客户端会上传视频故障的数值上下文。用 `video_session` 对照两端记录，用 `request`、`epoch` 和 `frame_id` 追踪编码切换、关键帧与连续出帧。QUIC 恢复状态码 1 到 5 依次表示乱序等待超时、乱序队列满、解码消费积压、预测帧不匹配、视频包被拒。拒绝视频包时，`code` 的 1 到 6 依次表示帧头、帧模式、视频格式、负载长度、分块描述符和 QUIC 单流长度错误。接收统计区分收到的包、缓冲中的解码输入和实际输出的帧。新版客户端连接旧 Hub 时仍发送旧版支持的诊断字段。
- 服务端按分钟聚合，保留 7 天，面板默认按小时显示最近 24 小时，可更换时间范围。每次最多返回 500 组结果，超出时会提示截断。关闭收集不删除历史；需要立即移除数据时，先关闭，再选择「清空诊断数据」并确认。清空不影响账号、会话或组织策略。请另行管理数据库备份。
- 管理接口沿用管理员 Bearer 凭据。`GET /api/v1/admin/telemetry` 查询状态和汇总；`POST` 同路径发送 `{"enabled":true}`、`{"enabled":false}` 或 `{"clear":true}`。管理员操作写入审计。勿向客户端分发管理密钥。
- v1.8.39 起，`GET /api/v1/admin/telemetry?hours=72` 支持 1 到 168 的整数小时数，返回 `hours` 和 `truncated`。设置可选的 `diagnostics_reader_key_file` 并重启 Hub，可让监控程序使用 `Authorization: Bearer rcr-metrics-<只读密钥>` 读取汇总。文件保存单独生成的 32 位十六进制随机值，不含前缀。必须启用管理接口，且只读密钥不能与管理员、组织接入或中继密钥相同。只读凭据不能修改设置、清除数据、浏览设备或管理员目录。

## 只读运维接口

设置可选的 `operations_reader_key_file` 并重启 Hub，即可启用独立的只读运维凭据。先配置管理员密钥。运维密钥文件保存单独生成的 32 位十六进制随机值，可用 `openssl rand -hex 16` 生成。它须与管理员、组织接入、诊断阅读和所有中继密钥分开。请求通过 HTTPS 发送 `Authorization: Bearer rcr-ops-<运维密钥>`，文件只保存密钥本体。

| 接口 | 运维凭据可读数据 |
|---|---|
| `GET /api/v1/admin/relays` | Hub 版本，以及各中继的节点 ID、版本、健康、探测状态、负载、容量和汇总预留情况。 |
| `GET /api/v1/admin/telemetry?hours=24` | 组织性能诊断开关状态和指定时段的聚合数据。 |

设备和用户目录、会话详情、审计、管理写操作和中继变更需要有效的短期管理会话或恢复密钥。`rcr-metrics-` 凭据可读取聚合诊断。

### 自动模式的中继切换

当前线路是组织中继且选择「自动」时，客户端综合近期 RTT、同一客户端到两个中继的实测延迟和负载判断是否切换。候选节点须可接入、负载不高于 75%，连续 3 次新测量至少快 15 ms 且至少低 25%。间隔不足 5 分钟不重复尝试。文件传输和桌面暂停时不启动切换。新线路通过验证并收到首帧后才接管，手动指定的线路不会自动改选。此规则不改变 Hub 的带宽准入阈值。

### 组织会话 IPv4 直连候选（1.8.40）

Hub 只对可确认公网 IPv4 的客户端声明此能力。使用回环反向代理时，必须按上文启用地理位置代理信任配置并**覆盖** `X-RCRemote-Client-IP`，不能透传请求方自填的值。不具备这些条件时仍可使用普通直连与中继。

`POST /api/v1/direct-candidate` 只接受当前已授权 Direct 会话两端的设备凭证；每一侧只允许提交一个与服务观测地址相符的公网 UDP 映射。映射不写入数据库。探测使用会话密钥派生的独立挑战密钥，确认后在原套接字上发起 QUIC，仍须通过原有一次性设备授权和会话认证。映射不一致、对称 NAT 或 UDP 受限时不保证打通，自动模式可继续回退中继。

设备会向 STUN 服务发送绑定请求，该服务能看到请求端公网地址。默认使用 `stun.miwifi.com:3478`，首选无响应时尝试 `stun.cloudflare.com:3478`。可在启动客户端前设置 `RCR_STUN_SERVER` 指向自有公网 STUN 服务（`主机:端口`），设置为空字符串可关闭该探测。探测不向 STUN 服务发送组织凭证或会话内容。
