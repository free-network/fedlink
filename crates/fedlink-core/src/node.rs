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

    async fn connect(&self) -> Result<WebApi, NodeError> {
        let (ws, _) = tokio::time::timeout(self.timeout, connect_async(self.url.as_str()))
            .await
            .map_err(|_| NodeError::Connect(self.url.clone(), "connect timed out".into()))?
            .map_err(|e| NodeError::Connect(self.url.clone(), e.to_string()))?;
        Ok(WebApi::start(ws))
    }

    /// Subscribe to `ids` on a connection of its own. Contracts the node
    /// refuses (e.g. not on the network yet) are left out and returned with
    /// the reason.
    pub async fn subscribe(
        &self,
        ids: &[ContractInstanceId],
    ) -> Result<(Subscription, Vec<(ContractInstanceId, String)>), NodeError> {
        let mut api = self.connect().await?;
        let mut refused = Vec::new();
        for &id in ids {
            api.send(ClientRequest::ContractOp(ContractRequest::Subscribe {
                key: id,
                summary: None,
            }))
            .await
            .map_err(|e| NodeError::Request(format!("sending SUBSCRIBE {id}: {e}")))?;
            loop {
                let answer = tokio::time::timeout(self.timeout, api.recv())
                    .await
                    .map_err(|_| NodeError::Request(format!("SUBSCRIBE {id} timed out")))?;
                match answer {
                    Ok(HostResponse::ContractResponse(ContractResponse::SubscribeResponse {
                        key,
                        subscribed,
                    })) if *key.id() == id => {
                        if !subscribed {
                            refused.push((id, "the node did not subscribe".into()));
                        }
                        break;
                    }
                    Ok(HostResponse::ContractResponse(ContractResponse::NotFound {
                        instance_id,
                    })) if instance_id == id => {
                        refused.push((id, "not found".into()));
                        break;
                    }
                    // Changes of contracts subscribed just before; the caller
                    // reads everything once subscribed anyway.
                    Ok(_) => {}
                    Err(e) if lost(&e) => {
                        return Err(NodeError::Request(format!("SUBSCRIBE {id}: {e}")));
                    }
                    Err(e) => {
                        refused.push((id, e.to_string()));
                        break;
                    }
                }
            }
        }
        Ok((Subscription { api }, refused))
    }

    /// Outer error: the exchange failed. Inner error: the node answered with an error.
    async fn request(
        &self,
        what: &str,
        req: ClientRequest<'static>,
    ) -> Result<Result<HostResponse, ClientError>, NodeError> {
        let mut slot = self.api.lock().await;
        if slot.is_none() {
            *slot = Some(self.connect().await?);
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
                Err(e) if lost(&e) => Err(format!("{what}: connection lost: {e}")),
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

    /// State, parameters and code hash (base58) of a contract; `None` if the
    /// network does not have it.
    pub async fn get_contract(
        &self,
        id: ContractInstanceId,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, String)>, NodeError> {
        let req = ClientRequest::ContractOp(ContractRequest::Get {
            key: id,
            return_contract_code: true,
            subscribe: false,
            blocking_subscribe: false,
        });
        match self.request(&format!("GET {id}"), req).await? {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                contract: Some(contract),
                state,
            })) if *key.id() == id => Ok(Some((
                state.to_vec(),
                contract.params().into_bytes(),
                key.encoded_code_hash(),
            ))),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id }))
                if instance_id == id =>
            {
                Ok(None)
            }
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
            Err(e) => Err(NodeError::Request(format!("GET {id}: {e}"))),
        }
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

    /// UPDATE a contract with a delta (the meta contract's registrations).
    pub async fn update(&self, key: ContractKey, delta: Vec<u8>) -> Result<(), NodeError> {
        let req = ClientRequest::ContractOp(ContractRequest::Update {
            key,
            data: freenet_stdlib::prelude::UpdateData::Delta(
                freenet_stdlib::prelude::StateDelta::from(delta),
            ),
        });
        match self.request(&format!("UPDATE {}", key.id()), req).await? {
            Ok(HostResponse::ContractResponse(ContractResponse::UpdateResponse { .. })) => Ok(()),
            Ok(other) => Err(NodeError::Request(format!(
                "unexpected answer to UPDATE {}: {other}",
                key.id()
            ))),
            Err(e) => Err(NodeError::Request(format!(
                "UPDATE {} failed: {e}",
                key.id()
            ))),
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

fn lost(e: &ClientError) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ChannelClosed | ErrorKind::Disconnect | ErrorKind::TransportProtocolDisconnect
    )
}

/// Change notifications from [`Node::subscribe`].
pub struct Subscription {
    api: WebApi,
}

impl Subscription {
    /// Waits for a subscribed contract to change. Not cancellation-safe: drop the subscription once a call was
    /// cancelled.
    pub async fn changed(&mut self) -> Result<ContractInstanceId, NodeError> {
        loop {
            match self.api.recv().await {
                Ok(HostResponse::ContractResponse(ContractResponse::UpdateNotification {
                    key,
                    ..
                })) => return Ok(*key.id()),
                Ok(_) => {}
                Err(e) => return Err(NodeError::Request(format!("subscription: {e}"))),
            }
        }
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
    hex::encode(random::<16>())
}

/// `N` bytes of OS randomness.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS randomness");
    b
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
