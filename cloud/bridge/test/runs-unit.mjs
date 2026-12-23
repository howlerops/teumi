// Cloud runs and schedules from the owner's computer (/api/host/runs,
// /api/host/schedules), in plain node: the Directory over node:sqlite, GitHub
// and the container worker as a stub of fetch. Run: node test/runs-unit.mjs
import { DatabaseSync } from "node:sqlite";
import { check, finish } from "./in-node.mjs";

const { Directory, default: router } = await import("../src/index.ts");
const { nextAt } = await import("../src/runs.ts");

const db = new DatabaseSync(":memory:");
const sql = {
  exec(text, ...given) {
    const values = given.map((v) => (v instanceof ArrayBuffer ? new Uint8Array(v) : v));
    const statement = db.prepare(text);
    const reads = /^\s*(SELECT|PRAGMA)/i.test(text);
    const rows = reads ? statement.all(...values) : [];
    const changes = reads ? 0 : Number(statement.run(...values).changes);
    return { toArray: () => rows, one: () => rows[0], rowsWritten: changes, [Symbol.iterator]: () => rows[Symbol.iterator]() };
  },
};
let alarm = null;
const storage = {
  sql,
  setAlarm: async (at) => { alarm = at; },
  deleteAlarm: async () => { alarm = null; },
};
const env = {
  OWNER_TOKEN: "owner", HOST_TOKEN: "host", VAULT_KEY: "vault", WAKE_TOKEN: "wake", CONTAINER_URL: "https://container.test",
};
const directory = new Directory({ storage, blockConcurrencyWhile: (f) => f() }, env);
env.DIRECTORY = { idFromName: (name) => name, get: () => directory };

const container = [];
let running = true;
let refuses = false;
globalThis.fetch = async (url, init) => {
  const path = new URL(url).pathname;
  if (new URL(url).hostname === "api.github.com") {
    return Response.json({ login: init.headers.authorization.includes("two") ? "acme" : "jo" });
  }
  container.push({ path, body: JSON.parse(init.body) });
  if (refuses) return new Response("no", { status: 500 });
  return Response.json({ running });
};
const lastWake = () => container.filter((c) => c.path === "/wake").at(-1).body;

const call = async (method, path, body, token = "host", headers = {}) => {
  const res = await router.fetch(new Request("https://bridge.test" + path, {
    method,
    headers: { authorization: "Bearer " + token, "content-type": "application/json", ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
  }), env);
  const text = await res.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* text */ }
  return { status: res.status, text, json };
};

const signIn = await router.fetch(new Request("https://bridge.test/auth", {
  method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ token: "owner" }),
}), env);
const cookie = signIn.headers.get("set-cookie").split(";")[0];
const addAccount = (token) =>
  call("POST", "/api/github/accounts", { token }, "", { cookie, origin: "https://bridge.test" });

check("a wrong token is refused", (await call("GET", "/api/host/runs", undefined, "other")).status === 401);
const none = await call("POST", "/api/host/runs", { repo: "jo/app" });
check("without a GitHub account it says where to add one", none.status === 409 && none.text.includes("portal"), none.text);
check("an account is added", (await addAccount("token-one")).status === 201);

const made = await call("POST", "/api/host/runs", { repo: "jo/app", branch: "main", task: " fix it\nplease " });
check("a run starts with its task", made.status === 201 && lastWake().task === "fix it\nplease", made.text);
check("with the only account's token", lastWake().git_token === "token-one" && lastWake().bridge_url === "wss://bridge.test");
const plain = await call("POST", "/api/host/runs", { repo: "jo/app", handoff_ref: "modron/handoff/x" });
check("a run without a task names none", plain.status === 201 && !("task" in lastWake()) && lastWake().handoff_ref === "modron/handoff/x");

await addAccount("token-two");
const which = await call("POST", "/api/host/runs", { repo: "other/app" });
check("with two accounts it asks which", which.status === 409 && which.text.includes("jo, acme"), which.text);
await call("POST", "/api/host/runs", { repo: "Acme/app" });
check("unless the repository belongs to one", lastWake().git_token === "token-two");
await call("POST", "/api/host/runs", { repo: "other/app", account: "acme" });
check("or one is named", lastWake().git_token === "token-two" && lastWake().repo === "other/app");
for (const bad of [{ repo: "x" }, { repo: "a/b", branch: "-x" }, { repo: "a/b", task: "x".repeat(8001) }, { repo: "a/b", extra: 1 }]) {
  check("refused: " + JSON.stringify(bad).slice(0, 40), (await call("POST", "/api/host/runs", bad)).status === 400);
}

