// Lets a test import src/*.ts in plain node: `cloudflare:workers` is a small
// stand-in, and imports without an extension find the .ts file.
import { registerHooks } from "node:module";

registerHooks({
  resolve(name, context, next) {
    if (name === "cloudflare:workers") {
      const text = "export class DurableObject { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }";
      return { url: "data:text/javascript," + encodeURIComponent(text), shortCircuit: true };
    }
    return next(name.startsWith("./") && !/\.m?[jt]s$/.test(name) ? name + ".ts" : name, context);
  },
});

let failed = 0;
export function check(what, ok, detail = "") {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}${ok ? "" : " " + detail}`);
  if (!ok) failed += 1;
}
export function finish() {
  console.log(failed === 0 ? "all passed" : `${failed} failed`);
  process.exit(failed === 0 ? 0 : 1);
}
