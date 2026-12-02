//! Phase 0 read-only camera probe (tests 1, 2, 3 and baseline state snapshot).
//!
//! Performs strictly read-only requests: no motion, no preset writes, no setting changes.
//!
//! Usage:
//!   cargo run -p nadir-core --example probe_readonly -- --ip <camera-ip>

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use futures_util::StreamExt;
use nadir_core::visca::{self, Frame, PayloadType, Reply};
use rosc::{OscMessage, OscPacket};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;

#[derive(Debug, Parser)]
#[command(about = "Read-only Phase 0 probe for OBSBOT Tail 2 (HTTP, WS, VISCA, OSC)")]
struct Args {
    /// Camera IPv4/IPv6 address (or set NADIR_CAMERA_IP).
    #[arg(long, env = "NADIR_CAMERA_IP")]
    ip: IpAddr,

    /// Print full raw JSON for range and status WebSocket messages.
    #[arg(long)]
    verbose: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("building HTTP client")?;
    let base = format!("http://{}", args.ip);

    println!("=== 1. HTTP connectivity & baseline snapshot ===");
    let endpoints = [
        "/camera/sdk/device_info",
        "/camera/sdk/setting_info",
        "/camera/sdk/ptz/rollbias",
        "/camera/sdk/ptz/gimbalinvert",
        "/camera/sdk/ptz/zoom",
        "/camera/sdk/ptz/preset",
        "/camera/sdk/image",
        "/camera/sdk/range",
    ];

    for path in endpoints {
        let url = format!("{base}{path}");
        match http.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                println!("\nGET {path} -> {status}");
                if path == "/camera/sdk/range" && !args.verbose {
                    if let Ok(json) = serde_json::from_str::<Value>(&text) {
                        if let Some(obj) = json.as_object() {
                            let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                            println!("  keys ({}): {}", keys.len(), keys.join(", "));
                            for key in ["zoom", "focus", "exposure", "balance", "screen", "ptz"] {
                                if let Some(v) = obj.get(key) {
                                    println!("  {key}: {v}");
                                }
                            }
                        } else {
                            println!("  {json}");
                        }
                    } else {
                        println!("  {text}");
                    }
                } else if let Ok(json) = serde_json::from_str::<Value>(&text) {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json).unwrap_or(text.clone())
                    );
                    if path == "/camera/sdk/ptz/preset" {
                        print_decoded_presets(&json);
                    }
                } else {
                    println!("  {text}");
                }
            }
            Err(err) => {
                println!("\nGET {path} -> ERROR: {err}");
            }
        }
    }

    println!("\n=== 1b. Status WebSocket (ws://<ip>/ws/) ===");
    probe_status_ws(args.ip, args.verbose).await;

    println!("\n=== 2. VISCA over IP (UDP 52381) ===");
    probe_visca(args.ip).await?;

    println!("\n=== 3. OSC (UDP 57110 -> 57120) ===");
    probe_osc(args.ip).await;

    Ok(())
}

fn print_decoded_presets(json: &Value) {
    let Some(list) = json.get("presetList").and_then(Value::as_array) else {
        return;
    };
    println!("  Decoded presets ({}):", list.len());
    for entry in list {
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let pitch = entry.get("pitch").and_then(Value::as_f64);
        let yaw = entry.get("yaw").and_then(Value::as_f64);
        let roll = entry.get("roll").and_then(Value::as_f64);
        let ratio = entry.get("ratio").and_then(Value::as_f64);
        let raw_name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(raw_name)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| format!("<non-utf8:{raw_name}>"));
        println!(
            "    slot {id}: name={decoded:?} yaw={yaw:?} pitch={pitch:?} roll={roll:?} zoom={ratio:?}"
        );
    }
}

