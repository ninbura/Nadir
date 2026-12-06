//! JSON Schema export for Nadir's v1 local WebSocket protocol.
//!
//! External plugins (such as the Phase 4 Python StreamController plugin or Stream Deck
//! Property Inspector scripts) validate their wire messages against these schemas.

use std::collections::BTreeMap;

use schemars::{Schema, schema_for};
use serde::Serialize;
use serde_json::Value;

use crate::error::Result;
use crate::messages::{ClientMessage, ServerMessage};

/// Generate the JSON Schema (Draft 2020-12) for client-to-server [`ClientMessage`] frames.
pub fn client_message_schema() -> Schema {
    schema_for!(ClientMessage)
}

/// Generate the JSON Schema (Draft 2020-12) for server-to-client [`ServerMessage`] frames.
pub fn server_message_schema() -> Schema {
    schema_for!(ServerMessage)
}

/// Render [`client_message_schema`] as pretty-printed JSON with deterministic sorted keys.
pub fn client_message_schema_json() -> Result<String> {
    canonical_pretty_json(&client_message_schema())
}

/// Render [`server_message_schema`] as pretty-printed JSON with deterministic sorted keys.
pub fn server_message_schema_json() -> Result<String> {
    canonical_pretty_json(&server_message_schema())
}

/// Sort JSON object keys recursively so output is byte-identical even when another workspace
/// crate enables `serde_json/preserve_order` via Cargo feature unification.
fn canonical_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Canonical {
        Null,
        Bool(bool),
        Number(serde_json::Number),
        String(String),
        Array(Vec<Canonical>),
        Object(BTreeMap<String, Canonical>),
    }

    fn from_value(v: Value) -> Canonical {
        match v {
            Value::Null => Canonical::Null,
            Value::Bool(b) => Canonical::Bool(b),
            Value::Number(n) => Canonical::Number(n),
            Value::String(s) => Canonical::String(s),
            Value::Array(arr) => Canonical::Array(arr.into_iter().map(from_value).collect()),
            Value::Object(map) => {
                Canonical::Object(map.into_iter().map(|(k, v)| (k, from_value(v))).collect())
            }
        }
    }

    let raw = serde_json::to_value(value)?;
    let mut text = serde_json::to_string_pretty(&from_value(raw))?;
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn generated_schemas_include_version_const_and_discriminants() {
        let client_json = client_message_schema_json().unwrap();
        let server_json = server_message_schema_json().unwrap();

        assert!(client_json.contains("\"const\": 1"));
        assert!(client_json.contains("\"recall_shot\""));
        assert!(client_json.contains("\"set_axis_lock\""));
        assert!(client_json.contains("\"nudge\""));
        assert!(client_json.contains("\"set_orientation\""));
        assert!(client_json.contains("\"set_ai_mode\""));
        assert!(client_json.contains("\"PictureSettings\""));
        assert!(client_json.contains("\"AntiFlickerMode\""));
        assert!(client_json.contains("\"sleep\""));
        assert!(client_json.contains("\"wake\""));

        assert!(server_json.contains("\"const\": 1"));
        assert!(server_json.contains("\"hello\""));
        assert!(server_json.contains("\"shots\""));
        assert!(server_json.contains("\"active_shot\""));
        assert!(server_json.contains("\"camera_status\""));
        assert!(server_json.contains("\"moving\""));
        assert!(server_json.contains("\"ack\""));
        assert!(server_json.contains("\"error\""));
    }

    #[test]
    fn committed_schema_files_match_generated_schemas() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .unwrap()
            .to_path_buf();
        let schema_dir = repo_root.join("docs").join("schema");

        let client_path = schema_dir.join("client-message.v1.schema.json");
        let server_path = schema_dir.join("server-message.v1.schema.json");

        let on_disk_client = std::fs::read_to_string(&client_path).unwrap_or_else(|e| {
            panic!(
                "failed to read {} ({e}); run `cargo run -p nadir-protocol --example export_schema`",
                client_path.display()
            )
        });
        let on_disk_server = std::fs::read_to_string(&server_path).unwrap_or_else(|e| {
            panic!(
                "failed to read {} ({e}); run `cargo run -p nadir-protocol --example export_schema`",
                server_path.display()
            )
        });

        assert_eq!(
            on_disk_client.replace("\r\n", "\n"),
            client_message_schema_json().unwrap(),
            "client-message.v1.schema.json is out of date; re-run export_schema"
        );
        assert_eq!(
            on_disk_server.replace("\r\n", "\n"),
            server_message_schema_json().unwrap(),
            "server-message.v1.schema.json is out of date; re-run export_schema"
        );
    }
}
