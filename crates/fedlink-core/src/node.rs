//! A Freenet node's WebSocket API, native side.
//!
//! `WebApi::recv` is not cancellation-safe and responses carry no request id,
//! so there is one request in flight at a time, and a connection whose request
//! failed or timed out is dropped and reopened on the next request.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ed25519_dalek::SigningKey;
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, ErrorKind,
    HostResponse, RequestError, WebApi,
};
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractInstanceId, ContractKey, ContractWasmAPIVersion,
    Parameters, WrappedContract, WrappedState,
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;

use crate::{Entry, Log, params, read, write};

/// WebSocket endpoint of a node on this machine.
pub const DEFAULT_URL: &str = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("node at {0}: {1}")]
    Connect(String, String),
    #[error("{0}")]
    Request(String),
    #[error(transparent)]
    Log(#[from] crate::Error),
}

pub struct Node {
    url: String,
    timeout: Duration,
    api: Mutex<Option<WebApi>>,
}

impl Node {
    pub fn new(url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            url: url.into(),
            timeout,
            api: Mutex::new(None),
        }
    }

    /// Outer error: the exchange failed. Inner error: the node answered with an error.
    async fn request(
        &self,
        what: &str,
        req: ClientRequest<'static>,
    ) -> Result<Result<HostResponse, ClientError>, NodeError> {
        let mut slot = self.api.lock().await;
        if slot.is_none() {
            let (ws, _) = tokio::time::timeout(self.timeout, connect_async(self.url.as_str()))
                .await
                .map_err(|_| NodeError::Connect(self.url.clone(), "connect timed out".into()))?
                .map_err(|e| NodeError::Connect(self.url.clone(), e.to_string()))?;
            *slot = Some(WebApi::start(ws));
        }
        let api = slot.as_mut().expect("connected above");
        let result = async {
            api.send(req)
                .await
                .map_err(|e| format!("sending {what}: {e}"))?;
            let answer = tokio::time::timeout(self.timeout, api.recv())
                .await
                .map_err(|_| format!("{what} timed out after {:?}", self.timeout))?;
            match answer {
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ChannelClosed
                            | ErrorKind::Disconnect
                            | ErrorKind::TransportProtocolDisconnect
                    ) =>
                {
                    Err(format!("{what}: connection lost: {e}"))
                }
                answer => Ok(answer),
            }
        }
        .await;
        if result.is_err() {
            // The answer may still arrive later and would be read as the next one's.
            *slot = None;
        }
        result.map_err(NodeError::Request)
    }

    /// State of a contract; `None` if the network does not have it.
    pub async fn get(&self, id: ContractInstanceId) -> Result<Option<Vec<u8>>, NodeError> {
        let req = ClientRequest::ContractOp(ContractRequest::Get {
            key: id,
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        });
        match self.request(&format!("GET {id}"), req).await? {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                state,
                ..
            })) if *key.id() == id => Ok(Some(state.to_vec())),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id }))
                if instance_id == id =>
            {
                Ok(None)
            }
            // What a node in local mode answers instead of NotFound.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::RequestError(RequestError::ContractError(ContractError::MissingContract { key }))
                        if *key == id
                ) =>
            {
                Ok(None)
            }
            Ok(other) => Err(NodeError::Request(format!(
                "unexpected answer to GET {id}: {other}"
            ))),
            Err(e) => Err(NodeError::Request(format!("GET {id} failed: {e}"))),
        }
    }

    /// PUT a state; on an existing contract the contract merges it in.
    pub async fn put(
        &self,
        code: &[u8],
        params: Vec<u8>,
        state: Vec<u8>,
    ) -> Result<ContractKey, NodeError> {
        let code = Arc::new(ContractCode::from(code.to_vec()));
        let params = Parameters::from(params);
        let key = ContractKey::from_params_and_code(&params, &*code);
        let req = ClientRequest::ContractOp(ContractRequest::Put {
            contract: ContractContainer::from(ContractWasmAPIVersion::V1(WrappedContract::new(
                code, params,
            ))),
            state: WrappedState::new(state),
            related_contracts: Default::default(),
            subscribe: false,
            blocking_subscribe: false,
        });
        match self.request(&format!("PUT {}", key.id()), req).await? {
            Ok(HostResponse::ContractResponse(ContractResponse::PutResponse { key: k }))
                if k == key =>
            {
                Ok(key)
            }
            // A PUT to a contract the node already has is answered as the update it is.
            Ok(HostResponse::ContractResponse(ContractResponse::UpdateResponse {
                key: k, ..
            })) if k == key => Ok(key),
            Ok(other) => Err(NodeError::Request(format!(
                "unexpected answer to PUT {}: {other}",
                key.id()
            ))),
            Err(e) => Err(NodeError::Request(format!("PUT {} failed: {e}", key.id()))),
        }
    }

    /// Read a log shard written by `key`'s public half.
    pub async fn read_log<T: DeserializeOwned>(
        &self,
        writer: &ed25519_dalek::VerifyingKey,
        name: &str,
    ) -> Result<(u64, Log<T>), NodeError> {
        let id = *crate::contract_key(writer, name).id();
        let state = self.get(id).await?.unwrap_or_default();
        Ok(read(&state, writer, name)?)
    }

    /// Append `items` to log `name` as its writer and publish it.
    /// Returns the new entries.
    ///
    /// ponytail: read-modify-write; two writers with the same key at the same
    /// moment both write `version + 1` and one append is lost. Fine for one owner.
    pub async fn append<T: Serialize + DeserializeOwned + Clone>(
        &self,
        key: &SigningKey,
        name: &str,
        items: Vec<T>,
    ) -> Result<Vec<Entry<T>>, NodeError> {
        let (version, mut log) = self.read_log::<T>(&key.verifying_key(), name).await?;
        let at = now();
        let new: Vec<Entry<T>> = items
            .into_iter()
            .map(|item| Entry {
                id: new_id(),
                at,
                item,
            })
            .collect();
        log.entries.extend(new.iter().cloned());
        let state = write(&log, key, name, version + 1)?;
        self.put(
            crate::CONTRACT_WASM,
            params(&key.verifying_key(), name),
            state,
        )
        .await?;
        Ok(new)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 16 random bytes, hex.
pub fn new_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS randomness");
    hex::encode(b)
}

/// A new signing key from OS randomness.
pub fn generate_key() -> SigningKey {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).expect("OS randomness");
    SigningKey::from_bytes(&secret)
}

/// Load a key written by [`save_key`]: the 32-byte secret, hex.
pub fn load_key(path: &std::path::Path) -> std::io::Result<SigningKey> {
    let text = std::fs::read_to_string(path)?;
    let bytes: [u8; 32] = hex::decode(text.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| {
            std::io::Error::other(format!("{}: expected 32 hex-encoded bytes", path.display()))
        })?;
    Ok(SigningKey::from_bytes(&bytes))
}

/// Write `key` to a new file (never overwrites; 0600 on unix).
pub fn save_key(path: &std::path::Path, key: &SigningKey) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path)?;
    writeln!(f, "{}", hex::encode(key.to_bytes()))?;
    f.sync_all()
}