async fn probe_status_ws(ip: IpAddr, verbose: bool) {
    let url = format!("ws://{ip}/ws/");
    let start = Instant::now();
    let conn = timeout(Duration::from_secs(5), connect_async(&url)).await;
    let Ok(Ok((mut ws, _))) = conn else {
        println!("  WS connect failed: {conn:?}");
        return;
    };
    println!(
        "  Connected in {:.1} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );

    match timeout(Duration::from_secs(5), ws.next()).await {
        Ok(Some(Ok(msg))) => {
            let text = msg.to_text().unwrap_or("<binary>");
            println!(
                "  First push received in {:.1} ms ({} bytes)",
                start.elapsed().as_secs_f64() * 1000.0,
                text.len()
            );
            if let Ok(json) = serde_json::from_str::<Value>(text) {
                if verbose {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json).unwrap_or_else(|_| text.to_owned())
                    );
                } else if let Some(obj) = json.as_object() {
                    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                    println!("  Top-level keys ({}): {}", keys.len(), keys.join(", "));
                    for key in [
                        "power_on",
                        "usb_mode",
                        "switch_portrait",
                        "ai_mode",
                        "roll_bias",
                        "zoom_ratio",
                        "focus_mode",
                        "auto_focus_mode",
                        "preset_cnt",
                        "preset_speed",
                    ] {
                        if let Some(v) = obj.get(key) {
                            println!("  {key}: {v}");
                        }
                    }
                }
            } else {
                println!("  raw: {text}");
            }
        }
        other => println!("  WS read failed: {other:?}"),
    }
    let _ = ws.close(None).await;
}

async fn probe_visca(ip: IpAddr) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("binding VISCA UDP socket")?;
    let target = SocketAddr::new(ip, visca::DEFAULT_PORT);
    sock.connect(target)
        .await
        .context("connecting VISCA UDP socket")?;

    // 1. Sequence reset (control command 0x0200, payload 0x01)
    let reset_frame = Frame::encode(
        PayloadType::ControlCommand,
        0,
        &visca::RESET_SEQUENCE_PAYLOAD,
    )?;
    let t0 = Instant::now();
    sock.send(&reset_frame).await?;
    let mut buf = [0u8; 256];
    match timeout(Duration::from_millis(800), sock.recv(&mut buf)).await {
        Ok(Ok(n)) => {
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  Seq reset reply ({ms:.1} ms): {:02X?} -> {:?}",
                &buf[..n],
                Frame::decode(&buf[..n])
            );
        }
        Ok(Err(e)) => println!("  Seq reset recv error: {e}"),
        Err(_) => println!("  Seq reset: no reply within 800 ms (may be ignored or silent)"),
    }

    // 2. Test inquiry payload type 0x0110 first, then fallback check 0x0100 if needed.
    let mut working_inq_type = None;
    let mut seq = 1u32;
    for ptype in [PayloadType::Inquiry, PayloadType::Command] {
        let frame = Frame::encode(ptype, seq, &visca::INQ_PAN_TILT_POS)?;
        seq += 1;
        let t0 = Instant::now();
        sock.send(&frame).await?;
        match timeout(Duration::from_millis(1000), sock.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "  Pan/tilt inquiry with {ptype:?} -> reply in {ms:.1} ms: {:02X?}",
                    &buf[..n]
                );
                match Frame::decode(&buf[..n]) {
                    Ok(decoded) => {
                        println!(
                            "    frame: type={:?} seq={} payload={:02X?}",
                            decoded.payload_type, decoded.sequence, decoded.payload
                        );
                        if let Ok(Reply::InquiryData(data)) = Reply::parse(&decoded.payload) {
                            match visca::parse_pan_tilt_position(&data) {
                                Ok(pos) => {
                                    println!(
                                        "    pan={} steps (0x{:04X}, {:.3}°), tilt={} steps (0x{:04X}, {:.3}°)",
                                        pos.pan_steps,
                                        pos.pan_steps as u16,
                                        pos.pan_deg(),
                                        pos.tilt_steps,
                                        pos.tilt_steps as u16,
                                        pos.tilt_deg(),
                                    );
                                    working_inq_type = Some(ptype);
                                    break;
                                }
                                Err(e) => println!("    parse pan/tilt failed: {e}"),
                            }
                        } else {
                            println!("    reply parse: {:?}", Reply::parse(&decoded.payload));
                        }
                    }
                    Err(e) => println!("    frame decode failed: {e}"),
                }
            }
            Ok(Err(e)) => println!("  Pan/tilt inquiry with {ptype:?} recv error: {e}"),
            Err(_) => println!("  Pan/tilt inquiry with {ptype:?}: timed out (1000 ms)"),
        }
    }

    if let Some(inq_type) = working_inq_type {
        // Measure pan/tilt inquiry latency across 10 samples.
        let mut latencies_ms = Vec::with_capacity(10);
        for _ in 0..10 {
            let frame = Frame::encode(inq_type, seq, &visca::INQ_PAN_TILT_POS)?;
            seq += 1;
            let t0 = Instant::now();
            sock.send(&frame).await?;
            if let Ok(Ok(n)) = timeout(Duration::from_millis(1000), sock.recv(&mut buf)).await {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                latencies_ms.push(ms);
                let _ = n;
            }
        }
        if !latencies_ms.is_empty() {
            let min = latencies_ms.iter().copied().fold(f64::INFINITY, f64::min);
            let max = latencies_ms.iter().copied().fold(0.0, f64::max);
            let avg = latencies_ms.iter().sum::<f64>() / (latencies_ms.len() as f64);
            println!(
                "  VISCA pan/tilt inquiry latency ({}/10 ok): min={min:.2} ms avg={avg:.2} ms max={max:.2} ms",
                latencies_ms.len()
            );
        }

        // Zoom inquiry
        let zframe = Frame::encode(inq_type, seq, &visca::INQ_ZOOM_POS)?;
        let t0 = Instant::now();
        sock.send(&zframe).await?;
        match timeout(Duration::from_millis(1000), sock.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let decoded = Frame::decode(&buf[..n])?;
                let reply = Reply::parse(&decoded.payload)?;
                println!(
                    "  Zoom inquiry ({ms:.1} ms): raw={:02X?} reply={reply:?}",
                    &buf[..n]
                );
                if let Reply::InquiryData(data) = reply {
                    let raw_zoom = visca::parse_zoom_position(&data)?;
                    println!(
                        "    zoom raw={raw_zoom} (0x{raw_zoom:04X}) -> ratio={:.3}x",
                        f64::from(raw_zoom) / 1000.0
                    );
                }
            }
            Ok(Err(e)) => println!("  Zoom inquiry recv error: {e}"),
            Err(_) => println!("  Zoom inquiry timed out"),
        }
    }

    Ok(())
}

