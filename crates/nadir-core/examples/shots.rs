//! Software shot capture and recall test tool (outside camera preset slots).
//!
//! Uses the Phase 0 motion strategy:
//! 1. VISCA absolute pan/tilt + zoom, plus HTTP `roll_bias` sent alongside the slew.
//! 2. Poll VISCA pan/tilt inquiry until settled (3 stable readings within +/-1 step).
//! 3. Verify `roll_bias` by readback and retry if firmware dropped it during motion.
//!
//! Usage:
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json capture "Seaboard"
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json recall "Seaboard"
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json list

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nadir_core::visca::{self, Frame, PanTiltPosition, PayloadType, Reply};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

#[derive(Debug, Parser)]
#[command(about = "Capture and recall software shots on an OBSBOT Tail 2")]
struct Args {
    /// Camera IP address (or set NADIR_CAMERA_IP).
    #[arg(long, env = "NADIR_CAMERA_IP")]
    ip: IpAddr,

    /// Path to JSON shot store file.
    #[arg(long)]
    file: PathBuf,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List saved shots in the JSON file.
    List,
    /// Capture the camera's current pose (pan, tilt, zoom, roll_bias) into the JSON file.
    Capture {
        /// Shot name (updates existing shot if name matches).
        name: String,
    },
    /// Recall a saved shot by name.
    Recall {
        /// Shot name to recall.
        name: String,
        /// VISCA pan/tilt speed (1..=24, default 16).
        #[arg(long, default_value_t = 16)]
        speed: u8,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ShotFile {
    shots: Vec<Shot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Shot {
    name: String,
    pan_deg: f64,
    tilt_deg: f64,
    zoom: f64,
    roll_bias: f64,
}

struct ViscaClient {
    sock: UdpSocket,
    seq: u32,
}

impl ViscaClient {
    async fn connect(ip: IpAddr) -> Result<Self> {
        let sock = UdpSocket::bind("0.0.0.0:0").await?;
        sock.connect(SocketAddr::new(ip, visca::DEFAULT_PORT))
            .await?;
        let mut client = Self { sock, seq: 0 };
        let reset = Frame::encode(
            PayloadType::ControlCommand,
            0,
            &visca::RESET_SEQUENCE_PAYLOAD,
        )?;
        client.sock.send(&reset).await?;
        let mut buf = [0u8; 256];
        let _ = timeout(Duration::from_millis(500), client.sock.recv(&mut buf)).await;
        client.seq = 1;
        Ok(client)
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.seq;
        self.seq = self.seq.wrapping_add(1);
        s
    }

    async fn inquire_pan_tilt(&mut self) -> Result<PanTiltPosition> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Inquiry, seq, &visca::INQ_PAN_TILT_POS)?;
        self.sock.send(&frame).await?;
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                bail!("timed out waiting for VISCA pan/tilt inquiry");
            }
            let n = timeout(rem, self.sock.recv(&mut buf)).await??;
            let decoded = Frame::decode(&buf[..n])?;
            if decoded.sequence != seq {
                continue;
            }
            if let Reply::InquiryData(data) = Reply::parse(&decoded.payload)? {
                return Ok(visca::parse_pan_tilt_position(&data)?);
            }
        }
    }

    async fn inquire_zoom(&mut self) -> Result<f64> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Inquiry, seq, &visca::INQ_ZOOM_POS)?;
        self.sock.send(&frame).await?;
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                bail!("timed out waiting for VISCA zoom inquiry");
            }
            let n = timeout(rem, self.sock.recv(&mut buf)).await??;
            let decoded = Frame::decode(&buf[..n])?;
            if decoded.sequence != seq {
                continue;
            }
            if let Reply::InquiryData(data) = Reply::parse(&decoded.payload)? {
                let raw = visca::parse_zoom_position(&data)?;
                return Ok(f64::from(raw) / 1000.0);
            }
        }
    }

    async fn send_command(&mut self, payload: &[u8]) -> Result<()> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Command, seq, payload)?;
        self.sock.send(&frame).await?;
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match timeout(rem, self.sock.recv(&mut buf)).await {
                Ok(Ok(n)) => {
                    let decoded = Frame::decode(&buf[..n])?;
                    if decoded.sequence != seq {
                        continue;
                    }
                    match Reply::parse(&decoded.payload)? {
                        Reply::Completion { .. } => break,
                        Reply::Error { code, .. } => {
                            bail!(
                                "VISCA command error 0x{code:02X}: {}",
                                Reply::error_meaning(code)
                            );
                        }
                        _ => {}
                    }
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => break,
            }
        }
        Ok(())
    }
}

