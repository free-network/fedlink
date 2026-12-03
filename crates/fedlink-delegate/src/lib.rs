//! `fedlink-delegate`: the owner's signing key, kept on the owner's node.
//!
//! A website stores its owner key once ([`Request::ImportKey`]); afterwards it
//! can only ask for outbox states signed with it. A site can also keep one
//! value of its own ([`Request::Store`]). Everything is stored per website
//! (the node attests which one sent a message), under `fedlink/site/<id>/`,
//! so no other site can use it.
//!
//! Upgrades (freenet-migrate): a site exports its own secrets from an older
//! build ([`Request::Export`]) and imports them here ([`Request::Import`]).
//! Export, import and the migration markers all work on the site's view of
//! the store, so one site's migration neither reads nor marks another's.

use ed25519_dalek::SigningKey;
use fedlink_core::delegate::{MAX_STORED, Request, Response};
use fedlink_core::{Log, OUTBOX, key_to_string};
use freenet_migrate::{
    ExportRequest, ExportScope, ExportedSecrets, OriginPolicy, PredecessorImportOutcome,
    SecretStore, SingleAppDelegateAck, handle_export_request, import_predecessor_secrets_once,
    predecessor_migration_had_data,
};
use freenet_stdlib::prelude::*;

pub struct FedlinkDelegate;

const OWNER_KEY: &[u8] = b"owner-key";
const VALUE: &[u8] = b"value";

/// One site's slice of a secret store: its keys without the site prefix.
struct SiteStore<'a, S: SecretStore + ?Sized> {
    store: &'a mut S,
    prefix: Vec<u8>,
}

impl<'a, S: SecretStore + ?Sized> SiteStore<'a, S> {
    fn new(store: &'a mut S, site: &ContractInstanceId) -> Self {
        let mut prefix = b"fedlink/site/".to_vec();
        prefix.extend_from_slice(site.as_bytes());
        prefix.push(b'/');
        SiteStore { store, prefix }
    }

    fn full(&self, key: &[u8]) -> Vec<u8> {
        [self.prefix.as_slice(), key].concat()
    }
}

impl<S: SecretStore + ?Sized> SecretStore for SiteStore<'_, S> {
    fn list_secrets(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        self.store
            .list_secrets(&self.full(prefix))
            .into_iter()
            .filter_map(|k| k.strip_prefix(self.prefix.as_slice()).map(<[u8]>::to_vec))
            .collect()
    }
    fn get_secret(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.store.get_secret(&self.full(key))
    }
    fn has_secret(&self, key: &[u8]) -> bool {
        self.store.has_secret(&self.full(key))
    }
    fn set_secret(&mut self, key: &[u8], value: &[u8]) -> bool {
        let k = self.full(key);
        self.store.set_secret(&k, value)
    }
}

/// The node API the delegate needs beyond [`SecretStore`].
trait Remove {
    fn remove(&mut self, key: &[u8]);
}

impl<S: SecretStore + Remove + ?Sized> Remove for SiteStore<'_, S> {
    fn remove(&mut self, key: &[u8]) {
        let k = self.full(key);
        self.store.remove(&k);
    }
}

