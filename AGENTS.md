# fedlink: notes for agents

Design and usage are in README.md. Running a bridge locally (state,
ports, portal, resets, tests): `.agents/skills/fedlink-local/SKILL.md`.
Production (`freenet-fedlink.com` on incus `atlas:freenet-prod-mkg`, built
from `~/free-network-nixos-infra`): `.agents/skills/fedlink-update/SKILL.md`.

Crates:

- `fedlink-core`: shard names, log types (`Command`, `Inbound`), admin API and
  delegate message types; `node` feature = native node client.
- `fedlink-bridge` (AGPL): `ap.rs` fediverse side, `sync.rs` polling and
  inbox publishing, `db.rs` storage, `admin.rs` admin API, `site.rs` website feeds,
  `extract.rs` extracted contracts (clover-extract, a git dependency on
  free-network/clover-search: bump its `rev` to pick up extractor changes).
  Accounts of an extracted contract are stored as `user.source` and served on
  `source.domain`; `ap::account_host` / `ap::account_name` map between the two.
- `fedlink-cli` (`fedlink`), `fedlink-admin` (Dioxus), `fedlink-site` (browser
  widget, Rust API, and the `FedlinkSite` TS API in `js.rs`), `fedlink-delegate` (owner key on the node).
- `fedlink-extract` (AGPL): reading sources (website feeds, outboxes,
  clover-extract contracts) and the extractor-kind allowlists, shared by the
  bridge and the portal so both test a source the same way.
- Portal (AGPL, uses viso-auth): `fedlink-portal` (Dioxus page the bridge
  publishes), `fedlink-meta-contract` (registrations), `fedlink-bridge/src/portal.rs`
  (publishing, requests). Protocol types: `fedlink_core::portal`.

Rules:

- `fedlink-core` and `fedlink-site` are published as `freenet-fedlink-core` and
  `freenet-fedlink-site` (crates.io; the site also on npm from
  `nix build .#fedlink-site`). Their lib names stay `fedlink_core` /
  `fedlink_site`. Keep `js.rs`'s TypeScript types in step with `Inbound` and
  `Command`.

- **Schema changes go through migrations:** add a file under
  `crates/fedlink-bridge/migrations/` and never edit one that has been released.
  Migrations and queries must run on both SQLite and Postgres: TEXT/BIGINT
  only, `$N` placeholders. Check with
  `FEDLINK_TEST_DATABASE=postgres://… cargo test -p fedlink-bridge db::`.
- The meta contract wasm is committed (`scripts/build-meta-wasm.sh`); its code
  hash is the meta contract's address, so rebuild it only on purpose: the
  bridge then publishes it under a higher pointer version. `pointer-v1.wasm`
  (freenet-migrate) and `web-container-contract.wasm` (the portal's address)
  in `fedlink-bridge` must never change.
- `crates/fedlink-delegate/fedlink_delegate.wasm` is committed too: its hash
  is the delegate's address, where every site's owner key and every portal
  sign-in is stored. Changes to `fedlink-core` change a fresh build, so the
  portal and the site package ship the committed file. Rebuild it only with
  `scripts/build-delegate-wasm.sh`, which records the replaced build in
  `fedlink-core/delegate-lineage.txt`; pages then carry each site's secrets
  over (`Site::migrate`: Export from the old build, Import into the new,
  freenet-migrate markers). Keep `Export`, `Import` and `Migrated` working in
  every build, and the per-site key layout (`fedlink/site/<id>/`).
- Everything the bridge stores about an account's activity (posts, replies,
  quotes, boosts, attachments, …) is shown on its public profile and post
  pages (`home.rs`), not only federated: a new kind of data comes with its
  rendering there.
- Users may only link extractor kinds in `extract::is_user_allowed`; add a
  kind there only if it has a single author.
- `SHARD_CODE_HASH` in core pins freenet-shared's committed shard wasm. A test
  checks it. Changing it moves every shard key.
- Keep the browser crates' `dioxus` / `wasm-bindgen` versions in step with
  `dioxus-cli` and `wasm-bindgen-cli_0_2_118` in `flake.nix`.
- Build `fedlink-delegate` in its own cargo invocation. Building it together
  with `fedlink-site` unifies features and pulls wasm-bindgen into it, and a
  node cannot load that delegate.
- Test against a throwaway node rather than the real network:
  `freenet local --ws-api-port 7611 --config-dir … --data-dir …`.
- Federation changes: run the Mastodon VM test (`nix/federation-test.nix`,
  `checks.<system>.federation`). It needs KVM and builds freenet-core from
  source.
