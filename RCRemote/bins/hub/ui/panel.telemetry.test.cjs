const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const source = readFileSync(join(__dirname, "panel.js"), "utf8").replace(/^import[^\n]+\n/gm, "");
const collapseSource = readFileSync(join(__dirname, "list-collapse.js"), "utf8").replace("export ", "");

function setup({ unlocked = true } = {}) {
  const elements = new Map();
  const requests = [];
  const chart = [];
  function element() {
    return {
      value: "", textContent: "", hidden: false, children: [], handlers: new Map(), dataset: {},
      ownerDocument: {},
      contains() { return false; },
      append(child) { this.children.push(child); },
      insertBefore(child, before) { this.children.splice(this.children.indexOf(before), 0, child); },
      replaceChildren(...children) { this.children = children; },
      addEventListener(name, handler) { this.handlers.set(name, handler); },
      setAttribute() {},
      getAttribute() { return null; },
      removeAttribute() {},
      reset() {},
      focus() {},
      toggleAttribute() {},
      showModal() { this.open = true; },
      close() { this.open = false; },
      click() { this.handlers.get("click")(); },
      change(value) {
        this.value = value;
        this.handlers.get("change")({ target: this });
      },
    };
  }
  function getElementById(id) {
    if (!elements.has(id)) elements.set(id, { ...element(), id });
    return elements.get(id);
  }
  const document = { ...element(), getElementById, createElement: element, createDocumentFragment: element };
  const canvas = getElementById("telemetry-chart");
  Object.assign(canvas, {
    width: 900, height: 280,
    getContext: () => Object.fromEntries(
      ["clearRect", "beginPath", "moveTo", "lineTo", "stroke", "fillText", "arc", "fill"]
        .map((method) => [method, (...args) => chart.push([method, ...args])]),
    ),
  });
  getElementById("telemetry-hours").value = "24";
  getElementById("telemetry-metric").value = "fps";
  const current = {
    token: "test", role: "admin", overview: {}, revision: 0, telemetryHours: 24,
    controller: new AbortController(),
  };
  const hooks = {};
  vm.runInNewContext(collapseSource + source.replace(/\}\)\(\);\s*$/, `
    if (unlocked) session = current;
    Object.assign(hooks, { paintForwardQuality, refreshTelemetry, refreshCodecDiagnostics, telemetryTrend, renderTelemetry, request, refresh,
      openAction, openQueue, getSession: () => session });
  })();`), {
    document, current, unlocked, hooks, AbortSignal, AbortController, window: element(), performance,
    setInterval: () => 1, clearInterval() {},
    createDirectory: () => ({ reset() {} }),
    bindGithubLogin: (_byId, _canStart, startSession) => {
      hooks.authorizeGithub = startSession;
      return { cancel() {} };
    },
    Option: function (text, value) { Object.assign(this, { text, value }); },
    getComputedStyle: () => ({ getPropertyValue: () => "#116655" }),
    fetch: (path, options) => new Promise((resolve) => {
      requests.push({
        path, options,
        complete: (data) => resolve({ ok: true, json: async () => data }),
        rejectWith: (status) => resolve({ ok: false, status, headers: new Headers() }),
      });
    }),
  });
  return { hooks, current, requests, chart, byId: getElementById };
}

