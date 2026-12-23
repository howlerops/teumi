// Cloud runs (PLAN 10.10): one `modron serve` container per run. The bridge
// builds the per-run environment at wake time (the account's git token is
// unsealed here and goes only to the container worker over https) and calls
// the container worker's /wake and /stop with WAKE_TOKEN. Nothing here is
// browser-facing: run rows never carry a token.

import type { Directory, GithubAccountRow, RunRow, ScheduleRow } from "./directory";
import { REPO_RE, isLoopback } from "./github";
import { openValue } from "./vault";

export const RUN_ID_RE = /^[a-z0-9-]{1,64}$/;
export const RUN_STATES = ["starting", "running", "sleeping", "stopped", "failed"] as const;
// Git refs and handoff refs: a conservative character set, no leading dash,
// no "..", at most 200 characters. The empty string means "not given".
const REF_RE = /^[A-Za-z0-9._/-]{1,200}$/;
const CONTAINER_CALL_MS = 10 * 1000;
// A stop lets the run hand its session off before the container ends.
const STOP_CALL_MS = 60 * 1000;
// A status poll rides on the run list, so it gives up sooner than a wake.
const STATUS_CALL_MS = 4 * 1000;

export interface RunsEnv {
  MODRON_TEST_HOOKS?: string;
  CONTAINER_URL?: string;
  WAKE_TOKEN?: string;
  HOST_TOKEN?: string;
  VAULT_KEY?: string;
}

// The container worker's base URL, or null when it is not usable. https only;
// plain http is accepted only for a loopback address under MODRON_TEST_HOOKS.
export function containerBase(env: RunsEnv): string | null {
  if (!env.CONTAINER_URL || !env.WAKE_TOKEN || !env.HOST_TOKEN) return null;
  let url: URL;
  try { url = new URL(env.CONTAINER_URL); } catch { return null; }
  if (url.search !== "" || url.hash !== "") return null;
  const local = env.MODRON_TEST_HOOKS !== undefined && url.protocol === "http:" && isLoopback(url);
  if (url.protocol !== "https:" && !local) return null;
  return url.href.replace(/\/$/, "");
}

// owner/name, the same shape the container entrypoint accepts.
export function validRepo(value: unknown): value is string {
  return typeof value === "string" && REPO_RE.test(value);
}

// "" (not given) or a ref from REF_RE that is not an option and has no "..".
export function validRef(value: unknown): value is string {
  if (typeof value !== "string") return false;
  if (value === "") return true;
  return REF_RE.test(value) && !value.startsWith("-") && !value.includes("..");
}

// The per-run environment the container worker takes (cloud/container
// src/worker.ts parseRunEnv). The field names are fixed by PLAN 10.10.
export function runEnvironment(
  runId: string,
  bridgeUrl: string,
  hostToken: string,
  row: { repo: string; branch: string },
  gitToken: string,
  handoffRef: string,
  task = "",
): Record<string, string> {
  return {
    // Left out when empty: a container worker from before tasks refuses it.
    ...(task === "" ? {} : { task }),
    run_id: runId,
    bridge_url: bridgeUrl,
    host_token: hostToken,
    repo: row.repo,
    branch: row.branch,
    git_token: gitToken,
    handoff_ref: handoffRef,
  };
}

// POST {container}{path} with the bearer and a JSON body. Ok on a 2xx answer.
// The reason is short and carries the status only, never the body.
export async function containerPost(
  env: RunsEnv,
  base: string,
  path: string,
  body: unknown,
): Promise<{ ok: true } | { ok: false; reason: string }> {
  let res: Response;
  try {
    res = await fetch(base + path, {
      method: "POST",
      headers: {
        authorization: "Bearer " + (env.WAKE_TOKEN ?? ""),
        "content-type": "application/json",
        "user-agent": "teumi-bridge",
      },
      body: JSON.stringify(body),
      redirect: "manual",
      signal: AbortSignal.timeout(path === "/stop" ? STOP_CALL_MS : CONTAINER_CALL_MS),
    });
  } catch {
    return { ok: false, reason: "container did not answer" };
  }
  if (res.status >= 200 && res.status < 300) return { ok: true };
  return { ok: false, reason: `container answered status ${res.status}` };
}

