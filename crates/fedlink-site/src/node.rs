//! The node's WebSocket API from inside a Freenet web app, the way River and
//! clover-search do it: URL from the page's location, plus the auth token the
//! node injects as `window.__FREENET_AUTH_TOKEN__`.
//!
//! Responses carry no request id, so requests go one at a time.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractResponse, ErrorKind, HostResponse, WebApi,
};
use freenet_stdlib::prelude::ContractInstanceId;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use futures::lock::Mutex;
use wasm_bindgen::JsValue;

const CONNECT_TIMEOUT_MS: i32 = 5_000;
/// Above the node's 60 s operation TTL.
const REQUEST_TIMEOUT_MS: i32 = 90_000;

/// The node's answer; transport failures are `ErrorKind::Unhandled`.
pub type Answer = Result<HostResponse, ClientError>;

fn failure(cause: String) -> ClientError {
    ErrorKind::Unhandled {
        cause: cause.into(),
    }
    .into()
}

#[derive(Default)]
struct Shared {
    waiting: RefCell<Option<oneshot::Sender<Answer>>>,
    /// The connection failed or closed: reconnect on the next request.
    lost: Cell<bool>,
    /// Bumped per connection, so a replaced socket's callbacks do nothing.
    current: Cell<u64>,
    /// Where update notifications of subscribed contracts go.
    changed: RefCell<Option<mpsc::UnboundedSender<ContractInstanceId>>>,
}

impl Shared {
    fn answer(&self, a: Answer) {
        // A subscribed contract changed: not an answer to a request.
        if let Ok(HostResponse::ContractResponse(ContractResponse::UpdateNotification {
            key,
            ..
        })) = &a
        {
            if let Some(tx) = &*self.changed.borrow() {
                let _ = tx.unbounded_send(*key.id());
            }
            return;
        }
        if let Some(tx) = self.waiting.borrow_mut().take() {
            let _ = tx.send(a);
        }
    }
}

#[derive(Default)]
pub struct Node {
    api: Mutex<Option<WebApi>>,
    shared: Rc<Shared>,
}

impl Node {
    /// The ids of subscribed contracts as they change. A new call replaces
    /// the previous receiver.
    pub fn changes(&self) -> mpsc::UnboundedReceiver<ContractInstanceId> {
        let (tx, rx) = mpsc::unbounded();
        *self.shared.changed.borrow_mut() = Some(tx);
        rx
    }

    pub async fn request(&self, req: ClientRequest<'static>) -> Answer {
        let mut api = self.api.lock().await;
        if api.is_none() || self.shared.lost.get() {
            *api = None;
            *api = Some(self.connect().await.map_err(failure)?);
        }
        let (tx, rx) = oneshot::channel();
        *self.shared.waiting.borrow_mut() = Some(tx);
        if let Err(e) = api.as_mut().expect("connected").send(req).await {
            self.shared.waiting.borrow_mut().take();
            self.shared.lost.set(true);
            return Err(failure(format!("sending to the node failed: {e}")));
        }
        let answer = match select(rx, Box::pin(sleep(REQUEST_TIMEOUT_MS))).await {
            Either::Left((Ok(a), _)) => a,
            Either::Left((Err(_), _)) => Err(failure("the request was dropped".into())),
            Either::Right(_) => Err(failure(format!(
                "no answer from the node within {} s",
                REQUEST_TIMEOUT_MS / 1000
            ))),
        };
        if answer.is_err() {
            // A late answer would be taken for the next request's.
            self.shared.waiting.borrow_mut().take();
            self.shared.lost.set(true);
        }
        answer
    }

    async fn connect(&self) -> Result<WebApi, String> {
        let (url, host) = websocket_url()?;
        let socket = web_sys::WebSocket::new(&url)
            // The exception can echo the URL with its auth token: name only the host.
            .map_err(|_| format!("could not open a WebSocket to the node at {host}"))?;
        let conn = self.shared.current.get() + 1;
        self.shared.current.set(conn);
        self.shared.lost.set(false);

        let (open_tx, open_rx) = oneshot::channel::<bool>();
        let open_tx = Rc::new(RefCell::new(Some(open_tx)));
        let on_result = {
            let shared = self.shared.clone();
            move |r: Answer| {
                if shared.current.get() == conn {
                    shared.answer(r);
                }
            }
        };
        let on_error = {
            let shared = self.shared.clone();
            let open_tx = open_tx.clone();
            move |e: freenet_stdlib::client_api::Error| {
                if let Some(tx) = open_tx.borrow_mut().take() {
                    let _ = tx.send(false);
                }
                if shared.current.get() == conn {
                    shared.lost.set(true);
                    shared.answer(Err(failure(format!(
                        "lost the connection to the node ({e})"
                    ))));
                }
            }
        };
        let api = WebApi::start(socket.clone(), on_result, on_error, move || {
            if let Some(tx) = open_tx.borrow_mut().take() {
                let _ = tx.send(true);
            }
        });
        // stdlib's onerror reads ErrorEvent fields off a plain Event and throws;
        // the close event that follows reports the failure.
        socket.set_onerror(None);

        match select(open_rx, Box::pin(sleep(CONNECT_TIMEOUT_MS))).await {
            Either::Left((Ok(true), _)) => Ok(api),
            _ => {
                self.shared.lost.set(true);
                Err(format!("could not connect to the Freenet node at {host}"))
            }
        }
    }
}

fn websocket_url() -> Result<(String, String), String> {
    let window = web_sys::window().ok_or("no window")?;
    let location = window.location();
    let host = location.host().map_err(|_| "cannot read the page's host")?;
    let scheme = if location.protocol().as_deref() == Ok("https:") {
        "wss:"
    } else {
        "ws:"
    };
    let mut url = format!("{scheme}//{host}/v1/contract/command?encodingProtocol=native");
    if let Some(token) = js_sys::Reflect::get(&window, &JsValue::from_str("__FREENET_AUTH_TOKEN__"))
        .ok()
        .and_then(|t| t.as_string())
    {
        url += &format!("&authToken={token}");
    }
    Ok((url, host))
}

pub async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        web_sys::window()
            .expect("window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
            .expect("setTimeout");
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}
