const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");

const source = readFileSync(join(__dirname, "login.js"));
const login = import(`data:text/javascript;base64,${source.toString("base64")}`);
const origin = "https://hub.example:8443";
const secret = "a".repeat(32);
const adminToken = `rcr-admin-${"b".repeat(32)}`;
const code = (service = origin, key = secret) =>
  `RCR-ORG-${Buffer.from(`${service}|${key}`).toString("base64url")}`;
const challenge = {
  id: "challenge", user_code: "ABCD-EFGH", verification_uri: "https://github.com/login/device",
  expires_in: 600, interval: 5,
};
const json = (value) => ({ ok: true, json: async () => value });

test("join code requires the exact normalized page origin and valid credentials", async () => {
  const { parseJoinCode } = await login;
  const wrapped = code().replace(/(.{22})/, "$1\n ");
  assert.equal(parseJoinCode(wrapped, origin), secret);
  assert.equal(parseJoinCode(code("hub.example:8443", ""), origin), "");
  assert.equal(parseJoinCode(code("http://localhost:8080"), "http://localhost:8080"), secret);
  for (const address of [
    "https://other.example:8443", "https://hub.example", "https://hub.example:8444",
    "http://hub.example:8443", `${origin}/admin/`, `${origin}?`, `${origin}#`,
    "https://user@hub.example:8443",
  ]) assert.throws(() => parseJoinCode(code(address), origin));
  assert.throws(() => parseJoinCode(code(origin, "wrong"), origin));
  assert.throws(() => parseJoinCode(`${code()}=`, origin));
});

test("device flow posts the join secret only to initiation, then follows the server poll interval", async () => {
  const { githubLogin } = await login;
  const { signal } = new AbortController();
  const requests = [], waits = [], displayed = [];
  const replies = [challenge, { status: "pending", interval: 8 }, { status: "authorized", token: adminToken }];
  const token = await githubLogin(code(), origin, signal, (...args) => displayed.push(args), {
    send: async (path, options) => {
      requests.push([path, options]);
      return json(replies.shift());
    },
    delay: async (ms) => { waits.push(ms); },
  });
  assert.equal(token, adminToken);
  assert.deepEqual(waits, [5000, 8000]);
  assert.deepEqual(displayed, [[challenge.user_code, challenge.verification_uri]]);
  assert.deepEqual(requests.map(([path]) => path), ["/api/v1/admin/login", "/api/v1/admin/login/poll", "/api/v1/admin/login/poll"]);
  assert.equal(requests[0][1].headers["x-rcr-join"], secret);
  for (const [, options] of requests.slice(1)) {
    assert.equal(options.headers["x-rcr-join"], undefined);
    assert.deepEqual(JSON.parse(options.body), { id: challenge.id });
    assert.equal(options.redirect, "error");
  }
});

test("mismatched origin never sends a login request", async () => {
  const { githubLogin } = await login;
  await assert.rejects(githubLogin(code(), "https://another.example", new AbortController().signal,
    () => assert.fail("unexpected challenge"), { send: () => assert.fail("unexpected fetch") }), /地址不一致/);
});

test("a challenge can only send the user to the GitHub device page", async () => {
  const { githubLogin } = await login;
  await assert.rejects(githubLogin(code(), origin, new AbortController().signal,
    () => assert.fail("unexpected challenge"), {
      send: async () => json({ ...challenge, verification_uri: "https://other.example/login/device" }),
    }), /无效的 GitHub 设备授权请求/);
});

test("cancel during the poll wait prevents a poll request", async () => {
  const { githubLogin } = await login;
  const controller = new AbortController();
  const calls = [];
  const flow = githubLogin(code(), origin, controller.signal, () => controller.abort(), {
    send: async (path) => {
      calls.push(path);
      return json(challenge);
    },
  });
  await assert.rejects(flow, { name: "AbortError" });
  assert.deepEqual(calls, ["/api/v1/admin/login"]);
});

test("cancel during an in-flight poll discards late authorization", async () => {
  const { githubLogin } = await login;
  const controller = new AbortController();
  const flow = githubLogin(code(), origin, controller.signal, () => {}, {
    send: async (path) => {
      if (path === "/api/v1/admin/login") return json(challenge);
      controller.abort();
      return json({ status: "authorized", token: adminToken });
    },
    delay: async () => {},
  });
  await assert.rejects(flow, { name: "AbortError" });
});

test("admin login rejects a desktop bearer returned by the poll endpoint", async () => {
  const { githubLogin } = await login;
  await assert.rejects(githubLogin(code(), origin, new AbortController().signal, () => {}, {
    send: async (path) => json(path.endsWith("/poll")
      ? { status: "authorized", token: "c".repeat(32) } : challenge),
    delay: async () => {},
  }), /无效的 GitHub 登录结果/);
});
