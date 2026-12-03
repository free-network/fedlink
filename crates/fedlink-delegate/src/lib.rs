//! `fedlink-delegate`: the owner's signing key, kept on the owner's node.
//!
//! A website stores its owner key once ([`Request::ImportKey`]); afterwards it
//! can only ask for outbox states signed with it. Keys are stored per website
//! (the node attests which one sent a message), so no other site can use them.
//! A site can also keep one value of its own ([`Request::Store`]).

use ed25519_dalek::SigningKey;
use fedlink_core::delegate::{Request, Response};
use fedlink_core::{Log, OUTBOX, key_to_string};
use freenet_stdlib::prelude::*;

pub struct FedlinkDelegate;

fn secret_name(site: &ContractInstanceId) -> Vec<u8> {
    let mut name = b"fedlink/owner-key/".to_vec();
    name.extend_from_slice(site.as_bytes());
    name
}

fn value_name(site: &ContractInstanceId) -> Vec<u8> {
    let mut name = b"fedlink/value/".to_vec();
    name.extend_from_slice(site.as_bytes());
    name
}

/// What to do with one request from `site`, given its stored secret key.
fn handle(stored: Option<SigningKey>, request: Request) -> (Response, Option<SigningKey>) {
    match request {
        Request::ImportKey { secret } => {
            let key = hex::decode(secret.trim())
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .map(|b| SigningKey::from_bytes(&b));
            match key {
                Some(key) => (
                    Response::Key {
                        public: Some(key_to_string(&key.verifying_key())),
                    },
                    Some(key),
                ),
                None => (
                    Response::Error {
                        message: "the key must be 32 bytes, hex".into(),
                    },
                    None,
                ),
            }
        }
        Request::PublicKey => (
            Response::Key {
                public: stored.map(|k| key_to_string(&k.verifying_key())),
            },
            None,
        ),
        // Handled with the store in `process`.
        Request::Store { .. } | Request::Load => (
            Response::Error {
                message: "not a key request".into(),
            },
            None,
        ),
        Request::SignOutbox { version, payload } => {
            let Some(key) = stored else {
                return (
                    Response::Error {
                        message: "no owner key imported for this site".into(),
                    },
                    None,
                );
            };
            // Only well-formed outbox logs get signed.
            let signed = serde_json::from_slice::<Log<fedlink_core::Command>>(&payload)
                .map_err(|e| e.to_string())
                .and_then(|log| {
                    fedlink_core::write(&log, &key, OUTBOX, version).map_err(|e| e.to_string())
                });
            match signed {
                Ok(state) => (Response::Signed { state }, None),
                Err(message) => (Response::Error { message }, None),
            }
        }
    }
}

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
        let response = match &request {
            Request::Store { value: Some(v) } if v.len() > fedlink_core::delegate::MAX_STORED => {
                Some(Response::Error {
                    message: "value too large".into(),
                })
            }
            Request::Store { value } => {
                let name = value_name(&site);
                let stored = match value {
                    Some(v) => ctx.set_secret(&name, v),
                    None => {
                        ctx.remove_secret(&name);
                        true
                    }
                };
                Some(if stored {
                    Response::Value {
                        value: value.clone(),
                    }
                } else {
                    Response::Error {
                        message: "could not store the value".into(),
                    }
                })
            }
            Request::Load => Some(Response::Value {
                value: ctx.get_secret(&value_name(&site)),
            }),
            _ => None,
        };
        if let Some(response) = response {
            let payload =
                serde_json::to_vec(&response).map_err(|e| DelegateError::Deser(e.to_string()))?;
            return Ok(vec![OutboundDelegateMsg::ApplicationMessage(
                ApplicationMessage::new(payload)
                    .with_context(msg.context)
                    .processed(true),
            )]);
        }
        let name = secret_name(&site);
        let stored = ctx
            .get_secret(&name)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(|b| SigningKey::from_bytes(&b));
        let (response, store) = handle(stored, request);
        if let Some(key) = store
            && !ctx.set_secret(&name, &key.to_bytes())
        {
            return Err(DelegateError::Other("could not store the key".into()));
        }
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
    use super::*;
    use fedlink_core::{Command, Entry, read};

    #[test]
    fn import_then_sign() {
        let secret = [9u8; 32];
        let (resp, stored) = handle(
            None,
            Request::ImportKey {
                secret: hex::encode(secret),
            },
        );
        let key = stored.expect("stored");
        assert_eq!(
            resp,
            Response::Key {
                public: Some(key_to_string(&key.verifying_key()))
            }
        );

        let log = Log {
            entries: vec![Entry {
                id: "1".into(),
                at: 1,
                item: Command::Delete { post: "p".into() },
            }],
        };
        let (resp, _) = handle(
            Some(key.clone()),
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

        let (resp, _) = handle(
            Some(key),
            Request::SignOutbox {
                version: 5,
                payload: b"not a log".to_vec(),
            },
        );
        assert!(matches!(resp, Response::Error { .. }));
        assert!(matches!(
            handle(
                None,
                Request::SignOutbox {
                    version: 1,
                    payload: vec![]
                }
            )
            .0,
            Response::Error { .. }
        ));
        assert!(matches!(
            handle(
                None,
                Request::ImportKey {
                    secret: "zz".into()
                }
            )
            .0,
            Response::Error { .. }
        ));
    }
}
