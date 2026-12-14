//! Storage: SQLite or Postgres through sqlx's `Any` driver.
//!
//! Queries use `$N` placeholders, which both backends bind; migrations in
//! `migrations/` are written to run unchanged on both.

use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use fedlink_core::admin::SourceConfig;
use sqlx::any::AnyPoolOptions;
use sqlx::{AnyPool, AssertSqlSafe, Row};

pub struct Db {
    pool: AnyPool,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub config: SourceConfig,
    pub private_key: String,
    pub public_key: String,
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    /// Extractor kind found for `config.contract`.
    pub detected_kind: Option<String>,
    /// Set on the accounts the bridge made for an extracted contract: the source's name.
    pub parent: Option<String>,
    /// The author an extracted account posts for; `None` on the group account.
    pub author: Option<String>,
    /// The portal persona that made or claimed this account.
    pub persona: Option<String>,
    /// A media ref (see `crate::media`).
    pub avatar: Option<String>,
    /// An account the admin turned off (spam): it posts nothing.
    pub disabled: bool,
    /// Actor URIs this account also is (`alsoKnownAs`).
    pub also_known_as: Vec<String>,
}

impl Source {
    /// Reads an extracted contract (either layout, see `crate::extract`).
    pub fn is_extracted(&self) -> bool {
        self.config.contract.is_some()
    }

    /// The extractor kind in use: the admin's, else the detected one.
    pub fn kind(&self) -> Option<&str> {
        self.config
            .kind
            .as_deref()
            .or(self.detected_kind.as_deref())
    }

    /// An extracted multi-user index: its row is configuration, its accounts
    /// live on its subdomain.
    pub fn is_index(&self) -> bool {
        self.is_extracted() && self.kind().is_some_and(crate::extract::is_index)
    }

    /// Served as an actor: everything but an extracted contract's own row,
    /// except a user's account that extracts a single-author contract.
    pub fn is_account(&self) -> bool {
        !self.is_extracted()
            || self.persona.is_some() && self.kind().is_some_and(crate::extract::is_user_allowed)
    }
}

/// See [`Db::create_account`].
pub struct NewAccount<'a> {
    pub name: &'a str,
    pub parent: &'a str,
    pub author: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub enabled: bool,
    pub private_key: &'a str,
    pub public_key: &'a str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Post {
    pub post: String,
    pub ap_id: String,
    pub content: String,
    pub url: Option<String>,
    pub in_reply_to: Option<String>,
    pub published: i64,
    /// Last edited (unix seconds), if ever.
    pub updated: Option<i64>,
    pub deleted: bool,
    /// Not safe for work: sent with a content warning.
    pub sensitive: bool,
    /// Media refs (see `crate::media`).
    pub attachments: Vec<String>,
    /// The post this one quotes (a repost with words), by ActivityPub id.
    pub quote: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RemoteActor {
    pub id: String,
    pub handle: String,
    pub name: Option<String>,
    pub inbox: String,
    pub shared_inbox: Option<String>,
    pub public_key: String,
    pub fetched_at: i64,
    /// Its avatar's URL.
    pub avatar: Option<String>,
    /// Its profile page.
    pub url: Option<String>,
}

const SOURCE_COLUMNS: &str = "name, display_name, summary, site, feed_path, owner_key, contract, kind, enabled, private_key, public_key, last_sync, last_error, detected_kind, parent, author, persona, portal_outbox, avatar, disabled, also_known_as";

fn source_from_row(r: &sqlx::any::AnyRow) -> Result<Source, sqlx::Error> {
    Ok(Source {
        config: SourceConfig {
            name: r.try_get("name")?,
            display_name: r.try_get("display_name")?,
            summary: r.try_get("summary")?,
            site: r.try_get("site")?,
            feed_path: r.try_get("feed_path")?,
            owner_key: r.try_get("owner_key")?,
            contract: r.try_get("contract")?,
            kind: r.try_get("kind")?,
            portal_outbox: r.try_get::<i64, _>("portal_outbox")? != 0,
            enabled: r.try_get::<i64, _>("enabled")? != 0,
        },
        private_key: r.try_get("private_key")?,
        public_key: r.try_get("public_key")?,
        last_sync: r.try_get("last_sync")?,
        last_error: r.try_get("last_error")?,
        detected_kind: r.try_get("detected_kind")?,
        parent: r.try_get("parent")?,
        author: r.try_get("author")?,
        persona: r.try_get("persona")?,
        avatar: r.try_get("avatar")?,
        disabled: r.try_get::<i64, _>("disabled")? != 0,
        also_known_as: match r.try_get::<Option<String>, _>("also_known_as")? {
            Some(j) => serde_json::from_str(&j).map_err(|e| sqlx::Error::Decode(e.into()))?,
            None => Vec::new(),
        },
    })
}

fn post_from_row(r: &sqlx::any::AnyRow) -> Result<Post, sqlx::Error> {
    Ok(Post {
        post: r.try_get("post")?,
        ap_id: r.try_get("ap_id")?,
        content: r.try_get("content")?,
        url: r.try_get("url")?,
        in_reply_to: r.try_get("in_reply_to")?,
        published: r.try_get("published")?,
        updated: r.try_get("updated")?,
        deleted: r.try_get::<i64, _>("deleted")? != 0,
        sensitive: r.try_get::<i64, _>("sensitive")? != 0,
        attachments: match r.try_get::<Option<String>, _>("attachments")? {
            Some(j) => serde_json::from_str(&j).map_err(|e| sqlx::Error::Decode(e.into()))?,
            None => Vec::new(),
        },
        quote: r.try_get("quote")?,
    })
}

impl Db {
    pub async fn connect(url: &str) -> Result<Self> {
        sqlx::any::install_default_drivers();
        // ponytail: one SQLite connection serializes writes (no "database is locked");
        // use Postgres when that becomes the bottleneck.
        let max = if url.starts_with("sqlite:") { 1 } else { 8 };
        let pool = AnyPoolOptions::new()
            .max_connections(max)
            .connect(url)
            .await
            .with_context(|| {
                format!("opening database {}", url.split('?').next().unwrap_or(url))
            })?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("running migrations")?;
        Ok(Self { pool })
    }

    /// The bridge's inbox signing key, created on first start.
    pub async fn inbox_key(&self) -> Result<SigningKey> {
        if let Some(row) = sqlx::query("SELECT v FROM meta WHERE k = 'inbox_key'")
            .fetch_optional(&self.pool)
            .await?
        {
            let hex: String = row.try_get("v")?;
            let bytes: [u8; 32] = hex::decode(&hex)
                .ok()
                .and_then(|b| b.try_into().ok())
                .context("meta.inbox_key is not 32 hex bytes")?;
            return Ok(SigningKey::from_bytes(&bytes));
        }
        let key = fedlink_core::node::generate_key();
        sqlx::query("INSERT INTO meta (k, v) VALUES ('inbox_key', $1)")
            .bind(hex::encode(key.to_bytes()))
            .execute(&self.pool)
            .await?;
        Ok(key)
    }

