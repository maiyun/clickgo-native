use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsEventPayload {
    pub handle_id: String,
    pub event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Manages native WebSocket connections with custom headers (unavailable in browser WebSocket API).
#[derive(Clone, Default)]
pub struct WsManager {
    sockets: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Message>>>>,
}

impl WsManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn connect<F>(
        &self,
        url: String,
        headers: HashMap<String, String>,
        on_event: F,
    ) -> NativeResult<String>
    where
        F: Fn(WsEventPayload) + Send + Sync + 'static,
    {
        let mut req = url
            .into_client_request()
            .map_err(|e| NativeError::InvalidParam(format!("invalid ws url: {e}")))?;
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| NativeError::InvalidParam(format!("invalid header `{k}`: {e}")))?;
            let val = HeaderValue::from_str(&v)
                .map_err(|e| NativeError::InvalidParam(format!("invalid header value: {e}")))?;
            req.headers_mut().insert(name, val);
        }

        let (ws_stream, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| NativeError::Network(format!("websocket connect failed: {e}")))?;

        let (mut sink, mut stream) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let handle_id = format!("ws_{}", Uuid::new_v4().simple());

        self.sockets
            .lock()
            .unwrap()
            .insert(handle_id.clone(), tx);

        let sockets_ref = Arc::clone(&self.sockets);
        let id_for_task = handle_id.clone();

        tokio::spawn(async move {
            on_event(WsEventPayload {
                handle_id: id_for_task.clone(),
                event: "open",
                text: None,
                data_base64: None,
                reason: None,
            });

            loop {
                tokio::select! {
                    Some(outbound) = rx.recv() => {
                        let is_close = matches!(outbound, Message::Close(_));
                        if sink.send(outbound).await.is_err() || is_close {
                            break;
                        }
                    }
                    inbound = stream.next() => {
                        match inbound {
                            Some(Ok(Message::Text(txt))) => {
                                on_event(WsEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "message",
                                    text: Some(txt.to_string()),
                                    data_base64: None,
                                    reason: None,
                                });
                            }
                            Some(Ok(Message::Binary(bin))) => {
                                on_event(WsEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "message",
                                    text: None,
                                    data_base64: Some(BASE64.encode(&bin)),
                                    reason: None,
                                });
                            }
                            Some(Ok(Message::Close(frame))) => {
                                on_event(WsEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "close",
                                    text: None,
                                    data_base64: None,
                                    reason: frame.map(|f| f.reason.to_string()),
                                });
                                break;
                            }
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                on_event(WsEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "error",
                                    text: None,
                                    data_base64: None,
                                    reason: Some(e.to_string()),
                                });
                                break;
                            }
                            None => {
                                on_event(WsEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "close",
                                    text: None,
                                    data_base64: None,
                                    reason: None,
                                });
                                break;
                            }
                        }
                    }
                }
            }

            sockets_ref.lock().unwrap().remove(&id_for_task);
        });

        Ok(handle_id)
    }

    pub fn send_text(&self, handle_id: &str, text: String) -> NativeResult<()> {
        let tx = self
            .sockets
            .lock()
            .unwrap()
            .get(handle_id)
            .cloned()
            .ok_or_else(|| NativeError::HandleNotFound(handle_id.to_string()))?;
        tx.send(Message::Text(text.into()))
            .map_err(|_| NativeError::Network("websocket already closed".into()))
    }

    pub fn send_binary(&self, handle_id: &str, data: Vec<u8>) -> NativeResult<()> {
        let tx = self
            .sockets
            .lock()
            .unwrap()
            .get(handle_id)
            .cloned()
            .ok_or_else(|| NativeError::HandleNotFound(handle_id.to_string()))?;
        tx.send(Message::Binary(data.into()))
            .map_err(|_| NativeError::Network("websocket already closed".into()))
    }

    pub fn close(&self, handle_id: &str) -> bool {
        if let Some(tx) = self.sockets.lock().unwrap().remove(handle_id) {
            let _ = tx.send(Message::Close(None));
            return true;
        }
        false
    }
}
