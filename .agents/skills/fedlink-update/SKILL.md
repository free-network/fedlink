---
name: fedlink-update
description: Update and operate the production fedlink bridge (freenet-fedlink.com) on incus atlas:freenet-prod-mkg, next to clover-search and the Freenet node. Build the system closure locally, copy only missing store paths into the container, switch, and verify. Triggers on: update prod fedlink, deploy fedlink, roll out a new fedlink version, restart the prod bridge, check the prod bridge, freenet-fedlink.com is down, prod bridge logs, prod admin UI.
---

# fedlink-update

Production runs in the incus container **`atlas:freenet-prod-mkg`**, the same
NixOS container as clover-search (see the `clover-update` skill in
clover-search for the container itself). Its flake is
`nixosConfigurations.freenet-prod-mkg` in
[free-network/nixos-infra](https://github.com/free-network/nixos-infra),
checked out at `~/free-network-nixos-infra` (cloned to `/etc/nixos` in the
container). The bridge's part is `hosts/freenet-prod-mkg/fedlink.nix`; the
flake input `fedlink` is `github:free-network/fedlink` (branch `trunk`).

## What runs there

| What | Where |
|---|---|
| `fedlink-bridge.service` | the bridge (`services.fedlink-bridge`, this repo's `nix/module.nix`), `DynamicUser`, state in `/var/lib/private/fedlink-bridge` (SQLite `fedlink.sqlite`: sources, posts, the bridge key) |
| public side | `127.0.0.1:9090`: ActivityPub, webfinger, account pages, `/media` |
| admin UI and API | `127.0.0.1:9100`: no authentication of its own |
| node | `freenet-node.service`, API `ws://127.0.0.1:7509` |
| portal | published on Freenet by the bridge at start (`portal` = this flake's `fedlink-portal`) |

The Cloudflare tunnel (`cloudflared-tunnel.service`, ingress set in the
Cloudflare dashboard, not in Nix) serves `freenet-fedlink.com` and
`*.freenet-fedlink.com` from `http://localhost:9090`, and
`admin.freenet-fedlink.com` from `http://localhost:9100` behind Cloudflare
Access. The admin rule must come before the wildcard. The bridge reserves the
`admin` subdomain, so no account or portal user can take it.

The bridge key, sources and accounts live only in the database: back up
`/var/lib/private/fedlink-bridge` before anything risky, and never reset it
on prod (a new key is a new bridge: every follower is lost).

## Update procedure

Build **locally** (the container has 4 GB RAM).

1. Push the fedlink change to `trunk` first. Federation changes: run the
   Mastodon VM test before (`nix build -L --no-link .#checks.x86_64-linux.federation`).
2. Update the lock and build the system closure:
   ```sh
   cd ~/free-network-nixos-infra && git pull
   nix flake update fedlink                 # clover-search keeps its revision
   nix build .#nixosConfigurations.freenet-prod-mkg.config.system.build.toplevel -o /tmp/prod-system
   ```
3. Copy only the store paths the container lacks:
   ```sh
   P=$(readlink -f /tmp/prod-system)
   nix-store -qR $P > /tmp/closure.txt
   incus exec atlas:freenet-prod-mkg -- sh -c 'while read p; do [ -e "$p" ] || echo "$p"; done' < /tmp/closure.txt > /tmp/missing.txt
   nix-store --export $(cat /tmp/missing.txt) | incus exec atlas:freenet-prod-mkg -- nix-store --import
   incus exec atlas:freenet-prod-mkg -- nix-store --verify-path $P
   ```
4. Switch:
   ```sh
   incus exec atlas:freenet-prod-mkg -- sh -c "nix-env -p /nix/var/nix/profiles/system --set $P && $P/bin/switch-to-configuration switch"
   ```
   The bridge restarts when its package or settings changed; migrations run at
   start.
5. Commit and push nixos-infra, then update the container's checkout:
   `incus exec atlas:freenet-prod-mkg -- git -C /etc/nixos pull --ff-only`.
6. Verify (below).

A new portal build changes its archive, so the bridge republishes the portal
under the next version on start. A rebuilt meta contract wasm moves the meta
contract (the bridge publishes it under a higher pointer version and carries
the registrations over); `fedlink_delegate.wasm` must never change by accident
(see AGENTS.md).

## Verify / operate

```sh
incus exec atlas:freenet-prod-mkg -- systemctl is-active fedlink-bridge freenet-node cloudflared-tunnel
incus exec atlas:freenet-prod-mkg -- journalctl -u fedlink-bridge -n 40 --no-pager
incus exec atlas:freenet-prod-mkg -- curl -s -H 'Host: freenet-fedlink.com' http://127.0.0.1:9090/ | head -c 300
incus exec atlas:freenet-prod-mkg -- curl -s http://127.0.0.1:9100/api/status | head -c 600
curl -s 'https://freenet-fedlink.com/.well-known/webfinger?resource=acct:radica@radica.freenet-fedlink.com'
```

The start log names the portal URL (`portal published url=…`, open it on a
local node) and the meta contract. The admin UI is at
`https://admin.freenet-fedlink.com` (Cloudflare Access), or tunnel it:
`incus exec atlas:freenet-prod-mkg -- curl …:9100/api/…` for the API.

Restart: `incus exec atlas:freenet-prod-mkg -- systemctl restart fedlink-bridge`.

## Gotchas

- `admin_bind` must be a loopback address: the bridge refuses to start
  otherwise. Access control for the admin is Cloudflare Access only.
- The tunnel must pass the original `Host` header (the default): accounts on
  subdomains are told apart by it.
- A fresh node refuses SUBSCRIBE for contracts it never held; the bridge
  polls those every `poll_secs` and logs "not subscribed".
- `freenet-fedlink.com` is a public bridge: its accounts federate. Test
  changes on a local bridge (`fedlink-local` skill), not here.
- Disk on this workstation is tight: `nix-collect-garbage` old
  `/tmp/prod-system` closures after a rollout if space runs low.
