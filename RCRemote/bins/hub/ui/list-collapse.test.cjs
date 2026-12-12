const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const load = (file) => readFileSync(join(__dirname, file), "utf8");
const source = load("list-collapse.js");
const helper = import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);

async function setup(size) {
  const { createListCollapse } = await helper;
  const document = { activeElement: null };
  const list = { id: "directory-list", ownerDocument: document, getAttribute: () => "组织用户" };
  const resize = (length) => {
    list.children = Array.from({ length }, () => ({
      hidden: false, child: {}, contains(child) { return child === this.child; },
    }));
  };
  resize(size);
  const attributes = new Map();
  const button = {
    dataset: {},
    setAttribute: (name, value) => attributes.set(name, value),
    addEventListener(_name, callback) { this.click = callback; },
    focus() { document.activeElement = this; },
  };
  const collapse = createListCollapse(list, button);
  const visible = () => list.children.filter((row) => !row.hidden).length;
  return { collapse, list, document, button, attributes, resize, visible };
}

test("a refreshed list updates the count and preserves the expanded choice", async () => {
  const { collapse, button, attributes, resize, visible } = await setup(6);
  assert.equal(visible(), 5);
  assert.equal(button.textContent, "展开其余 1 项");
  resize(8);
  collapse.update();
  assert.equal(button.textContent, "展开其余 3 项");
  button.click();
  assert.equal(visible(), 8);
  assert.equal(attributes.get("aria-expanded"), "true");
  resize(4);
  collapse.update();
  assert.equal(button.hidden, true);
  resize(9);
  collapse.update();
  assert.equal(visible(), 9);
  button.click();
  assert.equal(visible(), 5);
  assert.equal(button.textContent, "展开其余 4 项");
});

test("a new directory page starts folded and collapsing returns focus from hidden rows", async () => {
  const { collapse, list, document, button, attributes, resize, visible } = await setup(7);
  assert.equal(attributes.get("aria-controls"), "directory-list");
  assert.match(attributes.get("aria-label"), /组织用户/);
  button.click();
  document.activeElement = list.children[6].child;
  button.click();
  assert.equal(document.activeElement, button);
  assert.equal(list.children[6].hidden, true);
  button.click();
  resize(6);
  collapse.reset();
  assert.equal(visible(), 5);
  assert.equal(attributes.get("aria-expanded"), "false");
});

test("the directory pager stays outside the folded page and the toggle precedes the rows", () => {
  const html = load("index.html");
  const pager = html.indexOf('id="directory-pager"');
  const toggle = html.indexOf('id="directory-list-collapse"');
  const list = html.indexOf('id="directory-list"');
  assert.ok(pager >= 0 && pager < toggle && toggle < list);
  assert.match(html.slice(toggle, list), /type="button" hidden>/);
});

test("directory auto-refresh keeps the current page expanded and search and pagination still reach the Hub", async () => {
  const elements = new Map();
  const document = { activeElement: null, getElementById: get, createElement: element };
  function element(id) {
    return {
      id, ownerDocument: document, children: [], handlers: {}, dataset: {}, value: "",
      classList: { toggle() {} },
      addEventListener(name, fn) { this.handlers[name] = fn; },
      setAttribute() {},
      getAttribute() { return null; },
      querySelector() { return {}; },
      options: [{}],
      contains(node) { return node === this || this.children.includes(node); },
      focus() { document.activeElement = this; },
      append(node) { this.insertBefore(node, null); },
      insertBefore(node, before) {
        const index = this.children.indexOf(node);
        if (index >= 0) this.children.splice(index, 1);
        this.children.splice(before ? this.children.indexOf(before) : this.children.length, 0, node);
        node.remove = () => this.children.splice(this.children.indexOf(node), 1);
      },
      replaceChildren() { this.children = []; },
    };
  }
  function get(id) {
    if (!elements.has(id)) elements.set(id, element(id));
    return elements.get(id);
  }
  const requests = [];
  const current = { overview: {}, revision: 0 };
  let now = 0;
  const context = {
    document, URLSearchParams, performance: { now: () => now },
    config: {
      getSession: () => current,
      request: async (_current, path) => {
        requests.push(path);
        const { searchParams } = new URL(path, "https://hub.example");
        const page = Number(searchParams.get("page"));
        const items = Array.from({ length: page === 1 ? 25 : 7 }, (_, index) => ({
          github_id: (page - 1) * 25 + index + 1, login: `user-${index}`, role: "member",
        }));
        return { items, total: 32 };
      },
      makeView: () => {
        const store = new Map();
        return {
          root: element(),
          fields: new Proxy({}, { get(_target, name) {
            if (!store.has(name)) store.set(name, element());
            return store.get(name);
          } }),
        };
      },
      text(target, value) { target.textContent = value; },
      badge() {}, count: String, errorMessage: (error) => { throw error; },
    },
  };
  vm.runInNewContext(source.replace("export ", "") + load("directory.js")
    .replace(/^import[^\n]+\n/, "").replace("export ", "") + "\nthis.directory = createDirectory(config);", context);

  const list = get("directory-list");
  const toggle = get("directory-list-collapse");
  const visible = () => list.children.filter((row) => !row.hidden).length;
  await context.directory.refresh(current);
  assert.equal(visible(), 5);
  toggle.handlers.click();
  assert.equal(visible(), 25);
  now += 16_000;
  await context.directory.refresh(current);
  assert.equal(visible(), 25);
  assert.equal(requests[1], "./users?page=1&page_size=25");

  const next = get("directory-next");
  assert.equal(next.disabled, false);
  next.handlers.click();
  await new Promise(setImmediate);
  assert.equal(requests[2], "./users?page=2&page_size=25");
  assert.equal(visible(), 5);
  assert.equal(toggle.textContent, "展开其余 2 项");
  assert.equal(get("directory-pager").hidden, false);
  assert.equal(get("directory-prev").disabled, false);

  get("directory-search").value = "haoye";
  get("directory-filters").handlers.submit({ preventDefault() {} });
  await new Promise(setImmediate);
  assert.equal(requests[3], "./users?page=1&page_size=25&q=haoye");
  assert.equal(visible(), 5);
});
