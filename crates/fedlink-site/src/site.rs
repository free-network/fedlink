use std::cell::RefCell;
use std::sync::Arc;

use fedlink_core::delegate::{Request, Response};
use fedlink_core::{
    Command, Entry, Inbound, Log, OUTBOX, contract_key, inbox_name, params, parse_key, read,
};
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, DelegateRequest,
    ErrorKind, HostResponse, RequestError,
};
use freenet_stdlib::prelude::{
    ApplicationMessage, ContractCode, ContractContainer, ContractInstanceId, ContractKey,
    ContractWasmAPIVersion, Delegate, DelegateCode, DelegateContainer, DelegateKey,
    DelegateWasmAPIVersion, InboundDelegateMsg, OutboundDelegateMsg, Parameters, StateDelta,
    UpdateData, WrappedContract, WrappedState,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

use crate::node::{Answer, Node};

/// One page's connection to its node, and (after [`Site::load_delegate`]) to
/// the owner-key delegate.
#[derive(Default)]
pub struct Site {
    node: Node,
    delegate: RefCell<Option<DelegateKey>>,
}

fn err(e: ClientError) -> String {
    e.to_string()
}

impl Site {
    pub fn new() -> Self {
        Self::default()
    }

    /// A contract's state, parameters and code hash (base58); `None` if the
    /// network does not have it.
    pub async fn get_contract(
        &self,
        id: ContractInstanceId,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, String)>, String> {
        Ok(self.get_with_code(id).await?.map(|(contract, state)| {
            (
                state,
                contract.params().into_bytes(),
                contract.key().encoded_code_hash(),
            )
        }))
    }

    /// A contract with its code, and its state.
    async fn get_with_code(
        &self,
        id: ContractInstanceId,
    ) -> Result<Option<(ContractContainer, Vec<u8>)>, String> {
        let answer = self
            .node
            .request(ClientRequest::ContractOp(ContractRequest::Get {
                key: id,
                return_contract_code: true,
                subscribe: false,
                blocking_subscribe: false,
            }))
            .await;
        match answer {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                contract: Some(contract),
                state,
            })) if *key.id() == id => Ok(Some((contract, state.to_vec()))),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { .. })) => Ok(None),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::RequestError(RequestError::ContractError(
                        ContractError::MissingContract { .. }
                    ))
                ) =>
            {
                Ok(None)
            }
            other => Err(unexpected("GET", other)),
        }
    }

    /// Puts `state` into contract `id` again, with the code the network has
    /// for it. A PUT goes on to the network even when this node's copy holds
    /// the state already; an UPDATE that changes nothing here goes no
    /// further, so a peer that missed it never hears of it. False: no such
    /// contract.
    pub async fn put_again(&self, id: ContractInstanceId, state: Vec<u8>) -> Result<bool, String> {
        let Some((contract, _)) = self.get_with_code(id).await? else {
            return Ok(false);
        };
        self.put_container(contract, state).await?;
        Ok(true)
    }

    /// Subscribes to a contract: [`Site::changes`] yields its id when it changes.
    /// A lost connection ends subscriptions: subscribe again now and then.
    pub async fn subscribe(&self, id: ContractInstanceId) -> Result<(), String> {
        let answer = self
            .node
            .request(ClientRequest::ContractOp(ContractRequest::Subscribe {
                key: id,
                summary: None,
            }))
            .await;
        match answer {
            Ok(HostResponse::ContractResponse(ContractResponse::SubscribeResponse {
                subscribed: true,
                ..
            })) => Ok(()),
            other => Err(unexpected("SUBSCRIBE", other)),
        }
    }

    /// Ids of subscribed contracts as they change.
    pub fn changes(&self) -> futures::channel::mpsc::UnboundedReceiver<ContractInstanceId> {
        self.node.changes()
    }

    /// A contract's state; `None` if the network does not have it.
    pub async fn get(&self, id: ContractInstanceId) -> Result<Option<Vec<u8>>, String> {
        let answer = self
            .node
            .request(ClientRequest::ContractOp(ContractRequest::Get {
                key: id,
                return_contract_code: false,
                subscribe: false,
                blocking_subscribe: false,
            }))
            .await;
        match answer {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                state,
                ..
            })) if *key.id() == id => Ok(Some(state.to_vec())),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { .. })) => Ok(None),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::RequestError(RequestError::ContractError(
                        ContractError::MissingContract { .. }
                    ))
                ) =>
            {
                Ok(None)
            }
            other => Err(unexpected("GET", other)),
        }
    }

    /// The inbox of `account` on the bridge with key `bridge` (base58).
    /// Empty until the bridge has written it.
    pub async fn inbox(&self, bridge: &str, account: &str) -> Result<Log<Inbound>, String> {
        let bridge = parse_key(bridge).map_err(|e| e.to_string())?;
        let name = inbox_name(account);
        let state = self
            .get(*contract_key(&bridge, &name).id())
            .await?
            .unwrap_or_default();
        Ok(read(&state, &bridge, &name).map_err(|e| e.to_string())?.1)
    }

    /// Register `fedlink-delegate` (its wasm fetched from `wasm_url`) with the node.
    pub async fn load_delegate(&self, wasm_url: &str) -> Result<(), String> {
        let code = fetch_bytes(wasm_url).await?;
        let params = Parameters::from(Vec::<u8>::new());
        let delegate = Delegate::from((&DelegateCode::from(code), &params)).into_owned();
        let key = delegate.key().clone();
        let answer = self
            .node
            .request(ClientRequest::DelegateOp(
                DelegateRequest::RegisterDelegate {
                    delegate: DelegateContainer::Wasm(DelegateWasmAPIVersion::V1(delegate)),
                    // Ignored by the node (it derives the delegate's key itself).
                    cipher: [0; 32],
                    nonce: [0; 24],
                },
            ))
            .await;
        match answer {
            Ok(HostResponse::DelegateResponse { key: k, .. }) if k == key => {
                *self.delegate.borrow_mut() = Some(key);
                // An older build may hold this site's key or sign-in. Never
                // fatal: the page works with what this build has.
                if let Err(e) = self.migrate().await {
                    web_sys::console::warn_1(
                        &format!("fedlink: migrating the delegate: {e}").into(),
                    );
                }
                Ok(())
            }
            other => Err(unexpected("registering the delegate", other)),
        }
    }

    /// Sends one request to the loaded delegate ([`Site::load_delegate`]).
    pub async fn ask(&self, request: &Request) -> Result<Response, String> {
        let key = self
            .delegate
            .borrow()
            .clone()
            .ok_or("the fedlink delegate is not loaded")?;
        self.ask_at(key, request).await
    }

    /// Carries this site's secrets over from older delegate builds still
    /// registered on the node (`fedlink_core::delegate::LINEAGE`), newest
    /// first, stopping at the first that brings any. Returns how many came over.
    async fn migrate(&self) -> Result<usize, String> {
        use fedlink_core::delegate::predecessors;
        for p in predecessors() {
            let old = DelegateKey::from_params(p.code_hash, &Parameters::from(Vec::<u8>::new()))
                .map_err(|e| format!("lineage: {e}"))?;
            let predecessor = p.code_hash.to_owned();
            if !p.exports {
                // An early build: only the value a site stored comes over.
                if let Ok(Response::Value { value: Some(_) }) = self.ask(&Request::Load).await {
                    return Ok(0);
                }
                if let Ok(Response::Value { value: Some(v) }) =
                    self.ask_at(old, &Request::Load).await
                {
                    self.ask(&Request::Store { value: Some(v) }).await?;
                    return Ok(1);
                }
                continue;
            }
            if let Ok(Response::Migration { done: true, .. }) = self
                .ask(&Request::Migrated {
                    predecessor: predecessor.clone(),
                })
                .await
            {
                return Ok(0);
            }
            // Not registered on this node, or not answering: nothing to carry.
            let Ok(Response::Exported { data }) = self.ask_at(old, &Request::Export).await else {
                continue;
            };
            match self.ask(&Request::Import { predecessor, data }).await? {
                Response::Migration { imported, .. } if imported > 0 => return Ok(imported),
                Response::Migration { .. } => continue,
                other => return Err(format!("importing: unexpected answer {other:?}")),
            }
        }
        Ok(0)
    }

    async fn ask_at(&self, key: DelegateKey, request: &Request) -> Result<Response, String> {
        let payload = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        let answer = self
            .node
            .request(ClientRequest::DelegateOp(
                DelegateRequest::ApplicationMessages {
                    key: key.clone(),
                    params: Parameters::from(Vec::<u8>::new()),
                    inbound: vec![InboundDelegateMsg::ApplicationMessage(
                        ApplicationMessage::new(payload),
                    )],
                },
            ))
            .await;
        let values = match answer {
            Ok(HostResponse::DelegateResponse { key: k, values }) if k == key => values,
            other => return Err(unexpected("asking the delegate", other)),
        };
        let reply = values.into_iter().find_map(|v| match v {
            OutboundDelegateMsg::ApplicationMessage(m) => Some(m.payload),
            _ => None,
        });
        match serde_json::from_slice(&reply.ok_or("the delegate did not answer")?) {
            Ok(Response::Error { message }) => Err(message),
            Ok(r) => Ok(r),
            Err(e) => Err(format!("unreadable answer from the delegate: {e}")),
        }
    }

    /// The owner key this site stored in the delegate, if any (base58).
    pub async fn owner_key(&self) -> Result<Option<String>, String> {
        match self.ask(&Request::PublicKey).await? {
            Response::Key { public } => Ok(public),
            other => Err(format!("unexpected answer {other:?}")),
        }
    }

    /// Store the owner's secret key (hex) in the delegate; returns the public key.
    pub async fn import_key(&self, secret_hex: &str) -> Result<String, String> {
        match self
            .ask(&Request::ImportKey {
                secret: secret_hex.to_owned(),
            })
            .await?
        {
            Response::Key { public: Some(k) } => Ok(k),
            other => Err(format!("unexpected answer {other:?}")),
        }
    }

    /// Append `command` to the owner's outbox; returns the new entry's id.
    ///
    /// ponytail: read-modify-write like the CLI; two writers at once lose one append.
    pub async fn publish(&self, command: Command) -> Result<String, String> {
        let owner = self
            .owner_key()
            .await?
            .ok_or("import the owner key first")?;
        let owner = parse_key(&owner).map_err(|e| e.to_string())?;
        let state = self
            .get(*contract_key(&owner, OUTBOX).id())
            .await?
            .unwrap_or_default();
        let (version, mut log) =
            read::<Command>(&state, &owner, OUTBOX).map_err(|e| e.to_string())?;
        let id = random_id()?;
        let at = (js_sys::Date::now() / 1000.0) as u64;
        log.entries.push(Entry {
            id: id.clone(),
            at,
            item: command,
        });
        let payload = serde_json::to_vec(&log).map_err(|e| e.to_string())?;
        let signed = match self
            .ask(&Request::SignOutbox {
                version: version + 1,
                payload,
            })
            .await?
        {
            Response::Signed { state } => state,
            other => return Err(format!("unexpected answer {other:?}")),
        };
        self.put(fedlink_core::CONTRACT_WASM, params(&owner, OUTBOX), signed)
            .await
            .map_err(|e| format!("publishing the outbox: {e}"))?;
        Ok(id)
    }

    /// Stores `state` in the contract with `code` and `params`, creating it if needed.
    pub async fn put(&self, code: &[u8], params: Vec<u8>, state: Vec<u8>) -> Result<(), String> {
        let code = Arc::new(ContractCode::from(code.to_vec()));
        self.put_container(
            ContractContainer::from(ContractWasmAPIVersion::V1(WrappedContract::new(
                code,
                Parameters::from(params),
            ))),
            state,
        )
        .await
    }

    async fn put_container(
        &self,
        contract: ContractContainer,
        state: Vec<u8>,
    ) -> Result<(), String> {
        let answer = self
            .node
            .request(ClientRequest::ContractOp(ContractRequest::Put {
                contract,
                state: WrappedState::new(state),
                related_contracts: Default::default(),
                subscribe: false,
                blocking_subscribe: false,
            }))
            .await;
        match answer {
            Ok(HostResponse::ContractResponse(
                ContractResponse::PutResponse { .. } | ContractResponse::UpdateResponse { .. },
            )) => Ok(()),
            other => Err(unexpected("PUT", other)),
        }
    }

    /// Sends a delta to an existing contract, which merges it.
    pub async fn update(&self, key: ContractKey, delta: Vec<u8>) -> Result<(), String> {
        let answer = self
            .node
            .request(ClientRequest::ContractOp(ContractRequest::Update {
                key,
                data: UpdateData::Delta(StateDelta::from(delta)),
            }))
            .await;
        match answer {
            Ok(HostResponse::ContractResponse(ContractResponse::UpdateResponse { .. })) => Ok(()),
            other => Err(unexpected("UPDATE", other)),
        }
    }
}

fn unexpected(what: &str, answer: Answer) -> String {
    match answer {
        Ok(r) => format!("{what}: unexpected answer from the node: {r}"),
        Err(e) => format!("{what}: {}", err(e)),
    }
}

async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let window = web_sys::window().ok_or("no window")?;
    let resp: web_sys::Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|_| format!("fetching {url} failed"))?
        .dyn_into()
        .map_err(|_| "fetch returned no Response")?;
    if !resp.ok() {
        return Err(format!("fetching {url}: HTTP {}", resp.status()));
    }
    let buf = JsFuture::from(
        resp.array_buffer()
            .map_err(|_| "reading the response failed")?,
    )
    .await
    .map_err(|_| "reading the response failed")?;
    Ok(js_sys::Uint8Array::new(&buf).to_vec())
}

/// 16 random bytes, hex, from the browser's CSPRNG.
fn random_id() -> Result<String, String> {
    let crypto = web_sys::window()
        .ok_or("no window")?
        .crypto()
        .map_err(|_| "no crypto")?;
    let mut b = [0u8; 16];
    crypto
        .get_random_values_with_u8_array(&mut b)
        .map_err(|_| "no randomness")?;
    Ok(hex::encode(b))
}
