const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

test("device session polling repaints only rows with changed counts", () => {
  const source = readFileSync(join(__dirname, "directory.js"), "utf8")
    .replace(/^import[^\n]+\n/, "")
    .replace("export function", "function")
    .replace(/  reset\(\);\s+return \{ reset, refresh \};/, "  kind = 'devices'; return { rows, updateSessions };");
  const document = { getElementById: () => ({ addEventListener() {} }) };
  const createDirectory = vm.runInNewContext(source + "\ncreateDirectory", {
    document, createListCollapse: () => ({}),
  });
  const writes = [];
  const directory = createDirectory({
    count: String,
    text: (element, value) => writes.push([element.id, value]),
  });
  for (let id = 0; id < 100; id++) {
    directory.rows.set(id, { item: { id }, fields: { "status-extra": { id } }, disconnect: {} });
  }
  const poll = (sessions) => directory.updateSessions({ overview: { sessions } });
  const connection = { state: "active", controller_id: 1, host_id: 2 };
  poll([connection]);
  assert.deepEqual(writes.splice(0), [[1, "1 已连接"], [2, "1 已连接"]]);

  poll([{ ...connection }]);
  assert.deepEqual(writes, []);

  poll([{ ...connection, state: "connecting", host_id: 3 }]);
  assert.deepEqual(writes.splice(0), [[1, "1 正在建立"], [3, "1 正在建立"], [2, ""]]);
  assert.equal(directory.rows.get(2).disconnect.hidden, true);
});