test("relay quality shows forwarding loss separately and clears missing samples", () => {
  const { hooks } = setup();
  const fields = Object.fromEntries([...readFileSync(join(__dirname, "index.html"), "utf8")
    .matchAll(/data-field="([^"]+)"/g)].map(([, name]) => [name, {}]));
  hooks.paintForwardQuality(fields, {
    pps: 120, queue_us: 1500, cpu_pct: 85, drops_ppm: 2500,
    kernel_drops: 0, send_errors: 3, limited: 5, penalty_ms: 36,
  });
  const values = () => ["forward-loss", "forward-penalty", "forward-pps", "forward-queue",
    "forward-cpu", "kernel-drops", "send-errors", "forward-limited"].map(key => fields[key].textContent);
  assert.deepEqual(values(), ["0.25%", "36 ms", "120", "1.5 ms", "85%", "0", "3", "5"]);
  hooks.paintForwardQuality(fields, { drops_ppm: 1 });
  assert.equal(fields["forward-loss"].textContent, "1 ppm");
  hooks.paintForwardQuality(fields, null);
  assert.deepEqual(values(), Array(8).fill("—"));
});

const first = 1_700_000_000;
const row = {
  hour: first, platform: "windows", version: "<img>", role: "controller",
  route: "direct", codec: "delta", samples: 2, fps: 30, rtt_ms: null, drops: 0, target_fps: 60,
};
const result = (hours, rows) => ({ hours, enabled: true, retention_days: 7, rows });

test("device diagnostics show escaped templates and request older log pages within the device filter", async () => {
  const { hooks, requests, byId } = setup();
  byId("codec-device").value = "Office PC";
  const refresh = hooks.refreshCodecDiagnostics();
  assert.equal(requests[0].path, "./telemetry/logs?device=Office%20PC");
  assert.equal(requests[1].path, "./telemetry/codecs?device=Office%20PC");
  requests[0].complete({ next: "42", rows: [{
    device: "Office PC", version: "1.8.58", batch: { omitted: 0, events: [{
      level: 2, module: "rcr::client", line: 277, template: "<img> frame={}",
      last_ms: first * 1000, fields: { fps: "60" }, count: 8,
    }] },
  }] });
  requests[1].complete({ rows: [{
    device: "Office PC", version: "1.8.58", at: first, report: {
      codec: "av1", stage: "decoder_init", result: "failed", elapsed_ms: 12, native_error: 0x887a0027,
    },
  }] });
  await refresh;
  assert.equal(byId("device-log-body").children[0].children[0].children[5].textContent, "<img> frame={}");
  assert.equal(byId("codec-body").children[0].children[0].children[7].textContent, "0x887A0027");
  assert.equal(byId("device-log-older").hidden, false);
  byId("device-log-older").click();
  assert.equal(requests[2].path, "./telemetry/logs?device=Office%20PC&before=42");
  requests[2].complete({ rows: [], next: null });
  requests[3].complete({ rows: [] });
  await new Promise(setImmediate);
  assert.equal(byId("device-log-latest").hidden, false);
});

test("operations login only fetches scoped reads and locks on revoked access", async () => {
  const { hooks, requests, byId } = setup({ unlocked: false });
  const token = "rcr-ops-dddddddddddddddddddddddddddddddd";
  byId("admin-key").value = token;
  byId("unlock-form").handlers.get("submit")({ preventDefault() {} });
  assert.equal(requests[0].path, "./relays");
  assert.equal(requests[0].options.headers.Authorization, `Bearer ${token}`);
  assert.equal(byId("admin-key").value, "");
  requests[0].complete({ version: "1.8.40", relays: [{ id: "<relay>" }] });
  await new Promise(setImmediate);
  assert.equal(byId("operations-dashboard").hidden, false);
  assert.equal(byId("operations-navigation").hidden, false);
  assert.equal(byId("dashboard").hidden, true);
  assert.equal(byId("telemetry-clear").hidden, true);
  assert.equal(byId("operations-relays").children[0].children[0].children[0].textContent, "<relay>");
  assert.equal(requests[1].path, "./telemetry?hours=24");
  requests[1].complete(result(24, []));
  await new Promise(setImmediate);
  const session = hooks.getSession();
  assert.equal(byId("telemetry-clear").disabled, true);
  assert.equal(hooks.openAction({}), false);
  assert.equal(byId("telemetry-clear").click(), undefined);
  await assert.rejects(hooks.request(session, "./overview"));
  await assert.rejects(hooks.request(session, "./telemetry", { method: "POST", body: { clear: true } }));
  assert.equal(requests.length, 2);

  const refresh = hooks.refresh(session);
  assert.equal(requests[2].path, "./relays");
  requests[2].rejectWith(401);
  await refresh;
  assert.equal(hooks.getSession(), null);
  assert.equal(byId("operations-dashboard").hidden, true);
  assert.equal(byId("operations-relays").children.length, 0);
});

test("requests the default range and ignores late responses after changing it", async () => {
  const { hooks, current, requests, byId } = setup();
  const initial = hooks.refreshTelemetry(current);
  assert.equal(requests[0].path, "./telemetry?hours=24");
  byId("telemetry-hours").change("168");
  assert.equal(requests[1].path, "./telemetry?hours=168");
  requests[1].complete(result(168, [row]));
  await new Promise(setImmediate);
  requests[0].complete(result(24, []));
  await initial;
  assert.equal(current.telemetry.hours, 168);
  assert.equal(byId("telemetry-table").hidden, false);
});

test("a GitHub token must pass admin overview before unlocking the console", async () => {
  const { hooks, requests, byId } = setup({ unlocked: false });
  hooks.authorizeGithub("issued-organization-token");
  assert.equal(requests[0].path, "./overview?compact=true");
  assert.equal(requests[0].options.headers.Authorization, "Bearer issued-organization-token");
  assert.equal(byId("admin-key").value, "");
  requests[0].rejectWith(403);
  for (const request of requests.slice(1)) request.rejectWith(403);
  await new Promise(setImmediate);
  assert.equal(hooks.getSession(), null);
  assert.equal(byId("dashboard").hidden, true);
  assert.match(byId("login-status").textContent, /缺少管理员权限/);
});

test("explicit lock clears the GitHub credential locally and posts it only to admin logout", async () => {
  const { hooks, requests, byId } = setup({ unlocked: false });
  hooks.authorizeGithub("scoped-token");
  const current = hooks.getSession();
  const locked = byId("lock").handlers.get("click")();
  assert.equal(hooks.getSession(), null);
  assert.equal(current.token, "");
  const logout = requests.at(-1);
  assert.equal(logout.path, "/api/v1/admin/logout");
  assert.equal(logout.options.method, "POST");
  assert.equal(logout.options.headers.Authorization, "Bearer scoped-token");
  logout.complete({});
  await locked;
});

test("version reload preserves expansion for the same relay and folds a different relay", async () => {
  const { hooks, current, requests, byId } = setup();
  current.overview.relays = ["one", "two"].map((id) => ({ id, allow_updates: true, version: "1.7.0" }));
  const notes = [
    "## 变更", ...Array.from({ length: 7 }, (_, index) => `- 条目 ${index + 1}`),
    "", "完整补充说明。", "- 单独的小列表",
  ].join("\n");
  const versions = Array.from({ length: 8 }, (_, index) => ({ version: `1.8.${8 - index}`, notes }));
  const picker = byId("latest-release");
  const toggle = byId("latest-release-collapse");
  const shown = (list) => list.children.filter((row) => !row.hidden).length;
  async function load(id, catalog = versions) {
    byId("action-dialog").close();
    const pending = hooks.openQueue(id);
    assert.equal(requests.at(-1).path, "./relay-versions");
    requests.at(-1).complete({ versions: catalog });
    await pending;
  }

  await load("one");
  assert.equal(shown(picker), 5);
  const first = picker.children[0];
  assert.equal(first.children[0].children[0].textContent, "最新版 · v1.8.8");
  const releaseNotes = first.children.find((child) => child.className === "release-notes");
  const [heading, notesToggle, bullets, paragraph, smallList] = releaseNotes.children;
  assert.equal(heading.textContent, "变更");
  assert.equal(shown(bullets), 5);
  assert.equal(notesToggle.textContent, "展开其余 2 项");
  assert.equal(paragraph.textContent, "完整补充说明。");
  assert.equal(shown(smallList), 1);
  notesToggle.click();
  toggle.click();
  assert.equal(shown(picker), 8);
  assert.equal(shown(bullets), 7);

  await load("one", versions.slice(0, 7));
  assert.equal(shown(picker), 7);
  assert.equal(toggle.textContent, "收起");
  assert.ok(picker.children[0].children.includes(releaseNotes));
  assert.equal(shown(bullets), 7);

  await load("two");
  assert.equal(shown(picker), 5);
  assert.equal(toggle.textContent, "展开其余 3 项");
  const otherNotes = picker.children[0].children.find((child) => child.className === "release-notes");
  assert.equal(shown(otherNotes.children[2]), 5);
});

test("filters the returned rows and retains the 500-row limit notice", () => {
  const { hooks, current, byId } = setup();
  current.telemetry = result(24, [row, ...Array(499).fill({ ...row, platform: "linux" })]);
  hooks.renderTelemetry(current.telemetry);
  byId("telemetry-platform").change("windows");
  const rendered = byId("telemetry-body").children[0].children;
  assert.equal(rendered.length, 1);
  assert.equal(rendered[0].children[2].textContent, "<img>");
  assert.equal(rendered[0].children[8].textContent, "未测");
  assert.equal(rendered[0].children[10].textContent, "0");
  assert.match(byId("telemetry-result").textContent, /匹配 1 行.*500 行上限/);
  current.telemetry.truncated = true;
  hooks.renderTelemetry(current.telemetry);
  assert.match(byId("telemetry-result").textContent, /已截断至 500 行/);
});

test("weights numeric values by samples and leaves gaps in the trend", () => {
  const { hooks, chart, byId } = setup();
  const rows = [row, { ...row, samples: 6, fps: 50, rtt_ms: 0 }, { ...row, hour: first + 7200 }];
  const points = hooks.telemetryTrend(rows, "fps");
  assert.deepEqual(Array.from(points, ({ value }) => value), [45, 30]);
  assert.deepEqual(Array.from(hooks.telemetryTrend(rows, "rtt_ms"), ({ value }) => value), [0]);
  hooks.renderTelemetry(result(24, rows));
  assert.equal(byId("telemetry-chart-scroll").hidden, false);
  assert.equal(chart.filter(([method]) => method === "arc").length, 2);
  assert.equal(chart.filter(([method]) => method === "lineTo").length, 5);
});