async fn probe_osc(ip: IpAddr) {
    let target = SocketAddr::new(ip, 57110);
    let sock = match UdpSocket::bind("0.0.0.0:57120").await {
        Ok(s) => {
            println!("  Bound UDP 0.0.0.0:57120 for OSC replies");
            s
        }
        Err(e) => {
            println!(
                "  Could not bind UDP 57120 ({e}) — another app (e.g. OBSBOT Center) may hold it. Falling back to ephemeral port."
            );
            match UdpSocket::bind("0.0.0.0:0").await {
                Ok(s) => s,
                Err(e2) => {
                    println!("  Failed to bind fallback UDP socket: {e2}");
                    return;
                }
            }
        }
    };

    let packet = OscPacket::Message(OscMessage {
        addr: "/OBSBOT/WebCam/General/GetGimbalPosInfo".to_owned(),
        args: vec![],
    });
    let Ok(bytes) = rosc::encoder::encode(&packet) else {
        println!("  Failed to encode OSC packet");
        return;
    };

    let mut buf = [0u8; 1024];
    let mut latencies_ms = Vec::new();
    for i in 0..5 {
        let t0 = Instant::now();
        if let Err(e) = sock.send_to(&bytes, target).await {
            println!("  OSC send error: {e}");
            return;
        }
        match timeout(Duration::from_millis(1500), sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                latencies_ms.push(ms);
                if i == 0 {
                    println!("  OSC reply from {from} in {ms:.2} ms ({n} bytes)");
                    match rosc::decoder::decode_udp(&buf[..n]) {
                        Ok((_, pkt)) => println!("    decoded: {pkt:?}"),
                        Err(e) => println!("    decode error: {e}; raw={:02X?}", &buf[..n]),
                    }
                }
            }
            Ok(Err(e)) => {
                println!("  OSC recv error: {e}");
                break;
            }
            Err(_) => {
                println!(
                    "  OSC sample {i}: timed out waiting on {:?}",
                    sock.local_addr()
                );
                break;
            }
        }
    }
    if !latencies_ms.is_empty() {
        let min = latencies_ms.iter().copied().fold(f64::INFINITY, f64::min);
        let max = latencies_ms.iter().copied().fold(0.0, f64::max);
        let avg = latencies_ms.iter().sum::<f64>() / (latencies_ms.len() as f64);
        println!(
            "  OSC GetGimbalPosInfo latency ({}/5 ok): min={min:.2} ms avg={avg:.2} ms max={max:.2} ms",
            latencies_ms.len()
        );
    }
}
