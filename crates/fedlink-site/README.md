# freenet-fedlink-site

[fedlink](https://github.com/free-network/fedlink) for Freenet sites: show
what the fediverse sent back (replies, likes, boosts, follows) and publish
posts through the owner's outbox. Runs in the browser, inside a Freenet web
app, and talks to the node that serves the page.

## TypeScript / JavaScript

```sh
npm install freenet-fedlink-site
```

```ts
import init, { FedlinkSite } from "freenet-fedlink-site";

await init();
const site = new FedlinkSite();

// Replies and reactions, verified against the bridge's key.
const { notes, likes, boosts } = await site.reactions(BRIDGE_KEY, "blog", POST_ID);

// Publishing (owner only): register the delegate that keeps the owner key.
// Serve the package's fedlink_delegate.wasm with the site.
await site.loadDelegate("fedlink/fedlink_delegate.wasm");
if (!(await site.ownerKey())) await site.importKey(SECRET_HEX); // once per site
const id = await site.publish({ type: "post", content: "<p>Hello fediverse</p>" });
```

`init()` also mounts the drop-in widgets on `.fedlink` and `.fedlink-compose`
elements, if the page has any.

## Rust

```toml
freenet-fedlink-site = { version = "0.1", default-features = false }
```

`fedlink_site::Site` has the same calls (`inbox`, `load_delegate`,
`owner_key`, `import_key`, `publish`), for Dioxus and other wasm32 apps.

Licensed MIT OR Apache-2.0.
