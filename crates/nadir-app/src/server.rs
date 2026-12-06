//! Local loopback (`127.0.0.1`) WebSocket server implementing the Nadir v1 protocol.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use nadir_protocol::{ClientMessage, DEFAULT_WS_PATH, Event, ServerMessage, extract_request_id};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{StatusCode, header::ORIGIN};

use crate::backend::{AppSnapshot, BackendHandle};

/// A bound `127.0.0.1` TCP listener ready to serve Nadir's v1 local WebSocket API.
pub struct BoundWsServer {
    listener: TcpListener,
    addr: SocketAddr,
}

impl BoundWsServer {
    /// Actual bound loopback socket address (`127.0.0.1:<port>`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

/// Bind Nadir's local API strictly to `127.0.0.1:<port>` with an actionable `AddrInUse` error.
pub async fn bind_loopback(port: u16) -> Result<BoundWsServer> {
    let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match TcpListener::bind(bind_addr).await {
        Ok(listener) => {
            let addr = listener
                .local_addr()
                .context("reading bound loopback WebSocket address")?;
            Ok(BoundWsServer { listener, addr })
        }
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            bail!(
                "local API port 127.0.0.1:{port} is already in use — another Nadir instance or service is bound to it (override with --port or NADIR_API_PORT)"
            );
        }
        Err(err) => Err(err).with_context(|| format!("binding local WebSocket API on {bind_addr}")),
    }
}

