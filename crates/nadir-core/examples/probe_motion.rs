//! Phase 0 camera motion and write probes (tests 4, 5, 6, 7, 8).
//!
//! Each test is gated behind an explicit subcommand so nothing moves the camera
//! accidentally. All joystick (`gimbalcontrol`) commands use a guaranteed stop
//! cleanup path on normal exit, errors, and timeouts.
//!
//! Usage:
//!   cargo run -p nadir-core --example probe_motion -- --ip <camera-ip> <subcommand>

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use clap::{Parser, Subcommand};
use nadir_core::visca::{self, Frame, PanTiltPosition, PayloadType, PresetOp, Reply};
use rosc::{OscMessage, OscPacket};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

#[derive(Debug, Parser)]
#[command(about = "Phase 0 motion/write probes for OBSBOT Tail 2")]
struct Args {
    /// Camera IP address (or set NADIR_CAMERA_IP).
    #[arg(long, env = "NADIR_CAMERA_IP")]
    ip: IpAddr,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Test 4: VISCA absolute pan/tilt moves at -30, -63, -70, -78 deg.
    ViscaAbs,
    /// Test 5: HTTP roll_bias set to 3.0 (and boundary check), readback, restore.
    RollTrim,
    /// Test 6: Save a preset past -60 deg over HTTP into the specified slot (0..=2).
    HttpPreset {
        /// OBSBOT preset slot (0, 1, or 2) to temporarily test and restore.
        #[arg(long)]
        slot: u8,
        /// Original preset name to restore afterward.
        #[arg(long)]
        restore_name: String,
        /// Original pan/yaw (deg) to restore afterward.
        #[arg(long, allow_hyphen_values = true)]
        restore_pan: f64,
        /// Original tilt/pitch (deg) to restore afterward.
        #[arg(long, allow_hyphen_values = true)]
        restore_tilt: f64,
        /// Original zoom ratio to restore afterward.
        #[arg(long)]
        restore_zoom: f64,
    },
    /// Test 7: VISCA preset memory slots above 2 (slot 3 and slot 5).
    ViscaPresets,
    /// Test 8: Verify gimbalcontrol axis signs (incl. roll) and run 10 closed-loop moves.
    ClosedLoop {
        /// Target pan angle in degrees.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        target_pan: f64,
        /// Target tilt angle in degrees.
        #[arg(long, default_value_t = -78.0, allow_hyphen_values = true)]
        target_tilt: f64,
        /// Number of repeated runs.
        #[arg(long, default_value_t = 10)]
        runs: usize,
    },
    /// Restore baseline pose by recalling a preset slot and resetting roll_bias.
    Restore {
        #[arg(long, default_value_t = 1)]
        slot: u8,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        roll_bias: f64,
    },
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
        client.reset_sequence().await?;
        Ok(client)
    }

    async fn reset_sequence(&mut self) -> Result<()> {
        let frame = Frame::encode(
            PayloadType::ControlCommand,
            0,
            &visca::RESET_SEQUENCE_PAYLOAD,
        )?;
        self.sock.send(&frame).await?;
        let mut buf = [0u8; 256];
        let _ = timeout(Duration::from_millis(500), self.sock.recv(&mut buf)).await;
        self.seq = 1;
        Ok(())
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
                bail!("timed out waiting for VISCA pan/tilt inquiry seq={seq}");
            }
            let n = timeout(rem, self.sock.recv(&mut buf))
                .await
                .context("VISCA inquiry recv timeout")??;
            let decoded = Frame::decode(&buf[..n])?;
            if decoded.sequence != seq {
                continue;
            }
            match Reply::parse(&decoded.payload)? {
                Reply::InquiryData(data) => return Ok(visca::parse_pan_tilt_position(&data)?),
                Reply::Error { code, .. } => {
                    bail!(
                        "VISCA inquiry error 0x{code:02X}: {}",
                        Reply::error_meaning(code)
                    );
                }
                _ => continue,
            }
        }
    }

    async fn send_command(
        &mut self,
        payload: &[u8],
        wait_completion: Duration,
    ) -> Result<Vec<Reply>> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Command, seq, payload)?;
        self.sock.send(&frame).await?;

        let mut replies = Vec::new();
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + wait_completion;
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
                    let reply = Reply::parse(&decoded.payload)?;
                    let done = matches!(reply, Reply::Completion { .. } | Reply::Error { .. });
                    replies.push(reply);
                    if done {
                        break;
                    }
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => break,
            }
        }
        Ok(replies)
    }
}

