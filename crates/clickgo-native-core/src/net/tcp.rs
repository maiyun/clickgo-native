use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TcpEventPayload {
    pub handle_id: String,
    pub event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_handle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TcpListenInfo {
    pub handle_id: String,
    pub local_addr: String,
}

/// Manages raw TCP client sockets and local TCP listeners.
#[derive(Clone, Default)]
pub struct TcpManager {
    clients: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Vec<u8>>>>>,
    listeners: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
}

impl TcpManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect to a remote `host:port` TCP endpoint.
    pub async fn connect<F>(&self, addr: String, on_event: F) -> NativeResult<String>
    where
        F: Fn(TcpEventPayload) + Send + Sync + 'static,
    {
        let stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| NativeError::Network(format!("tcp connect `{addr}` failed: {e}")))?;
        Ok(self.spawn_client(stream, Arc::new(on_event)))
    }

    /// Bind a local TCP listener (e.g. `127.0.0.1:0` for ephemeral port).
    pub async fn listen<F>(&self, bind_addr: String, on_event: F) -> NativeResult<TcpListenInfo>
    where
        F: Fn(TcpEventPayload) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(&bind_addr)
            .await
            .map_err(|e| NativeError::Network(format!("tcp bind `{bind_addr}` failed: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| NativeError::Network(e.to_string()))?
            .to_string();

        let listener_id = format!("tcpl_{}", Uuid::new_v4().simple());
        let (stop_tx, mut stop_rx) = watch::channel(false);
        self.listeners
            .lock()
            .unwrap()
            .insert(listener_id.clone(), stop_tx);

        let manager = self.clone();
        let cb: Arc<dyn Fn(TcpEventPayload) + Send + Sync> = Arc::new(on_event);
        let id_for_task = listener_id.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, peer)) => {
                                let child_id = manager.spawn_client(stream, Arc::clone(&cb));
                                cb(TcpEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "accept",
                                    data_base64: None,
                                    text: None,
                                    peer_addr: Some(peer.to_string()),
                                    child_handle_id: Some(child_id),
                                    reason: None,
                                });
                            }
                            Err(e) => {
                                cb(TcpEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "error",
                                    data_base64: None,
                                    text: None,
                                    peer_addr: None,
                                    child_handle_id: None,
                                    reason: Some(e.to_string()),
                                });
                                break;
                            }
                        }
                    }
                }
            }
            manager.listeners.lock().unwrap().remove(&id_for_task);
        });

        Ok(TcpListenInfo {
            handle_id: listener_id,
            local_addr,
        })
    }

    fn spawn_client(
        &self,
        stream: TcpStream,
        cb: Arc<dyn Fn(TcpEventPayload) + Send + Sync>,
    ) -> String {
        let peer_addr = stream.peer_addr().ok().map(|a| a.to_string());
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let handle_id = format!("tcp_{}", Uuid::new_v4().simple());
        self.clients
            .lock()
            .unwrap()
            .insert(handle_id.clone(), tx);

        let clients_ref = Arc::clone(&self.clients);
        let id_for_task = handle_id.clone();

        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                tokio::select! {
                    outbound = rx.recv() => {
                        match outbound {
                            Some(data) => {
                                if writer.write_all(&data).await.is_err() {
                                    break;
                                }
                            }
                            None => {
                                let _ = writer.shutdown().await;
                                break;
                            }
                        }
                    }
                    read_res = reader.read(&mut buf) => {
                        match read_res {
                            Ok(0) => {
                                cb(TcpEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "close",
                                    data_base64: None,
                                    text: None,
                                    peer_addr: peer_addr.clone(),
                                    child_handle_id: None,
                                    reason: None,
                                });
                                break;
                            }
                            Ok(n) => {
                                let slice = &buf[..n];
                                cb(TcpEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "data",
                                    data_base64: Some(BASE64.encode(slice)),
                                    text: std::str::from_utf8(slice).ok().map(|s| s.to_string()),
                                    peer_addr: peer_addr.clone(),
                                    child_handle_id: None,
                                    reason: None,
                                });
                            }
                            Err(e) => {
                                cb(TcpEventPayload {
                                    handle_id: id_for_task.clone(),
                                    event: "error",
                                    data_base64: None,
                                    text: None,
                                    peer_addr: peer_addr.clone(),
                                    child_handle_id: None,
                                    reason: Some(e.to_string()),
                                });
                                break;
                            }
                        }
                    }
                }
            }
            clients_ref.lock().unwrap().remove(&id_for_task);
        });

        handle_id
    }

    pub fn write(&self, handle_id: &str, data: Vec<u8>) -> NativeResult<()> {
        let tx = self
            .clients
            .lock()
            .unwrap()
            .get(handle_id)
            .cloned()
            .ok_or_else(|| NativeError::HandleNotFound(handle_id.to_string()))?;
        tx.send(data)
            .map_err(|_| NativeError::Network("tcp socket already closed".into()))
    }

    pub fn close_client(&self, handle_id: &str) -> bool {
        self.clients.lock().unwrap().remove(handle_id).is_some()
    }

    pub fn close_listener(&self, handle_id: &str) -> bool {
        if let Some(tx) = self.listeners.lock().unwrap().remove(handle_id) {
            let _ = tx.send(true);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn tcp_loopback_echo_roundtrip() {
        let tcp = TcpManager::new();
        let received = Arc::new(AtomicBool::new(false));
        let received_flag = Arc::clone(&received);
        let tcp_for_server = tcp.clone();

        let info = tcp
            .listen("127.0.0.1:0".into(), move |ev| {
                if ev.event == "data"
                    && ev.text.as_deref() == Some("ping")
                {
                    let _ = tcp_for_server.write(&ev.handle_id, b"pong".to_vec());
                }
            })
            .await
            .unwrap();

        let client_id = tcp
            .connect(info.local_addr.clone(), move |ev| {
                if ev.event == "data" && ev.text.as_deref() == Some("pong") {
                    received_flag.store(true, Ordering::SeqCst);
                }
            })
            .await
            .unwrap();

        tcp.write(&client_id, b"ping".to_vec()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(received.load(Ordering::SeqCst));

        assert!(tcp.close_client(&client_id));
        assert!(tcp.close_listener(&info.handle_id));
    }
}