    pub async fn sources(&self) -> Result<Vec<Source>> {
        // Only constants are spliced in.
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SOURCE_COLUMNS} FROM sources ORDER BY name"
        )))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(source_from_row).collect::<Result<_, _>>()?)
    }

    pub async fn source(&self, name: &str) -> Result<Option<Source>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SOURCE_COLUMNS} FROM sources WHERE name = $1"
        )))
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(source_from_row).transpose()?)
    }

    /// Fails if the name is taken.
    pub async fn create_source(
        &self,
        c: &SourceConfig,
        private_key: &str,
        public_key: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO sources (name, display_name, summary, site, feed_path, owner_key, enabled, private_key, public_key, contract, kind)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&c.name)
        .bind(&c.display_name)
        .bind(&c.summary)
        .bind(&c.site)
        .bind(&c.feed_path)
        .bind(&c.owner_key)
        .bind(c.enabled as i64)
        .bind(private_key)
        .bind(public_key)
        .bind(&c.contract)
        .bind(&c.kind)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// An account for an extracted contract: `name` is `user.parent`.
    pub async fn create_account(&self, a: &NewAccount<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO sources (name, display_name, summary, enabled, private_key, public_key, parent, author)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(a.name)
        .bind(a.display_name)
        .bind(a.summary)
        .bind(a.enabled as i64)
        .bind(a.private_key)
        .bind(a.public_key)
        .bind(a.parent)
        .bind(a.author)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The accounts made for extracted source `parent`, by name.
    pub async fn accounts(&self, parent: &str) -> Result<Vec<Source>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SOURCE_COLUMNS} FROM sources WHERE parent = $1 ORDER BY name"
        )))
        .bind(parent)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(source_from_row).collect::<Result<_, _>>()?)
    }

    pub async fn set_profile(
        &self,
        name: &str,
        display_name: Option<&str>,
        summary: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE sources SET display_name = $2, summary = $3 WHERE name = $1")
            .bind(name)
            .bind(display_name)
            .bind(summary)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_detected_kind(&self, name: &str, kind: &str) -> Result<()> {
        sqlx::query("UPDATE sources SET detected_kind = $2 WHERE name = $1")
            .bind(name)
            .bind(kind)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Returns whether the source exists.
    pub async fn update_source(&self, c: &SourceConfig) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE sources SET display_name = $2, summary = $3, site = $4, feed_path = $5, owner_key = $6, enabled = $7, contract = $8, kind = $9, portal_outbox = $10
             WHERE name = $1 AND parent IS NULL",
        )
        .bind(&c.name)
        .bind(&c.display_name)
        .bind(&c.summary)
        .bind(&c.site)
        .bind(&c.feed_path)
        .bind(&c.owner_key)
        .bind(c.enabled as i64)
        .bind(&c.contract)
        .bind(&c.kind)
        .bind(c.portal_outbox as i64)
        .execute(&self.pool)
        .await?;
        // An extracted contract's accounts follow its switch.
        sqlx::query("UPDATE sources SET enabled = $2 WHERE parent = $1")
            .bind(&c.name)
            .bind(c.enabled as i64)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Removes the source and everything recorded for it. Returns whether it existed.
    /// Also removes the accounts made for it.
    pub async fn delete_source(&self, name: &str) -> Result<bool> {
        let mut names = vec![name.to_owned()];
        names.extend(
            self.accounts(name)
                .await?
                .into_iter()
                .map(|a| a.config.name),
        );
        let mut tx = self.pool.begin().await?;
        for n in &names {
            for table in [
                "followers",
                "following",
                "posts",
                "commands_done",
                "inbox",
                "likes",
            ] {
                sqlx::query(AssertSqlSafe(format!(
                    "DELETE FROM {table} WHERE source = $1"
                )))
                .bind(n)
                .execute(&mut *tx)
                .await?;
            }
        }
        let done = sqlx::query("DELETE FROM sources WHERE name = $1 AND parent IS NULL")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sources WHERE parent = $1")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn set_sync_result(&self, name: &str, at: i64, error: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE sources SET last_sync = $2, last_error = $3 WHERE name = $1")
            .bind(name)
            .bind(at)
            .bind(error)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// (followers, following, live posts, inbox entries) of a source.
    pub async fn counts(&self, name: &str) -> Result<(i64, i64, i64, i64)> {
        let mut out = [0i64; 4];
        for (i, q) in [
            "SELECT COUNT(*) AS n FROM followers WHERE source = $1",
            "SELECT COUNT(*) AS n FROM following WHERE source = $1",
            "SELECT COUNT(*) AS n FROM posts WHERE source = $1 AND deleted = 0",
            "SELECT COUNT(*) AS n FROM inbox WHERE source = $1",
        ]
        .into_iter()
        .enumerate()
        {
            out[i] = sqlx::query(q)
                .bind(name)
                .fetch_one(&self.pool)
                .await?
                .try_get("n")?;
        }
        Ok((out[0], out[1], out[2], out[3]))
    }

    // Followers.

    pub async fn follower_inboxes(&self, name: &str) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT DISTINCT inbox FROM followers WHERE source = $1")
            .bind(name)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| r.try_get("inbox"))
            .collect::<Result<_, _>>()?)
    }

    /// Up to `limit` followers (actor id, handle, name) after `after`, by actor id.
    pub async fn followers_page(
        &self,
        name: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        let rows = sqlx::query(
            "SELECT f.actor AS actor, a.handle AS handle, a.name AS name
             FROM followers f LEFT JOIN actors a ON a.id = f.actor
             WHERE f.source = $1 AND f.actor > $2 ORDER BY f.actor LIMIT $3",
        )
        .bind(name)
        .bind(after.unwrap_or(""))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("actor")?,
                    r.try_get("handle")?,
                    r.try_get("name")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    pub async fn add_follower(&self, name: &str, actor: &str, inbox: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO followers (source, actor, inbox) VALUES ($1, $2, $3)
             ON CONFLICT (source, actor) DO UPDATE SET inbox = excluded.inbox",
        )
        .bind(name)
        .bind(actor)
        .bind(inbox)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn remove_follower(&self, name: &str, actor: &str) -> Result<()> {
        sqlx::query("DELETE FROM followers WHERE source = $1 AND actor = $2")
            .bind(name)
            .bind(actor)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Following.

    pub async fn add_following(&self, name: &str, actor: &str) -> Result<()> {
        sqlx::query("INSERT INTO following (source, actor) VALUES ($1, $2) ON CONFLICT (source, actor) DO NOTHING")
            .bind(name)
            .bind(actor)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn accept_following(&self, name: &str, actor: &str) -> Result<()> {
        sqlx::query("UPDATE following SET accepted = 1 WHERE source = $1 AND actor = $2")
            .bind(name)
            .bind(actor)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn remove_following(&self, name: &str, actor: &str) -> Result<()> {
        sqlx::query("DELETE FROM following WHERE source = $1 AND actor = $2")
            .bind(name)
            .bind(actor)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whom `name` follows: (actor id, handle once fetched, accepted), by actor id.
    pub async fn following(&self, name: &str) -> Result<Vec<(String, Option<String>, bool)>> {
        self.following_page(name, None, i64::MAX).await
    }

    /// Up to `limit` of whom `name` follows after `after`, by actor id.
    pub async fn following_page(
        &self,
        name: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, Option<String>, bool)>> {
        let rows = sqlx::query(
            "SELECT f.actor AS actor, a.handle AS handle, f.accepted AS accepted
             FROM following f LEFT JOIN actors a ON a.id = f.actor
             WHERE f.source = $1 AND f.actor > $2 ORDER BY f.actor LIMIT $3",
        )
        .bind(name)
        .bind(after.unwrap_or(""))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("actor")?,
                    r.try_get("handle")?,
                    r.try_get::<i64, _>("accepted")? != 0,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    // Likes an account gave.

    /// Records a like; `false` if `name` liked `object` already.
    pub async fn add_like(&self, name: &str, object: &str, at: i64) -> Result<bool> {
        let done = sqlx::query(
            "INSERT INTO likes (source, object, at) VALUES ($1, $2, $3) ON CONFLICT (source, object) DO NOTHING",
        )
        .bind(name)
        .bind(object)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Drops a like; `false` if there was none.
    pub async fn remove_like(&self, name: &str, object: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM likes WHERE source = $1 AND object = $2")
            .bind(name)
            .bind(object)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Up to `limit` likes (object, at) of `name` before `before` (at, object), newest first.
    pub async fn likes_page(
        &self,
        name: &str,
        before: Option<(i64, &str)>,
        limit: i64,
    ) -> Result<Vec<(String, i64)>> {
        let (at, object) = before.unwrap_or((i64::MAX, ""));
        let rows = sqlx::query(
            "SELECT object, at FROM likes WHERE source = $1 AND (at < $2 OR (at = $2 AND object < $3))
             ORDER BY at DESC, object DESC LIMIT $4",
        )
        .bind(name)
        .bind(at)
        .bind(object)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| Ok((r.try_get("object")?, r.try_get("at")?)))
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// Sources that follow `actor` or asked to.
    pub async fn sources_following_any(&self, actor: &str) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT source FROM following WHERE actor = $1")
            .bind(actor)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| r.try_get("source"))
            .collect::<Result<_, _>>()?)
    }

    /// Sources that follow `actor` (and were accepted).
    pub async fn sources_following(&self, actor: &str) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT source FROM following WHERE actor = $1 AND accepted = 1")
            .bind(actor)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| r.try_get("source"))
            .collect::<Result<_, _>>()?)
    }

    // Posts.

    /// Posts of an account that are not deleted.
    pub async fn live_posts(&self, name: &str) -> Result<Vec<Post>> {
        let rows = sqlx::query("SELECT * FROM posts WHERE source = $1 AND deleted = 0")
            .bind(name)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(post_from_row).collect::<Result<_, _>>()?)
    }

    /// Up to `limit` live posts of the accounts `names` with their
    /// account, newest first, older than `before` (published, ap_id): keyset
    /// paging for the public preview.
    pub async fn posts_page(
        &self,
        names: &[String],
        before: Option<(i64, &str)>,
        limit: i64,
    ) -> Result<Vec<(String, Post)>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let (at, id) = before.unwrap_or((i64::MAX, ""));
        let sql = format!(
            "SELECT * FROM posts WHERE source IN ({}) AND deleted = 0
             AND (published < $1 OR (published = $1 AND ap_id < $2) OR $3 = 0)
             ORDER BY published DESC, ap_id DESC LIMIT $4",
            placeholders(5, names.len())
        );
        // Only placeholders are spliced in.
        let mut q = sqlx::query(AssertSqlSafe(sql))
            .bind(at)
            .bind(id)
            .bind(before.is_some() as i64)
            .bind(limit);
        for n in names {
            q = q.bind(n);
        }
        let rows = q.fetch_all(&self.pool).await?;
        rows.iter()
            .map(|r| Ok((r.try_get("source")?, post_from_row(r)?)))
            .collect()
    }

    pub async fn post(&self, name: &str, post: &str) -> Result<Option<Post>> {
        let row = sqlx::query("SELECT * FROM posts WHERE source = $1 AND post = $2")
            .bind(name)
            .bind(post)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(post_from_row).transpose()?)
    }

    /// The source and post an ActivityPub id of ours belongs to.
    pub async fn post_by_ap_id(&self, ap_id: &str) -> Result<Option<(String, Post)>> {
        let row = sqlx::query("SELECT * FROM posts WHERE ap_id = $1")
            .bind(ap_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(r) => Some((r.try_get("source")?, post_from_row(&r)?)),
            None => None,
        })
    }

    /// The live posts answering `ap_id` and their accounts, oldest first.
    ///
    /// ponytail: no index on in_reply_to; add one if threads get slow.
    pub async fn replies(&self, ap_id: &str) -> Result<Vec<(String, Post)>> {
        let rows = sqlx::query(
            "SELECT * FROM posts WHERE in_reply_to = $1 AND deleted = 0 ORDER BY published, ap_id",
        )
        .bind(ap_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("source")?, post_from_row(r)?)))
            .collect()
    }

    pub async fn upsert_post(&self, name: &str, p: &Post) -> Result<()> {
        sqlx::query(
            "INSERT INTO posts (source, post, ap_id, content, url, in_reply_to, published, deleted, sensitive, attachments, updated, quote)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (source, post) DO UPDATE SET ap_id = excluded.ap_id, content = excluded.content, url = excluded.url,
               in_reply_to = excluded.in_reply_to, deleted = excluded.deleted, sensitive = excluded.sensitive,
               attachments = excluded.attachments, updated = excluded.updated, quote = excluded.quote",
        )
        .bind(name)
        .bind(&p.post)
        .bind(&p.ap_id)
        .bind(&p.content)
        .bind(&p.url)
        .bind(&p.in_reply_to)
        .bind(p.published)
        .bind(p.deleted as i64)
        .bind(p.sensitive as i64)
        .bind((!p.attachments.is_empty()).then(|| serde_json::to_string(&p.attachments).expect("strings serialize")))
        .bind(p.updated)
        .bind(&p.quote)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `name`'s boosts: (post, boosted ActivityPub id, when).
    pub async fn boosts(&self, name: &str) -> Result<Vec<(String, String, i64)>> {
        let rows = sqlx::query("SELECT post, object, published FROM boosts WHERE source = $1")
            .bind(name)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("post")?,
                    r.try_get("object")?,
                    r.try_get("published")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// Up to `limit` boosts as [`Self::posts_page`] pages posts, keyed
    /// `boost:<account>/<post>` among them: (key, boosted ActivityPub id, when).
    pub async fn boosts_page(
        &self,
        names: &[String],
        before: Option<(i64, &str)>,
        limit: i64,
    ) -> Result<Vec<(String, String, i64)>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let (at, id) = before.unwrap_or((i64::MAX, ""));
        let sql = format!(
            "SELECT 'boost:' || source || '/' || post AS k, object, published FROM boosts
             WHERE source IN ({})
             AND (published < $1 OR (published = $1 AND 'boost:' || source || '/' || post < $2) OR $3 = 0)
             ORDER BY published DESC, k DESC LIMIT $4",
            placeholders(5, names.len())
        );
        // Only placeholders are spliced in.
        let mut q = sqlx::query(AssertSqlSafe(sql))
            .bind(at)
            .bind(id)
            .bind(before.is_some() as i64)
            .bind(limit);
        for n in names {
            q = q.bind(n);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("k")?,
                    r.try_get("object")?,
                    r.try_get("published")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    pub async fn add_boost(
        &self,
        name: &str,
        post: &str,
        object: &str,
        published: i64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO boosts (source, post, object, published) VALUES ($1, $2, $3, $4)
             ON CONFLICT (source, post) DO UPDATE SET object = excluded.object, published = excluded.published",
        )
        .bind(name)
        .bind(post)
        .bind(object)
        .bind(published)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn remove_boost(&self, name: &str, post: &str) -> Result<()> {
        sqlx::query("DELETE FROM boosts WHERE source = $1 AND post = $2")
            .bind(name)
            .bind(post)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Turns an account of a multi-user source off or on. False: no such account.
    pub async fn set_disabled(&self, name: &str, disabled: bool) -> Result<bool> {
        let done =
            sqlx::query("UPDATE sources SET disabled = $2 WHERE name = $1 AND parent IS NOT NULL")
                .bind(name)
                .bind(disabled as i64)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn set_aliases(&self, name: &str, aliases: &[String]) -> Result<()> {
        let json = (!aliases.is_empty())
            .then(|| serde_json::to_string(aliases))
            .transpose()?;
        sqlx::query("UPDATE sources SET also_known_as = $2 WHERE name = $1")
            .bind(name)
            .bind(json)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_avatar(&self, name: &str, avatar: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE sources SET avatar = $2 WHERE name = $1")
            .bind(name)
            .bind(avatar)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Media (see `crate::media`).

    /// Records a media ref; an inline one with its MIME type and base64 bytes.
    pub async fn add_media(&self, r: &str, inline: Option<(&str, &str)>) -> Result<()> {
        sqlx::query(
            "INSERT INTO media (ref, mime, data) VALUES ($1, $2, $3) ON CONFLICT (ref) DO NOTHING",
        )
        .bind(r)
        .bind(inline.map(|i| i.0))
        .bind(inline.map(|i| i.1))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Keeps the bytes of a media contract once fetched (it cannot change).
    pub async fn keep_media(&self, r: &str, mime: &str, base64: &str) -> Result<()> {
        sqlx::query("UPDATE media SET mime = $2, data = $3 WHERE ref = $1")
            .bind(r)
            .bind(mime)
            .bind(base64)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The media refs live posts and avatars name.
    pub async fn media_in_use(&self) -> Result<std::collections::HashSet<String>> {
        let mut used = std::collections::HashSet::new();
        for r in sqlx::query(
            "SELECT attachments FROM posts WHERE deleted = 0 AND attachments IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?
        {
            let refs: Vec<String> = serde_json::from_str(&r.try_get::<String, _>("attachments")?)?;
            used.extend(refs);
        }
        for r in sqlx::query("SELECT avatar FROM sources WHERE avatar IS NOT NULL")
            .fetch_all(&self.pool)
            .await?
        {
            used.insert(r.try_get("avatar")?);
        }
        Ok(used)
    }

    /// Removes every media ref but `keep`; how many went.
    pub async fn remove_media_except(
        &self,
        keep: &std::collections::HashSet<String>,
    ) -> Result<u64> {
        let mut removed = 0;
        for r in sqlx::query("SELECT ref FROM media")
            .fetch_all(&self.pool)
            .await?
        {
            let r: String = r.try_get("ref")?;
            if !keep.contains(&r) {
                removed += sqlx::query("DELETE FROM media WHERE ref = $1")
                    .bind(&r)
                    .execute(&self.pool)
                    .await?
                    .rows_affected();
            }
        }
        Ok(removed)
    }

    /// A recorded media ref: `Some(None)` for a media contract, `Some(Some((mime, base64)))` inline.
    pub async fn media(&self, r: &str) -> Result<Option<Option<(String, String)>>> {
        let row = sqlx::query("SELECT mime, data FROM media WHERE ref = $1")
            .bind(r)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            None => None,
            Some(row) => Some(
                match (
                    row.try_get::<Option<String>, _>("mime")?,
                    row.try_get::<Option<String>, _>("data")?,
                ) {
                    (Some(m), Some(d)) => Some((m, d)),
                    _ => None,
                },
            ),
        })
    }

    // Outbox commands.

    pub async fn command_done(&self, name: &str, entry: &str) -> Result<bool> {
        Ok(
            sqlx::query("SELECT 1 AS one FROM commands_done WHERE source = $1 AND entry = $2")
                .bind(name)
                .bind(entry)
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }

    /// Records outbox entry `entry` as carried out: a command of `kind`
    /// (`follow`, `like`, …) at unix time `at`.
    pub async fn mark_command_done(
        &self,
        name: &str,
        entry: &str,
        kind: &str,
        at: i64,
    ) -> Result<()> {
        sqlx::query("INSERT INTO commands_done (source, entry, kind, at) VALUES ($1, $2, $3, $4) ON CONFLICT (source, entry) DO NOTHING")
            .bind(name)
            .bind(entry)
            .bind(kind)
            .bind(at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// How many commands of `kind` `name` carried out since unix time `since`.
    pub async fn commands_since(&self, name: &str, kind: &str, since: i64) -> Result<i64> {
        Ok(sqlx::query(
            "SELECT COUNT(*) AS n FROM commands_done WHERE source = $1 AND kind = $2 AND at >= $3",
        )
        .bind(name)
        .bind(kind)
        .bind(since)
        .fetch_one(&self.pool)
        .await?
        .try_get("n")?)
    }

    // Inbox.

    /// Adds an entry unless one with this `ap` id is already there.
    pub async fn inbox_add(
        &self,
        name: &str,
        id: &str,
        ap: &str,
        at: i64,
        entry: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let exists = sqlx::query("SELECT 1 AS one FROM inbox WHERE source = $1 AND ap = $2")
            .bind(name)
            .bind(ap)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
        if !exists {
            sqlx::query(
                "INSERT INTO inbox (source, id, ap, at, entry) VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(name)
            .bind(id)
            .bind(ap)
            .bind(at)
            .bind(entry)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE sources SET inbox_change = inbox_change + 1 WHERE name = $1")
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Replaces the entry of `ap` everywhere (an edited note). Returns whether any changed.
    pub async fn inbox_replace(
        &self,
        ap: &str,
        entry_for: impl Fn(&str) -> Option<String>,
    ) -> Result<bool> {
        let rows = sqlx::query("SELECT source, id, entry FROM inbox WHERE ap = $1")
            .bind(ap)
            .fetch_all(&self.pool)
            .await?;
        let mut changed = false;
        for r in rows {
            let (source, id, old): (String, String, String) =
                (r.try_get("source")?, r.try_get("id")?, r.try_get("entry")?);
            let Some(new) = entry_for(&old) else { continue };
            let mut tx = self.pool.begin().await?;
            sqlx::query("UPDATE inbox SET entry = $3 WHERE source = $1 AND id = $2")
                .bind(&source)
                .bind(&id)
                .bind(&new)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE sources SET inbox_change = inbox_change + 1 WHERE name = $1")
                .bind(&source)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            changed = true;
        }
        Ok(changed)
    }

    /// Removes every entry about `ap` (retracted by its author). Returns whether any were.
    pub async fn inbox_remove(&self, ap: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE sources SET inbox_change = inbox_change + 1 WHERE name IN (SELECT source FROM inbox WHERE ap = $1)")
            .bind(ap)
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query("DELETE FROM inbox WHERE ap = $1")
            .bind(ap)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// The inbox entry (JSON) any account got for ActivityPub id `ap`.
    pub async fn inbox_entry_of(&self, ap: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query("SELECT entry FROM inbox WHERE ap = $1 ORDER BY source, id LIMIT 1")
                .bind(ap)
                .fetch_optional(&self.pool)
                .await?
                .map(|r| r.try_get("entry"))
                .transpose()?,
        )
    }

    /// (id, at, entry JSON) of a source's inbox, oldest first.
    pub async fn inbox_entries(&self, name: &str) -> Result<Vec<(String, i64, String)>> {
        let rows = sqlx::query("SELECT id, at, entry FROM inbox WHERE source = $1 ORDER BY at, id")
            .bind(name)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| Ok((r.try_get("id")?, r.try_get("at")?, r.try_get("entry")?)))
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// Sources whose inbox shard is out of date: (name, version last written, current change).
    pub async fn dirty_inboxes(&self) -> Result<Vec<(String, i64, i64)>> {
        let rows = sqlx::query(
            "SELECT name, inbox_version, inbox_change FROM sources WHERE inbox_change > inbox_published",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("name")?,
                    r.try_get("inbox_version")?,
                    r.try_get("inbox_change")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// Record that shard `version` reflecting change `change` was written. Read the
    /// change before the entries: a change in between leaves the inbox dirty.
    pub async fn inbox_written(&self, name: &str, version: i64, change: i64) -> Result<()> {
        sqlx::query("UPDATE sources SET inbox_version = $2, inbox_published = $3 WHERE name = $1")
            .bind(name)
            .bind(version)
            .bind(change)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Remote actors.

    pub async fn actor(&self, id: &str) -> Result<Option<RemoteActor>> {
        let row = sqlx::query("SELECT * FROM actors WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(r) => Some(RemoteActor {
                id: r.try_get("id")?,
                handle: r.try_get("handle")?,
                name: r.try_get("name")?,
                inbox: r.try_get("inbox")?,
                shared_inbox: r.try_get("shared_inbox")?,
                public_key: r.try_get("public_key")?,
                fetched_at: r.try_get("fetched_at")?,
                avatar: r.try_get("avatar")?,
                url: r.try_get("url")?,
            }),
            None => None,
        })
    }

    pub async fn upsert_actor(&self, a: &RemoteActor) -> Result<()> {
        sqlx::query(
            "INSERT INTO actors (id, handle, name, inbox, shared_inbox, public_key, fetched_at, avatar, url)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (id) DO UPDATE SET handle = excluded.handle, name = excluded.name, inbox = excluded.inbox,
               shared_inbox = excluded.shared_inbox, public_key = excluded.public_key, fetched_at = excluded.fetched_at,
               avatar = excluded.avatar, url = excluded.url",
        )
        .bind(&a.id)
        .bind(&a.handle)
        .bind(&a.name)
        .bind(&a.inbox)
        .bind(&a.shared_inbox)
        .bind(&a.public_key)
        .bind(a.fetched_at)
        .bind(&a.avatar)
        .bind(&a.url)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// A portal persona (see `crate::portal`).
#[derive(Clone, Debug, PartialEq)]
pub struct Persona {
    pub persona: String,
    pub subdomain: Option<String>,
    pub proof: String,
    /// Why the admin banned it.
    pub banned: Option<String>,
}

/// A portal request as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct PortalRequest {
    pub app_key: String,
    pub id: String,
    pub persona: String,
    pub request: String,
    pub outcome: String,
    pub at: i64,
}

fn request_from_row(r: &sqlx::any::AnyRow) -> Result<PortalRequest, sqlx::Error> {
    Ok(PortalRequest {
        app_key: r.try_get("app_key")?,
        id: r.try_get("id")?,
        persona: r.try_get("persona")?,
        request: r.try_get("request")?,
        outcome: r.try_get("outcome")?,
        at: r.try_get("at")?,
    })
}

fn persona_from_row(r: &sqlx::any::AnyRow) -> Result<Persona, sqlx::Error> {
    Ok(Persona {
        persona: r.try_get("persona")?,
        subdomain: r.try_get("subdomain")?,
        proof: r.try_get("proof")?,
        banned: r.try_get("banned")?,
    })
}

// The portal.
impl Db {
    pub async fn setting(&self, k: &str) -> Result<Option<String>> {
        Ok(sqlx::query("SELECT v FROM meta WHERE k = $1")
            .bind(k)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.try_get("v"))
            .transpose()?)
    }

    pub async fn set_setting(&self, k: &str, v: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO meta (k, v) VALUES ($1, $2) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
        )
        .bind(k)
        .bind(v)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records a registered app key (and its persona, the first time).
    /// Returns whether the app key is new.
    /// `app_path`: the client app it registered through, `None` for the portal page.
    pub async fn add_app_key(
        &self,
        app_key: &str,
        persona: &str,
        proof: &str,
        registration: &str,
        app_path: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        sqlx::query("INSERT INTO personas (persona, proof, created) VALUES ($1, $2, $3) ON CONFLICT (persona) DO NOTHING")
            .bind(persona)
            .bind(proof)
            .bind(now)
            .execute(&self.pool)
            .await?;
        let done = sqlx::query("INSERT INTO app_keys (app_key, persona, registration, app_path) VALUES ($1, $2, $3, $4) ON CONFLICT (app_key) DO NOTHING")
            .bind(app_key)
            .bind(persona)
            .bind(registration)
            .bind(app_path)
            .execute(&self.pool)
            .await?;
        if proof.is_empty() {
            return Ok(done.rows_affected() > 0);
        }
        // A badge that came later (the meta contract replaced the bare registration).
        let badged =
            sqlx::query("UPDATE personas SET proof = $2 WHERE persona = $1 AND proof = ''")
                .bind(persona)
                .bind(proof)
                .execute(&self.pool)
                .await?;
        sqlx::query("UPDATE app_keys SET registration = $2 WHERE app_key = $1")
            .bind(app_key)
            .bind(registration)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0 || badged.rows_affected() > 0)
    }

    /// Every registration JSON of an app (`None`: the portal page), unlinked
    /// devices' too (a new meta contract carries them all over: the contract
    /// cannot forget one anyway).
    pub async fn registrations(&self, app_path: Option<&str>) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT registration FROM app_keys WHERE COALESCE(app_path, '') = $1 ORDER BY app_key",
        )
        .bind(app_path.unwrap_or(""))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| r.try_get("registration"))
            .collect::<Result<_, _>>()?)
    }

    /// The persona's linked devices: (app key, name).
    pub async fn devices(&self, persona: &str) -> Result<Vec<(String, Option<String>)>> {
        let rows = sqlx::query(
            "SELECT app_key, device FROM app_keys WHERE persona = $1 AND unlinked = 0 ORDER BY app_key",
        )
        .bind(persona)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| Ok((r.try_get("app_key")?, r.try_get("device")?)))
            .collect::<Result<_, sqlx::Error>>()?)
    }

    pub async fn name_device(&self, app_key: &str, name: &str) -> Result<()> {
        sqlx::query("UPDATE app_keys SET device = $2 WHERE app_key = $1")
            .bind(app_key)
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Unlinks one of `persona`'s devices. Returns whether it was one.
    pub async fn unlink(&self, persona: &str, app_key: &str) -> Result<bool> {
        let done =
            sqlx::query("UPDATE app_keys SET unlinked = 1 WHERE app_key = $1 AND persona = $2")
                .bind(app_key)
                .bind(persona)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// (app key, persona, registration JSON) of every linked device.
    pub async fn app_keys(&self) -> Result<Vec<(String, String, String)>> {
        let rows =
            sqlx::query("SELECT app_key, persona, registration FROM app_keys WHERE unlinked = 0 ORDER BY app_key")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("app_key")?,
                    r.try_get("persona")?,
                    r.try_get("registration")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    pub async fn persona(&self, persona: &str) -> Result<Option<Persona>> {
        let row = sqlx::query(
            "SELECT persona, subdomain, proof, banned FROM personas WHERE persona = $1",
        )
        .bind(persona)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(persona_from_row).transpose()?)
    }

    pub async fn personas(&self) -> Result<Vec<Persona>> {
        let rows =
            sqlx::query("SELECT persona, subdomain, proof, banned FROM personas ORDER BY created")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .iter()
            .map(persona_from_row)
            .collect::<Result<_, _>>()?)
    }

    pub async fn persona_of_subdomain(&self, subdomain: &str) -> Result<Option<Persona>> {
        let row = sqlx::query(
            "SELECT persona, subdomain, proof, banned FROM personas WHERE subdomain = $1",
        )
        .bind(subdomain)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(persona_from_row).transpose()?)
    }

    /// Bans (`Some(reason)`) or unbans a persona.
    pub async fn set_banned(&self, persona: &str, reason: Option<&str>) -> Result<bool> {
        let r = sqlx::query("UPDATE personas SET banned = $2 WHERE persona = $1")
            .bind(persona)
            .bind(reason)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn set_subdomain(&self, persona: &str, subdomain: &str) -> Result<()> {
        sqlx::query("UPDATE personas SET subdomain = $2 WHERE persona = $1")
            .bind(persona)
            .bind(subdomain)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The accounts a persona made or claimed.
    pub async fn owned(&self, persona: &str) -> Result<Vec<Source>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SOURCE_COLUMNS} FROM sources WHERE persona = $1 ORDER BY name"
        )))
        .bind(persona)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(source_from_row).collect::<Result<_, _>>()?)
    }

    pub async fn set_owner(&self, name: &str, persona: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE sources SET persona = $2 WHERE name = $1")
            .bind(name)
            .bind(persona)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn has_request(&self, app_key: &str, id: &str) -> Result<bool> {
        Ok(
            sqlx::query("SELECT 1 AS one FROM requests WHERE app_key = $1 AND id = $2")
                .bind(app_key)
                .bind(id)
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }

    pub async fn add_request(&self, r: &PortalRequest) -> Result<()> {
        sqlx::query("INSERT INTO requests (app_key, id, persona, request, outcome, at) VALUES ($1, $2, $3, $4, $5, $6)")
            .bind(&r.app_key)
            .bind(&r.id)
            .bind(&r.persona)
            .bind(&r.request)
            .bind(&r.outcome)
            .bind(r.at)
            .execute(&self.pool)
            .await?;
        self.touch_persona(&r.persona).await
    }

    pub async fn set_outcome(&self, app_key: &str, id: &str, outcome: &str) -> Result<()> {
        sqlx::query("UPDATE requests SET outcome = $3 WHERE app_key = $1 AND id = $2")
            .bind(app_key)
            .bind(id)
            .bind(outcome)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn request(&self, app_key: &str, id: &str) -> Result<Option<PortalRequest>> {
        let row = sqlx::query("SELECT * FROM requests WHERE app_key = $1 AND id = $2")
            .bind(app_key)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(request_from_row).transpose()?)
    }

    /// Requests of every app key of a persona, oldest first.
    pub async fn requests_of_persona(&self, persona: &str) -> Result<Vec<PortalRequest>> {
        let rows = sqlx::query("SELECT * FROM requests WHERE persona = $1 ORDER BY at, id")
            .bind(persona)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(request_from_row)
            .collect::<Result<_, _>>()?)
    }

    /// Requests appealed after automatic moderation, oldest first.
    pub async fn appealed_requests(&self) -> Result<Vec<PortalRequest>> {
        let rows = sqlx::query("SELECT * FROM requests WHERE outcome LIKE $1 ORDER BY at, id")
            .bind(r#"{"status":"appealed"%"#)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(request_from_row)
            .collect::<Result<_, _>>()?)
    }

    /// Claims waiting for their proof post.
    pub async fn awaiting_proof(&self) -> Result<Vec<PortalRequest>> {
        let rows = sqlx::query("SELECT * FROM requests WHERE outcome LIKE $1 ORDER BY at, id")
            .bind(r#"{"status":"awaiting_proof"%"#)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(request_from_row)
            .collect::<Result<_, _>>()?)
    }

    /// Requests waiting for the admin, oldest first.
    pub async fn pending_requests(&self) -> Result<Vec<PortalRequest>> {
        let rows = sqlx::query("SELECT * FROM requests WHERE outcome = $1 ORDER BY at, id")
            .bind(r#"{"status":"pending"}"#)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(request_from_row)
            .collect::<Result<_, _>>()?)
    }

    /// Marks the response shards of a persona's app keys out of date.
    pub async fn touch_persona(&self, persona: &str) -> Result<()> {
        sqlx::query("UPDATE app_keys SET response_change = response_change + 1 WHERE persona = $1")
            .bind(persona)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// `$first, …` for `n` values bound after the others.
fn placeholders(first: usize, n: usize) -> String {
    (first..first + n)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQLite in memory, or the database in `FEDLINK_TEST_DATABASE` (e.g. a scratch Postgres).
    async fn db() -> Db {
        let url =
            std::env::var("FEDLINK_TEST_DATABASE").unwrap_or_else(|_| "sqlite::memory:".into());
        Db::connect(&url).await.unwrap()
    }

    fn source(name: &str) -> SourceConfig {
        SourceConfig {
            name: name.into(),
            owner_key: Some("k".into()),
            enabled: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn preview_pages() {
        let db = db().await;
        let post = |i: i64| Post {
            post: format!("p{i}"),
            ap_id: format!("https://b/p{i}"),
            content: "x".into(),
            url: None,
            in_reply_to: None,
            published: i / 2, // pairs share a timestamp
            updated: None,
            deleted: false,
            sensitive: false,
            attachments: if i == 3 {
                vec!["m1".into(), "m2".into()]
            } else {
                Vec::new()
            },
            quote: (i == 3).then(|| "https://b/q".into()),
        };
        for i in 0..7 {
            db.upsert_post("pv", &post(i)).await.unwrap();
        }
        let mut seen = Vec::new();
        let mut before: Option<(i64, String)> = None;
        loop {
            let page = db
                .posts_page(
                    &["pv".into()],
                    before.as_ref().map(|(a, i)| (*a, i.as_str())),
                    3,
                )
                .await
                .unwrap();
            let page: Vec<_> = page.into_iter().map(|(_, p)| p).collect();
            seen.extend(page.iter().map(|p| p.post.clone()));
            if page.len() < 3 {
                break;
            }
            let last = page.last().unwrap();
            before = Some((last.published, last.ap_id.clone()));
        }
        assert_eq!(seen, ["p6", "p5", "p4", "p3", "p2", "p1", "p0"]);
        assert_eq!(db.post("pv", "p3").await.unwrap(), Some(post(3)));
        // Replies to a post: live ones, oldest first.
        let mut r = post(10);
        r.in_reply_to = Some("https://b/p1".into());
        db.upsert_post("pv", &r).await.unwrap();
        let mut gone = post(11);
        gone.in_reply_to = Some("https://b/p1".into());
        gone.deleted = true;
        db.upsert_post("pv", &gone).await.unwrap();
        let replies = db.replies("https://b/p1").await.unwrap();
        assert_eq!(replies, [("pv".to_owned(), r)]);
        assert_eq!(db.post("pv", "p2").await.unwrap(), Some(post(2)));
        // An edit keeps its time.
        let mut edited = post(2);
        edited.content = "y".into();
        edited.updated = Some(9);
        db.upsert_post("pv", &edited).await.unwrap();
        assert_eq!(db.post("pv", "p2").await.unwrap(), Some(edited.clone()));
        let note = crate::ap::note_json("b", "pv", &edited);
        assert_eq!(note["updated"], "1970-01-01T00:00:09+00:00");
        let quoting = crate::ap::note_json("b", "pv", &post(3));
        assert_eq!(
            (&quoting["quote"], &quoting["quoteUrl"]),
            (
                &serde_json::json!("https://b/q"),
                &serde_json::json!("https://b/q")
            )
        );
        assert!(note.get("quote").is_none());

        // Boosts: one per post, replaced, removed.
        db.add_boost("pv", "r1", "https://b/p1", 5).await.unwrap();
        db.add_boost("pv", "r1", "https://b/p2", 6).await.unwrap();
        db.add_boost("pv", "r2", "https://b/p1", 7).await.unwrap();
        db.add_boost("pv", "r3", "https://b/p1", 6).await.unwrap();
        let names = ["pv".to_owned()];
        let page = |b| db.boosts_page(&names, b, 2);
        let keys = |v: Vec<(String, String, i64)>| v.into_iter().map(|b| b.0).collect::<Vec<_>>();
        assert_eq!(
            keys(page(None).await.unwrap()),
            ["boost:pv/r2", "boost:pv/r3"]
        );
        assert_eq!(
            keys(page(Some((6, "boost:pv/r3"))).await.unwrap()),
            ["boost:pv/r1"]
        );
        db.remove_boost("pv", "r2").await.unwrap();
        db.remove_boost("pv", "r3").await.unwrap();
        assert_eq!(
            db.boosts("pv").await.unwrap(),
            [("r1".to_owned(), "https://b/p2".to_owned(), 6)]
        );

        // Media: only recorded refs; inline ones with their bytes.
        db.add_media("pv-c", None).await.unwrap();
        db.add_media("pv-i", Some(("image/png", "AAAA")))
            .await
            .unwrap();
        db.add_media("pv-i", Some(("image/gif", "BBBB")))
            .await
            .unwrap();
        assert_eq!(db.media("pv-c").await.unwrap(), Some(None));
        assert_eq!(
            db.media("pv-i").await.unwrap(),
            Some(Some(("image/png".into(), "AAAA".into())))
        );
        assert_eq!(db.media("pv-x").await.unwrap(), None);
        // A media contract's bytes are kept once fetched.
        db.keep_media("pv-c", "image/webp", "CCCC").await.unwrap();
        assert_eq!(
            db.media("pv-c").await.unwrap(),
            Some(Some(("image/webp".into(), "CCCC".into())))
        );
        // Pruning keeps what live posts name (p3: m1, m2) and drops the rest.
        db.add_media("m1", None).await.unwrap();
        let used = db.media_in_use().await.unwrap();
        assert!(used.contains("m1") && used.contains("m2") && !used.contains("pv-c"));
        let mut keep = used.clone();
        keep.insert("pv-i".into());
        db.remove_media_except(&keep).await.unwrap();
        assert_eq!(db.media("pv-c").await.unwrap(), None);
        assert!(db.media("m1").await.unwrap().is_some());
        assert!(db.media("pv-i").await.unwrap().is_some());

        for a in ["https://r/c", "https://r/a", "https://r/b"] {
            db.add_follower("pv", a, "https://r/inbox").await.unwrap();
        }
        let first = db.followers_page("pv", None, 2).await.unwrap();
        assert_eq!(first.len(), 2);
        let rest = db.followers_page("pv", Some(&first[1].0), 2).await.unwrap();
        assert_eq!(
            rest.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["https://r/c"]
        );
    }

    #[tokio::test]
    async fn sources_and_inbox() {
        let db = db().await;
        let key = db.inbox_key().await.unwrap();
        assert_eq!(
            db.inbox_key().await.unwrap().to_bytes(),
            key.to_bytes(),
            "key is stable"
        );

        db.create_source(&source("a"), "priv", "pub").await.unwrap();
        assert!(
            db.create_source(&source("a"), "priv", "pub").await.is_err(),
            "names are unique"
        );
        let mut c = source("a");
        c.enabled = false;
        assert!(db.update_source(&c).await.unwrap());
        assert!(!db.source("a").await.unwrap().unwrap().config.enabled);

        let aka = vec!["https://m/users/a".to_string()];
        db.set_aliases("a", &aka).await.unwrap();
        assert!(db.update_source(&c).await.unwrap(), "an update keeps them");
        assert_eq!(db.source("a").await.unwrap().unwrap().also_known_as, aka);
        db.set_aliases("a", &[]).await.unwrap();
        assert!(
            db.source("a")
                .await
                .unwrap()
                .unwrap()
                .also_known_as
                .is_empty()
        );

        db.inbox_add("a", "1", "https://x/1", 5, "{}")
            .await
            .unwrap();
        db.inbox_add("a", "2", "https://x/1", 6, "{}")
            .await
            .unwrap();
        assert_eq!(
            db.inbox_entries("a").await.unwrap().len(),
            1,
            "one entry per ap id"
        );
        assert_eq!(
            db.dirty_inboxes().await.unwrap(),
            vec![("a".to_string(), 0, 1)]
        );
        db.inbox_written("a", 7, 1).await.unwrap();
        assert!(db.dirty_inboxes().await.unwrap().is_empty());

        assert!(db.inbox_remove("https://x/1").await.unwrap());
        assert_eq!(
            db.dirty_inboxes().await.unwrap(),
            vec![("a".to_string(), 7, 2)]
        );

        db.add_follower("a", "https://r/u", "https://r/inbox")
            .await
            .unwrap();
        db.add_follower("a", "https://r/u", "https://r/inbox")
            .await
            .unwrap();
        assert_eq!(db.counts("a").await.unwrap().0, 1);
        assert!(db.delete_source("a").await.unwrap());
        assert_eq!(db.counts("a").await.unwrap(), (0, 0, 0, 0));
    }

    #[tokio::test]
    async fn follows_likes_and_limits() {
        let db = db().await;
        let n = "fl_test";
        db.add_following(n, "https://r.example/users/b")
            .await
            .unwrap();
        db.add_following(n, "https://r.example/users/a")
            .await
            .unwrap();
        db.accept_following(n, "https://r.example/users/a")
            .await
            .unwrap();
        db.upsert_actor(&RemoteActor {
            id: "https://r.example/users/a".into(),
            handle: "@a@r.example".into(),
            name: None,
            inbox: "https://r.example/users/a/inbox".into(),
            shared_inbox: None,
            public_key: "k".into(),
            fetched_at: 1,
            avatar: Some("https://r.example/a.png".into()),
            url: Some("https://r.example/@a".into()),
        })
        .await
        .unwrap();
        assert_eq!(
            db.actor("https://r.example/users/a")
                .await
                .unwrap()
                .unwrap()
                .avatar
                .as_deref(),
            Some("https://r.example/a.png")
        );
        assert_eq!(
            db.following(n).await.unwrap(),
            [
                (
                    "https://r.example/users/a".to_string(),
                    Some("@a@r.example".to_string()),
                    true
                ),
                ("https://r.example/users/b".to_string(), None, false),
            ]
        );
        assert_eq!(
            db.following_page(n, Some("https://r.example/users/a"), 10)
                .await
                .unwrap()
                .len(),
            1
        );

        assert!(db.add_like(n, "https://r.example/n/1", 10).await.unwrap());
        assert!(
            !db.add_like(n, "https://r.example/n/1", 11).await.unwrap(),
            "once"
        );
        assert!(db.add_like(n, "https://r.example/n/2", 12).await.unwrap());
        let page = db.likes_page(n, None, 1).await.unwrap();
        assert_eq!(page, [("https://r.example/n/2".to_string(), 12)]);
        let page = db
            .likes_page(n, Some((12, "https://r.example/n/2")), 5)
            .await
            .unwrap();
        assert_eq!(page, [("https://r.example/n/1".to_string(), 10)]);
        assert!(db.remove_like(n, "https://r.example/n/1").await.unwrap());
        assert!(!db.remove_like(n, "https://r.example/n/1").await.unwrap());

        db.mark_command_done(n, "e1", "follow", 100).await.unwrap();
        db.mark_command_done(n, "e2", "follow", 200).await.unwrap();
        db.mark_command_done(n, "e3", "like", 200).await.unwrap();
        db.mark_command_done(n, "e3", "like", 300).await.unwrap();
        assert!(db.command_done(n, "e2").await.unwrap());
        assert_eq!(db.commands_since(n, "follow", 150).await.unwrap(), 1);
        assert_eq!(db.commands_since(n, "follow", 0).await.unwrap(), 2);
        assert_eq!(db.commands_since(n, "like", 0).await.unwrap(), 1);

        let note = r#"{"type":"note","object":"https://r.example/n/fl","actor":{"id":"https://r.example/users/a","handle":"@a@r.example"},"content":"x"}"#;
        db.inbox_add(n, "i1", "https://r.example/n/fl", 1, note)
            .await
            .unwrap();
        assert_eq!(
            db.inbox_entry_of("https://r.example/n/fl")
                .await
                .unwrap()
                .as_deref(),
            Some(note)
        );
        assert!(
            db.inbox_entry_of("https://r.example/n/none")
                .await
                .unwrap()
                .is_none()
        );

        // Removing the account removes what it did.
        db.create_source(&source(n), "priv", "pub").await.unwrap();
        db.delete_source(n).await.unwrap();
        assert!(db.likes_page(n, None, 5).await.unwrap().is_empty());
        assert!(db.following(n).await.unwrap().is_empty());
        assert_eq!(db.commands_since(n, "follow", 0).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn extracted_accounts() {
        let db = db().await;
        let mut c = SourceConfig {
            name: "room".into(),
            contract: Some("c".into()),
            enabled: true,
            ..Default::default()
        };
        db.create_source(&c, "priv", "pub").await.unwrap();
        let account = |name, author| NewAccount {
            name,
            parent: "room",
            author,
            display_name: None,
            summary: None,
            enabled: true,
            private_key: "priv",
            public_key: "pub",
        };
        db.create_account(&account("room.room", None))
            .await
            .unwrap();
        db.create_account(&account("alice.room", Some("key1")))
            .await
            .unwrap();
        let accounts = db.accounts("room").await.unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].author.as_deref(), Some("key1"));
        let room = db.source("room").await.unwrap().unwrap();
        assert!(
            room.is_extracted() && !room.is_account(),
            "kind not known yet"
        );
        db.set_detected_kind("room", "river-room").await.unwrap();
        let room = db.source("room").await.unwrap().unwrap();
        assert!(room.is_index() && !room.is_account());
        db.set_detected_kind("room", "freebird-feed").await.unwrap();
        let room = db.source("room").await.unwrap().unwrap();
        assert!(
            !room.is_index() && !room.is_account(),
            "single-author: users only"
        );
        db.set_owner("room", Some("p1")).await.unwrap();
        assert!(db.source("room").await.unwrap().unwrap().is_account());

        // Turning one author off (spam) leaves the others, and the source itself cannot be.
        let spam = accounts[0].config.name.clone();
        assert!(db.set_disabled(&spam, true).await.unwrap());
        assert!(!db.set_disabled("room", true).await.unwrap());
        let now = db.accounts("room").await.unwrap();
        assert_eq!(now.iter().filter(|a| a.disabled).count(), 1);
        assert!(db.source(&spam).await.unwrap().unwrap().disabled);

        c.enabled = false;
        db.update_source(&c).await.unwrap();
        assert!(
            db.accounts("room")
                .await
                .unwrap()
                .iter()
                .all(|a| !a.config.enabled)
        );
        db.add_follower("alice.room", "https://r/u", "https://r/inbox")
            .await
            .unwrap();
        assert!(db.delete_source("room").await.unwrap());
        assert!(db.accounts("room").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn portal() {
        let db = db().await;
        assert!(
            db.add_app_key("app1", "p1", "poh:github", "{}", None, 1)
                .await
                .unwrap()
        );
        assert!(
            !db.add_app_key("app1", "p1", "poh:github", "{}", None, 1)
                .await
                .unwrap()
        );
        db.add_app_key("app2", "p1", "poh:github", "{}", None, 2)
            .await
            .unwrap();
        assert_eq!(db.personas().await.unwrap().len(), 1);
        assert!(!db.set_banned("nobody", Some("x")).await.unwrap());
        assert!(db.set_banned("p1", Some("spam")).await.unwrap());
        assert_eq!(
            db.persona("p1").await.unwrap().unwrap().banned.as_deref(),
            Some("spam")
        );
        db.set_banned("p1", None).await.unwrap();
        assert_eq!(db.persona("p1").await.unwrap().unwrap().banned, None);
        db.set_subdomain("p1", "ada").await.unwrap();
        assert_eq!(
            db.persona_of_subdomain("ada")
                .await
                .unwrap()
                .unwrap()
                .persona,
            "p1"
        );
        db.add_app_key(
            "app3",
            "p2",
            "ghostkey",
            "{}",
            Some("/v1/contract/web/R/"),
            3,
        )
        .await
        .unwrap();
        assert!(
            db.set_subdomain("p2", "ada").await.is_err(),
            "subdomains are unique"
        );

        let r = PortalRequest {
            app_key: "app1".into(),
            id: "r1".into(),
            persona: "p1".into(),
            request: "{}".into(),
            outcome: r#"{"status":"pending"}"#.into(),
            at: 9,
        };
        db.add_request(&r).await.unwrap();
        assert!(db.has_request("app1", "r1").await.unwrap());
        assert_eq!(db.pending_requests().await.unwrap(), vec![r]);
        db.set_outcome(
            "app1",
            "r1",
            r#"{"status":"awaiting_proof","text":"fedlink-claim:1"}"#,
        )
        .await
        .unwrap();
        assert_eq!(db.awaiting_proof().await.unwrap().len(), 1);
        assert!(
            db.pending_requests().await.unwrap().is_empty(),
            "not the admin's"
        );
        db.set_outcome("app1", "r1", r#"{"status":"done","detail":""}"#)
            .await
            .unwrap();
        assert!(db.awaiting_proof().await.unwrap().is_empty());

        db.name_device("app2", "phone").await.unwrap();
        assert_eq!(
            db.devices("p1").await.unwrap(),
            vec![("app1".into(), None), ("app2".into(), Some("phone".into()))]
        );
        assert!(
            !db.unlink("p2", "app2").await.unwrap(),
            "only the persona's own"
        );
        assert!(db.unlink("p1", "app2").await.unwrap());
        assert_eq!(db.devices("p1").await.unwrap().len(), 1);
        assert_eq!(
            db.app_keys().await.unwrap().len(),
            2,
            "unlinked devices are left out"
        );
        assert_eq!(
            db.registrations(None).await.unwrap().len(),
            2,
            "their registrations are kept"
        );
        assert_eq!(
            db.registrations(Some("/v1/contract/web/R/"))
                .await
                .unwrap()
                .len(),
            1,
            "a client app's apart"
        );

        db.set_setting("auto_approve", "1").await.unwrap();
        db.set_setting("auto_approve", "0").await.unwrap();
        assert_eq!(
            db.setting("auto_approve").await.unwrap().as_deref(),
            Some("0")
        );
        assert_eq!(db.counts("alice.room").await.unwrap().0, 0);
    }
}