fn load_shots(path: &PathBuf) -> Result<ShotFile> {
    if !path.exists() {
        return Ok(ShotFile { shots: Vec::new() });
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading shot file {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing shot file {}", path.display()))
}

fn save_shots(path: &PathBuf, data: &ShotFile) -> Result<()> {
    let text = serde_json::to_string_pretty(data)?;
    std::fs::write(path, format!("{text}\n"))
        .with_context(|| format!("writing shot file {}", path.display()))
}

async fn get_roll_bias(http: &reqwest::Client, ip: IpAddr) -> Result<f64> {
    let url = format!("http://{ip}/camera/sdk/ptz/rollbias");
    let json: Value = http.get(&url).send().await?.json().await?;
    json.get("angle")
        .and_then(Value::as_f64)
        .context("missing angle in rollbias response")
}

async fn put_roll_bias(http: &reqwest::Client, ip: IpAddr, angle: f64) -> Result<f64> {
    let target = (angle.clamp(-10.0, 10.0) * 10.0).round() / 10.0;
    let url = format!("http://{ip}/camera/sdk/ptz/rollbias");
    let resp = http
        .put(&url)
        .json(&json!({ "angle": target }))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("PUT rollbias {target:.1} returned HTTP {}", resp.status());
    }
    Ok(target)
}

async fn ensure_roll_bias(http: &reqwest::Client, ip: IpAddr, angle: f64) -> Result<f64> {
    let target = (angle.clamp(-10.0, 10.0) * 10.0).round() / 10.0;
    let initial = get_roll_bias(http, ip).await?;
    if (initial - target).abs() <= 0.15 {
        return Ok(initial);
    }
    eprintln!("  roll_bias post-slew check: wanted {target:.1}, read {initial:.1}; retrying...");
    for attempt in 1..=4 {
        put_roll_bias(http, ip, target).await?;
        sleep(Duration::from_millis(350)).await;
        let readback = get_roll_bias(http, ip).await?;
        if (readback - target).abs() <= 0.15 {
            return Ok(readback);
        }
        eprintln!(
            "  roll_bias retry {attempt}: wanted {target:.1}, read {readback:.1}; retrying..."
        );
    }
    let final_val = get_roll_bias(http, ip).await?;
    bail!("roll_bias did not settle at {target:.1} (read back {final_val:.1})");
}

async fn wait_pan_tilt_settled(
    visca: &mut ViscaClient,
    max_wait: Duration,
) -> Result<PanTiltPosition> {
    let deadline = Instant::now() + max_wait;
    let mut last = visca.inquire_pan_tilt().await?;
    let mut stable = 0u8;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        let cur = visca.inquire_pan_tilt().await?;
        if (cur.pan_steps - last.pan_steps).abs() <= 1
            && (cur.tilt_steps - last.tilt_steps).abs() <= 1
        {
            stable += 1;
            if stable >= 3 {
                return Ok(cur);
            }
        } else {
            stable = 0;
        }
        last = cur;
    }
    Ok(last)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    match args.cmd {
        Command::List => {
            let store = load_shots(&args.file)?;
            if store.shots.is_empty() {
                println!("No shots saved in {}", args.file.display());
            } else {
                for (idx, s) in store.shots.iter().enumerate() {
                    println!(
                        "{}. {:<16} pan={:+7.2}°  tilt={:+7.2}°  zoom={:4.2}x  roll_bias={:+5.1}°",
                        idx + 1,
                        s.name,
                        s.pan_deg,
                        s.tilt_deg,
                        s.zoom,
                        s.roll_bias
                    );
                }
            }
        }
        Command::Capture { name } => {
            let mut visca = ViscaClient::connect(args.ip).await?;
            let pos = visca.inquire_pan_tilt().await?;
            let zoom = visca.inquire_zoom().await?;
            let roll_bias = get_roll_bias(&http, args.ip).await?;

            let shot = Shot {
                name: name.clone(),
                pan_deg: (pos.pan_deg() * 1000.0).round() / 1000.0,
                tilt_deg: (pos.tilt_deg() * 1000.0).round() / 1000.0,
                zoom: (zoom * 100.0).round() / 100.0,
                roll_bias: (roll_bias * 10.0).round() / 10.0,
            };

            let mut store = load_shots(&args.file)?;
            if let Some(existing) = store.shots.iter_mut().find(|s| s.name == name) {
                *existing = shot.clone();
            } else {
                store.shots.push(shot.clone());
            }
            save_shots(&args.file, &store)?;
            println!(
                "Saved {:?}: pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}°",
                shot.name, shot.pan_deg, shot.tilt_deg, shot.zoom, shot.roll_bias
            );
        }
        Command::Recall { name, speed } => {
            let store = load_shots(&args.file)?;
            let shot = store
                .shots
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&name))
                .with_context(|| format!("shot {name:?} not found in {}", args.file.display()))?;

            let t0 = Instant::now();
            let mut visca = ViscaClient::connect(args.ip).await?;

            let pan_speed = speed.clamp(1, 0x18);
            let tilt_speed = speed.clamp(1, 0x17);
            let zoom_raw = (shot.zoom.clamp(1.0, 12.0) * 1000.0).round() as u16;
            let zoom_cmd = visca::cmd_zoom_direct(zoom_raw);

            // Avoid crossing pan=0 near the -90° gravity pole on forward-tilted mounts,
            // which can flip the roll motor into its mechanical end-stop.
            let start = visca.inquire_pan_tilt().await?;
            let start_pan = start.pan_deg();
            let start_tilt = start.tilt_deg();
            let crosses_center = (start_pan < -1.0 && shot.pan_deg > 1.0)
                || (start_pan > 1.0 && shot.pan_deg < -1.0);
            let needs_arc = if crosses_center {
                let frac = (0.0 - start_pan) / (shot.pan_deg - start_pan);
                let tilt_at_zero = start_tilt + frac * (shot.tilt_deg - start_tilt);
                tilt_at_zero < -22.0
            } else {
                false
            };

            if needs_arc {
                let safe_tilt = -15.0;
                println!(
                    "  arcing through (pan=0.0°, tilt={safe_tilt:+.1}°) to avoid -90° roll singularity..."
                );
                let wp_cmd = visca::cmd_pan_tilt_absolute(
                    pan_speed,
                    tilt_speed,
                    visca::degrees_to_steps(0.0),
                    visca::degrees_to_steps(safe_tilt),
                );
                visca.send_command(&wp_cmd).await?;
                let wp_deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < wp_deadline {
                    sleep(Duration::from_millis(60)).await;
                    let cur = visca.inquire_pan_tilt().await?;
                    if cur.tilt_deg() >= -20.0 && cur.pan_deg().abs() <= 8.0 {
                        break;
                    }
                }
            }

            // Send the final pan/tilt command BEFORE zoom: Tail 2 firmware cancels any
            // in-flight zoom command if a VISCA pan/tilt command arrives after it.
            let pt_cmd = visca::cmd_pan_tilt_absolute(
                pan_speed,
                tilt_speed,
                visca::degrees_to_steps(shot.pan_deg),
                visca::degrees_to_steps(shot.tilt_deg),
            );
            visca.send_command(&pt_cmd).await?;
            visca.send_command(&zoom_cmd).await?;
            // Send roll_bias alongside the final slew so all axes move simultaneously.
            let _ = put_roll_bias(&http, args.ip, shot.roll_bias).await;

            let settled = wait_pan_tilt_settled(&mut visca, Duration::from_secs(6)).await?;
            // Wait briefly for optical zoom to finish ramping if pan/tilt finished first.
            let zoom_deadline = Instant::now() + Duration::from_secs(2);
            let mut final_zoom = visca.inquire_zoom().await?;
            while (final_zoom - shot.zoom).abs() > 0.05 && Instant::now() < zoom_deadline {
                sleep(Duration::from_millis(100)).await;
                final_zoom = visca.inquire_zoom().await?;
            }
            if (final_zoom - shot.zoom).abs() > 0.05 {
                visca.send_command(&zoom_cmd).await?;
                sleep(Duration::from_millis(800)).await;
                final_zoom = visca.inquire_zoom().await?;
            }
            let final_roll = ensure_roll_bias(&http, args.ip, shot.roll_bias).await?;

            println!(
                "Recalled {:?} in {:.0} ms:\n  target: pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}°\n  actual: pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}°",
                shot.name,
                t0.elapsed().as_secs_f64() * 1000.0,
                shot.pan_deg,
                shot.tilt_deg,
                shot.zoom,
                shot.roll_bias,
                settled.pan_deg(),
                settled.tilt_deg(),
                final_zoom,
                final_roll
            );
        }
    }

    Ok(())
}