const id = made.json.id;
await directory.linkRunSession(id, "11111111-1111-4111-8111-111111111111");
let listed = (await call("GET", "/api/host/runs")).json;
check("the list has the session", listed.runs.find((r) => r.id === id).session_id.startsWith("1111"));
check("no answer carries a token", !JSON.stringify(listed).includes("token-"));
running = false;
await call("GET", "/api/host/runs");
listed = (await call("GET", "/api/host/runs")).json;
check("a container that ended puts its run to sleep", listed.runs.find((r) => r.id === id).state === "sleeping");
running = true;
const woken = await call("POST", `/api/host/runs/${id}/wake`);
check("a wake goes on with the run's own session", woken.json.state === "starting" && lastWake().handoff_ref.startsWith("1111"));
check("and does not start its task again", !("task" in lastWake()));
check("a stop is passed on", (await call("POST", `/api/host/runs/${id}/stop`)).json.state === "stopped" && container.at(-1).path === "/stop");
check("an unknown run is not found", (await call("POST", "/api/host/runs/nope/stop")).status === 404);

running = false;
db.exec(`UPDATE runs SET created_at = 0 WHERE id = '${plain.json.id}'`);
listed = (await call("GET", "/api/host/runs")).json;
const dead = listed.runs.find((r) => r.id === plain.json.id);
check("a run whose container ended before a session failed", dead.state === "failed" && dead.reason.includes("before the session"));
running = true;

// --- schedules ---
const hour = 3600 * 1000;
const soon = Date.now() + hour;
const plan = (more) => ({ repo: "jo/app", task: "check the build", at: new Date(soon).toISOString(), ...more });
const daily = await call("POST", "/api/host/schedules", plan({ every_minutes: 1440, zone: "America/Phoenix" }));
check("a schedule is stored and armed", daily.status === 201 && alarm === soon, daily.text);
const once = await call("POST", "/api/host/schedules", plan({ at: new Date(soon + 1000).toISOString() }));
for (const bad of [{ task: " " }, { at: "never" }, { at: new Date(0).toISOString() }, { every_minutes: 5 }, { every_minutes: 1440, zone: "Mars" }]) {
  check("refused: " + JSON.stringify(bad), (await call("POST", "/api/host/schedules", plan(bad))).status === 400);
}
const before = container.length;
await directory.fireSchedules(soon - 1);
check("nothing starts early", container.length === before);
await directory.fireSchedules(soon + 2000);
listed = (await call("GET", "/api/host/runs")).json;
check("both start when due, with their task", container.filter((c) => c.body.task === "check the build").length === 2);
check("the one that repeats stays, a day later", listed.schedules.length === 1 && listed.schedules[0].id === daily.json.id
  && Date.parse(listed.schedules[0].next_at) === soon + 24 * hour && alarm === soon + 24 * hour);

await call("DELETE", "/api/github/accounts/" + directoryAccount("jo"), undefined, "", { cookie, origin: "https://bridge.test" });
await directory.fireSchedules(soon + 24 * hour);
listed = (await call("GET", "/api/host/runs")).json;
check("one that cannot start says why and stays", listed.schedules[0].problem.includes("GitHub account"));
check("it is removed", (await call("DELETE", "/api/host/schedules/" + daily.json.id)).status === 204 && alarm === null);
check("once", (await call("DELETE", "/api/host/schedules/" + once.json.id)).status === 404);
refuses = true;
const failed = await call("POST", "/api/host/runs", { repo: "acme/app" });
check("a container that does not start is said", failed.json.state === "failed" && failed.json.reason.includes("500"));

function directoryAccount(login) {
  return db.prepare("SELECT id FROM github_accounts WHERE login = ?").get(login).id;
}

// Berlin leaves summer time on 2026-10-25: 09:00 there stays 09:00.
const summer = Date.parse("2026-10-24T07:00:00Z");
const berlin = { next_at: summer, every_minutes: 1440, zone: "Europe/Berlin" };
check("a daily one keeps its time of day", nextAt(berlin, summer) === Date.parse("2026-10-25T08:00:00Z"));
check("missed days are not made up", nextAt(berlin, summer + 5 * 24 * hour + 1) === Date.parse("2026-10-30T08:00:00Z"));
check("an hourly one keeps its step", nextAt({ ...berlin, every_minutes: 60 }, summer + hour) === summer + 2 * hour);
check("one without a step fires once", nextAt({ ...berlin, every_minutes: null }, summer) === null);

finish();