/// Check whether a WebSocket handshake `Origin` header is allowed.
///
/// Native integrations (`nadir-streamdeck`, CLI tools, Python plugins) omit `Origin` and are
/// allowed. Browser-hosted contexts (such as Stream Deck Property Inspector `file://` webviews
/// or local loopback pages) are allowed only for `null`, `file://`, or loopback origins;
/// untrusted remote web pages (`https://...`, `http://example.com`) are rejected with 403.
pub fn is_allowed_origin(origin: Option<&str>) -> bool {
    let Some(raw) = origin else {
        return true;
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("null") || trimmed.starts_with("file://") {
        return true;
    }
    for prefix in [
        "http://127.0.0.1",
        "https://127.0.0.1",
        "http://localhost",
        "https://localhost",
        "http://[::1]",
        "https://[::1]",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
        {
            return true;
        }
    }
    false
}

/// Run the local WebSocket accept loop until `shutdown_rx` becomes `true`.
pub async fn serve(
    bound: BoundWsServer,
    backend: BackendHandle,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tracing::info!(
        "local WebSocket API listening on ws://{}{}",
        bound.addr,
        DEFAULT_WS_PATH
    );
    loop {
        tokio::select! {
            accept = bound.listener.accept() => {
                match accept {
                    Ok((stream, peer)) => {
                        let backend_clone = backend.clone();
                        let client_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, peer, backend_clone, client_shutdown).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!("local WS accept error: {err}");
                    }
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

fn snapshot_frames(snap: AppSnapshot, include_hello: bool) -> Vec<ServerMessage> {
    let mut frames = Vec::with_capacity(5);
    if include_hello {
        frames.push(ServerMessage::new(Event::Hello {
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
        }));
    }
    frames.push(ServerMessage::new(Event::Shots {
        shots: snap.shots,
        boot_shot_id: snap.boot_shot_id,
    }));
    frames.push(ServerMessage::new(Event::ActiveShot {
        id: snap.active_shot_id,
        recall: None,
    }));
    frames.push(ServerMessage::new(Event::CameraStatus(Box::new(
        snap.status,
    ))));
    frames.push(ServerMessage::new(Event::Moving {
        moving: snap.moving,
        reason: snap.moving_reason,
    }));
    frames
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    backend: BackendHandle,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let ws = match tokio_tungstenite::accept_hdr_async(
        stream,
        |req: &Request, response: Response| -> std::result::Result<Response, ErrorResponse> {
            let path = req.uri().path();
            if path != DEFAULT_WS_PATH {
                let mut err =
                    ErrorResponse::new(Some(format!("not found: connect to {DEFAULT_WS_PATH}")));
                *err.status_mut() = StatusCode::NOT_FOUND;
                return Err(err);
            }
            let origin = match req.headers().get(ORIGIN) {
                None => None,
                Some(val) => match val.to_str() {
                    Ok(s) => Some(s),
                    Err(_) => {
                        let mut err = ErrorResponse::new(Some("invalid Origin header".to_owned()));
                        *err.status_mut() = StatusCode::FORBIDDEN;
                        return Err(err);
                    }
                },
            };
            if !is_allowed_origin(origin) {
                let mut err = ErrorResponse::new(Some(
                    "forbidden Origin: Nadir local WebSocket accepts only local clients".to_owned(),
                ));
                *err.status_mut() = StatusCode::FORBIDDEN;
                return Err(err);
            }
            Ok(response)
        },
    )
    .await
    {
        Ok(ws) => ws,
        Err(err) => {
            tracing::debug!("local WS handshake rejected for {peer}: {err}");
            return;
        }
    };

    let client_id = backend.allocate_ws_client_id();
    let counter = backend.ws_client_counter();
    counter.fetch_add(1, Ordering::Relaxed);
    let _decrement = ClientCountGuard(counter);

    let (mut sink, mut source) = ws.split();
    let mut events_rx = backend.subscribe_events();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<ServerMessage>();

    // Send the documented v1 initial state sequence immediately on connect.
    for frame in snapshot_frames(backend.snapshot(), true) {
        if let Ok(json) = frame.to_json_string()
            && sink.send(Message::Text(json.into())).await.is_err()
        {
            return;
        }
    }

    loop {
        tokio::select! {
            incoming = source.next() => {
                let Some(frame) = incoming else {
                    break;
                };
                match frame {
                    Ok(Message::Text(text)) => {
                        let raw = text.as_str();
                        match ClientMessage::from_json_str(raw) {
                            Ok(msg) => {
                                // Dispatch asynchronously so long commands (recall/wake/sleep) never block Stop.
                                let backend_clone = backend.clone();
                                let reply_tx_clone = reply_tx.clone();
                                tokio::spawn(async move {
                                    let cmd_name = msg.command.command_name();
                                    let reply = match backend_clone.execute_command_as(client_id, msg.command).await {
                                        Ok(()) => ServerMessage::ack(msg.request_id, cmd_name),
                                        Err(err) => ServerMessage::error(msg.request_id, err.code, err.message),
                                    };
                                    let _ = reply_tx_clone.send(reply);
                                });
                            }
                            Err(err) => {
                                let req_id = extract_request_id(raw);
                                let _ = reply_tx.send(ServerMessage::error(
                                    req_id,
                                    err.error_code(),
                                    err.to_string(),
                                ));
                            }
                        }
                    }
                    Ok(Message::Ping(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!("local WS read error from {peer}: {err}");
                        break;
                    }
                }
            }
            maybe_reply = reply_rx.recv() => {
                let Some(reply) = maybe_reply else {
                    break;
                };
                if let Ok(json) = reply.to_json_string()
                    && sink.send(Message::Text(json.into())).await.is_err()
                {
                    break;
                }
            }
            broadcast_msg = events_rx.recv() => {
                match broadcast_msg {
                    Ok(msg) => {
                        if let Ok(json) = msg.to_json_string()
                            && sink.send(Message::Text(json.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!("local WS client {peer} lagged by {skipped} events; resyncing snapshot");
                        for frame in snapshot_frames(backend.snapshot(), false) {
                            if let Ok(json) = frame.to_json_string()
                                && sink.send(Message::Text(json.into())).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }

    // Hardware safety: stop active jog only if *this* client currently owns it.
    backend.stop_jog_if_owner(client_id);
}

struct ClientCountGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendRuntime;
    use nadir_core::{Config, ShotStore};
    use nadir_protocol::{AxisLock, Command, ErrorCode, PROTOCOL_VERSION};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use uuid::Uuid;

    fn temp_paths(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("nadir-ws-test-{tag}-{}", Uuid::new_v4()));
        (base.with_extension("toml"), base.with_extension("json"))
    }

    #[test]
    fn origin_policy_allows_local_and_rejects_remote_pages() {
        assert!(is_allowed_origin(None));
        assert!(is_allowed_origin(Some("null")));
        assert!(is_allowed_origin(Some("file:///Applications/StreamDeck")));
        assert!(is_allowed_origin(Some("http://127.0.0.1:8080")));
        assert!(is_allowed_origin(Some("http://localhost:3000")));
        assert!(is_allowed_origin(Some("http://[::1]:17942")));

        assert!(!is_allowed_origin(Some("https://evil.example")));
        assert!(!is_allowed_origin(Some("http://localhost.evil.example")));
        assert!(!is_allowed_origin(Some("http://127.0.0.1.evil.example")));
        assert!(!is_allowed_origin(Some("https://192.0.2.10")));
    }

    #[tokio::test]
    async fn local_ws_server_serves_v1_handshake_origin_check_commands_and_errors() {
        let (cfg_path, shots_path) = temp_paths("handshake");
        let cfg = Config {
            api_port: 0,
            ..Config::default()
        };
        let store = ShotStore::open(&shots_path).unwrap();
        let runtime = BackendRuntime::start(cfg, cfg_path.clone(), store).unwrap();
        let addr = runtime.handle().api_addr();
        assert_eq!(addr.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));

        // Wrong path must be rejected with 404.
        let wrong_url = format!("ws://{addr}/wrong");
        assert!(tokio_tungstenite::connect_async(&wrong_url).await.is_err());

        // Untrusted browser Origin must be rejected with 403.
        let url = format!("ws://{addr}{DEFAULT_WS_PATH}");
        let mut bad_req = url.as_str().into_client_request().unwrap();
        bad_req
            .headers_mut()
            .insert(ORIGIN, "https://evil.example".parse().unwrap());
        assert!(tokio_tungstenite::connect_async(bad_req).await.is_err());

        // Valid /ws connection without Origin receives hello -> shots -> active_shot -> camera_status -> moving.
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        let mut received_types = Vec::new();
        for _ in 0..5 {
            let msg = ws.next().await.unwrap().unwrap();
            let parsed = ServerMessage::from_json_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(parsed.v.as_u16(), PROTOCOL_VERSION);
            received_types.push(parsed.event);
        }
        assert!(matches!(received_types[0], Event::Hello { .. }));
        assert!(matches!(received_types[1], Event::Shots { .. }));
        assert!(matches!(
            received_types[2],
            Event::ActiveShot { id: None, .. }
        ));
        assert!(matches!(received_types[3], Event::CameraStatus(_)));
        assert!(matches!(
            received_types[4],
            Event::Moving { moving: false, .. }
        ));

        // Invalid protocol version echoes request_id with unsupported_version.
        ws.send(Message::Text(
            r#"{"v":2,"request_id":"bad-v","type":"stop"}"#.into(),
        ))
        .await
        .unwrap();
        let err_frame = ws.next().await.unwrap().unwrap();
        let err_msg = ServerMessage::from_json_str(err_frame.to_text().unwrap()).unwrap();
        assert_eq!(err_msg.request_id.as_deref(), Some("bad-v"));
        assert!(matches!(
            err_msg.event,
            Event::Error {
                code: ErrorCode::UnsupportedVersion,
                ..
            }
        ));

        // set_axis_lock succeeds and broadcasts updated camera_status + ack.
        let lock_cmd = ClientMessage::with_request_id(
            "lock-1",
            Command::SetAxisLock {
                axis_lock: AxisLock::PanOnly,
            },
        );
        ws.send(Message::Text(lock_cmd.to_json_string().unwrap().into()))
            .await
            .unwrap();

        let mut saw_ack = false;
        let mut saw_lock_status = false;
        for _ in 0..4 {
            let frame = ws.next().await.unwrap().unwrap();
            let msg = ServerMessage::from_json_str(frame.to_text().unwrap()).unwrap();
            match msg.event {
                Event::Ack { ref command } if command == "set_axis_lock" => {
                    assert_eq!(msg.request_id.as_deref(), Some("lock-1"));
                    saw_ack = true;
                }
                Event::CameraStatus(st) if st.axis_lock == AxisLock::PanOnly => {
                    saw_lock_status = true;
                }
                _ => {}
            }
            if saw_ack && saw_lock_status {
                break;
            }
        }
        assert!(saw_ack);
        assert!(saw_lock_status);

        let _ = ws.close(None).await;
        tokio::task::spawn_blocking(move || runtime.shutdown())
            .await
            .unwrap();
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&shots_path);
    }

    #[tokio::test]
    async fn bind_loopback_reports_clear_error_when_port_is_in_use() {
        let first = bind_loopback(0).await.unwrap();
        let port = first.local_addr().port();
        let err = bind_loopback(port).await.err().unwrap();
        assert!(err.to_string().contains("already in use"));
        drop(first);
    }
}
