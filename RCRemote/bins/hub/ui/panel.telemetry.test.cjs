const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const source = readFileSync(join(__dirname, "panel.js"), "utf8").replace(/^import[^\n]+\n/, "");

function setup() {
  const elements = new Map();
  const requests = [];
  const chart = [];
  function element() {
    return {
      value: "", textContent: "", hidden: false, children: [], handlers: new Map(),
      append(child) { this.children.push(child); },
      replaceChildren(...children) { this.children = children; },
      addEventListener(name, handler) { this.handlers.set(name, handler); },
      setAttribute() {},
      click() { this.handlers.get("click")(); },
      change(value) {
        this.value = value;
        this.handlers.get("change")({ target: this });
      },
    };
  }
  function getElementById(id) {
    if (!elements.has(id)) elements.set(id, element());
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
    token: "test", overview: {}, revision: 0, telemetryHours: 24, controller: new AbortController(),
  };
  const hooks = {};
  vm.runInNewContext(source.replace(/\}\)\(\);\s*$/, `
    session = current;
    Object.assign(hooks, { refreshTelemetry, telemetryTrend, renderTelemetry });
  })();`), {
    document, current, hooks, AbortSignal, window: element(), performance,
    createDirectory: () => ({}),
    Option: function (text, value) { Object.assign(this, { text, value }); },
    getComputedStyle: () => ({ getPropertyValue: () => "#116655" }),
    fetch: (path) => new Promise((resolve) => {
      requests.push({ path, complete: (data) => resolve({ ok: true, json: async () => data }) });
    }),
  });
  return { hooks, current, requests, chart, byId: getElementById };
}

const first = 1_700_000_000;
const row = {
  hour: first, platform: "windows", version: "<img>", role: "controller",
  route: "direct", codec: "delta", samples: 2, fps: 30, rtt_ms: null, drops: 0, target_fps: 60,
};
const result = (hours, rows) => ({ hours, enabled: true, retention_days: 7, rows });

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
