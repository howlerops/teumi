# Remote control - `teumi serve`

The remote-control server (Phases 2+3) runs the Teumi engine as a
long-lived process so clients anywhere (desktop, phone, another machine)
can submit tasks, watch the live stream, answer approvals, and interrupt
runs. Sessions are server-owned: a client disconnecting never touches a
running task, and a run keeps going with zero clients attached.

```
+----------------+        WebSocket (JSON frames)      +----------------------+
| remote client  | <-----------------------------------> |    teumi serve      |
| (app/web)      |                                       |  SessionHub          |
+----------------+                                       |  - broadcast/seq     |
                                                         |  - approvals         |
+----------------+        Unix socket (NDJSON frames)    |  - interrupt         |
| local client   | <-----------------------------------> |  - per-session engine|
+----------------+                                       +----------+-----------+
                                                                    | BroadcastingStore
                                                              (persist + fan out)
```

## Wire protocol

One vocabulary for both transports: `teumi-protocol::Frame`, tagged
`type` in snake_case, serialized as JSON.

- WebSocket: one JSON `Frame` per text message (default
  `ws://127.0.0.1:7699`, override with `--listen <ADDR>` or disable with
  `--listen disabled`).
- Unix socket: one JSON `Frame` per line (NDJSON) on `~/.teumi/serve.sock`
  (`--socket <PATH>` picks another). When a server already answers there, the
  next one listens on `~/.teumi/run/serve-<pid>.sock` instead. The `.json`
  file next to a socket names the server's process and folder.

Every connection starts with a `hello` frame and gets `welcome`:

```json
-> {"id":1,"type":"hello","client":"my-client","protocol":1}
<- {"id":1,"seq":0,"type":"welcome","server_version":"0.1.2","protocol":1}
```

Server-to-client event frames carry a per-session monotonic `seq`. The
server deduplicates the snapshot/live overlap for you: an `attach` holds
the session's append lock across "load the log + read the watermark" and
drops any buffered frame at or below it, so the snapshot plus the
buffered live frames tile exactly. If the server's buffer overflows
while your socket is slow you get an explicit `error` frame (re-`attach`
to resync) instead of silently missing frames.

### The 60-second client

```json
-> {"id":2,"type":"submit","task":"fix the flaky test"}
<- {"seq":1,"session":"<uuid>","type":"event","event":{"type":"task","text":"fix the flaky test"}}
<- {"seq":2,"session":"<uuid>","type":"delta","delta":{"kind":"text","text":"looking..."}}
<- {"seq":3,"session":"<uuid>","type":"tool","activity":{"kind":"start","name":"bash"}}
<- {"seq":9,"session":"<uuid>","type":"turn_done","summary":{...}}
```

Commands: `submit` (session_id omitted starts a new session; the
submitting connection is attached automatically), `attach`
(`last_seq`-based catch-up, answered by `snapshot`), `detach`,
`interrupt`, `approve` (first responder wins), `set_config`
(model/provider/sandbox/approval mode/allow/deny/persona/goal for future
turns), `fork`, `new_session`, `list_sessions`, `delete_session`,
`create_task` / `get_task_status` / `merge_task` (worktree tasks),
`automations_list` / `automation_add` / `automation_remove`,
`remote_control` (open a tunnel), `publish_page` (share an answer),
`auth_providers_req` (provider status rows), `persist_router` (write
router defaults), `ping`. Every failure answers `error` with a
machine-readable `kind` (auth / not_found / conflict / forbidden / other).

## Pairing (remote auth)

The Unix socket is trusted -- no token. A loopback `--listen` bind is
trusted too UNLESS you pass `--require-token`. Any non-loopback bind, and
any bind with `--require-token`, requires a device token in the `hello`
frame.

Trust follows the listening address, not the peer. A reverse proxy or
tunnel in front of a loopback bind (tailscale serve, cloudflared, nginx)
makes every remote client look like a loopback peer, so ALWAYS pass
`--require-token` when anything proxies to the listener.