// POST {container}/status with the bearer and { run_id }: the container's
// running flag. null when the container worker did not give a usable answer,
// so the caller keeps the stored state rather than guessing.
export async function containerRunning(env: RunsEnv, base: string, runId: string): Promise<boolean | null> {
  let res: Response;
  try {
    res = await fetch(base + "/status", {
      method: "POST",
      headers: {
        authorization: "Bearer " + (env.WAKE_TOKEN ?? ""),
        "content-type": "application/json",
        "user-agent": "teumi-bridge",
      },
      body: JSON.stringify({ run_id: runId }),
      redirect: "manual",
      signal: AbortSignal.timeout(STATUS_CALL_MS),
    });
  } catch {
    return null;
  }
  if (res.status !== 200) return null;
  try {
    const body = (await res.json()) as { running?: unknown };
    return typeof body.running === "boolean" ? body.running : null;
  } catch {
    return null;
  }
}

// The run routes' config, or null: CONTAINER_URL (https), WAKE_TOKEN, HOST_TOKEN.
export type RunsConfig = RunsEnv & { base: string; hostToken: string };
export function runsConfig(env: RunsEnv): RunsConfig | null {
  const base = containerBase(env);
  if (base === null || !env.HOST_TOKEN) return null;
  return { ...env, base, hostToken: env.HOST_TOKEN };
}

// The GitHub token of an account, or null when the row cannot be opened.
export async function unsealGithubToken(env: RunsEnv, row: GithubAccountRow): Promise<string | null> {
  if (!env.VAULT_KEY) return null;
  try {
    return await openValue(env.VAULT_KEY, row.id, { nonce: new Uint8Array(row.nonce), ciphertext: new Uint8Array(row.ciphertext) });
  } catch {
    return null;
  }
}

// The parts of the Directory these use, called on the object itself or on a
// stub of it.
type Runs = Pick<Directory, "putRun" | "setRunState">;

// What a new run starts from. "" where it was not given.
export type RunStart = { repo: string; branch: string; handoff_ref: string; task: string };

// Stores a run and wakes its container. A failed wake is on the row.
export async function launchRun(
  config: RunsConfig,
  dir: Runs,
  origin: string,
  account: GithubAccountRow,
  token: string,
  start: RunStart,
  now: number,
): Promise<string> {
  const run: RunRow = {
    id: crypto.randomUUID(),
    repo: start.repo,
    account_id: account.id,
    branch: start.branch,
    state: "starting",
    reason: null,
    created_at: now,
    session_id: null,
    handoff_ref: start.handoff_ref,
  };
  await dir.putRun(run);
  const wake = await containerPost(config, config.base, "/wake",
    runEnvironment(run.id, origin, config.hostToken, run, token, run.handoff_ref, start.task));
  if (!wake.ok) await dir.setRunState(run.id, "failed", "wake failed: " + wake.reason);
  return run.id;
}

// The task a run starts with: text of at most 8000 characters.
export const TASK_MAX = 8000;
export function validTask(value: unknown): value is string {
  return typeof value === "string" && value.length <= TASK_MAX && !value.includes("\u0000");
}

// --- schedules ---

export const SCHEDULE_LIMIT = 20;
const DAY_MINUTES = 24 * 60;

export function validZone(zone: string): boolean {
  try { new Intl.DateTimeFormat("en", { timeZone: zone }); return true; } catch { return false; }
}

// What the clocks of `zone` are ahead of UTC at `at`, in milliseconds.
function zoneOffset(at: number, zone: string): number {
  const parts = new Intl.DateTimeFormat("en-US", {
    timeZone: zone, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric",
    hour: "numeric", minute: "numeric", second: "numeric",
  }).formatToParts(new Date(at));
  const n = (type: string) => Number(parts.find((p) => p.type === type)?.value);
  const local = Date.UTC(n("year"), n("month") - 1, n("day"), n("hour"), n("minute"), n("second"));
  return local - Math.floor(at / 1000) * 1000;
}

// The first firing after `now`; null for a schedule that fires once. Whole
// days keep their time on the clock of the schedule's zone when it moves.
export function nextAt(row: Pick<ScheduleRow, "next_at" | "every_minutes" | "zone">, now: number): number | null {
  if (row.every_minutes === null) return null;
  const step = row.every_minutes * 60 * 1000;
  let next = row.next_at + Math.max(1, Math.floor((now - row.next_at) / step) + 1) * step;
  if (row.every_minutes % DAY_MINUTES === 0) {
    next += zoneOffset(row.next_at, row.zone) - zoneOffset(next, row.zone);
    if (next <= now) next += step;
  }
  return next;
}
