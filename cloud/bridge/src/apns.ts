// Alerts for the phone app, through Apple's push service (cloud/bridge/README.md
// "Alerts on an iPhone"). Nothing here touches storage; sendApple is the only
// one that reaches the network. This file imports nothing, so
// test/apns-unit.mjs can load it directly under Node's type stripping.
// Secrets (Worker): APNS_KEY (the .p8 file's text), APNS_KEY_ID, APNS_TEAM_ID.
// Never logged.

const enc = new TextEncoder();

// The phone app's id, which its alerts are for.
export const APPLE_TOPIC = "dev.howlerops.teumi";
// Apple takes a sign-in for an hour, and refuses one that changes more often
// than every 20 minutes.
export const APPLE_SIGN_IN_MS = 40 * 60 * 1000;
// How long Apple tries a phone that is off or has no network.
const KEEP_S = 3600;

const HOSTS: Record<string, string> = {
  production: "https://api.push.apple.com",
  sandbox: "https://api.sandbox.push.apple.com",
};

export interface AppleKey {
  key: string; // the .p8 file's text
  keyId: string;
  teamId: string;
}

// A phone's address as it is kept: apns://production/<token>, or
// apns://sandbox/<token> for a build that Apple did not hand out. The token is
// the hexadecimal name Apple gave the phone.
export function appleAddress(endpoint: string): { host: string; token: string } | null {
  const m = /^apns:\/\/(production|sandbox)\/([0-9a-f]{64,200})$/.exec(endpoint);
  return m ? { host: HOSTS[m[1]], token: m[2] } : null;
}

function b64url(bytes: Uint8Array): string {
  let s = "";
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

// The sign-in at Apple's push service: an ES256 JWT of the team's push key.
export async function appleSignIn(key: AppleKey, nowMs: number): Promise<string> {
  const der = key.key.split("\n").filter((line) => !line.startsWith("-----")).join("").replace(/\s/g, "");
  const signer = await crypto.subtle.importKey(
    "pkcs8",
    Uint8Array.from(atob(der), (c) => c.charCodeAt(0)),
    { name: "ECDSA", namedCurve: "P-256" },
    false,
    ["sign"],
  );
  const part = (value: unknown) => b64url(enc.encode(JSON.stringify(value)));
  const input = part({ alg: "ES256", kid: key.keyId.trim() }) + "." +
    part({ iss: key.teamId.trim(), iat: Math.floor(nowMs / 1000) });
  const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, signer, enc.encode(input));
  return input + "." + b64url(new Uint8Array(sig));
}

// What an alert says, by its kind. It shows on a locked phone, so it never has
// the chat's words: not its title (often the first message), not the command
// that waits, not an error's text. The app shows those once it is open.
const SAYS: Record<string, string> = {
  approval: "A chat waits for your approval.",
  plan: "A plan is ready for you.",
  done: "A chat has finished.",
  failed: "A chat stopped with an error.",
  wake: "A planned run has started.",
  paused: "A chat is paused.",
};

// The alert's payload: the chat and the kind are for the app, which opens that
// chat on a press.
export function applePayload(session: string, kind: string): string {
  return JSON.stringify({
    aps: {
      alert: { title: "Teumi", body: SAYS[kind] ?? "There is news in a chat." },
      sound: "default",
      "thread-id": session,
    },
    session,
    kind,
  });
}

// What became of one alert. gone: the phone does not have the app any more, or
// the address was never one of this app.
export type AppleOutcome = { status: number; gone: boolean };

// Sends one alert. A newer one of the same kind takes the place of an older one
// that was not looked at. Never logs the address, the sign-in or the answer.
export async function sendApple(
  endpoint: string,
  note: { session: string; kind: string },
  signIn: string,
  nowMs: number,
  testOrigin?: string,
): Promise<AppleOutcome> {
  const to = appleAddress(endpoint);
  if (!to) return { status: 0, gone: true };
  const res = await fetch(`${testOrigin ?? to.host}/3/device/${to.token}`, {
    method: "POST",
    headers: {
      authorization: "bearer " + signIn,
      "apns-topic": APPLE_TOPIC,
      "apns-push-type": "alert",
      "apns-priority": "10",
      "apns-expiration": String(Math.floor(nowMs / 1000) + KEEP_S),
      "apns-collapse-id": `${note.session}:${note.kind}`,
      "content-type": "application/json",
    },
    body: applePayload(note.session, note.kind),
  });
  const reason = res.ok ? "" : (await res.text().catch(() => "")).slice(0, 256);
  if (res.ok) await res.body?.cancel();
  const gone = res.status === 410 || (res.status === 400 && /"(BadDeviceToken|DeviceTokenNotForTopic)"/.test(reason));
  return { status: res.status, gone };
}
