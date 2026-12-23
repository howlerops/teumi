---
title: From your phone
about: Watch and steer a session from another device, through a bridge you own.
art: run0
---
Teumi has no server of its own in the middle. You put a small relay, called the bridge, into your own Cloudflare account, and your devices meet there.

## Set up the bridge once

You need a Cloudflare account and Node. The bridge is in the `cloud/bridge` folder of the project.

```sh
git clone https://github.com/howlerops/teumi
cd teumi/cloud/bridge
npx wrangler login
```

Then follow [the bridge's own guide](https://github.com/howlerops/teumi/blob/main/cloud/bridge/README.md) to deploy it under your own name.

## Share a session

```text In Teumi
/remote-control wss://your-bridge.example.com
```

Teumi prints a link. Open it on any device to watch the session, send messages, stop it, and answer when it asks.

> hydra: Whoever has the link can drive that session. Treat it like a password, and send it only to people you would hand your keyboard to.

When someone acts through the link, the session goes back to asking before each command, for everyone. If you chose yolo mode yourself, that choice covers them too.

## On your own network

You can skip the bridge and connect straight to your computer, for example over Tailscale.

```sh
teumi serve --listen 100.101.102.103:7699
teumi pair myphone
```

`teumi pair` prints a token once. The other device needs it to get in. `teumi pair list` shows your devices, and `teumi pair revoke myphone` shuts one out.

> hydra: If anything passes connections on to Teumi from outside, like a tunnel or a proxy, start it with `--require-token`. Without that, everyone who comes through looks like you.

## Put a page on the web

`/share report.md` publishes one file through your bridge, and `/share` alone publishes the conversation. Anyone with the link can read it, and it is gone a week after you last shared it.
