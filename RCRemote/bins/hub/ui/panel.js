import { createDirectory } from "./directory.js";
import { bindGithubLogin } from "./login.js";
import { createListCollapse } from "./list-collapse.js";

(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const collapses = new Map([
    "relay-list", "session-list", "audit-body", "operations-relays",
    "telemetry-body", "telemetry-trend-body", "codec-body", "device-log-body", "latest-release",
  ].map((id) => [id, createListCollapse(byId(id), byId(`${id}-collapse`))]));
  const key = byId("admin-key");
  const unlock = byId("unlock");
  const dialog = byId("action-dialog");
  const confirmAction = byId("confirm-action");
  const cancelAction = byId("cancel-action");
  const relayCards = new Map();
  const sessionRows = new Map();
  const number = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 3 });
  const dateTime = new Intl.DateTimeFormat("zh-CN", { dateStyle: "medium", timeStyle: "medium" });
  const missing = "—";
  const relayNetworkLabels = new Map([
    ["online", ["在线", "ok"]], ["offline", ["离线", "error"]],
    ["stale", ["探测已过期", "warning"]], ["checking", ["正在探测", "warning"]],
  ]);
  let session = null;
  let action = null;
  let releasePicker;

  const updateStates = new Map([
    ["queued", ["已排队", "warning"]],
    ["waiting_for_idle", ["正在下载或等待节点空闲", "warning"]],
    ["downloading", ["正在下载更新包", "warning"]],
    ["completed", ["已完成", "ok"]],
    ["cancelled", ["已取消", ""]],
    ["failed", ["更新失败", "error"]],
  ]);
  const auditActions = new Map([
    ["device_enrolled", "登记设备"],
    ["device_revoked", "撤销设备授权"],
    ["device_logged_out", "设备退出"],
    ["connection_allocated", "分配线路"],
    ["connection_started", "建立连接"],
    ["connection_finished", "结束连接"],
    ["connection_cancelled", "取消连接"],
    ["connection_no_capacity", "中继接入失败"],
    ["connection_route_failed", "线路建立失败"],
    ["connection_route_replaced", "切换线路"],
    ["connection_candidate_finished", "结束候选线路"],
    ["connection_lease_ended", "连接授权结束"],
    ["session_terminated", "管理员断开会话"],
    ["device_disconnected", "管理员断开设备"],
    ["user_suspended", "停用用户"],
    ["user_resumed", "恢复用户访问"],
    ["user_vip_granted", "授予 VIP"],
    ["user_vip_revoked", "取消 VIP"],
    ["relay_config_updated", "修改中继设置"],
    ["relay_policy_updated", "修改组织策略"],
    ["telemetry_enabled", "开启组织性能诊断"],
    ["telemetry_disabled", "关闭组织性能诊断"],
    ["telemetry_cleared", "清空组织性能诊断数据"],
  ]);
  const telemetryRoles = new Map([["controller", "主控端"], ["host", "被控端"]]);
  const telemetryRoutes = new Map([["direct", "直连"], ["relay", "中继"]]);
  const telemetryCodecs = new Map([
    ["h264", "H.264 视频"], ["hevc", "HEVC 视频"], ["av1", "AV1 视频"], ["h264_444", "H.264 4:4:4"], ["avc444", "AVC444v2"],
    ["lossless", "无损差分"], ["raw", "原始像素"], ["delta", "桌面差分"],
  ]);
  const telemetryGroups = new Map([
    ["platform", new Map()], ["version", new Map()], ["role", telemetryRoles],
    ["route", telemetryRoutes], ["codec", telemetryCodecs], ["target_fps", new Map()],
  ]);
  const telemetryMetrics = new Map([["fps", "帧率（FPS）"], ["rtt_ms", "往返时延（ms）"], ["kbps", "码率（kbps）"]]);
  const telemetryHours = new Set([1, 6, 24, 72, 168]);
  const chartTime = new Intl.DateTimeFormat("zh-CN", {
    month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23",
  });

  function text(element, value) {
    const content = value == null || value === "" ? missing : String(value);
    if (element.textContent !== content) element.textContent = content;
  }

  function feedback(id, message = "", tone = "") {
    const element = byId(id);
    element.className = tone ? `feedback ${tone}` : "feedback";
    element.hidden = !message;
    if (element.textContent !== message) element.textContent = message;
  }

  function badge(element, label, tone = "") {
    element.className = tone ? `badge ${tone}` : "badge";
    text(element, label);
  }

  const count = (value) => Number.isFinite(value) ? number.format(value) : missing;
  const mbps = (kbps) => Number.isFinite(kbps) ? `${count(kbps / 1000)} Mbps` : missing;
  const percentage = (value) => Number.isFinite(value) ? `${count(value)}%` : missing;
  const milliseconds = (value) => Number.isFinite(value)
    ? `${value > 0 && value < 0.1 ? "<0.1" : count(Math.round(value * 10) / 10)} ms` : missing;
  const timestamp = (seconds) => Number.isFinite(seconds) && seconds > 0
    ? dateTime.format(seconds * 1000) : missing;
  const queued = (update) => ["queued", "waiting_for_idle", "downloading"].includes(update?.state);
  const relayUpdatePath = (id) => `./relay-updates/${encodeURIComponent(id)}`;
  const relayPath = (id) => `./relays/${encodeURIComponent(id)}`;
  const relayRemovalPath = (id) => `${relayPath(id)}/removal`;
  const telemetryPath = "./telemetry";
  const codecStages = new Map([
    ["encoder_discovery", "编码器枚举"], ["hardware_round_trip", "硬件编解码验证"],
    ["software_decode_round_trip", "硬件编码／软件解码验证"], ["decoder_available", "解码能力"],
    ["decoder_init", "解码器初始化"], ["decoder_frame", "测试帧解码"],
    ["ffmpeg_lookup", "查找 FFmpeg"], ["ffmpeg_encode", "FFmpeg 编码"],
    ["ffmpeg_decode", "FFmpeg 解码"], ["ffmpeg_validate", "全色度验证"],
    ["controller_fallback", "主控解码回退"], ["host_fallback", "被控端通知回退"],
  ]);
  const codecResults = new Map([
    ["passed", "通过"], ["failed", "失败"], ["unavailable", "不可用"], ["timeout", "超时"],
  ]);
  const operationsRelayPath = "./relays";
  const telemetryRefreshInterval = 30_000;
  const errorMessage = (error) => error instanceof Error ? error.message : "请求失败，请重试。";
  const countryNames = new Intl.DisplayNames(["zh-CN"], { type: "region" });

  function relayName(node) {
    if (node.display?.name_zh) return node.display.name_zh;
    const sequence = node.display?.sequence || node.id.match(/-([1-9]\d*)$/)?.[1] || 1;
    return node.city ? `${node.city}${sequence}` : node.id;
  }

  class ApiError extends Error {
    constructor(status, detail) {
      super(detail || `Hub 请求失败（HTTP ${status}）。`);
      this.status = status;
    }
  }

  async function request(current, path, { method = "GET", body } = {}) {
    if (current.role === "operations" && (method !== "GET" || body !== undefined
      || ![operationsRelayPath, telemetryPath].includes(path.split("?")[0]))) {
      throw new Error("只读运维凭证仅可读取中继健康和汇总性能诊断。");
    }
    const headers = { Authorization: `Bearer ${current.token}`, Accept: "application/json" };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    const deadline = AbortSignal.timeout(25_000);
    const signal = AbortSignal.any([current.controller.signal, deadline]);
    let response;
    try {
      response = await fetch(path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        mode: "same-origin",
        credentials: "omit",
        redirect: "error",
        cache: "no-store",
        signal,
      });
      if (!response.ok) {
        const contentType = response.headers.get("content-type") || "";
        const detail = contentType.startsWith("text/plain") ? (await response.text()).trim() : "";
        throw new ApiError(response.status, detail.slice(0, 320));
      }
      if (response.status === 204) return null;
      return await response.json();
    } catch (error) {
      if (error instanceof ApiError || current.controller.signal.aborted) throw error;
      if (deadline.aborted) throw new Error("Hub 请求超时，请重试。");
      if (error instanceof SyntaxError) throw new Error("Hub 返回了无效的响应。");
      throw new Error("无法连接 Hub，请检查网络后重试。");
    }
  }

  async function getOverview(current) {
    const overview = await request(current, "./overview?compact=true");
    if (!overview || !Array.isArray(overview.relays) || !Array.isArray(overview.audit)
      || !Array.isArray(overview.vip_github_users) || !overview.totals) {
      throw new Error("Hub 返回的概览格式无效。");
    }
    return overview;
  }

  async function getUpdates(current) {
    const updates = await request(current, "./relay-updates");
    if (!Array.isArray(updates)) throw new Error("Hub 返回的更新列表格式无效。");
    return new Map(updates.map((update) => [update.node, update]));
  }

  function makeView(template) {
    const root = byId(template).content.firstElementChild.cloneNode(true);
    const fields = Object.fromEntries(
      [...root.querySelectorAll("[data-field]")].map((element) => [element.dataset.field, element]),
    );
    return { root, fields };
  }

  function renderRows(container, views, rows, create, paint) {
    const retained = new Set();
    for (const [index, row] of rows.entries()) {
      retained.add(row.id);
      let view = views.get(row.id);
      if (!view) {
        view = create(row);
        views.set(row.id, view);
      }
      if (container.children[index] !== view.root) container.insertBefore(view.root, container.children[index] ?? null);
      paint(view, row);
    }
    for (const [id, view] of views) {
      if (!retained.has(id)) {
        view.root.remove();
        views.delete(id);
      }
    }
    collapses.get(container.id).update();
  }

  function newRelay(node) {
    const view = makeView("relay-template");
    view.fields.queue.addEventListener("click", () => openQueue(node.id));
    view.fields.cancel.addEventListener("click", () => openCancellation(node.id));
    view.fields.edit.addEventListener("click", () => openRelayEditor(node.id));
    view.fields.toggle.addEventListener("click", () => openRelayToggle(node.id));
    view.fields.remove.addEventListener("click", () => openRelayRemoval(node.id));
    return view;
  }

  function networkState(node, snapshotAge) {
    const probe = node.probe;
    if (!probe) return node.online ? "online" : "offline";
    if (Number.isFinite(probe.last_checked_age_ms)
      && probe.last_checked_age_ms + snapshotAge >= probe.stale_after_ms) return "stale";
    return probe.state;
  }

  function paintForwardQuality(fields, metrics) {
    const ppm = metrics?.drops_ppm;
    text(fields["forward-loss"], ppm > 0 && ppm < 10 ? `${count(ppm)} ppm` : percentage(ppm / 10_000));
    text(fields["forward-penalty"], milliseconds(metrics?.penalty_ms));
    text(fields["forward-pps"], count(metrics?.pps));
    text(fields["forward-queue"], milliseconds(metrics?.queue_us / 1000));
    text(fields["forward-cpu"], percentage(metrics?.cpu_pct));
    text(fields["kernel-drops"], count(metrics?.kernel_drops));
    text(fields["send-errors"], count(metrics?.send_errors));
    text(fields["forward-limited"], count(metrics?.limited));
  }

  function paintRelay({ fields }, node, admission, updates, snapshotAge) {
    text(fields.name, relayName(node));
    text(fields.location, /^[A-Z]{2}$/.test(node.country) ? countryNames.of(node.country) : node.region);
    text(fields.id, node.id);
    text(fields.address, node.address);
    const state = networkState(node, snapshotAge);
    const probe = node.probe;
    badge(fields["network-state"], ...(relayNetworkLabels.get(state) ?? ["状态未知", "warning"]));
    const historical = state === "stale";
    const window = probe?.window;
    paintForwardQuality(fields, state === "online" ? probe?.metrics : null);
    text(fields.rtt, state === "online" ? milliseconds(probe?.rtt_ms) : "暂无有效读数");
    text(fields["probe-loss"], historical ? "已过期" : percentage(window?.failure_percent));
    text(fields["probe-responses"], historical || !window?.attempts ? missing : `${count(window.responses)} / ${count(window.attempts)}`);
    text(fields["last-probe"], timestamp(probe?.last_checked_at));
    text(fields["last-success"], timestamp(probe?.last_response_at));
    text(fields["average-rtt"], historical || !window?.responses ? missing : `${milliseconds(window.avg_rtt_ms)} / ${milliseconds(window.min_rtt_ms)}`);
    text(fields.jitter, historical ? missing : milliseconds(window?.jitter_ms));
    text(fields["probe-address"], probe?.address);
    const retiring = node.removal_state === "queued" || node.removal_state === "cleaning";
    if (retiring) badge(fields.availability, "正在退出服务", "warning");
    else if (node.removal_state === "failed") badge(fields.availability, "清理失败", "error");
    else if (!node.enabled) badge(fields.availability, "暂停接入", "warning");
    else if (state !== "online" || !node.online) badge(fields.availability, "暂不可接入", "warning");
    else if (!node.accepting) badge(fields.availability, "容量已满", "warning");
    else badge(fields.availability, "可接入", "ok");

    const percent = Math.max(0, Math.min(100, node.percent));
    fields.meter.value = percent;
    const meterTone = !node.enabled || state !== "online" ? "inactive"
      : percent >= admission ? "error" : percent >= admission * 0.75 ? "warning" : "";
    fields.meter.className = meterTone;
    text(fields.percent, percentage(percent));
    text(fields.capacity, `${count(node.ingress_mbps)} / ${count(node.egress_mbps)} Mbps`);
    text(fields.reserved, `${count(node.reserved_kbps / 1000)} / ${mbps(node.admission_limit_kbps)}`);
    text(fields.available, mbps(Math.max(0, node.admission_limit_kbps - node.reserved_kbps)));
    text(fields.rooms, `${count(node.occupied_rooms)} / ${count(node.effective_room_capacity)}`);
    text(fields.traffic, state === "online" ? `${count(node.node_active)} / ${count(node.node_waiting)}` : missing);
    text(fields.sessions, count(node.reserved_sessions));

    const update = updates?.get(node.id);
    const phaseDetail = update?.state === "waiting_for_idle"
      && ["正在下载更新包", "等待节点空闲"].includes(update.detail);
    if (update) {
      const status = phaseDetail ? [update.detail, "warning"] : updateStates.get(update.state) ?? [update.state];
      badge(fields["update-state"], ...status);
    } else if (!node.allow_updates) {
      badge(fields["update-state"], "远程更新未启用");
    } else if (!updates) badge(fields["update-state"], "更新状态未知", "warning");
    fields["update-state"].hidden = !update && node.allow_updates && Boolean(updates);
    const installed = update?.installed_version || node.version || missing;
    const target = queued(update) ? ` → ${update.version}` : "";
    text(fields.versions, `已安装 ${installed}${target}`);
    fields["update-at"].hidden = !update?.updated_at;
    text(fields["update-at"], `任务更新于 ${timestamp(update?.updated_at)}`);
    fields["update-detail"].hidden = phaseDetail || !update?.detail;
    text(fields["update-detail"], update?.detail);
    fields["update-details"].hidden = !update?.updated_at && fields["update-detail"].hidden;
    fields.queue.hidden = !node.allow_updates;
    fields.cancel.hidden = !queued(update);
    for (const name of ["edit", "toggle", "queue", "cancel"]) fields[name].disabled = retiring;
    text(fields.toggle, node.enabled ? "暂停新连接" : "恢复接入");
    fields.remove.disabled = !node.removal_ready || retiring;
    fields["removal-help"].hidden = Boolean(node.removal_ready) || retiring;
    const removalLabels = {
      queued: "等待当前会话结束",
      cleaning: "节点正在清理 RCRemote",
      failed: node.removal_detail || "节点清理失败，请重试。",
    };
    fields["removal-status"].hidden = !node.removal_state;
    fields["removal-status"].className = node.removal_state === "failed" ? "feedback error" : "feedback warning";
    text(fields["removal-status"], removalLabels[node.removal_state]);
  }

  function appendText(parent, tag, value, className = "") {
    const item = document.createElement(tag);
    if (className) item.className = className;
    text(item, value);
    parent.append(item);
    return item;
  }

  function newSession(connection) {
    const view = makeView("session-template");
    view.fields.disconnect.addEventListener("click", () => openSessionDisconnect(connection.id));
    return view;
  }

  function paintSession({ fields }, connection, relays) {
    const node = relays.find((relay) => relay.id === connection.relay_id);
    text(fields.name, `${connection.controller || "主控设备"} → ${connection.host || "被控设备"}`);
    text(fields.route, connection.route === "relay" ? `中继${node ? ` · ${relayName(node)}` : ""}` : "直连");
    const active = connection.state === "active";
    badge(fields.state, active ? "已连接" : "正在建立", active ? "ok" : "warning");
    fields.duration.hidden = !Number.isFinite(connection.duration_seconds);
    const seconds = connection.duration_seconds || 0;
    text(fields.duration, `${Math.floor(seconds / 60)} 分 ${seconds % 60} 秒`);
    text(fields.bandwidth, connection.route === "relay" ? mbps(connection.bitrate_kbps) : "不限码率");
  }

  function renderAudit(audit) {
    const rows = document.createDocumentFragment();
    for (const event of audit) {
      const row = document.createElement("tr");
      appendText(row, "td", timestamp(event.unix_time));
      appendText(row, "td", auditActions.get(event.action) || event.action);
      appendText(row, "td", event.actor, "mono");
      appendText(row, "td", event.target, "mono");
      appendText(row, "td", event.node, "mono");
      rows.append(row);
    }
    byId("audit-body").replaceChildren(rows);
    collapses.get("audit-body").update();
    byId("audit-scroll").hidden = !audit.length;
    byId("audit-empty").hidden = Boolean(audit.length);
  }

  function renderRelays(current) {
    const { overview, updates } = current;
    const { relays } = overview;
    const snapshotAge = performance.now() - current.overviewAt;
    const online = relays.filter((node) => networkState(node, snapshotAge) === "online");
    text(byId("summary-relays"), `${count(online.length)} / ${count(relays.length)}`);
    renderRows(byId("relay-list"), relayCards, relays, newRelay,
      (view, node) => paintRelay(view, node, overview.admission_percent, updates, snapshotAge));
    byId("relay-empty").hidden = Boolean(relays.length);
  }

  function render(current) {
    const { overview } = current;
    const { relays, sessions = [], owner_github_user: owner, totals } = overview;
    renderRelays(current);
    text(byId("hub-version"), overview.version);
    text(byId("summary-reserved"), mbps(relays.reduce((sum, node) => sum + node.reserved_kbps, 0)));
    text(byId("summary-sessions"), count(sessions.filter((connection) => connection.state === "active").length));
    text(byId("summary-devices"), count(totals.devices.total));
    text(byId("summary-users"), count(totals.users.total));
    text(byId("admission-policy"), `带宽准入上限 ${percentage(overview.admission_percent)} · 预留余量 ${percentage(overview.headroom_percent)}`);
    text(byId("member-max"), mbps(overview.member_max_kbps));
    text(byId("vip-max"), mbps(overview.vip_max_kbps));
    text(byId("owner"), owner ? `GitHub ID ${owner}` : "未配置");

    renderRows(byId("session-list"), sessionRows, sessions, newSession,
      (view, connection) => paintSession(view, connection, relays));
    byId("session-list").hidden = !sessions.length;
    byId("session-empty").hidden = Boolean(sessions.length);
    const auditKey = JSON.stringify(overview.audit);
    if (current.auditKey !== auditKey) {
      current.auditKey = auditKey;
      renderAudit(overview.audit);
    }
  }

  function setUnlocked(isUnlocked) {
    const operations = session?.role === "operations";
    byId("login").hidden = isUnlocked;
    byId("console-content").hidden = !isUnlocked;
    byId("dashboard").hidden = !isUnlocked || operations;
    byId("navigation").hidden = !isUnlocked || operations;
    byId("operations-dashboard").hidden = !isUnlocked || !operations;
    byId("operations-navigation").hidden = !isUnlocked || !operations;
    byId("telemetry-toggle").hidden = operations;
    byId("telemetry-clear").hidden = operations;
    byId("codec-diagnostics").hidden = !isUnlocked || operations;
    byId("toolbar").hidden = !isUnlocked;
  }

  function renderTelemetry(data) {
    const toggle = byId("telemetry-toggle");
    const canManage = session?.role === "admin";
    toggle.disabled = !data || !canManage;
    toggle.setAttribute("aria-checked", String(data?.enabled === true));
    byId("telemetry-clear").disabled = !data || !canManage;
    badge(byId("telemetry-state"), data ? (data.enabled ? "已开启" : "已关闭") : "待读取",
      data?.enabled ? "ok" : "");
    text(byId("telemetry-retention"), data?.retention_days ?? 7);

    const allRows = data?.rows ?? [];
    const filters = new Map();
    for (const [field, labels] of telemetryGroups) {
      const select = byId(`telemetry-${field}`);
      const selected = select.value;
      const values = new Set(allRows.map((row) => String(row[field] ?? "")).filter(Boolean));
      if (selected) values.add(selected);
      const options = [...values].sort((left, right) => left.localeCompare(right, "zh-CN", { numeric: true }))
        .map((value) => new Option(labels.get(value) ?? value, value));
      select.replaceChildren(new Option("全部", ""), ...options);
      select.value = selected;
      select.disabled = !data;
      if (selected) filters.set(field, selected);
    }
    const rows = allRows.filter((row) =>
      [...filters].every(([field, value]) => String(row[field] ?? "") === value));
    const fragment = document.createDocumentFragment();
    for (const row of rows) {
      const element = document.createElement("tr");
      for (const value of [
        timestamp(row.hour), row.platform, row.version,
        telemetryRoles.get(row.role) ?? row.role,
        telemetryRoutes.get(row.route) ?? row.route,
        telemetryCodecs.get(row.codec) ?? row.codec,
        count(row.samples), count(row.fps), row.rtt_ms === null ? "未测" : count(row.rtt_ms), count(row.kbps),
        count(row.drops), count(row.target_fps),
      ]) appendText(element, "td", value);
      fragment.append(element);
    }
    byId("telemetry-body").replaceChildren(fragment);
    collapses.get("telemetry-body").update();
    byId("telemetry-table").hidden = !rows.length;
    byId("telemetry-empty").hidden = !data || Boolean(rows.length);
    text(byId("telemetry-empty"), allRows.length ? "当前筛选条件下暂无诊断数据。" : "此时间范围暂无诊断数据。");
    const result = byId("telemetry-result");
    result.hidden = !data;
    const limit = data?.truncated === true ? " 已截断至 500 行。"
      : data?.truncated !== false && allRows.length >= 500 ? " 已达到 500 行上限，结果可能有截断。" : "";
    text(result, `匹配 ${count(rows.length)} 行，共返回 ${count(allRows.length)} 行。${limit}`);
    renderTelemetryTrend(rows, allRows);
  }

  function telemetryTrend(rows, metric) {
    const hours = new Map();
    for (const row of rows) {
      if (!Number.isFinite(row[metric]) || !Number.isFinite(row.samples) || row.samples <= 0) continue;
      const bucket = hours.get(row.hour) ?? { sum: 0, samples: 0 };
      bucket.sum += row[metric] * row.samples;
      bucket.samples += row.samples;
      hours.set(row.hour, bucket);
    }
    return [...hours].sort(([left], [right]) => left - right)
      .map(([hour, bucket]) => ({ hour, value: bucket.sum / bucket.samples }));
  }

  function renderTelemetryTrend(rows, allRows) {
    const metric = byId("telemetry-metric").value;
    const label = telemetryMetrics.get(metric);
    const points = telemetryTrend(rows, metric);
    byId("telemetry-trend").hidden = !rows.length;
    byId("telemetry-chart-scroll").hidden = !points.length;
    byId("telemetry-trend-values").hidden = !points.length;
    text(byId("telemetry-trend-metric"), label);
    text(byId("telemetry-trend-summary"), points.length
      ? `按样本数加权的每小时${label}，共 ${points.length} 个小时有可绘制的数据。缺失小时留空。`
      : "当前筛选结果中，此指标暂无测量值。");
    const fragment = document.createDocumentFragment();
    for (const { hour, value } of points) {
      const row = document.createElement("tr");
      appendText(row, "td", timestamp(hour));
      appendText(row, "td", count(value));
      fragment.append(row);
    }
    byId("telemetry-trend-body").replaceChildren(fragment);
    collapses.get("telemetry-trend-body").update();
    if (!points.length) return;
    const hours = allRows.map((row) => row.hour);
    drawTelemetryTrend(points, Math.min(...hours), Math.max(...hours));
  }

  function drawTelemetryTrend(points, firstHour, lastHour) {
    const canvas = byId("telemetry-chart");
    const context = canvas.getContext("2d");
    if (!context) {
      byId("telemetry-chart-scroll").hidden = true;
      byId("telemetry-trend-values").open = true;
      return;
    }
    const colors = getComputedStyle(canvas);
    const left = 100;
    const right = canvas.width - 66;
    const top = 16;
    const bottom = canvas.height - 42;
    const peak = Math.max(1, ...points.map(({ value }) => value));
    const step = 10 ** Math.floor(Math.log10(peak / 4));
    const ceiling = Math.ceil(peak / (4 * step)) * 4 * step;
    const x = (hour) => firstHour === lastHour ? (left + right) / 2
      : left + (hour - firstHour) / (lastHour - firstHour) * (right - left);
    const y = (value) => bottom - value / ceiling * (bottom - top);
    context.clearRect(0, 0, canvas.width, canvas.height);
    context.font = "16px system-ui, sans-serif";
    context.fillStyle = colors.getPropertyValue("--muted").trim();
    context.strokeStyle = colors.getPropertyValue("--rule").trim();
    context.lineWidth = 1;
    context.textAlign = "right";
    for (let tick = 0; tick <= 4; tick++) {
      const value = ceiling * tick / 4;
      const position = y(value);
      context.beginPath();
      context.moveTo(left, position);
      context.lineTo(right, position);
      context.stroke();
      context.fillText(count(value), left - 10, position + 5);
    }
    context.textAlign = "center";
    const spanHours = (lastHour - firstHour) / 3600;
    const intervals = Math.min(5, Math.floor(spanHours));
    for (let tick = 0; tick <= intervals; tick++) {
      const hour = intervals ? firstHour + Math.round(tick * spanHours / intervals) * 3600 : firstHour;
      context.fillText(chartTime.format(hour * 1000), x(hour), bottom + 26);
    }
    context.fillStyle = colors.getPropertyValue("--accent").trim();
    context.strokeStyle = context.fillStyle;
    context.lineWidth = 2;
    let previous;
    for (const point of points) {
      if (previous && point.hour - previous.hour === 3600) {
        context.beginPath();
        context.moveTo(x(previous.hour), y(previous.value));
        context.lineTo(x(point.hour), y(point.value));
        context.stroke();
      }
      context.beginPath();
      context.arc(x(point.hour), y(point.value), 3, 0, 2 * Math.PI);
      context.fill();
      previous = point;
    }
  }

  function validateTelemetry(data) {
    if (typeof data?.enabled !== "boolean" || !Number.isInteger(data.retention_days)
      || data.retention_days < 1 || !Array.isArray(data.rows)
      || !data.rows.every((row) => Number.isFinite(row?.hour) && Math.abs(row.hour) <= 8.64e12)) {
      throw new Error("Hub 返回的性能诊断格式无效。");
    }
  }

  function applyTelemetry(current, data) {
    current.telemetry = data;
    current.telemetryRefreshAt = performance.now();
    renderTelemetry(data);
    feedback("telemetry-feedback");
  }

  async function refreshCodecDiagnostics(before = "") {
    const current = session;
    if (current?.role !== "admin") return;
    const pending = {};
    current.codecRequest = pending;
    const button = byId("codec-refresh");
    button.disabled = true;
    const value = byId("codec-device").value.trim();
    const query = value ? `?device=${encodeURIComponent(value)}` : "";
    const isCurrent = () => current === session && current.codecRequest === pending;
    const logQuery = before ? `${query}${query ? "&" : "?"}before=${encodeURIComponent(before)}` : query;
    const logs = refreshDeviceLogs(current, logQuery, before, isCurrent);
    const hex = (value, width) => Number.isInteger(value)
      ? value.toString(16).toUpperCase().padStart(width, "0") : null;
    try {
      const data = await request(current, `${telemetryPath}/codecs${query}`);
      if (!isCurrent()) return;
      const fragment = document.createDocumentFragment();
      for (const { device, version, at, report } of data.rows) {
        const row = document.createElement("tr");
        for (const value of [
          timestamp(at), device, version, telemetryCodecs.get(report.codec) ?? report.codec,
          codecStages.get(report.stage) ?? report.stage,
          codecResults.get(report.result) ?? report.result, `${report.elapsed_ms} ms`,
          hex(report.native_error, 8) ? `0x${hex(report.native_error, 8)}` : missing,
          report.gpu_vendor != null ? `${hex(report.gpu_vendor, 4)}:${hex(report.gpu_device, 4) ?? missing}` : missing,
          telemetryCodecs.get(report.next_codec) ?? report.next_codec ?? missing,
        ]) appendText(row, "td", value);
        fragment.append(row);
      }
      byId("codec-body").replaceChildren(fragment);
      byId("codec-table").hidden = !data.rows.length;
      collapses.get("codec-body").update();
      feedback("codec-feedback", data.truncated ? "显示最近 100 条。可按设备筛选。"
        : data.rows.length ? "" : "暂无匹配的设备诊断。");
    } catch (error) {
      if (!isCurrent()) return;
      byId("codec-table").hidden = true;
      byId("codec-body").replaceChildren();
      collapses.get("codec-body").update();
      feedback("codec-feedback", errorMessage(error), "error");
    } finally {
      await logs;
      if (isCurrent()) button.disabled = false;
    }
  }

  async function refreshDeviceLogs(current, query, before, isCurrent) {
    const target = byId("device-log-body");
    const table = byId("device-log-table");
    const older = byId("device-log-older");
    const latest = byId("device-log-latest");
    older.hidden = true;
    latest.hidden = true;
    try {
      const data = await request(current, `${telemetryPath}/logs${query}`);
      if (!isCurrent()) return;
      const fragment = document.createDocumentFragment();
      const events = data.rows.flatMap(({ device, version, batch }) =>
        batch.events.map(event => ({ device, version, ...event })));
      events.sort((a, b) => b.last_ms - a.last_ms);
      for (const event of events) {
        const row = document.createElement("tr");
        for (const value of [
          timestamp(event.last_ms / 1000), event.device, event.version,
          ["错误", "信息", "调试"][event.level] ?? missing,
          `${event.module}:${event.line}`, event.template,
          Object.entries(event.fields ?? {}).map(([key, value]) => `${key}=${value}`).join(" ") || missing,
          event.count,
        ]) appendText(row, "td", value);
        fragment.append(row);
      }
      target.replaceChildren(fragment);
      table.hidden = !events.length;
      collapses.get("device-log-body").update();
      const omitted = data.rows.reduce((count, row) => count + row.batch.omitted, 0);
      const messages = [];
      if (!events.length) messages.push("暂无匹配的设备日志。");
      older.dataset.before = data.next ?? "";
      older.hidden = !data.next;
      latest.hidden = !before;
      if (omitted) messages.push(`客户端队列已满，省略了 ${number.format(omitted)} 条日志。`);
      feedback("device-log-feedback", messages.join(" "));
    } catch (error) {
      if (!isCurrent()) return;
      target.replaceChildren();
      table.hidden = true;
      collapses.get("device-log-body").update();
      feedback("device-log-feedback", errorMessage(error), "error");
    }
  }

  async function refreshTelemetry(current, manual = false) {
    const now = performance.now();
    if (current !== session || current.mutating || current.telemetryRequest
      || (!manual && now - (current.telemetryRefreshAt ?? -Infinity) < telemetryRefreshInterval)) return;
    const pending = {};
    current.telemetryRequest = pending;
    current.telemetryRefreshAt = now;
    const revision = current.revision;
    const hours = current.telemetryHours;
    const isCurrent = () => current === session && current.telemetryRequest === pending
      && revision === current.revision;
    try {
      const data = await request(current, `${telemetryPath}?hours=${hours}`);
      if (!isCurrent()) return;
      validateTelemetry(data);
      if ((data.hours ?? 24) !== hours) throw new Error("Hub 未返回所选时间范围的数据。");
      applyTelemetry(current, data);
    } catch (error) {
      if (!isCurrent()) return;
      if (error.status === 401 || error.status === 403) {
        lock("控制台凭证无效或访问已被撤销，请重新解锁。", "error");
        return;
      }
      current.telemetry = null;
      renderTelemetry(null);
      badge(byId("telemetry-state"), "读取失败", "warning");
      const message = error.status === 404
        ? "此 Hub 暂未提供性能诊断接口。"
        : `性能诊断读取失败。 ${errorMessage(error)}`;
      feedback("telemetry-feedback", message, "error");
    } finally {
      if (current.telemetryRequest === pending) current.telemetryRequest = null;
    }
  }

  function openTelemetryAction(clear = false) {
    if (session?.role !== "admin" || !session.telemetry) return;
    const enabled = !session.telemetry.enabled;
    const verb = enabled ? "开启" : "关闭";
    openAction({
      title: clear ? "清空组织性能诊断数据" : `${verb}组织性能诊断`,
      description: clear
        ? "将永久删除本组织所有已保留的诊断数据，包括最近 24 小时以外的数据。若收集已开启，之后仍会收到新样本。"
        : enabled ? "开启后，Hub 将收集本组织远程会话的性能样本。" : "关闭后停止收集新的性能样本。",
      label: clear ? "确认清空" : `确认${verb}`,
      danger: clear,
      path: telemetryPath,
      method: "POST",
      body: clear ? { clear: true } : { enabled },
      apply: (current, data) => {
        validateTelemetry(data);
        const hours = current.telemetryHours;
        const history = current.telemetry;
        const rows = clear ? [] : hours === 24 ? data.rows : history?.rows ?? [];
        const truncated = clear ? false : hours === 24 ? data.truncated : history?.truncated;
        applyTelemetry(current, { ...data, hours, rows, truncated });
        current.telemetryRequest = null;
        current.telemetryRefreshAt = -Infinity;
      },
      successStatus: "telemetry-operation-status",
      success: clear ? "已清空组织性能诊断数据。" : `已${verb}组织性能诊断。`,
    });
  }

  function lock(message = "", tone = "", focus = true) {
    githubLogin.cancel();
    if (session) {
      session.token = "";
      session.controller.abort();
      clearInterval(session.timer);
      session = null;
    }
    if (dialog.open) dialog.close();
    action = null;
    releasePicker = undefined;
    byId("action-form").reset();
    key.value = "";
    key.removeAttribute("aria-invalid");
    key.disabled = false;
    unlock.disabled = false;
    directory.reset();
    byId("telemetry-hours").value = "24";
    byId("telemetry-metric").value = "fps";
    byId("telemetry-trend-values").open = false;
    byId("codec-device").value = "";
    byId("codec-refresh").disabled = false;
    byId("codec-body").replaceChildren();
    byId("codec-table").hidden = true;
    feedback("codec-feedback");
    byId("device-log-body").replaceChildren();
    byId("device-log-table").hidden = true;
    byId("device-log-older").hidden = true;
    byId("device-log-latest").hidden = true;
    feedback("device-log-feedback");
    for (const field of telemetryGroups.keys()) byId(`telemetry-${field}`).value = "";
    renderTelemetry(null);
    feedback("telemetry-feedback");
    feedback("telemetry-operation-status");
    relayCards.clear();
    sessionRows.clear();
    for (const id of ["relay-list", "session-list", "audit-body", "latest-release", "operations-relays"]) {
      byId(id).replaceChildren();
    }
    for (const collapse of collapses.values()) collapse.reset();
    for (const id of [
      "hub-version", "summary-relays", "summary-reserved", "summary-sessions", "summary-devices", "summary-users",
      "member-max", "vip-max", "owner", "admission-policy", "last-refresh", "sync-state",
      "action-title", "action-description", "operations-version",
    ]) byId(id).textContent = "";
    for (const id of ["operation-status", "refresh-status", "action-error"]) feedback(id);
    setUnlocked(false);
    feedback("login-status", message, tone);
    if (focus) (document.documentElement?.dataset.rcrDesktop ? byId("github-start") : key).focus();
  }

  async function refresh(current, initial = false) {
    if (current !== session || current.refreshing || current.mutating) return;
    if (current.role === "operations") {
      await refreshOperations(current, initial);
      return;
    }
    current.refreshing = true;
    const revision = current.revision;
    const [overview, updates] = await Promise.allSettled([getOverview(current), getUpdates(current)]);
    if (current !== session) return;
    current.refreshing = false;
    if (overview.reason?.status === 401 || overview.reason?.status === 403 || updates.reason?.status === 401) {
      lock(current.github
        ? "此 GitHub 会话缺少管理员权限或已失效，请重新登录。"
        : "管理员密钥无效或访问已被撤销，请重新解锁。", "error");
      return;
    }
    if (revision !== current.revision) {
      void refresh(current);
      return;
    }
    if (overview.status === "fulfilled") {
      current.overview = overview.value;
      current.overviewAt = performance.now();
      text(byId("last-refresh"), `概览更新于 ${dateTime.format(Date.now())}`);
    } else if (initial) {
      const message = overview.reason?.status === 404
        ? "管理概览接口还不可用，请检查 Hub 配置。" : errorMessage(overview.reason);
      lock(message, "error");
      return;
    }
    if (updates.status === "fulfilled") current.updates = updates.value;
    const warnings = [];
    if (overview.status === "rejected") warnings.push(`概览刷新失败，正在显示上次取得的数据。 ${errorMessage(overview.reason)}`);
    if (updates.status === "rejected") warnings.push(`中继更新列表刷新失败。 ${errorMessage(updates.reason)}`);
    badge(byId("sync-state"), warnings.length ? "刷新异常" : "自动刷新中", warnings.length ? "warning" : "ok");
    feedback("refresh-status", warnings.join(" "), "warning");
    render(current);
    void directory.refresh(current);
    void refreshTelemetry(current);
    if (initial) {
      feedback("login-status");
      setUnlocked(true);
      byId("overview-heading").focus();
      current.timer = setInterval(() => {
        if (document.hidden) return;
        renderRelays(current);
        void refresh(current);
      }, 5_000);
    }
  }

  async function refreshOperations(current, initial) {
    current.refreshing = true;
    try {
      const health = await request(current, operationsRelayPath);
      if (current !== session) return;
      if (typeof health?.version !== "string" || !Array.isArray(health.relays)
        || !health.relays.every((relay) => typeof relay?.id === "string")) {
        throw new Error("Hub 返回的中继健康格式无效。");
      }
      const rows = document.createDocumentFragment();
      for (const relay of health.relays) {
        const row = document.createElement("tr");
        const state = relayNetworkLabels.get(relay.probe_state)?.[0]
          ?? (relay.online === true ? "在线" : relay.online === false ? "离线" : "状态未知");
        const access = relay.enabled === false ? "已停用"
          : relay.accepting === true ? "可接入" : relay.accepting === false ? "暂停接入" : missing;
        for (const value of [
          relay.id, state, access, percentage(relay.percent),
          `${count(relay.occupied_rooms)} / ${count(relay.effective_room_capacity)}`,
          count(relay.reserved_sessions), mbps(relay.reserved_kbps), relay.version,
        ]) appendText(row, "td", value);
        rows.append(row);
      }
      byId("operations-relays").replaceChildren(rows);
      collapses.get("operations-relays").update();
      byId("operations-table").hidden = !health.relays.length;
      byId("operations-empty").hidden = Boolean(health.relays.length);
      text(byId("operations-version"), `Hub ${health.version} · 更新于 ${dateTime.format(Date.now())}`);
      feedback("refresh-status");
      if (initial) {
        feedback("login-status");
        setUnlocked(true);
        byId("operations-heading").focus();
        current.timer = setInterval(() => {
          if (!document.hidden) void refresh(current);
        }, 5_000);
      }
    } catch (error) {
      if (current !== session) return;
      if (error.status === 401 || error.status === 403) {
        lock("只读运维凭证无效或访问已被撤销。", "error");
      } else if (initial) {
        lock(errorMessage(error), "error");
      } else {
        feedback("refresh-status", `中继健康刷新失败，正在显示上次结果。 ${errorMessage(error)}`, "warning");
      }
    } finally {
      current.refreshing = false;
    }
    if (current === session) void refreshTelemetry(current);
  }

  function showAction(next) {
    action = next;
    dialog.toggleAttribute("data-removal", Boolean(next.removal));
    text(byId("action-title"), next.title);
    text(byId("action-description"), next.description);
    byId("version-picker").hidden = !next.picker;
    byId("relay-editor").hidden = !next.edit;
    byId("policy-editor").hidden = !next.policy;
    feedback("action-error");
    confirmAction.hidden = Boolean(next.picker);
    confirmAction.disabled = false;
    cancelAction.disabled = false;
    confirmAction.className = next.danger ? "danger" : "primary";
    text(confirmAction, next.label);
    if (!dialog.open) dialog.showModal();
    cancelAction.focus();
  }

  function openAction(next) {
    if (session?.role !== "admin" || !session.overview || session.mutating || dialog.open) return false;
    showAction(next);
    return true;
  }

  function versionParts(value) {
    if (typeof value !== "string" || !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(value)) return null;
    return value.split(".").map(Number);
  }

  function compareVersions(left, right) {
    for (let index = 0; index < 3; index++) {
      if (left[index] !== right[index]) return left[index] - right[index];
    }
    return 0;
  }

  function releaseNotes(notes) {
    const section = document.createElement("div");
    section.className = "release-notes";
    const lists = [];
    let list = null;
    for (const line of notes.split(/\r?\n/)) {
      const content = line.trim();
      if (content.startsWith("- ")) {
        if (!list) {
          list = document.createElement("ul");
          lists.push(list);
          section.append(list);
        }
        appendText(list, "li", content.slice(2));
      } else {
        list = null;
        if (content) {
          const heading = /^#{1,6}\s+(.+)$/.exec(content);
          appendText(section, heading ? "h4" : "p", heading ? heading[1] : content);
        }
      }
    }
    for (const [index, items] of lists.entries()) {
      if (items.children.length <= 5) continue;
      items.id = `latest-release-notes-${index + 1}`;
      const toggle = document.createElement("button");
      toggle.type = "button";
      toggle.dataset.listName = `发布说明列表 ${index + 1}`;
      section.insertBefore(toggle, items);
      createListCollapse(items, toggle);
    }
    return section;
  }

  function versionCard(release, installed, pending, latest, current, next) {
    const card = document.createElement("article");
    card.className = latest ? "release latest" : "release";
    const heading = document.createElement("div");
    heading.className = "release-heading";
    appendText(heading, "h3", `${latest ? "最新版 · " : ""}v${release.version}`);
    const button = appendText(heading, "button", "安排更新", latest ? "primary" : "");
    button.type = "button";
    const order = installed ? compareVersions(versionParts(release.version), installed) : 1;
    if (release.version === pending) {
      button.disabled = true;
      text(button, "已排队");
    } else if (order <= 0) {
      button.disabled = true;
      text(button, order === 0 ? "已安装" : "早于已安装版本");
    }
    card.append(heading);
    const published = Date.parse(release.published_at);
    if (Number.isFinite(published)) appendText(card, "p", dateTime.format(published));
    if (latest && release.notes) {
      if (releasePicker.notesVersion !== release.version || releasePicker.notesText !== release.notes) {
        releasePicker.notes = releaseNotes(release.notes);
        releasePicker.notesVersion = release.version;
        releasePicker.notesText = release.notes;
      }
      card.append(releasePicker.notes);
    }
    const notesLink = appendText(card, "a", "发行页面");
    notesLink.href = `https://github.com/Computerization/RCRemote/releases/tag/v${release.version}`;
    notesLink.target = "_blank";
    notesLink.rel = "noopener noreferrer";
    button.addEventListener("click", () => {
      if (current === session && next === action) {
        void mutate(current, next, { version: release.version }, button);
      }
    });
    return card;
  }

  async function openQueue(id) {
    const current = session;
    const node = session?.overview?.relays.find((candidate) => candidate.id === id);
    if (!node?.allow_updates) return;
    const existing = current.updates?.get(id);
    const installed = existing?.installed_version || node.version;
    const pending = queued(existing) ? existing.version : null;
    const next = {
      title: `更新 ${relayName(node)}`,
      description: pending
        ? `已安装 ${installed || "未知"}，已安排安装 ${pending}。节点将在空闲时安装。`
        : `已安装 ${installed || "未知"}。选定版本后，节点将在空闲时安装。`,
      path: relayUpdatePath(id),
      method: "POST",
      picker: true,
      success: `已为 ${relayName(node)} 安排更新。`,
      apply(current, update) {
        if (current.updates && update?.node === id) current.updates.set(id, update);
      },
    };
    if (!openAction(next)) return;
    const latest = byId("latest-release");
    const message = byId("release-message");
    const collapse = collapses.get("latest-release");
    latest.replaceChildren();
    if (releasePicker?.node !== id) {
      releasePicker = { node: id };
      collapse.reset();
    } else {
      collapse.update();
    }
    message.hidden = false;
    text(message, "正在查询正式版本…");
    try {
      const catalog = await request(current, "./relay-versions");
      if (current !== session || next !== action) return;
      if (!Array.isArray(catalog?.versions)) throw new Error("版本列表格式无效。");
      const versions = catalog.versions.filter((release) => versionParts(release.version));
      message.hidden = Boolean(versions.length);
      if (!versions.length) {
        text(message, "暂无可托管更新的正式版本。");
        return;
      }
      const previous = versionParts(installed);
      for (const [index, release] of versions.entries()) {
        latest.append(versionCard(release, previous, pending, index === 0, current, next));
      }
      collapse.update();
    } catch (error) {
      if (current !== session || next !== action) return;
      if (error.status === 401) {
        lock("管理员密钥无效或访问已被撤销，请重新解锁。", "error");
        return;
      }
      latest.replaceChildren();
      collapse.update();
      message.hidden = true;
      feedback("action-error", errorMessage(error), "error");
      const retry = appendText(latest, "button", "重试");
      retry.type = "button";
      retry.addEventListener("click", () => {
        dialog.close();
        void openQueue(id);
      });
    }
  }

  function openRelayEditor(id) {
    const node = session?.overview?.relays.find((candidate) => candidate.id === id);
    if (!node) return;
    const editor = byId("relay-editor");
    const inputs = [...editor.querySelectorAll("input")];
    const displayKeys = new Set(["name_zh", "name_en", "city_en", "sequence", "large_region"]);
    for (const input of inputs) {
      const source = displayKeys.has(input.name) ? node.display : node;
      if (input.type === "checkbox") input.checked = Boolean(source?.[input.name]);
      else input.value = source?.[input.name] ?? "";
    }
    editor.querySelector("details").open = false;
    openAction({
      title: `${relayName(node)} · 节点设置`,
      description: "更新后的容量用于新会话的准入判断。",
      label: "保存设置",
      path: relayPath(id),
      method: "PATCH",
      edit: true,
      success: `已保存 ${relayName(node)} 的设置。`,
      readBody() {
        const values = { display: {} };
        for (const input of inputs) {
          if (input.name === "sequence" && !input.value) continue;
          if (!input.checkValidity() || (input.type === "number" && !Number.isInteger(input.valueAsNumber))) {
            if (input.closest("details")) editor.querySelector("details").open = true;
            input.focus();
            throw new Error(`请检查「${input.labels[0].textContent.trim()}」的值。`);
          }
          const target = displayKeys.has(input.name) ? values.display : values;
          target[input.name] = input.type === "checkbox" ? input.checked
            : input.type === "number" ? input.valueAsNumber : input.value.trim();
        }
        return values;
      },
    });
  }

  function openPolicyEditor() {
    const overview = session?.overview;
    if (!overview) return;
    const panel = byId("policy-editor");
    const inputs = Object.fromEntries([...panel.querySelectorAll("input")].map((input) => [input.name, input]));
    inputs.admission_percent.value = overview.admission_percent;
    inputs.headroom_percent.value = overview.headroom_percent;
    inputs.presets_kbps.value = (overview.presets_kbps || []).map((kbps) => kbps / 1000).join(", ");
    const previousVips = overview.vip_github_users.join(", ");
    inputs.vip_github_users.value = previousVips;
    panel.querySelector("details").open = false;
    openAction({
      title: "编辑组织策略",
      description: "保存后应用于新的带宽申请。",
      label: "保存策略",
      path: "./policy",
      method: "PATCH",
      policy: true,
      success: "已保存组织策略。",
      readBody() {
        const split = (name) => inputs[name].value.split(/[\s,，]+/).filter(Boolean);
        const vipIds = split("vip_github_users");
        const presets = split("presets_kbps");
        const numeric = [inputs.admission_percent, inputs.headroom_percent];
        if (numeric.some((input) => !input.checkValidity())) {
          throw new Error("请填写有效的带宽准入上限和预留余量。");
        }
        if (vipIds.some((id) => !/^[1-9]\d{0,19}$/.test(id))) {
          throw new Error("请输入有效的 VIP GitHub 数字 ID。");
        }
        if (presets.some((rate) => !/^\d+(\.\d{1,3})?$/.test(rate))) {
          throw new Error("请输入有效的 Mbps 码率档位，最多三位小数。");
        }
        return {
          admission_percent: inputs.admission_percent.valueAsNumber,
          headroom_percent: inputs.headroom_percent.valueAsNumber,
          presets_kbps: presets.map((rate) => Math.round(Number(rate) * 1000)),
          ...(previousVips !== inputs.vip_github_users.value ? { vip_github_users: vipIds } : {}),
        };
      },
    });
  }

  function openRelayToggle(id) {
    const node = session?.overview?.relays.find((candidate) => candidate.id === id);
    if (!node) return;
    const label = node.enabled ? "暂停新连接" : "恢复接入";
    openAction({
      title: `${label} · ${relayName(node)}`,
      description: node.enabled ? "当前会话继续运行，暂停期间停止分配新会话。" : "容量充足时，Hub 将继续向此节点分配会话。",
      label,
      path: relayPath(id),
      method: "PATCH",
      body: { enabled: !node.enabled },
      success: `已${label} · ${relayName(node)}`,
    });
  }

  function openRelayRemoval(id) {
    const node = session?.overview?.relays.find((candidate) => candidate.id === id);
    if (!node?.removal_ready) return;
    const name = relayName(node);
    const path = relayRemovalPath(id);
    openAction({
      title: `删除 ${name} · 1/2`,
      description: "删除后，这台节点的 RCRemote 程序、配置、密钥和专属记录将被清理。节点会先等待现有会话结束。",
      label: "继续确认删除",
      path: `${path}/prepare`,
      method: "POST",
      danger: true,
      removal: true,
      advance(result) {
        if (!result?.confirmation) throw new Error("Hub 未返回删除确认，请稍后重试。");
        return {
          title: `永久删除 ${name} · 2/2`,
          description: `确认永久删除 ${name}（${id}）并清空此节点的记录？提交后会停止向该节点分配新会话。`,
          label: "永久删除并清空记录",
          path,
          method: "POST",
          body: { confirmation: result.confirmation },
          danger: true,
          removal: true,
          success: `已安排清理 ${name}。`,
        };
      },
    });
  }

  function openCancellation(id) {
    const update = session?.updates?.get(id);
    if (!queued(update)) return;
    openAction({
      title: "取消中继更新",
      description: `取消节点 ${id} 排队的 ${update.version || missing} 更新？`,
      label: "确认取消",
      danger: true,
      path: relayUpdatePath(id),
      method: "DELETE",
      success: `已取消中继 ${id} 的更新。`,
      apply(current) {
        current.updates?.set(id, { ...update, state: "cancelled", detail: null, updated_at: null });
      },
    });
  }

  function openSessionDisconnect(id) {
    const connection = session?.overview?.sessions?.find((candidate) => candidate.id === id);
    if (!connection) return;
    openAction({
      title: "断开远程会话",
      description: `${connection.controller} → ${connection.host}`,
      label: "确认断开",
      danger: true,
      method: "DELETE",
      path: `./sessions/${encodeURIComponent(id)}`,
      success: "已断开远程会话。",
    });
  }

  function submitAction(event) {
    event.preventDefault();
    const current = session;
    const next = action;
    if (current?.role !== "admin" || !next || current.mutating || next.picker) return;
    try {
      void mutate(current, next, next.readBody?.() ?? next.body, confirmAction);
    } catch (error) {
      feedback("action-error", errorMessage(error), "error");
    }
  }

  async function mutate(current, next, body, button) {
    if (current.role !== "admin" || current.mutating) return;
    current.mutating = true;
    current.revision++;
    const initialLabel = button.textContent;
    button.disabled = true;
    cancelAction.disabled = true;
    text(button, "正在提交…");
    feedback("action-error");
    const successStatus = next.successStatus
      ?? (next.refreshDirectory ? "directory-operation-status" : "operation-status");
    feedback(successStatus);
    try {
      const result = await request(current, next.path, {
        method: next.method,
        body,
      });
      if (current !== session) return;
      if (next.advance) {
        showAction(next.advance(result));
        return;
      }
      next.apply?.(current, result);
      dialog.close();
      render(current);
      feedback(successStatus, next.success);
    } catch (error) {
      if (current !== session) return;
      if (error.status === 401) {
        lock("管理员密钥无效或访问已被撤销，请重新解锁。", "error");
        return;
      }
      feedback("action-error", errorMessage(error), "error");
      button.disabled = false;
      cancelAction.disabled = false;
      text(button, initialLabel);
      button.focus();
    } finally {
      if (current === session) {
        current.mutating = false;
        if (next.refreshDirectory) void directory.refresh(current, true);
        void refresh(current);
      }
    }
  }

  const directory = createDirectory({
    getSession: () => session,
    request,
    openAction,
    onUnauthorized: () => lock("管理员密钥无效或访问已被撤销，请重新解锁。", "error"),
    makeView, text, badge, count, timestamp, errorMessage,
  });

  const githubLogin = bindGithubLogin(byId, () => !session,
    (token) => startSession(token, "admin", true), feedback);

  byId("unlock-form").addEventListener("submit", (event) => {
    event.preventDefault();
    if (session) return;
    const token = key.value.trim();
    key.value = "";
    const role = /^rcr-ops-[\da-fA-F]{32}$/.test(token) ? "operations"
      : /^[\da-f]{32}$/i.test(token) ? "admin" : null;
    if (!role) {
      key.setAttribute("aria-invalid", "true");
      feedback("login-status", "请输入管理员密钥或带 rcr-ops- 前缀的只读运维凭证。", "error");
      key.focus();
      return;
    }
    githubLogin.cancel();
    startSession(token, role);
  });

  function startSession(token, role, github = false) {
    key.removeAttribute("aria-invalid");
    key.value = "";
    key.disabled = true;
    unlock.disabled = true;
    byId("github-start").disabled = true;
    feedback("login-status", github ? "正在验证 GitHub 管理员权限…" : "正在验证密钥并读取 Hub 状态…");
    session = {
      token,
      role,
      github,
      controller: new AbortController(),
      revision: 0,
      overview: null,
      updates: null,
      telemetryHours: 24,
    };
    void refresh(session, true);
  }
  key.addEventListener("input", () => key.removeAttribute("aria-invalid"));
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden && session && (session.overview || session.role === "operations")) void refresh(session);
  });
  byId("refresh").addEventListener("click", () => {
    if (session && !session.refreshing && !session.mutating) {
      if (session.role === "admin") {
        void directory.refresh(session, true);
        badge(byId("sync-state"), "正在刷新");
      }
      void refreshTelemetry(session, true);
      void refresh(session);
    }
  });
  byId("lock").addEventListener("click", async () => {
    const token = session?.github ? session.token : "";
    const message = "控制台已锁定。";
    lock(message);
    if (!token) return;
    try {
      const response = await fetch("/api/v1/admin/logout", {
        method: "POST", headers: { Authorization: `Bearer ${token}` },
        cache: "no-store", credentials: "omit", redirect: "error", keepalive: true,
      });
      if (!response.ok && response.status !== 401) throw new Error();
    } catch {
      if (!session && byId("login-status").textContent === message) {
        feedback("login-status", "控制台已锁定。Hub 未确认撤销 GitHub 会话。", "warning");
      }
    }
  });
  byId("edit-policy").addEventListener("click", openPolicyEditor);
  byId("telemetry-toggle").addEventListener("click", () => openTelemetryAction());
  byId("telemetry-clear").addEventListener("click", () => openTelemetryAction(true));
  byId("codec-refresh").addEventListener("click", () => refreshCodecDiagnostics());
  byId("device-log-older").addEventListener("click", () => {
    void refreshCodecDiagnostics(byId("device-log-older").dataset.before);
  });
  byId("device-log-latest").addEventListener("click", () => refreshCodecDiagnostics());
  byId("codec-device").addEventListener("keydown", (event) => {
    if (event.key === "Enter") void refreshCodecDiagnostics();
  });
  byId("telemetry-hours").addEventListener("change", (event) => {
    const hours = Number(event.target.value);
    if (!session || !telemetryHours.has(hours) || session.telemetryHours === hours) return;
    session.telemetryHours = hours;
    session.telemetry = null;
    session.telemetryRequest = null;
    renderTelemetry(null);
    feedback("telemetry-feedback", "正在读取所选时间范围的诊断数据…");
    void refreshTelemetry(session, true);
  });
  for (const field of telemetryGroups.keys()) {
    byId(`telemetry-${field}`).addEventListener("change", () => renderTelemetry(session?.telemetry));
  }
  byId("telemetry-metric").addEventListener("change", () => renderTelemetry(session?.telemetry));
  window.addEventListener("pagehide", () => lock("", "", false));
  byId("action-form").addEventListener("submit", submitAction);
  cancelAction.addEventListener("click", () => dialog.close());
  dialog.addEventListener("cancel", (event) => {
    if (session?.mutating) event.preventDefault();
  });
  dialog.addEventListener("close", () => {
    if (!dialog.open) action = null;
  });
  unlock.disabled = false;
})();