Browsers: a WebSocket upgrade that carries an `Origin` header is refused
with 403 unless the origin was allowed with `--allow-origin <origin>`
(repeatable, exact match). This stops a web page you happen to visit from
driving a local server. Native clients send no `Origin` and are unaffected.

```sh
teumi pair myphone     # mint + print a 32-char token (stored 0600)
teumi pair list        # paired devices
teumi pair revoke myphone
```

The token lives in `~/.teumi/clients/<name>.token` as
`{"name", "token", "created_at"}`. Send it with every remote hello:

```json
{"id":1,"type":"hello","client":"myphone","protocol":1,"token":"<32 chars>"}
```

Tokens are shown once at mint time; revoke stops the device at the next
hello. `teumi serve` on the default socket writes `~/.teumi/serve.pid`, and
removes the socket + pid file on ctrl+c.

Servers share the sessions directory. The one a session is open in holds
`<sessions dir>/<id>.lock`; another refuses to attach to or run it (error kind
`conflict`) until that server stops or deletes the session.

## Runbooks

### Tailscale

Recommended: bind the tailnet IP directly. The address is non-loopback,
so device tokens are required automatically, and WireGuard encrypts the
link.

```sh
teumi serve --listen 100.101.102.103:7699   # your tailscale IPv4
teumi pair myphone                          # token for the hello frame
```

Alternative: bind loopback and let `tailscale serve` terminate TLS in
front of it. The proxy makes every tailnet peer look like loopback, so
`--require-token` is mandatory:

```sh
teumi serve --listen 127.0.0.1:7699 --require-token &
teumi pair myphone
tailscale serve --bg --https=443 http://127.0.0.1:7699
```

Clients connect to `wss://<machine>.<tailnet>.ts.net` and send the token
in their hello frame.

### Cloudflare Tunnel

