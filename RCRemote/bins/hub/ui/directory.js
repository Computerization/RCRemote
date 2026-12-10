const roles = { owner: "所有者", vip: "VIP", member: "普通成员" };

export function createDirectory({ getSession, request, openAction, onUnauthorized, makeView, text, badge, count, timestamp, errorMessage }) {
  const el = (id) => document.getElementById(id);
  const tabs = { users: el("users-tab"), devices: el("devices-tab") };
  const list = el("directory-list");
  const search = el("directory-search");
  const status = el("directory-status");
  const role = el("directory-role");
  const access = el("directory-access");
  const limit = el("directory-limit");
  const pageInput = el("directory-page");
  const prev = el("directory-prev");
  const next = el("directory-next");
  const rows = new Map();
  let kind = "users";
  let page = 1;
  let pages = 1;
  let scope = null;
  let pending;
  let inFlight;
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
    el("directory-reset").hidden = !search.value && !status.value && !role.value && !access.value;
  }

  function showMessage(message) {
    const target = el("directory-status-message");
    target.hidden = !message;
    text(target, message);
  }

  function clearRows(resetPager = true) {
    rows.clear();
    list.replaceChildren();
    el("directory-header").hidden = true;
    if (resetPager) el("directory-pager").hidden = true;
  }

  function changeQuery(debounce = false, resetPage = true) {
    clearTimeout(pending);
    const currentRevision = ++revision;
    if (resetPage) page = 1;
    updateControls();
    clearRows(resetPage);
    el("directory-error").hidden = true;
    showMessage("正在加载…");
    const run = () => void refresh(getSession(), currentRevision);
    if (debounce) pending = setTimeout(run, 250);
    else run();
  }

  function select(name, account = null, selectedRole = "") {
    if (name === kind && !account && !selectedRole && !scope) return;
    kind = name;
    scope = account;
    search.value = status.value = access.value = "";
    role.value = selectedRole;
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
      success: `已撤销「${name}」的设备授权。`,
    } : {
      title: `断开 ${name} 的会话`,
      description: "该设备当前的远程会话将结束，设备授权会保留。",
      label: "确认断开",
      danger: true,
      method: "POST",
      path: `${path}/disconnect`,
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

  function paintRow(view, item, sessionCounts) {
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
      const sessions = sessionCounts.get(item.id) || 0;
      fields["status-extra"].hidden = !sessions;
      text(fields["status-extra"], `${count(sessions)} 个会话`);
      facts(fields.facts, [
        `设备 ID ${item.id}`,
        `授权到期 ${timestamp(item.expires_at)}`,
        ...(item.last_seen_at ? [`最后在线 ${timestamp(item.last_seen_at)}`] : []),
        ...(item.version ? [`v${item.version} · 协议 ${item.protocol} · ${item.can_host ? "可被控" : "仅主控"}`] : []),
      ]);
      view.disconnect.hidden = !sessions;
    }
  }

  function paintPage(data) {
    const idOf = (item) => kind === "users" ? item.github_id : item.id;
    const retained = new Set(data.items.map(idOf));
    const sessionCounts = new Map();
    if (kind === "devices") {
      for (const { controller_id: controller, host_id: host } of getSession().overview.sessions) {
        sessionCounts.set(controller, (sessionCounts.get(controller) || 0) + 1);
        if (host !== controller) sessionCounts.set(host, (sessionCounts.get(host) || 0) + 1);
      }
    }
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
      paintRow(view, item, sessionCounts);
    }
    if (focused?.isConnected && focused !== document.activeElement) focused.focus({ preventScroll: true });
    const size = Number(limit.value);
    pages = Math.max(1, Math.ceil(data.total / size));
    const haveRows = data.items.length > 0;
    el("directory-header").hidden = !haveRows;
    el("directory-pager").hidden = !haveRows && !data.total;
    if (document.activeElement !== pageInput) pageInput.value = String(page);
    pageInput.max = String(pages);
    prev.disabled = page <= 1;
    next.disabled = page >= pages;
    const start = (page - 1) * size;
    text(el("directory-range"), haveRows ? `${count(start + 1)}–${count(start + data.items.length)} 条 · 共 ${count(data.total)} 条` : "");
    showMessage(haveRows ? "" : kind === "users" ? "没有符合条件的用户。" : "没有符合条件的设备。");
  }

  async function refresh(current, expectedRevision) {
    if (!current?.overview || current !== getSession()) return;
    // A filter change invalidates all previous responses, including a background refresh.
    if (expectedRevision !== undefined && expectedRevision !== revision) return;
    if (expectedRevision === undefined && (pending || inFlight === revision)) return;
    pending = undefined;
    const ticket = ++revision;
    inFlight = ticket;
    const params = new URLSearchParams({ page, page_size: limit.value });
    if (search.value.trim()) params.set("q", search.value.trim());
    if (role.value) params.set("role", role.value);
    if (kind === "users") {
      if (status.value) params.set("presence", status.value);
      if (access.value) params.set("status", access.value);
    } else {
      if (status.value) params.set("status", status.value);
      if (scope) params.set("github_id", scope.id);
    }

    try {
      const data = await request(current, `./${kind}?${params}`);
      if (ticket !== revision || current !== getSession()) return;
      if (!Array.isArray(data?.items) || !Number.isSafeInteger(data.total) || data.total < 0) {
        throw new Error("Hub 返回的目录格式无效。");
      }
      const last = Math.max(1, Math.ceil(data.total / Number(limit.value)));
      if (page > last) {
        page = last;
        changeQuery(false, false);
        return;
      }
      el("directory-error").hidden = true;
      paintPage(data);
    } catch (error) {
      if (ticket !== revision || current !== getSession()) return;
      if (error.status === 401 || error.status === 403) {
        onUnauthorized();
        return;
      }
      showMessage("");
      el("directory-error").hidden = false;
      text(el("directory-error-message"), rows.size
        ? `目录刷新失败，正在显示上次取得的结果。 ${errorMessage(error)}`
        : errorMessage(error));
    } finally {
      if (inFlight === ticket) inFlight = undefined;
    }
  }

  function goTo(target) {
    const nextPage = Math.min(pages, Math.max(1, target));
    if (nextPage === page) {
      pageInput.value = String(page);
      return;
    }
    page = nextPage;
    changeQuery(false, false);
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
  search.addEventListener("input", (event) => {
    if (!event.isComposing) changeQuery(true);
  });
  search.addEventListener("compositionend", () => changeQuery(true));
  el("directory-filters").addEventListener("submit", (event) => {
    event.preventDefault();
    changeQuery();
  });
  for (const input of [status, role, access, limit]) input.addEventListener("change", () => changeQuery());
  el("directory-reset").addEventListener("click", () => {
    search.value = status.value = role.value = access.value = "";
    changeQuery();
    search.focus();
  });
  el("directory-clear-scope").addEventListener("click", () => {
    select("devices");
    search.focus();
  });
  el("directory-retry").addEventListener("click", () => changeQuery(false, false));
  el("view-vips").addEventListener("click", () => {
    select("users", null, "vip");
    tabs.users.focus();
  });
  prev.addEventListener("click", () => goTo(page - 1));
  next.addEventListener("click", () => goTo(page + 1));
  el("directory-jump").addEventListener("submit", (event) => {
    event.preventDefault();
    if (Number.isSafeInteger(pageInput.valueAsNumber)) goTo(pageInput.valueAsNumber);
  });
  pageInput.addEventListener("blur", () => { pageInput.value = String(page); });

  function reset() {
    clearTimeout(pending);
    pending = undefined;
    inFlight = undefined;
    revision++;
    kind = "users";
    page = pages = 1;
    scope = null;
    search.value = status.value = role.value = access.value = "";
    limit.value = "25";
    pageInput.value = "1";
    el("directory-error").hidden = true;
    el("directory-error-message").textContent = "";
    el("directory-range").textContent = "";
    clearRows();
    updateControls();
    showMessage("正在加载…");
  }

  reset();
  return { reset, refresh };
}
