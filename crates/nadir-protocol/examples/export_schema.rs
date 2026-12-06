//! Export v1 JSON Schema files for Nadir's local WebSocket API.
//!
//! Usage:
//!   cargo run -p nadir-protocol --example export_schema -- [out-dir]
//!
//! Defaults to writing `docs/schema/client-message.v1.schema.json` and
//! `docs/schema/server-message.v1.schema.json` at the workspace root.

use std::path::PathBuf;

use anyhow::{Context, Result};
use nadir_protocol::{client_message_schema_json, server_message_schema_json};

fn main() -> Result<()> {
    let out_dir = match std::env::args().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .context("could not resolve workspace root from CARGO_MANIFEST_DIR")?
            .join("docs")
            .join("schema"),
    };

    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("creating schema directory {}", out_dir.display()))?;

    let client_path = out_dir.join("client-message.v1.schema.json");
    let server_path = out_dir.join("server-message.v1.schema.json");

    let client_json =
        client_message_schema_json().context("generating client-message JSON Schema")?;
    let server_json =
        server_message_schema_json().context("generating server-message JSON Schema")?;

    std::fs::write(&client_path, client_json)
        .with_context(|| format!("writing {}", client_path.display()))?;
    std::fs::write(&server_path, server_json)
        .with_context(|| format!("writing {}", server_path.display()))?;

    println!("Wrote {}", client_path.display());
    println!("Wrote {}", server_path.display());
    Ok(())
}