Run the server loopback-only WITH `--require-token` and put a
`cloudflared` sidecar in front (TLS terminates at Cloudflare's edge).
Without `--require-token` the tunnel hostname is an unauthenticated
full-control endpoint for anyone who learns it.

```sh
teumi serve --listen 127.0.0.1:7699 --require-token &
teumi pair myphone

# quick tunnel (ephemeral URL, fine for trying it out):
cloudflared tunnel --url http://127.0.0.1:7699

# named tunnel (stable hostname):
cloudflared tunnel create teumi
cloudflared tunnel route dns teumi teumi.example.com
cat > ~/.cloudflared/config.yml <<'YAML'
tunnel: teumi
credentials-file: /Users/you/.cloudflared/<tunnel-id>.json
ingress:
  - hostname: teumi.example.com
    service: http://127.0.0.1:7699
  - service: http_status:404
YAML
cloudflared tunnel run teumi
```

Clients connect to `wss://teumi.example.com` with their device token.
For defense in depth, also put a Cloudflare Access application in front
of the hostname; Access authenticates the person, the device token
authenticates the client to teumi.

### Share links (/remote-control)

`/remote-control <bridge-url>` opens an outbound tunnel to the relay and
prints a share URL containing a random key. Anyone holding that URL can
watch the shared session and submit, interrupt, and answer approvals on
it - treat the URL like a password and share it only over a private
channel. A share link cannot change configuration, set API keys, manage
automations, delete or list other sessions, or open further tunnels.

### Approvals from elsewhere

Teumi runs in yolo mode by default on your own machine. That default does not
extend to people or devices that are somewhere else. A connection counts as
elsewhere when it comes through a tunnel (a share link or the portal, whatever
the role) or when it had to present a device token (any non-loopback address,
and every connection under `--require-token`, including one from this machine).

- **Watching changes nothing.** The session keeps its mode.
- **Acting makes the session ask.** When someone elsewhere submits, steers, queues,
  starts a subtask or a review, runs a shell line, decides a plan, sets a goal or arms a wake in a session that is in
  yolo only by default, the session switches to `ask` for everyone, also in a run already
  under way. Everyone attached sees a note, and the mode is saved with the session.
- **What they create asks.** New sessions, forks, handoffs and worktree tasks started from
  elsewhere are in `ask`, and so are automations added from elsewhere.
- **To go back,** use `/mode yolo` or Shift+Tab at your machine.

If you chose yolo yourself (`--yolo`, `--approval-mode yolo`, `[permissions] mode =
"yolo"` or `/mode yolo`), it covers remote clients too. Anyone with the share link can
then run commands on your machine without being asked, so choose it with that in mind.

The bridge URL must be `wss://` (or `https://` for publishing) for any
host. Plaintext `ws://` (or `http://`) is accepted only when the host is
loopback (`localhost`, `127.0.0.0/8`, `[::1]`); any other host is refused,
because the share key, publish token and transcript would cross the
network in clear.

### Open at start (`serve --remote-control`)

`teumi serve --remote-control <bridge-url>` opens the tunnel itself, when
the server starts, with no client attached. `TEUMI_REMOTE_CONTROL` sets the
same thing from the environment; the flag wins when both are set. The bridge
URL must be `ws://` or `wss://` (the same rule as `/remote-control`), and
plaintext `ws://` only for a loopback host. A bad URL exits non-zero before
anything is bound.

At start, after the listeners are up, the server picks the session for the
tunnel: the most recently updated session in its store that is not a worktree
task's, or a new one when there is none. The store records no working
directory, so "the session for this directory" means "the session in this
server's store": run one serve per repository. The tunnel then starts through
the same code the `remote_control` frame uses, with the same checks, the same
`TEUMI_HOST_TOKEN` and the same portal registration.

The project marker rule is the one `/remote-control` uses: the agent is handed
its working directory, so that directory must be a project, not an empty one.
A `.teumi` directory marks it. With the flag, serve creates `.teumi` when the
working directory is a git repository (a `.git` directory or worktree file) and
logs that it did; a directory that is neither, with no marker, is refused.

The share URL is logged at info level. `--share-url-file <path>` also writes it
to that file, mode 0600, so a launcher can read it. The file needs the flag.

A tunnel reconnects on its own, however it was opened (at start or by a
`remote_control` frame). When the socket drops, or the bridge cannot be reached,
the tunnel redials with exponential backoff and jitter: 1 s, doubling, capped at
60 s, each delay jittered between half and all of its nominal value. A
connection that stayed up 30 s resets the schedule. Every redial reuses the same
share key and session, so existing share links, portal entries and invites keep
working; each new connection re-registers the portal entry (the entry is removed
when the socket drops and put back on reconnect) and sends viewers a fresh
snapshot. The redials log at info, at most one line per attempt, and once a
minute while they sit at the cap. Redialling stops when the tunnel is stopped,
when its session is deleted, or when the server shuts down. A bridge that
refuses the host token (401 or 403) ends the tunnel for good, logged once at
error with the fix (set `TEUMI_HOST_TOKEN` to the bridge's `HOST_TOKEN`); it is
never retried. The server keeps running either way.

```sh
TEUMI_HOST_TOKEN=... teumi serve --listen 127.0.0.1:7699 \
  --remote-control wss://bridge.howlerops.com \
  --share-url-file ~/.teumi/share-url
```

## Notes and limits

- Sessions and transcripts are the shared JSONL store
  (`~/.teumi/sessions`): `teumi sessions list`, `--resume`, and the
  app see everything the server creates.
- Attach snapshots carry the full persisted log plus the live view
  (streaming buffers, grouped tool activity, pending approval, cumulative
  usage, model/provider/goal labels).
- Approve-rest: answering one request with `allow_all` auto-approves
  every later mutating call in that session (the app's `a`).
- A run whose task panics would leave the run slot occupied until restart;
  engine failures are reported as `turn_failed` frames, never slots.
- v1 wire format is JSON over WS/NDJSON; a binary codec can replace the
  framing later without touching `teumi-protocol`.
