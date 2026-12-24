const prefix = "RCR-ORG-";
const githubDevicePage = "https://github.com/login/device";

export function parseJoinCode(input, pageOrigin) {
  const code = input.replace(/\s/gu, "");
  const encoded = code.slice(prefix.length);
  const invalid = () => new Error("组织接入码无效，请重新复制。");
  if (!code.startsWith(prefix) || !/^[A-Za-z0-9_-]{1,448}$/.test(encoded)) throw invalid();
  let url, secret;
  try {
    const binary = atob(encoded.replace(/-/g, "+").replace(/_/g, "/"));
    if (btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "") !== encoded) throw invalid();
    const payload = new TextDecoder("utf-8", { fatal: true }).decode(Uint8Array.from(binary, (char) => char.charCodeAt(0)));
    const fields = payload.split("|");
    if (fields.length !== 2) throw invalid();
    const [address, key] = fields;
    if (key && !/^[a-f0-9]{32}$/i.test(key)) throw invalid();
    const candidate = address.includes("://") ? address : `https://${address}`;
    if (!/^https?:\/\/[^\s\\/@?#]+\/?$/i.test(candidate) || candidate.length > 300) throw invalid();
    url = new URL(candidate);
    const loopback = /^(?:localhost|127(?:\.\d{1,3}){3}|\[::1\])$/.test(url.hostname);
    if (!(url.protocol === "https:" || (url.protocol === "http:" && loopback)) || url.port === "0") throw invalid();
    secret = key;
  } catch {
    throw invalid();
  }
  if (url.origin !== pageOrigin) throw new Error("组织接入码的服务地址与当前控制台地址不一致。");
  return secret;
}

function wait(ms, signal) {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", abort);
      resolve();
    }, ms);
    function abort() {
      clearTimeout(timer);
      reject(signal.reason);
    }
    signal.addEventListener("abort", abort, { once: true });
  });
}

export async function githubLogin(code, origin, signal, showChallenge, { send = fetch, delay = wait } = {}) {
  const post = async (path, options) => {
    signal.throwIfAborted();
    const response = await send(path, {
      method: "POST", cache: "no-store", credentials: "omit", redirect: "error", signal, ...options,
    });
    signal.throwIfAborted();
    if (response.status === 403) throw new Error(path.endsWith("/poll") ? "此 GitHub 账户无权登录管理员控制台。" : "组织接入码未获接受。");
    if (response.status === 404) throw new Error("此 Hub 未启用 GitHub 管理员登录。");
    if (response.status === 429) throw new Error("登录请求过多，请稍后重试。");
    if (!response.ok) throw new Error("Hub 无法完成 GitHub 登录，请重试。");
    const body = await response.json();
    signal.throwIfAborted();
    return body;
  };
  const secret = parseJoinCode(code, origin);
  const challenge = await post("/api/v1/admin/login", { headers: secret ? { "x-rcr-join": secret } : {} });
  if (!challenge?.id || !challenge.user_code || challenge.verification_uri !== githubDevicePage
    || !Number.isFinite(challenge.expires_in) || challenge.expires_in <= 0) {
    throw new Error("Hub 返回了无效的 GitHub 设备授权请求。");
  }
  showChallenge(challenge.user_code, githubDevicePage);
  const expires = performance.now() + challenge.expires_in * 1000;
  let interval = challenge.interval;
  while (performance.now() < expires) {
    const pollAfter = Math.max(1, Number(interval) || 5) * 1000;
    await delay(Math.min(pollAfter, Math.max(0, expires - performance.now())), signal);
    if (performance.now() >= expires) break;
    const reply = await post("/api/v1/admin/login/poll", {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: challenge.id }),
    });
    if (reply?.status === "authorized" && typeof reply.token === "string"
      && /^rcr-admin-[a-f0-9]{32}$/i.test(reply.token)) return reply.token;
    if (reply?.status === "expired") break;
    if (reply?.status !== "pending") throw new Error("Hub 返回了无效的 GitHub 登录结果。");
    interval = reply.interval;
  }
  throw new Error("GitHub 设备验证码已过期，请重新登录。");
}

export function bindGithubLogin(byId, canStart, startSession, feedback) {
  const input = byId("join-code");
  const start = byId("github-start");
  const cancelButton = byId("github-cancel");
  const challenge = byId("github-challenge");
  const userCode = byId("github-code");
  const link = byId("github-device-page");
  let pending;

  function cancel() {
    pending?.abort();
    pending = undefined;
    input.value = input.defaultValue || "";
    input.disabled = start.disabled = false;
    cancelButton.hidden = challenge.hidden = true;
    userCode.textContent = "";
    link.removeAttribute("href");
  }

  byId("github-login-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    if (pending || !canStart()) return;
    const code = input.value;
    const current = new AbortController();
    pending = current;
    input.value = "";
    input.disabled = start.disabled = true;
    cancelButton.hidden = false;
    feedback("login-status", "正在向 Hub 请求 GitHub 设备验证码…");
    try {
      const token = await githubLogin(code, location.origin, current.signal, (value, url) => {
        userCode.textContent = value;
        link.href = url;
        challenge.hidden = false;
        feedback("login-status", "等待 GitHub 授权…");
      });
      if (pending !== current) return;
      cancel();
      startSession(token);
    } catch (error) {
      if (pending !== current) return;
      cancel();
      feedback("login-status", error instanceof TypeError || error instanceof SyntaxError
        ? "无法读取 Hub 登录响应，请重试。" : error.message, "error");
    }
  });
  cancelButton.addEventListener("click", () => {
    cancel();
    feedback("login-status", "已取消 GitHub 登录。");
    input.focus();
  });
  byId("github-copy").addEventListener("click", async () => {
    const current = pending;
    let message = "已复制 GitHub 设备验证码。";
    let tone = "";
    try {
      await navigator.clipboard.writeText(userCode.textContent);
    } catch {
      message = "无法复制，请手动输入页面上的验证码。";
      tone = "error";
    }
    if (pending === current) feedback("login-status", message, tone);
  });
  start.disabled = false;
  return { cancel };
}
