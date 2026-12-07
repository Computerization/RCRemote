(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const key = byId("admin-key");
  const unlock = byId("unlock");
  const dialog = byId("action-dialog");
  const versionInput = byId("target-version");
  const confirmAction = byId("confirm-action");
  const cancelAction = byId("cancel-action");
  const relayCards = new Map();
  const deviceRows = new Map();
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
  const errorMessage = (error) => error instanceof Error ? error.message : "请求失败，请重试。";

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
    return view;
  }

  function paintRelay({ fields }, node, admission, updates) {
    text(fields.name, node.id);
    text(fields.location, [...new Set([node.city, node.region, node.country].filter(Boolean))].join(" · "));
    text(fields.address, node.address);
    if (!node.enabled) badge(fields.availability, "已停用");
    else if (!node.online) badge(fields.availability, "离线", "error");
    else if (!node.accepting) badge(fields.availability, "暂停接入", "warning");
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
    } else {
      badge(fields["update-state"], updates ? "暂无任务" : "状态未取得");
    }
    const installed = update?.installed_version || node.version || missing;
    const running = node.version && node.version !== installed ? ` · 健康探测版本 ${node.version}` : "";
    const target = update ? ` · 目标 ${update.version || missing}` : "";
    text(fields.versions, `已安装 ${installed}${running}${target}`);
    fields["update-at"].hidden = !update?.updated_at;
    text(fields["update-at"], `任务更新于 ${timestamp(update?.updated_at)}`);
    fields["update-detail"].hidden = !update?.detail;
    text(fields["update-detail"], update?.detail);
    fields.queue.hidden = !node.allow_updates;
    text(fields.queue, queued(update) ? "重新排队" : "排队更新");
    fields.cancel.hidden = !queued(update);
    fields.actions.hidden = fields.queue.hidden && fields.cancel.hidden;
  }

  function newDevice(device) {
    const view = makeView("device-template");
    view.fields.revoke.addEventListener("click", () => openRevocation(device.id));
    return view;
  }

  function paintDevice({ fields }, device, owner, vips) {
    const account = String(device.account ?? "");
    const tier = account === owner ? "所有者" : vips.has(account) ? "VIP" : "普通成员";
    text(fields.name, device.name || "未命名设备");
    text(fields.id, device.id);
    text(fields.account, device.login ? `@${device.login} · ${tier}` : tier);
    text(fields["account-id"], account ? `GitHub ID ${account}` : missing);
    fields.online.hidden = typeof device.online !== "boolean";
    badge(fields.online, device.online ? "在线" : "离线", device.online ? "ok" : "");
    text(fields.expiration, `授权到期 ${timestamp(device.expires_at)}`);
  }

  function appendText(parent, tag, value, className = "") {
    const item = document.createElement(tag);
    if (className) item.className = className;
    text(item, value);
    parent.append(item);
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
    const { relays, devices, owner_github_user: owner, vip_github_users: vips } = overview;
    const online = relays.filter((node) => node.enabled && node.online);
    text(byId("hub-version"), overview.version);
    text(byId("summary-relays"), `${count(online.filter((node) => node.accepting).length)} / ${count(online.length)}`);
    text(byId("summary-reserved"), mbps(relays.reduce((sum, node) => sum + node.reserved_kbps, 0)));
    text(byId("summary-updates"), updates ? count(relays.filter((node) => queued(updates.get(node.id))).length) : missing);
    text(byId("summary-devices"), count(devices.length));
    text(byId("admission-policy"), `带宽准入上限 ${percentage(overview.admission_percent)} · 预留余量 ${percentage(overview.headroom_percent)}`);
    text(byId("member-max"), mbps(overview.member_max_kbps));
    text(byId("vip-max"), mbps(overview.vip_max_kbps));
    text(byId("owner"), owner ? `GitHub ID ${owner}` : "未配置");
    const ids = document.createDocumentFragment();
    for (const id of vips) appendText(ids, "li", id, "mono");
    byId("vip-users").replaceChildren(ids);
    byId("vip-empty").hidden = Boolean(vips.length);

    const vipIds = new Set(vips);
    renderRows(byId("relay-list"), relayCards, relays, newRelay,
      (view, node) => paintRelay(view, node, overview.admission_percent, updates));
    renderRows(byId("device-list"), deviceRows, devices, newDevice,
      (view, device) => paintDevice(view, device, owner, vipIds));
    byId("relay-empty").hidden = Boolean(relays.length);
    byId("device-list").hidden = !devices.length;
    byId("device-empty").hidden = Boolean(devices.length);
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
    key.value = "";
    key.removeAttribute("aria-invalid");
    key.disabled = false;
    unlock.disabled = false;
    versionInput.value = "";
    relayCards.clear();
    deviceRows.clear();
    for (const id of ["relay-list", "device-list", "vip-users", "audit-body"]) byId(id).replaceChildren();
    for (const id of [
      "hub-version", "summary-relays", "summary-reserved", "summary-updates", "summary-devices",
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

  function openAction(next) {
    if (!session?.overview || session.mutating || dialog.open) return;
    action = next;
    text(byId("action-title"), next.title);
    text(byId("action-description"), next.description);
    byId("version-field").hidden = !next.queue;
    versionInput.value = "";
    versionInput.disabled = false;
    versionInput.removeAttribute("aria-invalid");
    feedback("action-error");
    confirmAction.disabled = false;
    cancelAction.disabled = false;
    confirmAction.className = next.queue ? "primary" : "danger";
    text(confirmAction, next.label);
    dialog.showModal();
    (next.queue ? versionInput : cancelAction).focus();
  }

  function openQueue(id) {
    const node = session?.overview?.relays.find((candidate) => candidate.id === id);
    if (!node?.allow_updates) return;
    openAction({
      title: "排队更新中继",
      description: `节点 ${id}。提交后，此节点已有的更新任务会被替换。`,
      label: "排队更新",
      path: relayUpdatePath(id),
      method: "POST",
      queue: true,
      success: `已为中继 ${id} 排队更新。`,
      apply(current, update) {
        if (current.updates && update?.node === id) current.updates.set(id, update);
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
      path: relayUpdatePath(id),
      method: "DELETE",
      success: `已取消中继 ${id} 的更新。`,
      apply(current) {
        current.updates.set(id, { ...update, state: "cancelled", detail: null, updated_at: null });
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
      path: `./devices/${encodeURIComponent(id)}`,
      method: "DELETE",
      success: `已撤销「${name}」的设备授权。`,
      apply(current) {
        current.overview.devices = current.overview.devices.filter((candidate) => candidate.id !== id);
      },
    });
  }

  async function submitAction(event) {
    event.preventDefault();
    const current = session;
    const next = action;
    if (!current || !next || current.mutating) return;
    const version = versionInput.value.trim();
    if (next.queue && !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(version)) {
      feedback("action-error", "请输入三段正式版本号，例如 1.8.4。", "error");
      versionInput.setAttribute("aria-invalid", "true");
      versionInput.focus();
      return;
    }
    current.mutating = true;
    current.revision++;
    confirmAction.disabled = true;
    cancelAction.disabled = true;
    versionInput.disabled = true;
    text(confirmAction, "正在提交…");
    feedback("action-error");
    feedback("operation-status");
    try {
      const result = await request(current, next.path, {
        method: next.method,
        body: next.queue ? { version } : undefined,
      });
      if (current !== session) return;
      next.apply(current, result);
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
      confirmAction.disabled = false;
      cancelAction.disabled = false;
      versionInput.disabled = false;
      text(confirmAction, next.label);
      confirmAction.focus();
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
  versionInput.addEventListener("input", () => versionInput.removeAttribute("aria-invalid"));
  byId("refresh").addEventListener("click", () => {
    if (session && !session.refreshing && !session.mutating) {
      badge(byId("sync-state"), "正在刷新");
      void refresh(session);
    }
  });
  byId("lock").addEventListener("click", () => lock("控制台已锁定。"));
  window.addEventListener("pagehide", () => lock("", "", false));
  byId("action-form").addEventListener("submit", submitAction);
  cancelAction.addEventListener("click", () => dialog.close());
  dialog.addEventListener("cancel", (event) => {
    if (session?.mutating) event.preventDefault();
  });
  dialog.addEventListener("close", () => {
    action = null;
    versionInput.value = "";
  });
  unlock.disabled = false;
})();