async fn osc_query_pos(ip: IpAddr) -> Option<(i32, i32)> {
    let sock = UdpSocket::bind("0.0.0.0:57120").await.ok()?;
    let packet = OscPacket::Message(OscMessage {
        addr: "/OBSBOT/WebCam/General/GetGimbalPosInfo".to_owned(),
        args: vec![],
    });
    let bytes = rosc::encoder::encode(&packet).ok()?;
    sock.send_to(&bytes, SocketAddr::new(ip, 57110))
        .await
        .ok()?;
    let mut buf = [0u8; 512];
    let (n, _) = timeout(Duration::from_millis(500), sock.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    let (_, OscPacket::Message(msg)) = rosc::decoder::decode_udp(&buf[..n]).ok()? else {
        return None;
    };
    if msg.args.len() >= 2 {
        let a = msg.args[0].clone().int()?;
        let b = msg.args[1].clone().int()?;
        Some((a, b))
    } else {
        None
    }
}

async fn http_gimbal_stop(http: &reqwest::Client, ip: IpAddr) {
    let url = format!("http://{ip}/camera/sdk/ptz/gimbalcontrol");
    let body = json!({ "stop": true, "pitch": 0, "roll": 0, "yaw": 0 });
    for _ in 0..3 {
        if http.post(&url).json(&body).send().await.is_ok() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn http_gimbal_speed(
    http: &reqwest::Client,
    ip: IpAddr,
    pitch: i32,
    roll: i32,
    yaw: i32,
) -> Result<()> {
    let url = format!("http://{ip}/camera/sdk/ptz/gimbalcontrol");
    let body = json!({
        "stop": false,
        "pitch": pitch.clamp(-178, 178),
        "roll": roll.clamp(-178, 178),
        "yaw": yaw.clamp(-178, 178),
    });
    let resp = http.post(&url).json(&body).send().await?;
    if !resp.status().is_success() {
        bail!("gimbalcontrol returned HTTP {}", resp.status());
    }
    Ok(())
}

async fn wait_settled(visca: &mut ViscaClient, max_wait: Duration) -> Result<PanTiltPosition> {
    let deadline = Instant::now() + max_wait;
    let mut last = visca.inquire_pan_tilt().await?;
    let mut stable_count = 0u8;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(120)).await;
        let cur = visca.inquire_pan_tilt().await?;
        if (cur.pan_steps - last.pan_steps).abs() <= 1
            && (cur.tilt_steps - last.tilt_steps).abs() <= 1
        {
            stable_count += 1;
            if stable_count >= 3 {
                return Ok(cur);
            }
        } else {
            stable_count = 0;
        }
        last = cur;
    }
    Ok(last)
}

async fn run_visca_abs(ip: IpAddr) -> Result<()> {
    let mut visca = ViscaClient::connect(ip).await?;
    let start = visca.inquire_pan_tilt().await?;
    println!(
        "Start pose: pan={:.3}° ({}) tilt={:.3}° ({})",
        start.pan_deg(),
        start.pan_steps,
        start.tilt_deg(),
        start.tilt_steps
    );

    let targets: &[(f64, f64)] = &[
        (0.0, -30.0),
        (0.0, -63.0),
        (0.0, -70.0),
        (0.0, -78.0),
        (0.0, -85.0),
    ];

    for &(pan_deg, tilt_deg) in targets {
        let pan_steps = visca::degrees_to_steps(pan_deg);
        let tilt_steps = visca::degrees_to_steps(tilt_deg);
        let cmd = visca::cmd_pan_tilt_absolute(0x0C, 0x0C, pan_steps, tilt_steps);
        println!(
            "\n-> Command pan={pan_deg:.1}° ({pan_steps}, 0x{:04X}), tilt={tilt_deg:.1}° ({tilt_steps}, 0x{:04X})",
            pan_steps as u16, tilt_steps as u16
        );
        let t0 = Instant::now();
        let replies = visca.send_command(&cmd, Duration::from_secs(4)).await?;
        let cmd_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let settled = wait_settled(&mut visca, Duration::from_secs(4)).await?;
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let osc = osc_query_pos(ip).await;
        println!(
            "   replies ({cmd_ms:.0} ms): {replies:?}\n   settled ({total_ms:.0} ms): VISCA pan={:.3}° ({}) tilt={:.3}° ({}) | OSC={osc:?}",
            settled.pan_deg(),
            settled.pan_steps,
            settled.tilt_deg(),
            settled.tilt_steps,
        );
    }

    Ok(())
}

async fn run_roll_trim(http: &reqwest::Client, ip: IpAddr) -> Result<()> {
    let url = format!("http://{ip}/camera/sdk/ptz/rollbias");
    let orig_json: Value = http.get(&url).send().await?.json().await?;
    let orig = orig_json
        .get("angle")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    println!("Original roll_bias: {orig}");

    for test_angle in [3.0_f64, 10.0, 12.0, -10.0] {
        let resp = http
            .put(&url)
            .json(&json!({ "angle": test_angle }))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        sleep(Duration::from_millis(600)).await;
        let readback: Value = http.get(&url).send().await?.json().await?;
        println!("PUT rollbias {test_angle:.1} -> HTTP {status} {body} | readback={readback}");
    }

    // Always restore original roll_bias
    let resp = http
        .put(&url)
        .json(&json!({ "angle": orig }))
        .send()
        .await?;
    println!("Restore PUT rollbias {orig:.1} -> HTTP {}", resp.status());
    sleep(Duration::from_millis(600)).await;
    let final_rb: Value = http.get(&url).send().await?.json().await?;
    println!("Restored readback: {final_rb}");
    Ok(())
}

async fn run_visca_presets(ip: IpAddr) -> Result<()> {
    let mut visca = ViscaClient::connect(ip).await?;
    for slot in [3u8, 5u8] {
        println!("\n--- Testing VISCA preset slot {slot} ---");
        // Move to pose A (pan 15, tilt -20)
        let cmd_a = visca::cmd_pan_tilt_absolute(
            0x0C,
            0x0C,
            visca::degrees_to_steps(15.0),
            visca::degrees_to_steps(-20.0),
        );
        let _ = visca.send_command(&cmd_a, Duration::from_secs(3)).await?;
        let pose_a = wait_settled(&mut visca, Duration::from_secs(3)).await?;
        println!(
            "  Pose A: pan={:.2}° tilt={:.2}°",
            pose_a.pan_deg(),
            pose_a.tilt_deg()
        );

        // Save slot
        let set_replies = visca
            .send_command(
                &visca::cmd_preset(PresetOp::Set, slot),
                Duration::from_secs(2),
            )
            .await?;
        println!("  VISCA SET slot {slot} replies: {set_replies:?}");
        sleep(Duration::from_millis(500)).await;

        // Move away to pose B (pan -15, tilt -45)
        let cmd_b = visca::cmd_pan_tilt_absolute(
            0x0C,
            0x0C,
            visca::degrees_to_steps(-15.0),
            visca::degrees_to_steps(-45.0),
        );
        let _ = visca.send_command(&cmd_b, Duration::from_secs(3)).await?;
        let pose_b = wait_settled(&mut visca, Duration::from_secs(3)).await?;
        println!(
            "  Moved away to Pose B: pan={:.2}° tilt={:.2}°",
            pose_b.pan_deg(),
            pose_b.tilt_deg()
        );

        // Recall slot
        let recall_replies = visca
            .send_command(
                &visca::cmd_preset(PresetOp::Recall, slot),
                Duration::from_secs(3),
            )
            .await?;
        let after = wait_settled(&mut visca, Duration::from_secs(3)).await?;
        println!(
            "  VISCA RECALL slot {slot} replies: {recall_replies:?} -> pan={:.2}° tilt={:.2}°",
            after.pan_deg(),
            after.tilt_deg()
        );

        // Reset/clean up slot
        let reset_replies = visca
            .send_command(
                &visca::cmd_preset(PresetOp::Reset, slot),
                Duration::from_secs(2),
            )
            .await?;
        println!("  VISCA RESET slot {slot} replies: {reset_replies:?}");
    }
    Ok(())
}

async fn move_closed_loop_once(
    http: &reqwest::Client,
    visca: &mut ViscaClient,
    ip: IpAddr,
    target_pan: f64,
    target_tilt: f64,
    pitch_sign: i32,
    yaw_sign: i32,
) -> Result<(PanTiltPosition, Duration, usize)> {
    let t0 = Instant::now();
    let max_duration = Duration::from_secs(10);
    let tol_deg = 0.25;
    let mut iters = 0usize;

    let result: Result<PanTiltPosition> = async {
        loop {
            if t0.elapsed() > max_duration {
                bail!("closed-loop move exceeded 10 s timeout");
            }
            let pos = visca.inquire_pan_tilt().await?;
            let err_pan = target_pan - pos.pan_deg();
            let err_tilt = target_tilt - pos.tilt_deg();
            if err_pan.abs() <= tol_deg && err_tilt.abs() <= tol_deg {
                http_gimbal_stop(http, ip).await;
                sleep(Duration::from_millis(250)).await;
                let settled = visca.inquire_pan_tilt().await?;
                if (target_pan - settled.pan_deg()).abs() <= 0.4
                    && (target_tilt - settled.tilt_deg()).abs() <= 0.4
                {
                    return Ok(settled);
                }
            }

            let speed_for_err = |err: f64| -> i32 {
                let a = err.abs();
                if a <= tol_deg {
                    0
                } else if a > 25.0 {
                    45
                } else if a > 10.0 {
                    25
                } else if a > 3.0 {
                    12
                } else if a > 1.0 {
                    6
                } else {
                    3
                }
            };

            let yaw_cmd = if err_pan.abs() <= tol_deg {
                0
            } else {
                speed_for_err(err_pan) * (if err_pan > 0.0 { yaw_sign } else { -yaw_sign })
            };
            let pitch_cmd = if err_tilt.abs() <= tol_deg {
                0
            } else {
                speed_for_err(err_tilt)
                    * (if err_tilt > 0.0 {
                        pitch_sign
                    } else {
                        -pitch_sign
                    })
            };

            http_gimbal_speed(http, ip, pitch_cmd, 0, yaw_cmd).await?;
            iters += 1;
            sleep(Duration::from_millis(45)).await;
        }
    }
    .await;

    // Guaranteed stop in all exit paths (success, error, timeout)
    http_gimbal_stop(http, ip).await;
    let pos = result?;
    Ok((pos, t0.elapsed(), iters))
}

async fn read_test_status_gimbal(http: &reqwest::Client, ip: IpAddr) -> Option<Value> {
    let url = format!("http://{ip}/camera/test/status");
    let resp = http.get(&url).send().await.ok()?;
    let json: Value = resp.json().await.ok()?;
    json.pointer("/device/gimbal_status/status").cloned()
}

async fn probe_axis_signs(
    http: &reqwest::Client,
    visca: &mut ViscaClient,
    ip: IpAddr,
) -> Result<(i32, i32)> {
    // Move to a safe middle pose (0, -35) first
    let mid = visca::cmd_pan_tilt_absolute(
        0x0C,
        0x0C,
        visca::degrees_to_steps(0.0),
        visca::degrees_to_steps(-35.0),
    );
    let _ = visca.send_command(&mid, Duration::from_secs(3)).await?;
    let p0 = wait_settled(visca, Duration::from_secs(3)).await?;
    println!(
        "Sign calibration start: pan={:.2}° tilt={:.2}°",
        p0.pan_deg(),
        p0.tilt_deg()
    );

    // Pulse +pitch (speed 15 for 350 ms)
    let r = async {
        http_gimbal_speed(http, ip, 15, 0, 0).await?;
        sleep(Duration::from_millis(350)).await;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    http_gimbal_stop(http, ip).await;
    r?;
    let p1 = wait_settled(visca, Duration::from_secs(2)).await?;
    let dpitch = p1.tilt_deg() - p0.tilt_deg();
    let pitch_sign = if dpitch >= 0.0 { 1 } else { -1 };
    println!(
        "  +pitch pulse: tilt {:.2}° -> {:.2}° (delta {dpitch:+.2}°) => pitch_sign={pitch_sign}",
        p0.tilt_deg(),
        p1.tilt_deg()
    );

    // Pulse +yaw (speed 15 for 350 ms)
    let r = async {
        http_gimbal_speed(http, ip, 0, 0, 15).await?;
        sleep(Duration::from_millis(350)).await;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    http_gimbal_stop(http, ip).await;
    r?;
    let p2 = wait_settled(visca, Duration::from_secs(2)).await?;
    let dyaw = p2.pan_deg() - p1.pan_deg();
    let yaw_sign = if dyaw >= 0.0 { 1 } else { -1 };
    println!(
        "  +yaw pulse:   pan  {:.2}° -> {:.2}° (delta {dyaw:+.2}°) => yaw_sign={yaw_sign}",
        p1.pan_deg(),
        p2.pan_deg()
    );

    // Pulse +roll (speed 15 for 350 ms) and inspect /camera/test/status gimbal euler if available
    let g_before = read_test_status_gimbal(http, ip).await;
    let r = async {
        http_gimbal_speed(http, ip, 0, 15, 0).await?;
        sleep(Duration::from_millis(350)).await;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    http_gimbal_stop(http, ip).await;
    r?;
    sleep(Duration::from_millis(400)).await;
    let g_after = read_test_status_gimbal(http, ip).await;
    println!(
        "  +roll pulse gimbal_status before={g_before:?}\n  +roll pulse gimbal_status after ={g_after:?}"
    );

    Ok((pitch_sign, yaw_sign))
}

async fn run_closed_loop(
    http: &reqwest::Client,
    ip: IpAddr,
    target_pan: f64,
    target_tilt: f64,
    runs: usize,
) -> Result<()> {
    let mut visca = ViscaClient::connect(ip).await?;
    let (pitch_sign, yaw_sign) = probe_axis_signs(http, &mut visca, ip).await?;

    let mut pan_errors = Vec::with_capacity(runs);
    let mut tilt_errors = Vec::with_capacity(runs);
    let mut times_ms = Vec::with_capacity(runs);

    for run in 1..=runs {
        // Move to repeatable starting point (pan 15°, tilt -45°) before each closed-loop run
        let start_cmd = visca::cmd_pan_tilt_absolute(
            0x12,
            0x12,
            visca::degrees_to_steps(15.0),
            visca::degrees_to_steps(-45.0),
        );
        let _ = visca
            .send_command(&start_cmd, Duration::from_secs(3))
            .await?;
        let _ = wait_settled(&mut visca, Duration::from_secs(3)).await?;

        let (final_pos, elapsed, iters) = move_closed_loop_once(
            http,
            &mut visca,
            ip,
            target_pan,
            target_tilt,
            pitch_sign,
            yaw_sign,
        )
        .await?;
        let ep = final_pos.pan_deg() - target_pan;
        let et = final_pos.tilt_deg() - target_tilt;
        let ms = elapsed.as_secs_f64() * 1000.0;
        pan_errors.push(ep);
        tilt_errors.push(et);
        times_ms.push(ms);
        println!(
            "  Run {run:2}/{runs}: final pan={:.3}° (err {ep:+.3}°) tilt={:.3}° (err {et:+.3}°) in {ms:.0} ms ({iters} iters)",
            final_pos.pan_deg(),
            final_pos.tilt_deg()
        );
    }

    let max_abs_pan = pan_errors.iter().map(|e| e.abs()).fold(0.0_f64, f64::max);
    let max_abs_tilt = tilt_errors.iter().map(|e| e.abs()).fold(0.0_f64, f64::max);
    let avg_ms = times_ms.iter().sum::<f64>() / (times_ms.len() as f64);
    println!(
        "\nClosed-loop summary ({runs} runs to pan={target_pan}°, tilt={target_tilt}°): max |pan err|={max_abs_pan:.3}°, max |tilt err|={max_abs_tilt:.3}°, avg time={avg_ms:.0} ms"
    );
    Ok(())
}

async fn run_http_preset(
    http: &reqwest::Client,
    ip: IpAddr,
    slot: u8,
    restore_name: &str,
    restore_pan: f64,
    restore_tilt: f64,
    restore_zoom: f64,
) -> Result<()> {
    if slot > 2 {
        bail!("HTTP preset slot must be 0, 1, or 2");
    }
    let mut visca = ViscaClient::connect(ip).await?;
    let (pitch_sign, yaw_sign) = probe_axis_signs(http, &mut visca, ip).await?;

    // Move to ~-78° tilt using closed-loop (works regardless of whether VISCA abs clamps)
    let (pos_78, _, _) =
        move_closed_loop_once(http, &mut visca, ip, 0.0, -78.0, pitch_sign, yaw_sign).await?;
    println!(
        "Positioned for HTTP preset test: pan={:.2}° tilt={:.2}°",
        pos_78.pan_deg(),
        pos_78.tilt_deg()
    );

    let preset_url = format!("http://{ip}/camera/sdk/ptz/preset");
    let test_name = base64::engine::general_purpose::STANDARD.encode("NadirTest78");
    let set_resp = http
        .put(&preset_url)
        .json(&json!({ "operation": "set", "id": slot, "name": test_name }))
        .send()
        .await?;
    println!(
        "PUT preset set slot={slot} at -78° -> HTTP {} {}",
        set_resp.status(),
        set_resp.text().await.unwrap_or_default()
    );
    sleep(Duration::from_millis(1200)).await;

    let list_after_set: Value = http.get(&preset_url).send().await?.json().await?;
    println!(
        "GET preset list after save:\n{}",
        serde_json::to_string_pretty(&list_after_set)?
    );

    // Move away to (0, -30)
    let away = visca::cmd_pan_tilt_absolute(
        0x0C,
        0x0C,
        visca::degrees_to_steps(0.0),
        visca::degrees_to_steps(-30.0),
    );
    let _ = visca.send_command(&away, Duration::from_secs(3)).await?;
    let pose_away = wait_settled(&mut visca, Duration::from_secs(3)).await?;
    println!(
        "Moved away to pan={:.2}° tilt={:.2}°",
        pose_away.pan_deg(),
        pose_away.tilt_deg()
    );

    // Recall the slot over HTTP
    let call_resp = http
        .put(&preset_url)
        .json(&json!({ "operation": "call", "id": slot }))
        .send()
        .await?;
    println!(
        "PUT preset call slot={slot} -> HTTP {} {}",
        call_resp.status(),
        call_resp.text().await.unwrap_or_default()
    );
    sleep(Duration::from_millis(500)).await;
    let recalled = wait_settled(&mut visca, Duration::from_secs(4)).await?;
    let osc = osc_query_pos(ip).await;
    println!(
        "After HTTP recall: VISCA pan={:.2}° tilt={:.2}° | OSC={osc:?}",
        recalled.pan_deg(),
        recalled.tilt_deg()
    );

    // Restore original preset slot
    println!(
        "\nRestoring slot {slot} ({restore_name:?}) to pan={restore_pan}°, tilt={restore_tilt}°, zoom={restore_zoom}x..."
    );
    let restore_cmd = visca::cmd_pan_tilt_absolute(
        0x0C,
        0x0C,
        visca::degrees_to_steps(restore_pan),
        visca::degrees_to_steps(restore_tilt),
    );
    let _ = visca
        .send_command(&restore_cmd, Duration::from_secs(4))
        .await?;
    let _ = wait_settled(&mut visca, Duration::from_secs(4)).await?;
    let zoom_url = format!("http://{ip}/camera/sdk/ptz/zoom");
    let _ = http
        .put(&zoom_url)
        .json(&json!({ "ratio": restore_zoom, "speed": 5 }))
        .send()
        .await?;
    sleep(Duration::from_millis(800)).await;
    let orig_name_b64 = base64::engine::general_purpose::STANDARD.encode(restore_name);
    let restore_resp = http
        .put(&preset_url)
        .json(&json!({ "operation": "set", "id": slot, "name": orig_name_b64 }))
        .send()
        .await?;
    println!(
        "Restore PUT preset set slot={slot} -> HTTP {}",
        restore_resp.status()
    );
    sleep(Duration::from_millis(1200)).await;
    let final_list: Value = http.get(&preset_url).send().await?.json().await?;
    println!(
        "GET preset list after restore:\n{}",
        serde_json::to_string_pretty(&final_list)?
    );

    Ok(())
}

async fn run_restore(http: &reqwest::Client, ip: IpAddr, slot: u8, roll_bias: f64) -> Result<()> {
    let preset_url = format!("http://{ip}/camera/sdk/ptz/preset");
    let resp = http
        .put(&preset_url)
        .json(&json!({ "operation": "call", "id": slot }))
        .send()
        .await?;
    println!("Recall slot {slot} -> HTTP {}", resp.status());
    sleep(Duration::from_millis(2000)).await;

    let rb_url = format!("http://{ip}/camera/sdk/ptz/rollbias");
    let rb_resp = http
        .put(&rb_url)
        .json(&json!({ "angle": roll_bias }))
        .send()
        .await?;
    println!("Set roll_bias {roll_bias:.1} -> HTTP {}", rb_resp.status());
    sleep(Duration::from_millis(600)).await;
    let rb_read: Value = http.get(&rb_url).send().await?.json().await?;
    let mut visca = ViscaClient::connect(ip).await?;
    let pos = visca.inquire_pan_tilt().await?;
    println!(
        "Restored state: VISCA pan={:.3}° tilt={:.3}°, roll_bias={rb_read}",
        pos.pan_deg(),
        pos.tilt_deg()
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("building HTTP client")?;

    match args.cmd {
        Command::ViscaAbs => run_visca_abs(args.ip).await,
        Command::RollTrim => run_roll_trim(&http, args.ip).await,
        Command::HttpPreset {
            slot,
            restore_name,
            restore_pan,
            restore_tilt,
            restore_zoom,
        } => {
            run_http_preset(
                &http,
                args.ip,
                slot,
                &restore_name,
                restore_pan,
                restore_tilt,
                restore_zoom,
            )
            .await
        }
        Command::ViscaPresets => run_visca_presets(args.ip).await,
        Command::ClosedLoop {
            target_pan,
            target_tilt,
            runs,
        } => run_closed_loop(&http, args.ip, target_pan, target_tilt, runs).await,
        Command::Restore { slot, roll_bias } => run_restore(&http, args.ip, slot, roll_bias).await,
    }
}
