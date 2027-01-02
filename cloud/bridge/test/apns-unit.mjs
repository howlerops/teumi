// Unit checks for src/apns.ts. No Worker runs here:
//   node --experimental-strip-types test/apns-unit.mjs   (from cloud/bridge)
import { webcrypto } from "node:crypto";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const { appleAddress, applePayload, appleSignIn, sendApple } = await import(join(here, "..", "src", "apns.ts"));
const { NOTIFY_KINDS } = await import(join(here, "..", "src", "push.ts"));

let failures = 0;
const check = (name, ok, detail = "") => {
  console.log((ok ? "PASS " : "FAIL ") + name + (ok || !detail ? "" : " -- " + detail));
  if (!ok) failures++;
};
const token = "0123456789abcdef".repeat(4);
const session = "3b241101-e2bb-4255-8caf-4136c566a962";

check("a phone's address is read", appleAddress("apns://production/" + token)?.host === "https://api.push.apple.com");
check("so is a development build's", appleAddress("apns://sandbox/" + token)?.host === "https://api.sandbox.push.apple.com");
for (const bad of [
  "apns://elsewhere/" + token, "apns://production/" + token.slice(1), "apns://production/" + token + "/..",
  "apns://production/" + token.toUpperCase(), "https://api.push.apple.com/3/device/" + token,
  "apns://production/" + token + "\n", "apns://production/" + "0".repeat(201),
]) check("refused: " + JSON.stringify(bad).slice(0, 60), appleAddress(bad) === null);

for (const kind of NOTIFY_KINDS) {
  const payload = JSON.parse(applePayload(session, kind));
  check(`${kind}: general words, the chat and the kind`,
    payload.session === session && payload.kind === kind && payload.aps["thread-id"] === session &&
    payload.aps.alert.title === "Teumi" && payload.aps.alert.body !== "There is news in a chat.", JSON.stringify(payload));
}

const pair = await webcrypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
const der = Buffer.from(await webcrypto.subtle.exportKey("pkcs8", pair.privateKey)).toString("base64");
const p8 = `-----BEGIN PRIVATE KEY-----\n${der.match(/.{1,64}/g).join("\n")}\n-----END PRIVATE KEY-----\n`;
const now = 1_798_916_400_000;
const signIn = await appleSignIn({ key: p8, keyId: "ABC123DEFG", teamId: "TEAM123456\n" }, now);
const [head, claims, sig] = signIn.split(".");
const read = (part) => JSON.parse(Buffer.from(part, "base64url").toString());
check("the sign-in names the key", read(head).alg === "ES256" && read(head).kid === "ABC123DEFG");
check("and the team and the time", read(claims).iss === "TEAM123456" && read(claims).iat === now / 1000);
check("and is signed with the key", await webcrypto.subtle.verify(
  { name: "ECDSA", hash: "SHA-256" }, pair.publicKey, Buffer.from(sig, "base64url"), Buffer.from(head + "." + claims)));

const real = globalThis.fetch;
let asked;
const answer = (status, body = null) => { globalThis.fetch = async (url, init) => { asked = { url, init }; return new Response(body, { status }); }; };
const go = () => sendApple("apns://production/" + token, { session, kind: "approval" }, signIn, now);
answer(200);
const sent = await go();
check("an alert goes to Apple", sent.status === 200 && !sent.gone && asked.url === "https://api.push.apple.com/3/device/" + token);
check("for this app, at once, in place of an older one",
  asked.init.headers["apns-topic"] === "dev.howlerops.teumi" && asked.init.headers["apns-priority"] === "10" &&
  asked.init.headers["apns-collapse-id"].length <= 64 && asked.init.headers["apns-expiration"] === String(now / 1000 + 3600));
answer(410, '{"reason":"Unregistered"}');
check("a phone without the app is gone", (await go()).gone);
answer(400, '{"reason":"BadDeviceToken"}');
check("so is an address that is none", (await go()).gone);
answer(400, '{"reason":"BadExpirationDate"}');
check("another 400 is not the phone's fault", !(await go()).gone);
answer(403, '{"reason":"InvalidProviderToken"}');
check("nor is a refused key", !(await go()).gone);
globalThis.fetch = real;

console.log(failures === 0 ? "ALL PASS" : failures + " FAILED");
process.exit(failures === 0 ? 0 : 1);
