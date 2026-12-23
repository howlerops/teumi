// Published pages (README "Pages"), run in plain node: the Durable Object
// class over a Map, no wrangler. Run: node test/pages-unit.mjs
import { registerHooks } from "node:module";

registerHooks({
  resolve(name, context, next) {
    if (name === "cloudflare:workers") {
      const text = "export class DurableObject { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }";
      return { url: "data:text/javascript," + encodeURIComponent(text), shortCircuit: true };
    }
    return next(name.startsWith("./") && !name.endsWith(".ts") ? name + ".ts" : name, context);
  },
});
const { SessionBridge, default: router } = await import("../src/index.ts");

let failed = 0;
function check(what, ok, detail = "") {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}${ok ? "" : " " + detail}`);
  if (!ok) failed += 1;
}

const objects = new Map();
const env = { PUBLISH_TOKEN: "publish" };
env.BRIDGE = {
  idFromName: (name) => name,
  get(name) {
    if (!objects.has(name)) {
      const stored = new Map();
      const storage = {
        get: async (key) => Array.isArray(key)
          ? new Map(key.filter((k) => stored.has(k)).map((k) => [k, stored.get(k)]))
          : stored.get(key),
        put: async (key, value) => {
          for (const [k, v] of typeof key === "string" ? [[key, value]] : Object.entries(key)) {
            if (JSON.stringify(v).length > 128 * 1024) throw new Error("value too large");
            stored.set(k, structuredClone(v));
          }
        },
        delete: async (keys) => [keys].flat().forEach((k) => stored.delete(k)),
        list: async ({ prefix }) => new Map([...stored].filter(([k]) => k.startsWith(prefix))),
        getAlarm: async () => null,
        setAlarm: async () => {},
      };
      const object = new SessionBridge({ storage, getWebSockets: () => [] }, env);
      object.stored = stored;
      objects.set(name, object);
    }
    return objects.get(name);
  },
};

const KEY = "0123456789abcdef0123456789abcdef";
const call = (path, init) => router.fetch(new Request("https://bridge.test" + path, init), env);
const publish = (body, token = "publish") => call("/pages/" + KEY, {
  method: "POST",
  headers: { authorization: "Bearer " + token, "content-type": "application/json" },
  body: JSON.stringify(body),
});
const keys = () => [...objects.get(KEY).stored.keys()];

check("a wrong token is refused", (await publish({}, "other")).status === 401);

const html = "<!doctype html><title>Größe</title><p>" + "ä€𝄞 ".repeat(40000) + "</p>";
const first = await (await publish({ title: "t", content_md: "text", content_html: html })).json();
check("the answer says the document is shown", first.html === true);
const shown = await call("/p/" + first.id);
check("a document comes back as it was, across its pieces", (await shown.text()) === html);
const csp = shown.headers.get("content-security-policy");
check("it is sandboxed and loads nothing", csp.startsWith("sandbox allow-scripts") && !csp.includes("allow-same-origin")
  && csp.includes("default-src 'none'") && !csp.includes("http"), csp);
check("it is stored in pieces", keys().filter((k) => k.startsWith("html:")).length > 1);

const again = await (await publish({ id: first.id, content_html: "<p>two</p>" })).json();
check("sharing again keeps the address", again.id === first.id && (await (await call("/p/" + again.id)).text()) === "<p>two</p>");
check("the old pieces are gone", keys().filter((k) => k.startsWith("html:")).length === 1, keys().join());
const other = await (await publish({ id: "not-there", content_html: "x" })).json();
check("an unknown id gets a new page", other.id !== "not-there");

const text = await (await publish({ title: "<t>", content_md: "a <b>\n\nc" })).json();
const page = await (await call("/p/" + text.id)).text();
check("text alone is shown as text", text.html === false && page.includes("<p>a &lt;b&gt;</p><p>c</p>"), page);

check("text over 96 KB is refused", (await publish({ content_md: "x".repeat(97 * 1024) })).status === 413);
check("a document over 1 MB is refused", (await publish({ content_html: "x".repeat(1024 * 1024 + 1) })).status === 413);

for (const [k, v] of objects.get(KEY).stored) if (k.startsWith("page:")) v.ts = 0;
await objects.get(KEY).alarm();
check("an expired page leaves nothing", keys().length === 0, keys().join());
check("and its address is gone", (await call("/p/" + first.id)).status === 404);

console.log(failed === 0 ? "all passed" : failed + " failed");
process.exit(failed === 0 ? 0 : 1);