fn error(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

fn predecessor_key(code_hash: &str) -> Result<DelegateKey, Response> {
    DelegateKey::from_params(code_hash, &Parameters::from(Vec::<u8>::new()))
        .map_err(|_| error("bad predecessor code hash"))
}

/// One request from `site`, against its own view of the store.
fn handle<S: SecretStore + Remove + ?Sized>(
    store: &mut SiteStore<'_, S>,
    site: &ContractInstanceId,
    request: Request,
) -> Response {
    let owner = |store: &SiteStore<'_, S>| {
        store
            .get_secret(OWNER_KEY)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(|b| SigningKey::from_bytes(&b))
    };
    match request {
        Request::ImportKey { secret } => {
            let key = hex::decode(secret.trim())
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .map(|b| SigningKey::from_bytes(&b));
            match key {
                Some(key) if store.set_secret(OWNER_KEY, &key.to_bytes()) => Response::Key {
                    public: Some(key_to_string(&key.verifying_key())),
                },
                Some(_) => error("could not store the key"),
                None => error("the key must be 32 bytes, hex"),
            }
        }
        Request::PublicKey => Response::Key {
            public: owner(store).map(|k| key_to_string(&k.verifying_key())),
        },
        Request::SignOutbox { version, payload } => {
            let Some(key) = owner(store) else {
                return error("no owner key imported for this site");
            };
            // Only well-formed outbox logs get signed.
            let signed = serde_json::from_slice::<Log<fedlink_core::Command>>(&payload)
                .map_err(|e| e.to_string())
                .and_then(|log| {
                    fedlink_core::write(&log, &key, OUTBOX, version).map_err(|e| e.to_string())
                });
            match signed {
                Ok(state) => Response::Signed { state },
                Err(message) => error(message),
            }
        }
        Request::Store { value: Some(v) } if v.len() > MAX_STORED => error("value too large"),
        Request::Store { value } => {
            let stored = match &value {
                Some(v) => store.set_secret(VALUE, v),
                None => {
                    store.remove(VALUE);
                    true
                }
            };
            if stored {
                Response::Value { value }
            } else {
                error("could not store the value")
            }
        }
        Request::Load => Response::Value {
            value: store.get_secret(VALUE),
        },
        Request::Export => {
            // The site's view holds only its own secrets: a whole-view export
            // is a single-app export.
            let scope = ExportScope::EntireDelegate(
                SingleAppDelegateAck::i_certify_this_delegate_serves_a_single_web_app(),
            );
            let origin = MessageOrigin::WebApp(*site);
            let out = handle_export_request(
                &*store,
                Some(&origin),
                &OriginPolicy::SameWebApp(*site),
                &scope,
                &ExportRequest {
                    source_generation: 0,
                },
            );
            match out.as_deref() {
                Ok([OutboundDelegateMsg::ApplicationMessage(m)]) => Response::Exported {
                    data: m.payload.clone(),
                },
                Ok(_) => error("unexpected export"),
                Err(e) => error(e.to_string()),
            }
        }
        Request::Import { predecessor, data } => {
            let key = match predecessor_key(&predecessor) {
                Ok(k) => k,
                Err(e) => return e,
            };
            let secrets = match ExportedSecrets::from_bytes(&data) {
                Ok(s) => s.secrets,
                Err(e) => return error(e.to_string()),
            };
            match import_predecessor_secrets_once(store, &key, &secrets) {
                PredecessorImportOutcome::Imported { imported, .. } => Response::Migration {
                    done: true,
                    imported,
                },
                PredecessorImportOutcome::AlreadyMigrated => Response::Migration {
                    done: true,
                    imported: 0,
                },
                PredecessorImportOutcome::Incomplete { imported, .. } => Response::Migration {
                    done: false,
                    imported,
                },
            }
        }
        // Done only when it brought data: an empty predecessor does not stop
        // the page from looking at older ones.
        Request::Migrated { predecessor } => match predecessor_key(&predecessor) {
            Ok(key) => Response::Migration {
                done: predecessor_migration_had_data(&*store, &key) == Some(true),
                imported: 0,
            },
            Err(e) => e,
        },
    }
}

#[cfg(target_family = "wasm")]
impl Remove for DelegateCtx {
    fn remove(&mut self, key: &[u8]) {
        self.remove_secret(key);
    }
}

#[cfg(target_family = "wasm")]
#[delegate]
impl DelegateInterface for FedlinkDelegate {
    fn process(
        ctx: &mut DelegateCtx,
        _parameters: Parameters<'static>,
        origin: Option<MessageOrigin>,
        message: InboundDelegateMsg,
    ) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
        let Some(MessageOrigin::WebApp(site)) = origin else {
            return Err(DelegateError::Other(
                "fedlink-delegate only serves websites".into(),
            ));
        };
        let InboundDelegateMsg::ApplicationMessage(msg) = message else {
            return Err(DelegateError::Other("unexpected message".into()));
        };
        let request: Request = serde_json::from_slice(&msg.payload)
            .map_err(|e| DelegateError::Deser(e.to_string()))?;
        let response = handle(&mut SiteStore::new(ctx, &site), &site, request);
        let payload =
            serde_json::to_vec(&response).map_err(|e| DelegateError::Deser(e.to_string()))?;
        Ok(vec![OutboundDelegateMsg::ApplicationMessage(
            ApplicationMessage::new(payload)
                .with_context(msg.context)
                .processed(true),
        )])
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use fedlink_core::{Command, Entry, read};

    #[derive(Default)]
    struct Mem(BTreeMap<Vec<u8>, Vec<u8>>);

