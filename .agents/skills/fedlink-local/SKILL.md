---
name: fedlink-local
description: Run and work on a local fedlink bridge against a local Freenet node - state in ~/.local/share/fedlink, ports, the admin UI with dx serve, republishing the portal, resetting keys, throwaway nodes and the Mastodon VM test. Triggers on: start the fedlink bridge, restart the bridge, republish the portal, portal URL, reset the bridge, fresh keys, open the admin UI, dx serve for the admin, which port is the public page, visit a subdomain locally, test against a throwaway node, run the federation VM test.
---

# fedlink, locally

A development bridge on one machine, talking to the Freenet node there. Its
domain is `localhost`, so its accounts cannot federate; the portal and the
homepage say so in a big warning.

## Pieces and ports

| what | where |
|---|---|
| Freenet node (WebSocket API, web apps) | `127.0.0.1:7509` |
| bridge, public side (homepage, ActivityPub, WebFinger) | `127.0.0.1:8080` |
| bridge, admin API and UI | `127.0.0.1:8081` (loopback only, no auth) |
| admin UI under `dx serve` (proxies `/api` to 8081) | `127.0.0.1:8090` |

Subdomains need no DNS: browsers send `*.localhost` to 127.0.0.1 and the
bridge reads the subdomain from the `Host` header, ignoring the port. A user
subdomain `test` is <http://test.localhost:8080/>; the main domain is
<http://localhost:8080/>. (`curl` needs the name too: `curl http://test.localhost:8080/`;
Chrome refuses a script-set `Host` header.)

## State: `~/.local/share/fedlink/`

```toml
# fedlink.toml
domain = "localhost"
bind = "127.0.0.1:8080"
admin_bind = "127.0.0.1:8081"
database = "sqlite://<home>/.local/share/fedlink/fedlink.sqlite?mode=rwc"
node = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native"
portal = "<home>/.local/share/fedlink/portal"
```

- `fedlink.sqlite` holds everything, **including the bridge key** (`meta.inbox_key`).
  The portal's address, its meta contract and pointer all derive from that key:
  keep the database and the portal keeps its URL.
- `portal` is a GC-rooted symlink to `nix build .#fedlink-portal`.

- `moderation.env` (mode 600, never committed): `OPENAI_API_KEY=…` for the
  `[moderation]` model (an OpenAI-compatible endpoint, e.g. DeepSeek with
  `api_base = "https://api.deepseek.com/v1"`). Load it before starting the
  bridge: `set -a; . ~/.local/share/fedlink/moderation.env; set +a`.
  `cargo run -p fedlink-bridge -- -c … moderate "some name"` asks the model directly.

## Run the bridge

```sh
cd <repo>
nix develop -c env -u RUSTC_WRAPPER cargo run -p fedlink-bridge -- -c ~/.local/share/fedlink/fedlink.toml
```

Run it in the background; it logs `fediverse side on …, inbox key …`, then
`portal published url=…` once the portal is on the node. The admin API
(`curl -s http://127.0.0.1:8081/api/status | jq`) gives the portal URL as
`.portal.url`.

`env -u RUSTC_WRAPPER`: an sccache `RUSTC_WRAPPER` breaks `dx` and is not
needed here.

## Change the portal (or anything the page shows)

1. Edit, `cargo clippy --target wasm32-unknown-unknown -p fedlink-portal`.
2. Commit, then `nix build .#fedlink-portal -o ~/.local/share/fedlink/portal`
   (nix builds from git: uncommitted changes are left out).
3. Restart the bridge. It republishes the web container when the files
   changed (`portal published … version=N`), at the same URL.

The delegate the portal ships is the committed
`crates/fedlink-delegate/fedlink_delegate.wasm`, so republishing never loses
sign-ins. Rebuild it only with `scripts/build-delegate-wasm.sh` (pages then
migrate their secrets, see AGENTS.md).

## Admin UI with hot reload

```sh
cd crates/fedlink-admin
nix develop ../.. -c env -u RUSTC_WRAPPER dx serve --port 8090 --open false
```

<http://127.0.0.1:8090/> (8080 is the bridge). `Dioxus.toml` proxies `/api`
to 8081, so the bridge must be running.

## Reset (fresh keys)

Stop the bridge, move the database aside, start again:

```sh
d=~/.local/share/fedlink; b=$d/backup-$(date +%Y%m%d-%H%M%S)
mkdir -p "$b" && mv "$d"/fedlink.sqlite* "$b"/
```

A new key means a new portal URL, meta contract and pointer, and no
sources, personas or settings (approvals on). Signed-in users sign in again.
The old portal stays on the network, unmaintained. Move the backup back to
undo.

## Tests

- Is a contract or feed usable? `cargo run -p fedlink-bridge -- test --contract <id>`
  (also `--site <id> --feed <path>`, `--owner <key>`, `--node <ws url>`): kind,
  whether a user can link it, and every feed file inside a website.

- `cargo test --workspace` (in `nix develop`); Postgres: `FEDLINK_TEST_DATABASE=postgres://… cargo test -p fedlink-bridge db::`.
- A throwaway node, nothing on the real network:
  `freenet local --ws-api-port 7611 --config-dir <tmp>/config --data-dir <tmp>/data`,
  and a second bridge config pointing `node` at port 7611 with other ports
  (e.g. 8180/8181) and its own database.
- Federation over plain HTTP on this machine (no KVM): `nix develop -c
  scripts/local-federation.sh [scratch dir]`: a `freenet local` node on 7611,
  GoToSocial on 8280 and a `debug = true` bridge on 8180/8181; a persona
  claims an account, follows, likes and replies. Never point it at 7509.
- Federation with a real Mastodon (needs KVM and nixos-test):
  `nix build -L --no-link .#checks.x86_64-linux.federation` (about 15 minutes).
- The portal in a browser: Playwright with the system Chrome
  (`executable_path` = the resolved `google-chrome`); the app runs inside
  the node's sandboxed iframe, so read `page.frames`, not the top page.
