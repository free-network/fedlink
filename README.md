<img src="crates/fedlink-core/logo.svg" alt="" width="96">

# fedlink

Bridges Freenet sites to the fediverse. A site's posts go out over ActivityPub
as `@name@your-bridge`. Replies, likes, boosts and follows come back into a
Freenet contract that the site can show.

```
 Freenet                                         clearnet
 website (feed.xml) ─────────┐                ┌──────────────────────┐
 owner outbox shard ─────────┼─ subscribed ─▶ │ fedlink-bridge       │ ── ActivityPub ──▶ fediverse
   (posts, follows, deletes) │                │  admin UI (loopback) │ ◀── inbox ──────
 inbox shard per account ◀───┴── written ──── │  SQLite / Postgres   │
   (signed by the bridge)                     └──────────────────────┘
```

The site and the bridge never talk directly. Everything goes through
[signed-shard-contract](https://github.com/free-network/freenet-shared)
instances, each with a single writer:

| shard | written by | holds |
|---|---|---|
| `fedlink/outbox` | site owner | `post`, `follow`, `unfollow`, `delete`, `like`, `unlike` commands |
| `fedlink/outbox/<account>` | a portal device (app key) | the same commands, for an account its persona owns (see [Portal](#portal)) |
| `fedlink/inbox/<account>` | bridge | `note` (replies, mentions, posts from followed accounts), `like`, `boost`, `followed` |

Readers skip log entries of a `type` they do not know, so new commands and
inbox entries do not break older sites; new fields are optional. A `note`
carries the sanitized HTML and, when the remote server gave them, its
author's avatar and profile page, a content warning (`summary`) and
`sensitive` flag, media `attachments` (URLs on the author's server, and for
pictures the `contract` holding a copy, see [Things to know](#things-to-know)), the
remote post it answers (`in_reply_to`) and when it was `published`.

A shard's contract key follows from its writer's public key and its name, so
an owner key plus a bridge key is all the configuration either side needs.

## Integration levels

1. **No site changes.** Give the bridge the website's contract id and the path
   of its RSS/Atom/JSON feed. New feed entries are published and changed ones
   updated. Follows and deletes go through the `fedlink` CLI.
2. **Replies on the site.** Copy the `fedlink-site` build into the site as
   `fedlink/` and add:
   ```html
   <div class="fedlink" data-bridge="BRIDGE_KEY" data-account="blog" data-post="FEED_ENTRY_ID"></div>
   <script type="module">import init from "./fedlink/fedlink_site.js"; init();</script>
   ```
   Leave out `data-post` to show everything sent to the account. The admin UI
   shows this snippet for each source.
3. **Publish from the site.** Add `<div class="fedlink-compose"></div>`. On the
   owner's node, `fedlink-delegate` keeps the owner key (imported once, stored
   per website) and signs outbox updates.

Sites with their own UI use the `freenet-fedlink-site` API instead of the
widgets: `FedlinkSite` from TypeScript/JavaScript (npm, typed), or
`fedlink_site::Site` from Rust (crates.io, `default-features = false`). See
[its README](crates/fedlink-site/README.md).

## Extracted contracts

A source can also be any Freenet contract that
[clover-extract](https://github.com/free-network/clover-search) reads, such as a
River room, a Freebird or Radica feed, a Calliope board or thread, or a
website. Choose "Extracted contract" in the admin UI and give the contract id.
The bridge detects the kind, or you pick one when detection fails.

- The admin adds multi-user indexes (a River room, a Calliope board or
  thread, a directory). Each gets an extractor subdomain. Every author has an
  account there,
  `@ada@room.bridge.example.org`, named from their profile where the contract
  has one. The group account `@room@room.bridge.example.org` (an ActivityPub
  `Group`) boosts every author's posts, so one follow covers the whole
  contract; posts without an author come from the group itself.
- Radica's `directory` log (`B9yiawF7J2p7tPoRDickzgRFxFafeZHtkaGCgJBJQYZ7`)
  mirrors all of Radica: added like any multi-user source (say as `radica`),
  it fans out to the feed of every persona in the directory and of everyone
  commenting on them. Each persona is `@name@radica.bridge.example.org`, with
  their avatar; comments are replies to their post; post images are
  attached. Personas opt out with `#noindex` in their bio (their comments on
  others' posts go too) and take over their account by claiming it in the
  portal, which needs no proof as the Radica key is theirs. Feeds the network
  cannot deliver are skipped for an hour, and their posts are kept meanwhile.
- Images (Radica's media contracts and older inline images) are served from
  `https://bridge.example.org/media/<ref>`, only those a post or avatar
  names.
- Single-author contracts (a Freebird feed, a Pixie album, a
  website) are not the admin's: their owners link them to an account on
  their user subdomain in the portal. Users can only link kinds on an
  allowlist (`extract::is_user_allowed`), so new kinds stay off until listed.
- Markdown is rendered to HTML. Posts the source marks NSFW are sent as
  sensitive. Changed docs send an Update, and vanished docs send a Delete.
- Docs whose authors opted out of indexing are not bridged.

`https://bridge.example.org/` is a homepage listing the accounts and
subdomains; each subdomain's homepage lists its accounts.
An account's page is `/@name`; its ActivityPub id (`/users/name`) sends browsers
there and answers everyone else with JSON.

Subdomains need wildcard DNS and a wildcard TLS certificate (`*.bridge.example.org`)
on the reverse proxy, and the proxy must pass the `Host` header through.

## Portal

With `portal` set in `fedlink.toml` (the output of `nix build .#fedlink-portal`),
the bridge publishes a Freenet page where people get accounts themselves:

1. They sign in with their [Viso](https://github.com/scobru/viso) persona.
2. With a verified badge on it (GitHub, Google or a Freenet ghostkey) they
   claim a user subdomain, e.g. `ada.bridge.example.org` (permanent: one
   per persona, never changed; a second request is refused at once), and make
   accounts on it (`@blog@ada.bridge.example.org`) with a wizard: name, what
   it posts, the details, a last look. An account posts from a website feed,
   an owner outbox, one of the persona's single-author contracts, or what is
   written in the portal itself. Account and sources are one request, and
   what an account posts is fixed: only its display name and profile change;
   anything else means deleting it and making a new one.
   Every source has a mandatory test: the portal reads it in the browser with
   the bridge's own code (`fedlink-extract`: the feed parser and
   clover-extract) before the wizard goes on, and the bridge reads it again
   before making the account (it does the same for sources the admin adds).
   Each sign-in is a named device; devices can be unlinked, after which their
   requests and posts are ignored.
3. They can claim an author account the bridge made on an extractor
   subdomain. If the author's key is the persona's own (Radica, asocial), the
   claim goes through at once (`claim_own_author` needs no handle: it claims
   every account whose author key is the persona's). Otherwise the portal
   shows a proof text to post
   from that account; the bridge looks for it in the account's contract every
   5 minutes and gives up after 7 days. Claims don't wait for the admin.
4. A claimed account still posts what its contract holds, and its owner's
   devices act for it through their outbox for the account
   (`fedlink/outbox/<account name>`, signed by the device's app key): follow
   and unfollow fediverse accounts (`user@host` or an actor URL), like and
   unlike a post, and reply to one (a `post` with `in_reply_to`, the post's
   id or its web address, followed author or not; the reply mentions and
   reaches the post's author). The followed accounts' posts and
   the replies, likes and boosts of the account's posts come back in its
   inbox. Accounts made in the portal take the same commands, and posts.
   The bridge reads only the outboxes of the owning persona's linked devices,
   checks every URL (https, not the bridge itself), and allows 100 follows
   and unfollows, 2000 followed accounts and 500 likes a day per account.
   The persona's responses list each account's `following` (accepted or
   not) and the last sync `error`.
5. An owner names the accounts an account also is (`set_aliases`: `user@host`
   or actor URLs; the admin does the same with
   `PUT /api/accounts/<name>/aliases`). The bridge resolves them, serves them
   as the actor's `alsoKnownAs`, shows them on the profile page and sends the
   followers a profile `Update`. That is what Mastodon's "Move to a different
   account" checks: the old account's followers then follow this one. When an
   account the bridge's accounts follow moves (a `Move` whose target names it
   in `alsoKnownAs`), they follow the new account instead.

Apps other than the portal page (Radica) register their own app keys: the
admin lists their app paths in `client_apps`, and the bridge keeps a meta
contract for each (the same code, the app's path in its parameters), so a
sign-in certificate for that app admits its key. A persona holding its key
can also certify an app key itself (`fedlink_core::portal::connect_message`,
`bare_credential`); `fedlink portal register|request|status` does this from
the command line.

```toml
# fedlink.toml
client_apps = [{ name = "Radica", path = "/v1/contract/web/<Radica's web app id>/" }]
```

`name` is what the page below calls the app; a plain path works too ("your app").

Someone who types their bridged handle into Mastodon's "sign in to continue"
dialog is sent to `/authorize_interaction?uri=…`, which WebFinger names
(`http://ostatus.org/schema/1.0/subscribe`). The page links each client app on
the visitor's own node as `<app path>#fedi=<uri>`; the app offers to reply to
that post or follow that account.

New subdomains and accounts wait for the admin. The admin UI lists
them, and approvals can be switched off there.

Approving new subdomains and accounts has three modes in the admin UI:
manual (the admin decides each one), LLM moderation, or always allow. With
LLM moderation an OpenAI(-compatible) model, through
[swiftide](https://github.com/bosun-ai/swiftide), checks the requested names
and profile text for profanity and inconsiderate language: what passes is
approved at once. A declined request can be appealed, and goes to the
admin's appeal queue with the model's reason and the appeal. When the model
gives no verdict after three tries, the bridge appeals for the user and
flags the appeal as its own. To enable it:

```toml
# fedlink.toml; the key comes from OPENAI_API_KEY
[moderation]
model = "gpt-4o-mini"          # default
# api_base = "http://127.0.0.1:8080/v1"   # any OpenAI-compatible endpoint
```

`fedlink-bridge moderate "some name"` asks the configured model directly.

How it works: the bridge publishes the page (a web container signed with its
key), a meta contract and a [freenet-migrate](https://github.com/freenet/freenet-migrate)
pointer to it, so the meta contract's code can be upgraded. The meta contract
holds the bridge's signed config and the registrations of signed-in app keys.
It checks each registration's Viso credential itself
([viso-auth](https://github.com/free-network/viso-auth)). Each app key writes
its requests to its own shard, and the bridge answers in a shard of its own.
Both are encrypted with X25519 derived from the two ed25519 keys. Every
request has an id, and the page waits until its answer appears.

## Running the bridge

```sh
nix build .#fedlink-bridge .#fedlink-admin   # or: cargo build -p fedlink-bridge
fedlink-bridge -c fedlink.toml
```

```toml
# fedlink.toml
domain = "bridge.example.org"     # accounts are @name@bridge.example.org; serve it over HTTPS
bind = "127.0.0.1:8080"           # put a TLS reverse proxy in front
admin_bind = "127.0.0.1:8081"     # loopback only: the admin API has no authentication
admin_ui = "/path/to/fedlink-admin"   # output of `nix build .#fedlink-admin`
database = "sqlite://fedlink.sqlite?mode=rwc"   # or postgres://user@host/db
node = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native"
poll_secs = 300                   # fallback; changes arrive by subscription
```

Add sources in the admin UI (`http://127.0.0.1:8081`; use an SSH tunnel when
the bridge runs remotely). Each source is one account and needs a website plus
feed path, an owner key, or both.

To work on the admin UI, run the bridge and `dx serve --port 8090` in
`crates/fedlink-admin`. It proxies `/api` to `127.0.0.1:8081`. With sccache
as `RUSTC_WRAPPER`, unset it for dx.

On NixOS, import `fedlink.nixosModules.default`:

```nix
services.fedlink-bridge = {
  enable = true;
  settings.domain = "bridge.example.org";   # any fedlink.toml key
};
```

It runs the bridge only: add a Freenet node and a TLS reverse proxy to
`127.0.0.1:8080`. The bridge trusts the system CA store as well as the
bundled roots.

## Testing

`cargo test --workspace` covers the logic. `nix build .#checks.x86_64-linux.federation -L`
is a NixOS VM test against a real Mastodon: a bridge VM runs a Freenet node
and the bridge, and a Mastodon user finds and follows the bridged account. It
then checks that posts arrive, that replies, likes and the user's own posts
reach the Freenet inbox, that the bridge can follow back, and that deletes and
unfollows work. Then a persona registers a device through a client app's meta
contract, claims its author account, follows the Mastodon user, gets her post
in its inbox, likes it, replies to it (she is notified) and unlikes it.
Last, moves both ways: a Mastodon account moves its followers to the claimed
account after it set the alias, and the claimed account follows the account a
followed Mastodon user moved to.

### On one machine, without TLS

With `debug = true` the bridge writes `http://` into its own URLs, talks
plain HTTP to peers on loopback, and takes a domain with a port. For a test
network (Radica's testnet runs one this way):

```toml
domain = "localhost:8180"            # accounts are @name@localhost:8180
bind = "127.0.0.1:8180"
admin_bind = "127.0.0.1:8181"
database = "sqlite:///tmp/fedlink-test/fedlink.sqlite?mode=rwc"
node = "ws://127.0.0.1:7611/v1/contract/command?encodingProtocol=native"   # a `freenet local` node
portal = "/tmp/fedlink-test/portal"  # any directory with an index.html runs the portal loop
poll_secs = 10
debug = true
client_apps = [{ name = "Radica", path = "/v1/contract/web/<the test Radica's id>/" }]
```

Extractor subdomains are `<source>.localhost:8180` (glibc resolves
`*.localhost` to loopback). The bridge signs its fetches with its own actor
(`/actor`), which GoToSocial and Mastodon in secure mode require.

[GoToSocial](https://gotosocial.org/) (nixpkgs `gotosocial`) serves as the
fediverse peer: `host: "localhost:8280"`, `protocol: "http"`,
`http-client: { allow-ips: ["127.0.0.0/8", "::1/128"], insecure-outgoing: true }`,
and `web-template-base-dir` / `web-asset-base-dir` pointing into the package's
`share/gotosocial/web`. `scripts/local-federation.sh` sets up a node,
GoToSocial and a bridge in a scratch directory and runs the claimed-account
flow against them (follow, post, like, reply); it needs no root and no KVM:

```sh
cargo build -p fedlink-bridge -p fedlink-cli
nix develop -c scripts/local-federation.sh
```

## Testing a source

`fedlink-bridge test` reads sources from a node with the same code the
portal and the bridge use, and says whether they can be linked:

```sh
fedlink-bridge test --contract <id>                 # kind, linkable?, and for a website every feed inside it
fedlink-bridge test --site <id> --feed feed.xml     # one website feed
fedlink-bridge test --owner <public key>            # an owner outbox
fedlink-bridge test --node ws://127.0.0.1:7611/v1/contract/command?encodingProtocol=native --contract <id>
```

It exits non-zero when a source does not work.

## Owner CLI

```sh
fedlink keygen owner.key                       # prints the public key for the admin UI
fedlink follow --key owner.key alice@example.social
fedlink unfollow --key owner.key alice@example.social
fedlink delete --key owner.key FEED_ENTRY_ID
fedlink post --key owner.key "<p>Hello fediverse</p>"
fedlink like --key owner.key https://mastodon.example/users/alice/statuses/1
fedlink inbox --bridge BRIDGE_KEY --account blog

# A portal device: --account writes its outbox for an account its persona owns.
fedlink portal register --bridge BRIDGE_KEY --app app.key --persona persona.key [--app-path PATH]
fedlink portal request --bridge BRIDGE_KEY --app app.key '{"op":"claim_own_author"}'
fedlink portal status --bridge BRIDGE_KEY --app app.key
fedlink follow --key app.key --account ada.radica alice@mastodon.example
fedlink post --key app.key --account ada.radica --in-reply-to NOTE_ID "<p>Hi</p>"
```

## Things to know

- **Anonymity.** The bridge links a public domain to the Freenet site, and
  post timing can be correlated. If the owner needs to stay anonymous, run the
  bridge somewhere that doesn't identify them.
- **Deletes are best effort** on the fediverse, and Freenet keeps old versions
  too.
- **Inbound policy is fixed.** The bridge accepts follows of its accounts,
  replies and mentions, likes and boosts of its posts, and posts by accounts a
  source follows. Note HTML is sanitized before it is signed into the inbox.
  Remote Deletes and Undos remove entries again.
- **Feed links** are rewritten to `http://127.0.0.1:7509/v1/contract/web/…`,
  which opens for readers who run a node.
- **Limits:** a shard holds at most 4 MiB, and the outbox and inbox are single
  shards for now.
- **Extracted authors did not opt in.** Bridging a River room or a feed
  publishes other people's words on the fediverse under accounts the bridge
  makes for them. Only bridge contracts whose authors are fine with that.
- **Sync** starts when the node reports a change of a site, outbox or
  extracted contract, and syncs only the sources reading it. Every
  `poll_secs` the bridge also reads all sources, in case a notification was
  missed or the node refused a subscription (an outbox nobody wrote yet). A
  mirrored Radica keeps each feed it read and reads it again when the node
  reports a change, or after an hour; the admin's "Sync now" reads them all.
- **Images** of mirrored posts are served from `/media` and kept in the
  database once fetched; those no live post or avatar names are dropped.
- **Pictures in followed accounts' public posts** are copied to Freenet, since
  a Freenet app cannot load them from the author's server. Each goes, shrunk
  to 768 KB if larger, into Radica's media contract
  (`crates/fedlink-bridge/radica-media.wasm`), which the entry's attachment
  names as `contract`. JPEG, PNG, GIF and WebP only, fetched over https from
  public addresses. Freenet has no delete: when the author deletes the post its
  entry goes, but the copy stays until nodes drop it.
- **Turning an account back on** posts its withdrawn posts again, under new
  ids (servers refuse a deleted one).

## Licenses

`fedlink-bridge` is AGPL-3.0-only, because it builds on `activitypub_federation`
(and uses clover-extract, AGPL-3.0-or-later).
Everything else (core, CLI, site, delegate, admin UI) is MIT OR Apache-2.0.
See [LICENSE-AGPL](LICENSE-AGPL), [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE).
