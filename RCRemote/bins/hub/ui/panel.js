(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const key = byId("admin-key");
  const unlock = byId("unlock");
  const dialog = byId("action-dialog");
  const confirmAction = byId("confirm-action");
  const cancelAction = byId("cancel-action");
  const relayCards = new Map();
  const deviceRows = new Map();
  const sessionRows = new Map();
  const number = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 3 });
  const dateTime = new Intl.DateTimeFormat("zh-CN", { dateStyle: "medium", timeStyle: "medium" });
  const missing = "—";
  let session = null;
  let action = null;

  const updateStates = new Map([
    ["queued", ["已排队", "warning"]],
    ["waiting_for_idle", ["等待节点空闲", "warning"]],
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
    ["relay_config_updated", "修改中继设置"],
    ["relay_policy_updated", "修改组织策略"],
  ]);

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
  const timestamp = (seconds) => Number.isFinite(seconds) && seconds > 0
    ? dateTime.format(seconds * 1000) : missing;
  const queued = (update) => update?.state === "queued" || update?.state === "waiting_for_idle";
  const relayUpdatePath = (id) => `./relay-updates/${encodeURIComponent(id)}`;
  const relayPath = (id) => `./relays/${encodeURIComponent(id)}`;
  const relayRemovalPath = (id) => `${relayPath(id)}/removal`;
  const devicePath = (id) => `./devices/${encodeURIComponent(id)}`;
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
    const overview = await request(current, "./overview");
    if (!overview || !Array.isArray(overview.relays) || !Array.isArray(overview.devices)
      || !Array.isArray(overview.audit) || !Array.isArray(overview.vip_github_users)) {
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
    for (const row of rows) {
      retained.add(row.id);
      let view = views.get(row.id);
      if (!view) {
        view = create(row);
        views.set(row.id, view);
        container.append(view.root);
      }
      paint(view, row);
    }
    for (const [id, view] of views) {
      if (!retained.has(id)) {
        view.root.remove();
        views.delete(id);
      }
    }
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

  function paintRelay({ fields }, node, admission, updates) {
    text(fields.name, relayName(node));
    text(fields.location, /^[A-Z]{2}$/.test(node.country) ? countryNames.of(node.country) : node.region);
    text(fields.id, node.id);
    text(fields.address, node.address);
    const retiring = node.removal_state === "queued" || node.removal_state === "cleaning";
    if (retiring) badge(fields.availability, "正在退出服务", "warning");
    else if (node.removal_state === "failed") badge(fields.availability, "清理失败", "error");
    else if (!node.enabled) badge(fields.availability, "暂停接入", "warning");
    else if (!node.online) badge(fields.availability, "离线", "error");
    else if (!node.accepting) badge(fields.availability, "容量已满", "warning");
    else badge(fields.availability, "可接入", "ok");

    const percent = Math.max(0, Math.min(100, node.percent));
    fields.meter.value = percent;
    const meterTone = !node.enabled || !node.online ? "inactive"
      : percent >= admission ? "error" : percent >= admission * 0.75 ? "warning" : "";
    fields.meter.className = meterTone;
    text(fields.percent, percentage(percent));
    text(fields.capacity, `${count(node.ingress_mbps)} / ${count(node.egress_mbps)} Mbps`);
    text(fields.reserved, `${count(node.reserved_kbps / 1000)} / ${mbps(node.admission_limit_kbps)}`);
    text(fields.available, mbps(Math.max(0, node.admission_limit_kbps - node.reserved_kbps)));
    text(fields.rooms, `${count(node.occupied_rooms)} / ${count(node.effective_room_capacity)}`);
    text(fields.traffic, `${count(node.node_active)} / ${count(node.node_waiting)}`);
    text(fields.sessions, count(node.reserved_sessions));

    const update = updates?.get(node.id);
    if (update) {
      badge(fields["update-state"], ...(updateStates.get(update.state) || [update.state]));
    } else if (!node.allow_updates) {
      badge(fields["update-state"], "远程更新未启用");
    } else if (!updates) badge(fields["update-state"], "更新状态未知", "warning");
    fields["update-state"].hidden = !update && node.allow_updates && Boolean(updates);
    const installed = update?.installed_version || node.version || missing;
    const target = queued(update) ? ` → ${update.version}` : "";
    text(fields.versions, `已安装 ${installed}${target}`);
    fields["update-at"].hidden = !update?.updated_at;
    text(fields["update-at"], `任务更新于 ${timestamp(update?.updated_at)}`);
    fields["update-detail"].hidden = !update?.detail;
    text(fields["update-detail"], update?.detail);
    fields["update-details"].hidden = !update?.updated_at && !update?.detail;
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

  function newDevice(device) {
    const view = makeView("device-template");
    view.fields.revoke.addEventListener("click", () => openRevocation(device.id));
    view.fields.disconnect.addEventListener("click", () => openDeviceDisconnect(device.id));
    return view;
  }

  function paintDevice({ fields }, device, owner, vips, sessions) {
    const account = String(device.account ?? "");
    const tier = account === owner ? "所有者" : vips.has(account) ? "VIP" : "普通成员";
    text(fields.name, device.name || "未命名设备");
    text(fields.id, device.id);
    text(fields.account, device.login ? `@${device.login} · ${tier}` : tier);
    text(fields["account-id"], account ? `GitHub ID ${account}` : missing);
    fields.online.hidden = typeof device.online !== "boolean";
    badge(fields.online, device.online ? "在线" : "离线", device.online ? "ok" : "");
    text(fields.expiration, `授权到期 ${timestamp(device.expires_at)}`);
    fields.version.hidden = !device.version;
    text(fields.version, `v${device.version} · 协议 ${device.protocol} · ${device.can_host ? "可被控" : "仅主控"}`);
    fields["session-count"].hidden = !sessions;
    text(fields["session-count"], `${count(sessions)} 个会话`);
    fields.disconnect.hidden = !sessions;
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

  function renderDevices(overview, sessions) {
    const query = byId("device-search").value.trim().toLowerCase();
    const status = byId("device-status").value;
    const devices = overview.devices.filter((device) =>
      (status === "all" || Boolean(device.online) === (status === "online"))
      && [device.name, device.login, device.id].some((value) => String(value || "").toLowerCase().includes(query)));
    const deviceCounts = new Map();
    for (const connection of sessions) {
      for (const id of [connection.controller_id, connection.host_id]) {
        deviceCounts.set(id, (deviceCounts.get(id) || 0) + 1);
      }
    }
    const vips = new Set(overview.vip_github_users);
    renderRows(byId("device-list"), deviceRows, devices, newDevice, (view, device) =>
      paintDevice(view, device, overview.owner_github_user, vips, deviceCounts.get(device.id) || 0));
    byId("device-list").hidden = !devices.length;
    byId("device-empty").hidden = Boolean(devices.length);
    text(byId("device-empty"), overview.devices.length ? "没有符合条件的设备。" : "暂无有效的设备授权。");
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
    byId("audit-scroll").hidden = !audit.length;
    byId("audit-empty").hidden = Boolean(audit.length);
  }

  function render(current) {
    const { overview, updates } = current;
    const { relays, devices, sessions = [], owner_github_user: owner, vip_github_users: vips } = overview;
    const online = relays.filter((node) => node.enabled && node.online);
    text(byId("hub-version"), overview.version);
    text(byId("summary-relays"), `${count(online.filter((node) => node.accepting).length)} / ${count(online.length)}`);
    text(byId("summary-reserved"), mbps(relays.reduce((sum, node) => sum + node.reserved_kbps, 0)));
    text(byId("summary-sessions"), count(sessions.filter((connection) => connection.state === "active").length));
    text(byId("summary-devices"), count(devices.length));
    text(byId("admission-policy"), `带宽准入上限 ${percentage(overview.admission_percent)} · 预留余量 ${percentage(overview.headroom_percent)}`);
    text(byId("member-max"), mbps(overview.member_max_kbps));
    text(byId("vip-max"), mbps(overview.vip_max_kbps));
    text(byId("owner"), owner ? `GitHub ID ${owner}` : "未配置");
    const ids = document.createDocumentFragment();
    for (const id of vips) appendText(ids, "li", id, "mono");
    byId("vip-users").replaceChildren(ids);
    byId("vip-empty").hidden = Boolean(vips.length);

    renderRows(byId("relay-list"), relayCards, relays, newRelay,
      (view, node) => paintRelay(view, node, overview.admission_percent, updates));
    renderRows(byId("session-list"), sessionRows, sessions, newSession,
      (view, connection) => paintSession(view, connection, relays));
    byId("session-list").hidden = !sessions.length;
    byId("session-empty").hidden = Boolean(sessions.length);
    renderDevices(overview, sessions);
    byId("relay-empty").hidden = Boolean(relays.length);
    const auditKey = JSON.stringify(overview.audit);
    if (current.auditKey !== auditKey) {
      current.auditKey = auditKey;
      renderAudit(overview.audit);
    }
  }

  function setUnlocked(isUnlocked) {
    byId("login").hidden = isUnlocked;
    byId("dashboard").hidden = !isUnlocked;
    byId("navigation").hidden = !isUnlocked;
    byId("toolbar").hidden = !isUnlocked;
  }

  function lock(message = "", tone = "", focus = true) {
    if (session) {
      session.token = "";
      session.controller.abort();
      clearInterval(session.timer);
      session = null;
    }
    if (dialog.open) dialog.close();
    action = null;
    byId("action-form").reset();
    key.value = "";
    key.removeAttribute("aria-invalid");
    key.disabled = false;
    unlock.disabled = false;
    byId("device-search").value = "";
    byId("device-status").value = "all";
    relayCards.clear();
    deviceRows.clear();
    sessionRows.clear();
    for (const id of ["relay-list", "session-list", "device-list", "vip-users", "audit-body", "latest-release", "older-release-list"]) {
      byId(id).replaceChildren();
    }
    for (const id of [
      "hub-version", "summary-relays", "summary-reserved", "summary-sessions", "summary-devices",
      "member-max", "vip-max", "owner", "admission-policy", "last-refresh", "sync-state",
      "action-title", "action-description",
    ]) byId(id).textContent = "";
    for (const id of ["operation-status", "refresh-status", "action-error"]) feedback(id);
    setUnlocked(false);
    feedback("login-status", message, tone);
    if (focus) key.focus();
  }

  async function refresh(current, initial = false) {
    if (current !== session || current.refreshing || current.mutating) return;
    current.refreshing = true;
    const revision = current.revision;
    const [overview, updates] = await Promise.allSettled([getOverview(current), getUpdates(current)]);
    if (current !== session) return;
    current.refreshing = false;
    if (overview.reason?.status === 401 || overview.reason?.status === 403 || updates.reason?.status === 401) {
      lock("管理员密钥无效或访问已被撤销，请重新解锁。", "error");
      return;
    }
    if (revision !== current.revision) {
      void refresh(current);
      return;
    }
    if (overview.status === "fulfilled") {
      current.overview = overview.value;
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
    if (initial) {
      feedback("login-status");
      setUnlocked(true);
      byId("overview-heading").focus();
      current.timer = setInterval(() => void refresh(current), 12_000);
    }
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
    if (!session?.overview || session.mutating || dialog.open) return false;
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

  function appendNotes(card, notes) {
    if (!notes) return;
    const section = document.createElement("div");
    section.className = "release-notes";
    let list = null;
    for (const line of notes.split(/\r?\n/)) {
      const content = line.trim();
      if (content.startsWith("- ")) {
        if (!list) {
          list = document.createElement("ul");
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
    card.append(section);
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
    if (latest) appendNotes(card, release.notes);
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
    const older = byId("older-releases");
    latest.replaceChildren();
    older.open = false;
    older.hidden = true;
    byId("older-release-list").replaceChildren();
    appendText(latest, "p", "正在查询正式版本…").role = "status";
    try {
      const catalog = await request(current, "./relay-versions");
      if (current !== session || next !== action) return;
      if (!Array.isArray(catalog?.versions)) throw new Error("版本列表格式无效。");
      const versions = catalog.versions.filter((release) => versionParts(release.version));
      latest.replaceChildren();
      if (!versions.length) {
        appendText(latest, "p", "暂无可托管更新的正式版本。");
        return;
      }
      const previous = versionParts(installed);
      latest.append(versionCard(versions[0], previous, pending, true, current, next));
      older.hidden = versions.length === 1;
      text(byId("older-summary"), `其他版本 · ${versions.length - 1}`);
      for (const release of versions.slice(1)) {
        byId("older-release-list").append(versionCard(release, previous, pending, false, current, next));
      }
    } catch (error) {
      if (current !== session || next !== action) return;
      if (error.status === 401) {
        lock("管理员密钥无效或访问已被撤销，请重新解锁。", "error");
        return;
      }
      latest.replaceChildren();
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
    inputs.vip_github_users.value = overview.vip_github_users.join(", ");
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
          vip_github_users: vipIds,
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

  function openRevocation(id) {
    const device = session?.overview?.devices.find((candidate) => candidate.id === id);
    if (!device) return;
    const name = device.name || "未命名设备";
    openAction({
      title: "撤销设备授权",
      description: `撤销「${name}」（${id}）的授权？该设备需要重新登录组织才能建立远程连接。`,
      label: "确认撤销",
      danger: true,
      path: devicePath(id),
      method: "DELETE",
      success: `已撤销「${name}」的设备授权。`,
      apply(current) {
        current.overview.devices = current.overview.devices.filter((candidate) => candidate.id !== id);
      },
    });
  }

  function openDeviceDisconnect(id) {
    const device = session?.overview?.devices.find((candidate) => candidate.id === id);
    if (!device) return;
    const name = device.name || "未命名设备";
    openAction({
      title: `断开 ${name} 的会话`,
      description: "该设备当前的远程会话将结束，设备授权保留。",
      label: "确认断开",
      danger: true,
      method: "POST",
      path: `${devicePath(id)}/disconnect`,
      success: `已断开 ${name} 的会话。`,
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
    if (!current || !next || current.mutating || next.picker) return;
    try {
      void mutate(current, next, next.readBody?.() ?? next.body, confirmAction);
    } catch (error) {
      feedback("action-error", errorMessage(error), "error");
    }
  }

  async function mutate(current, next, body, button) {
    if (current.mutating) return;
    current.mutating = true;
    current.revision++;
    const initialLabel = button.textContent;
    button.disabled = true;
    cancelAction.disabled = true;
    text(button, "正在提交…");
    feedback("action-error");
    feedback("operation-status");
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
      feedback("operation-status", next.success);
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
        void refresh(current);
      }
    }
  }

  byId("unlock-form").addEventListener("submit", (event) => {
    event.preventDefault();
    if (session) return;
    const token = key.value.trim();
    key.value = "";
    if (!/^[\da-f]{32}$/i.test(token)) {
      key.setAttribute("aria-invalid", "true");
      feedback("login-status", "请输入 32 位十六进制管理员密钥。", "error");
      key.focus();
      return;
    }
    key.removeAttribute("aria-invalid");
    key.disabled = true;
    unlock.disabled = true;
    feedback("login-status", "正在验证密钥并读取 Hub 状态…");
    session = {
      token,
      controller: new AbortController(),
      revision: 0,
      overview: null,
      updates: null,
    };
    void refresh(session, true);
  });
  key.addEventListener("input", () => key.removeAttribute("aria-invalid"));
  for (const id of ["device-search", "device-status"]) {
    byId(id).addEventListener("input", () => {
      if (session?.overview) renderDevices(session.overview, session.overview.sessions || []);
    });
  }
  byId("refresh").addEventListener("click", () => {
    if (session && !session.refreshing && !session.mutating) {
      badge(byId("sync-state"), "正在刷新");
      void refresh(session);
    }
  });
  byId("lock").addEventListener("click", () => lock("控制台已锁定。"));
  byId("edit-policy").addEventListener("click", openPolicyEditor);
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
