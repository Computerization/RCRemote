import { createListCollapse } from "./list-collapse.js";

const roles = { owner: "所有者", vip: "VIP", member: "普通成员" };
const refreshInterval = 15_000;

export function createDirectory({ getSession, request, openAction, onUnauthorized, makeView, text, badge, count, timestamp, errorMessage }) {
  const el = (id) => document.getElementById(id);
  const tabs = { users: el("users-tab"), devices: el("devices-tab") };
  const list = el("directory-list");
  const collapse = createListCollapse(list, el("directory-list-collapse"));
  const search = el("directory-search");
  const status = el("directory-status");
  const role = el("directory-role");
  const access = el("directory-access");
  const limit = el("directory-limit");
  const pageInput = el("directory-page");
  const prev = el("directory-prev");
  const next = el("directory-next");
  const first = el("directory-first");
  const last = el("directory-last");
  const reload = el("directory-refresh");
  const sync = el("directory-sync");
  const filterInputs = [search, status, role, access];
  const rows = new Map();
  let kind = "users";
  let page = 1;
  let pages = 1;
  let scope = null;
  let applied;
  let inFlight;
  let queued = false;
  let lastRequestAt = -Infinity;
  let sessionsSnapshot;
  let sessionCounts = new Map();
  let revision = 0;

  function updateControls() {
    const users = kind === "users";
    for (const [name, tab] of Object.entries(tabs)) {
      tab.setAttribute("aria-selected", String(name === kind));
      tab.tabIndex = name === kind ? 0 : -1;
    }
    el("directory-content").setAttribute("aria-labelledby", tabs[kind].id);
    search.setAttribute("aria-label", users ? "搜索组织用户" : "搜索组织设备");
    search.placeholder = users ? "搜索 GitHub 用户名或 ID" : "搜索设备名、设备 ID 或 GitHub 用户";
    el("directory-kind").textContent = users ? "用户" : "设备";
    el("directory-detail").textContent = users ? "角色与权限" : "所属用户";
    list.setAttribute("aria-label", users ? "组织用户" : "组织设备");
    status.setAttribute("aria-label", users ? "在线状态" : "设备状态");
    status.options[0].textContent = users ? "全部在线状态" : "全部设备状态";
    status.querySelector('[value="expired"]').hidden = users;
    access.hidden = !users;
    el("directory-scope").hidden = users || !scope;
    el("directory-scope-label").textContent = scope ? `所属用户 ${scope.name}` : "";
    el("directory-reset").hidden = !filterInputs.some((input) => input.value)
      && !Object.values(applied ?? {}).some(Boolean);
    const draft = readFilters();
    el("directory-apply").disabled = Object.keys(draft).every((key) => draft[key] === applied[key]);
  }

  function showMessage(message) {
    const target = el("directory-status-message");
    target.hidden = !message;
    text(target, message);
  }

  function clearRows(resetPager = true) {
    rows.clear();
    list.replaceChildren();
    collapse.reset();
    el("directory-header").hidden = true;
    if (resetPager) el("directory-pager").hidden = true;
  }

  function readFilters() {
    return { q: search.value.trim(), status: status.value, role: role.value, access: access.value };
  }

  function changeQuery({ resetPage = true } = {}) {
    revision++;
    if (resetPage) {
      page = pages = 1;
      pageInput.value = "1";
    }
    updateControls();
    clearRows(resetPage);
    first.disabled = prev.disabled = next.disabled = last.disabled = true;
    pageInput.disabled = true;
    el("directory-error").hidden = true;
    sync.textContent = "";
    showMessage("正在加载…");
    void refresh(getSession(), true);
  }

  function applyFilters() {
    const filters = readFilters();
    if (Object.keys(filters).every((key) => filters[key] === applied[key])) return;
    applied = filters;
    changeQuery();
  }

  function select(name, account = null, selectedRole = "") {
    if (name === kind && !account && !selectedRole && !scope) return;
    kind = name;
    scope = account;
    search.value = status.value = access.value = "";
    role.value = selectedRole;
    applied = readFilters();
    changeQuery();
  }

  function button(container, label, handler, danger = false) {
    const control = document.createElement("button");
    control.type = "button";
    control.textContent = label;
    if (danger) control.className = "danger-text";
    control.addEventListener("click", handler);
    container.append(control);
    return control;
  }

  function makeRow(item) {
    const view = makeView("directory-template");
    view.item = item;
    const { fields } = view;
    fields.manage.addEventListener("click", () => {
      const expanded = fields.more.hidden;
      fields.more.hidden = !expanded;
      fields.manage.setAttribute("aria-expanded", String(expanded));
      fields.manage.textContent = expanded ? "收起" : "管理";
    });
    if (kind === "users") {
      fields.devices.hidden = false;
      fields.devices.addEventListener("click", () => {
        const account = view.item;
        select("devices", { id: account.github_id, name: userName(account) });
        tabs.devices.focus();
      });
      view.role = button(fields.actions, "设为 VIP", () => changeRole(view.item));
      view.access = button(fields.actions, "停用用户", () => changeAccess(view.item), true);
    } else {
      view.disconnect = button(fields.actions, "断开会话", () => deviceAction(view.item, false));
      button(fields.actions, "撤销授权", () => deviceAction(view.item, true), true);
    }
    return view;
  }

  function userName(user) {
    return user.login ? `@${user.login}` : `GitHub ID ${user.github_id}`;
  }

  function deviceAction(device, revoke) {
    const name = device.name || "未命名设备";
    const path = `./devices/${encodeURIComponent(device.id)}`;
    openAction(revoke ? {
      title: "撤销设备授权",
      description: `撤销「${name}」（${device.id}）的授权？该设备需要重新登录组织才能建立远程连接。`,
      label: "确认撤销",
      danger: true,
      method: "DELETE",
      path,
      refreshDirectory: true,
      success: `已撤销「${name}」的设备授权。`,
    } : {
      title: `断开 ${name} 的会话`,
      description: "该设备当前的远程会话将结束，设备授权会保留。",
      label: "确认断开",
      danger: true,
      method: "POST",
      path: `${path}/disconnect`,
      refreshDirectory: true,
      success: `已断开 ${name} 的会话。`,
    });
  }

  function changeRole(user) {
    const isVip = user.role === "vip";
    const label = isVip ? "设为普通成员" : "设为 VIP";
    openAction({
      title: `${label} · ${userName(user)}`,
      description: "之后的带宽申请将使用新角色的权限。",
      label,
      method: "PATCH",
      path: `./users/${encodeURIComponent(user.github_id)}`,
      body: { role: isVip ? "member" : "vip" },
      refreshDirectory: true,
      success: `已将 ${userName(user)} ${label}。`,
    });
  }

  function changeAccess(user) {
    const suspended = user.status !== "suspended";
    const label = suspended ? "停用用户" : "恢复访问";
    openAction({
      title: `${label} · ${userName(user)}`,
      description: suspended
        ? "该用户将失去组织访问权限，当前组织会话也会结束。"
        : "该用户可使用仍有效的设备授权重新接入组织。",
      label,
      danger: suspended,
      method: "PATCH",
      path: `./users/${encodeURIComponent(user.github_id)}`,
      body: { status: suspended ? "suspended" : "active" },
      refreshDirectory: true,
      success: suspended ? `已停用 ${userName(user)}。` : `已恢复 ${userName(user)} 的访问。`,
    });
  }

  function facts(container, values) {
    for (const [index, value] of values.entries()) {
      if (!container.children[index]) container.append(document.createElement("p"));
      text(container.children[index], value);
    }
    while (container.children.length > values.length) container.lastElementChild.remove();
  }

  function paintDeviceSessions(view) {
    const sessions = sessionCounts.get(view.item.id);
    const active = sessions?.active ?? 0;
    const connecting = sessions?.connecting ?? 0;
    const labels = [];
    if (active) labels.push(`${count(active)} 已连接`);
    if (connecting) labels.push(`${count(connecting)} 正在建立`);
    view.fields["status-extra"].hidden = !labels.length;
    text(view.fields["status-extra"], labels.join(" · "));
    view.disconnect.hidden = !labels.length;
  }

  function updateSessions(current) {
    const sessions = current?.overview?.sessions;
    if (kind !== "devices" || sessions === sessionsSnapshot) return;
    sessionsSnapshot = sessions;
    const previousCounts = sessionCounts;
    sessionCounts = new Map();
    for (const connection of sessions ?? []) {
      const state = connection.state === "active" ? "active" : "connecting";
      for (const id of new Set([connection.controller_id, connection.host_id])) {
        const totals = sessionCounts.get(id) ?? { active: 0, connecting: 0 };
        totals[state]++;
        sessionCounts.set(id, totals);
      }
    }
    for (const [id, totals] of sessionCounts) {
      const previous = previousCounts.get(id);
      if (previous?.active === totals.active && previous?.connecting === totals.connecting) continue;
      const view = rows.get(id);
      if (view) paintDeviceSessions(view);
    }
    for (const id of previousCounts.keys()) {
      if (sessionCounts.has(id)) continue;
      const view = rows.get(id);
      if (view) paintDeviceSessions(view);
    }
  }

  function paintRow(view, item) {
    view.item = item;
    const { fields } = view;
    if (kind === "users") {
      text(fields.name, userName(item));
      text(fields.id, item.login ? `GitHub ID ${item.github_id}` : "");
      fields.id.hidden = !item.login;
      text(fields.detail, roles[item.role] || item.role);
      fields["detail-extra"].hidden = false;
      const suspended = item.status === "suspended";
      text(fields["detail-extra"], suspended ? "已停用" : "可访问");
      const online = item.online_device_count > 0;
      badge(fields.online, online ? "在线" : "离线", online ? "ok" : "");
      fields["status-extra"].hidden = false;
      text(fields["status-extra"], `${count(item.online_device_count)} / ${count(item.device_count)} 台设备`);
      facts(fields.facts, [item.role === "owner" ? "组织所有者由 Hub 配置指定。" : `GitHub ID ${item.github_id}`]);
      view.role.hidden = view.access.hidden = item.role === "owner";
      text(view.role, item.role === "vip" ? "设为普通成员" : "设为 VIP");
      text(view.access, suspended ? "恢复访问" : "停用用户");
      view.access.classList.toggle("danger-text", !suspended);
    } else {
      text(fields.name, item.name || "未命名设备");
      fields.id.hidden = true;
      text(fields.detail, item.login ? `@${item.login}` : `GitHub ID ${item.github_id}`);
      text(fields["detail-extra"], roles[item.role] || item.role);
      fields["detail-extra"].hidden = false;
      const expired = item.status === "expired";
      const presence = item.boot_only ? "等待 Windows 登录" : "在线";
      badge(fields.online, expired ? "授权已过期" : item.online ? presence : "离线", expired || item.boot_only ? "warning" : item.online ? "ok" : "");
      paintDeviceSessions(view);
      facts(fields.facts, [
        `设备 ID ${item.id}`,
        `授权到期 ${timestamp(item.expires_at)}`,
        ...(item.last_seen_at ? [`最后在线 ${timestamp(item.last_seen_at)}`] : []),
        ...(item.version ? [`v${item.version} · 协议 ${item.protocol} · ${item.can_host ? "可被控" : "仅主控"}`] : []),
      ]);
    }
  }

  function paintPage(data) {
    const idOf = (item) => kind === "users" ? item.github_id : item.id;
    const retained = new Set(data.items.map(idOf));
    const focused = list.contains(document.activeElement) ? document.activeElement : null;
    for (const [id, view] of rows) {
      if (!retained.has(id)) {
        view.root.remove();
        rows.delete(id);
      }
    }
    for (const [index, item] of data.items.entries()) {
      const id = idOf(item);
      let view = rows.get(id);
      if (!view) {
        view = makeRow(item);
        rows.set(id, view);
      }
      if (list.children[index] !== view.root) list.insertBefore(view.root, list.children[index] || null);
      paintRow(view, item);
    }
    if (focused?.isConnected && focused !== document.activeElement) focused.focus({ preventScroll: true });
    collapse.update();
    const size = Number(limit.value);
    pages = Math.max(1, Math.ceil(data.total / size));
    const haveRows = data.items.length > 0;
    el("directory-header").hidden = !haveRows;
    el("directory-pager").hidden = !haveRows && !data.total;
    if (document.activeElement !== pageInput) pageInput.value = String(page);
    pageInput.max = String(pages);
    first.disabled = prev.disabled = page <= 1;
    last.disabled = next.disabled = page >= pages;
    pageInput.disabled = false;
    text(el("directory-page-total"), `/ ${count(pages)} 页`);
    const start = (page - 1) * size;
    text(el("directory-range"), haveRows ? `${count(start + 1)}–${count(start + data.items.length)} 条 · 共 ${count(data.total)} 条` : "");
    showMessage(haveRows ? "" : kind === "users" ? "没有符合条件的用户。" : "没有符合条件的设备。");
  }

  async function refresh(current, force = false) {
    if (!current?.overview || current !== getSession()) return;
    updateSessions(current);
    if (inFlight || current.mutating) {
      queued ||= force;
      return;
    }
    const now = performance.now();
    if (!force && !queued && now - lastRequestAt < refreshInterval) return;
    queued = false;
    lastRequestAt = now;
    const ticket = {};
    inFlight = ticket;
    reload.disabled = true;
    list.setAttribute("aria-busy", "true");
    const queryRevision = revision;
    const adminRevision = current.revision;
    const isCurrent = () => queryRevision === revision && current === getSession()
      && adminRevision === current.revision;
    const params = new URLSearchParams({ page, page_size: limit.value });
    if (applied.q) params.set("q", applied.q);
    if (applied.role) params.set("role", applied.role);
    if (kind === "users") {
      if (applied.status) params.set("presence", applied.status);
      if (applied.access) params.set("status", applied.access);
    } else {
      if (applied.status) params.set("status", applied.status);
      if (scope) params.set("github_id", scope.id);
    }

    try {
      const data = await request(current, `./${kind}?${params}`);
      if (!isCurrent()) return;
      if (!Array.isArray(data?.items) || !Number.isSafeInteger(data.total) || data.total < 0) {
        throw new Error("Hub 返回的目录格式无效。");
      }
      const last = Math.max(1, Math.ceil(data.total / Number(limit.value)));
      if (page > last) {
        page = last;
        changeQuery({ resetPage: false });
        return;
      }
      el("directory-error").hidden = true;
      paintPage(data);
      const time = new Date().toLocaleTimeString("zh-CN", { hour12: false });
      text(sync, `更新于 ${time} · 约每 15 秒自动刷新`);
    } catch (error) {
      if (!isCurrent()) return;
      if (error.status === 401 || error.status === 403) {
        onUnauthorized();
        return;
      }
      showMessage("");
      text(sync, rows.size ? "刷新失败 · 显示上次结果" : "列表读取失败");
      el("directory-error").hidden = false;
      text(el("directory-error-message"), rows.size
        ? `目录刷新失败，正在显示上次取得的结果。 ${errorMessage(error)}`
        : errorMessage(error));
    } finally {
      if (inFlight === ticket) {
        inFlight = undefined;
        reload.disabled = false;
        list.setAttribute("aria-busy", "false");
        if (queued) void refresh(getSession());
      }
    }
  }

  function goTo(target) {
    const nextPage = Math.min(pages, Math.max(1, target));
    if (nextPage === page) {
      pageInput.value = String(page);
      return;
    }
    page = nextPage;
    changeQuery({ resetPage: false });
  }

  for (const [name, tab] of Object.entries(tabs)) {
    tab.addEventListener("click", () => select(name));
    tab.addEventListener("keydown", (event) => {
      const target = { ArrowLeft: name === "users" ? "devices" : "users",
        ArrowRight: name === "users" ? "devices" : "users", Home: "users", End: "devices" }[event.key];
      if (!target) return;
      event.preventDefault();
      if (target !== name) select(target);
      tabs[target].focus();
    });
  }
  search.addEventListener("input", updateControls);
  el("directory-filters").addEventListener("submit", (event) => {
    event.preventDefault();
    applyFilters();
  });
  for (const input of [status, role, access]) input.addEventListener("change", updateControls);
  limit.addEventListener("change", () => changeQuery());
  el("directory-reset").addEventListener("click", () => {
    search.value = status.value = role.value = access.value = "";
    applyFilters();
    updateControls();
    search.focus();
  });
  el("directory-clear-scope").addEventListener("click", () => {
    select("devices");
    search.focus();
  });
  el("directory-retry").addEventListener("click", () => void refresh(getSession(), true));
  reload.addEventListener("click", () => void refresh(getSession(), true));
  el("view-vips").addEventListener("click", () => {
    select("users", null, "vip");
    tabs.users.focus();
  });
  prev.addEventListener("click", () => goTo(page - 1));
  next.addEventListener("click", () => goTo(page + 1));
  first.addEventListener("click", () => goTo(1));
  last.addEventListener("click", () => goTo(pages));
  el("directory-jump").addEventListener("submit", (event) => {
    event.preventDefault();
    if (Number.isSafeInteger(pageInput.valueAsNumber)) goTo(pageInput.valueAsNumber);
  });
  pageInput.addEventListener("blur", () => { pageInput.value = String(page); });

  function reset() {
    inFlight = undefined;
    queued = false;
    lastRequestAt = -Infinity;
    sessionsSnapshot = undefined;
    sessionCounts = new Map();
    revision++;
    kind = "users";
    page = pages = 1;
    scope = null;
    search.value = status.value = role.value = access.value = "";
    applied = readFilters();
    sync.textContent = "";
    reload.disabled = false;
    list.setAttribute("aria-busy", "false");
    limit.value = "25";
    pageInput.value = "1";
    el("directory-error").hidden = true;
    el("directory-error-message").textContent = "";
    el("directory-range").textContent = "";
    el("directory-operation-status").textContent = "";
    el("directory-operation-status").hidden = true;
    clearRows();
    updateControls();
    showMessage("正在加载…");
  }

  reset();
  return { reset, refresh };
}