    impl SecretStore for Mem {
        fn list_secrets(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
            self.0
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect()
        }
        fn get_secret(&self, key: &[u8]) -> Option<Vec<u8>> {
            self.0.get(key).cloned()
        }
        fn has_secret(&self, key: &[u8]) -> bool {
            self.0.contains_key(key)
        }
        fn set_secret(&mut self, key: &[u8], value: &[u8]) -> bool {
            self.0.insert(key.to_vec(), value.to_vec());
            true
        }
    }

    impl Remove for Mem {
        fn remove(&mut self, key: &[u8]) {
            self.0.remove(key);
        }
    }

    fn site(n: u8) -> ContractInstanceId {
        ContractInstanceId::new([n; 32])
    }

    fn ask(store: &mut Mem, s: u8, r: Request) -> Response {
        handle(&mut SiteStore::new(store, &site(s)), &site(s), r)
    }

    #[test]
    fn import_then_sign() {
        let mut m = Mem::default();
        let secret = [9u8; 32];
        let resp = ask(
            &mut m,
            1,
            Request::ImportKey {
                secret: hex::encode(secret),
            },
        );
        let key = SigningKey::from_bytes(&secret);
        assert_eq!(
            resp,
            Response::Key {
                public: Some(key_to_string(&key.verifying_key()))
            }
        );
        assert_eq!(
            ask(&mut m, 2, Request::PublicKey),
            Response::Key { public: None },
            "per site"
        );

        let log = Log {
            entries: vec![Entry {
                id: "1".into(),
                at: 1,
                item: Command::Delete { post: "p".into() },
            }],
        };
        let resp = ask(
            &mut m,
            1,
            Request::SignOutbox {
                version: 4,
                payload: serde_json::to_vec(&log).unwrap(),
            },
        );
        let Response::Signed { state } = resp else {
            panic!("{resp:?}")
        };
        assert_eq!(
            read::<Command>(&state, &key.verifying_key(), OUTBOX).unwrap(),
            (4, log)
        );
        assert!(matches!(
            ask(
                &mut m,
                1,
                Request::SignOutbox {
                    version: 5,
                    payload: b"no".to_vec()
                }
            ),
            Response::Error { .. }
        ));
        assert!(matches!(
            ask(
                &mut m,
                1,
                Request::ImportKey {
                    secret: "zz".into()
                }
            ),
            Response::Error { .. }
        ));
    }

    #[test]
    fn migrates_one_site_at_a_time() {
        // The old build holds keys and values of two sites.
        let mut old = Mem::default();
        ask(
            &mut old,
            1,
            Request::ImportKey {
                secret: hex::encode([9u8; 32]),
            },
        );
        ask(
            &mut old,
            1,
            Request::Store {
                value: Some(b"sign-in".to_vec()),
            },
        );
        ask(
            &mut old,
            2,
            Request::Store {
                value: Some(b"other".to_vec()),
            },
        );
        let Response::Exported { data } = ask(&mut old, 1, Request::Export) else {
            panic!()
        };
        let exported = ExportedSecrets::from_bytes(&data).unwrap();
        assert_eq!(exported.secrets.len(), 2, "only site 1's own secrets");

        let pred = "2UTxAfiaRQAGyTU57gGZ3arGChP5X9kcJt6X44WVDGmb".to_string();
        let mut new = Mem::default();
        let migrated = |m: &mut Mem, s| {
            ask(
                m,
                s,
                Request::Migrated {
                    predecessor: pred.clone(),
                },
            )
        };
        assert_eq!(
            migrated(&mut new, 1),
            Response::Migration {
                done: false,
                imported: 0
            }
        );
        let import = Request::Import {
            predecessor: pred.clone(),
            data: data.clone(),
        };
        assert_eq!(
            ask(&mut new, 1, import.clone()),
            Response::Migration {
                done: true,
                imported: 2
            }
        );
        assert_eq!(
            ask(&mut new, 1, Request::Load),
            Response::Value {
                value: Some(b"sign-in".to_vec())
            }
        );
        assert!(matches!(
            ask(&mut new, 1, Request::PublicKey),
            Response::Key { public: Some(_) }
        ));
        // Once only, and only for that site.
        assert_eq!(
            ask(&mut new, 1, import),
            Response::Migration {
                done: true,
                imported: 0
            }
        );
        assert_eq!(
            migrated(&mut new, 1),
            Response::Migration {
                done: true,
                imported: 0
            }
        );
        assert_eq!(
            migrated(&mut new, 2),
            Response::Migration {
                done: false,
                imported: 0
            }
        );
        assert_eq!(
            ask(&mut new, 2, Request::Load),
            Response::Value { value: None }
        );
    }
}
