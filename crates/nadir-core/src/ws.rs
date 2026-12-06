//! Async status WebSocket client for OBSBOT Tail 2 (`ws://<ip>/ws/`).
//!
//! The Tail 2 pushes ~2 KB JSON status snapshots automatically on connect
//! without any subscription message. Pan/tilt angles are not included in this
//! stream (those come from VISCA inquiries), but `power_on`, `roll_bias`,
//! `zoom_ratio`, `focus_mode`, `ai_mode`, and `usb_mode` are pushed live.

use std::net::IpAddr;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use crate::error::{Error, Result};
use crate::http::format_url_host;

/// Timeout for receiving the next WebSocket frame before treating the link as stale.
const WS_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Parsed snapshot from the Tail 2 status WebSocket (`ws://<ip>/ws/`).
///
/// Fields are optional so partial frames never fabricate defaults (such as `power_on: true`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    /// Whether the camera daemon reports powered-on / awake state.
    pub power_on: Option<bool>,
    /// Current global roll trim angle in degrees.
    pub roll_bias: Option<f64>,
    /// Current zoom ratio.
    pub zoom_ratio: Option<f64>,
    /// Active focus mode string (e.g. `"afs"`, `"mf"`).
    pub focus_mode: Option<String>,
    /// Active AI tracking mode string (e.g. `"none"`).
    pub ai_mode: Option<String>,
    /// Whether the motorized lens barrel is rotated to portrait orientation.
    pub switch_portrait: Option<bool>,
    /// Active USB mode integer reported by firmware.
    pub usb_mode: Option<i64>,
    /// Preset switching speed (`1..=10`).
    pub preset_speed: Option<i64>,
}

impl StatusSnapshot {
    /// Parse a Tail 2 status WebSocket JSON object into a [`StatusSnapshot`].
    pub fn from_json(value: &Value) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| Error::WebSocket("expected JSON object from /ws/".to_owned()))?;
        Ok(Self {
            power_on: obj.get("power_on").and_then(Value::as_bool),
            roll_bias: obj.get("roll_bias").and_then(Value::as_f64),
            zoom_ratio: obj.get("zoom_ratio").and_then(Value::as_f64),
            focus_mode: obj
                .get("focus_mode")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ai_mode: obj
                .get("ai_mode")
                .and_then(Value::as_str)
                .map(str::to_owned),
            switch_portrait: obj.get("switch_portrait").and_then(Value::as_bool),
            usb_mode: obj.get("usb_mode").and_then(Value::as_i64),
            preset_speed: obj.get("preset_speed").and_then(Value::as_i64),
        })
    }
}

/// Handle to a background camera status WebSocket task.
///
/// Publishes `None` whenever disconnected so subscribers never observe stale status.
/// Dropping this handle aborts the background task.
pub struct StatusWatcher {
    rx: watch::Receiver<Option<StatusSnapshot>>,
    task: tokio::task::JoinHandle<()>,
}

impl StatusWatcher {
    /// Spawn a background status WebSocket watcher targeting `ws://<ip>/ws/`.
    pub fn spawn(ip: IpAddr) -> Self {
        Self::spawn_url(format!("ws://{}/ws/", format_url_host(ip)))
    }

    /// Spawn a background status WebSocket watcher targeting an explicit URL.
    pub fn spawn_url(url: String) -> Self {
        let (tx, rx) = watch::channel(None);
        let task = tokio::spawn(async move {
            let mut backoff = Duration::from_millis(500);
            loop {
                match tokio_tungstenite::connect_async(&url).await {
                    Ok((mut ws, _)) => {
                        backoff = Duration::from_millis(500);
                        loop {
                            match timeout(WS_READ_TIMEOUT, ws.next()).await {
                                Ok(Some(Ok(Message::Text(text)))) => {
                                    if let Ok(val) = serde_json::from_str::<Value>(&text)
                                        && let Ok(snap) = StatusSnapshot::from_json(&val)
                                    {
                                        let _ = tx.send(Some(snap));
                                    }
                                }
                                Ok(Some(Ok(Message::Close(_))) | None) => break,
                                Ok(Some(Ok(_))) => {}
                                Ok(Some(Err(err))) => {
                                    tracing::debug!("camera status ws read error: {err}");
                                    break;
                                }
                                Err(_) => {
                                    tracing::debug!(
                                        "camera status ws read timed out; reconnecting"
                                    );
                                    break;
                                }
                            }
                        }
                        // Clear cached status on disconnect so callers never see stale power_on.
                        let _ = tx.send(None);
                    }
                    Err(err) => {
                        tracing::debug!("camera status ws connect error ({url}): {err}");
                        let _ = tx.send(None);
                    }
                }
                if tx.is_closed() {
                    break;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        });
        Self { rx, task }
    }

    /// Return the latest received status snapshot, or `None` when disconnected.
    pub fn latest(&self) -> Option<StatusSnapshot> {
        self.rx.borrow().clone()
    }

    /// Subscribe to status updates via a cloned `watch::Receiver`.
    pub fn subscribe(&self) -> watch::Receiver<Option<StatusSnapshot>> {
        self.rx.clone()
    }
}

impl Drop for StatusWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_status_snapshot_fields_and_preserves_missing_as_none() {
        let payload = json!({
            "power_on": true,
            "roll_bias": -9.0,
            "zoom_ratio": 2.3,
            "focus_mode": "afs",
            "ai_mode": "none",
            "switch_portrait": false,
            "usb_mode": 4,
            "preset_speed": 5
        });
        let snap = StatusSnapshot::from_json(&payload).unwrap();
        assert_eq!(snap.power_on, Some(true));
        assert_eq!(snap.roll_bias, Some(-9.0));
        assert_eq!(snap.zoom_ratio, Some(2.3));
        assert_eq!(snap.focus_mode.as_deref(), Some("afs"));
        assert_eq!(snap.ai_mode.as_deref(), Some("none"));
        assert_eq!(snap.switch_portrait, Some(false));
        assert_eq!(snap.usb_mode, Some(4));

        // Partial message must not fabricate power_on = true.
        let partial = StatusSnapshot::from_json(&json!({ "zoom_ratio": 2.0 })).unwrap();
        assert_eq!(partial.power_on, None);
        assert_eq!(partial.zoom_ratio, Some(2.0));
    }

    #[test]
    fn rejects_non_object_payload() {
        let err = StatusSnapshot::from_json(&json!([1, 2, 3])).unwrap_err();
        assert!(err.to_string().contains("expected JSON object"));
    }
}
