//! CLI wrapper around `nadir-core` for capturing, recalling, nudging, and managing shots.
//!
//! Usage:
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json list
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json capture "Desk"
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json recall "Desk"
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json nudge --pan 2.0
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json sleep
//!   cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json wake

use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nadir_core::{CameraController, HttpClient, RecallOptions, ShotStore, wake_camera};

#[derive(Debug, Parser)]
#[command(about = "Manage and recall Nadir software shots on an OBSBOT Tail 2")]
struct Args {
    /// Camera IP address (or set NADIR_CAMERA_IP).
    #[arg(long, env = "NADIR_CAMERA_IP")]
    ip: IpAddr,

    /// Path to JSON shot store file (defaults to Nadir's platform data directory).
    #[arg(long)]
    file: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List saved shots in the shot store.
    List,
    /// Capture the camera's current pose into the shot store.
    Capture {
        /// Shot name (updates existing shot if name matches case-insensitively).
        name: String,
        /// Also capture exposure, white balance, and focus settings.
        #[arg(long)]
        with_image: bool,
    },
    /// Recall a saved shot by name.
    Recall {
        /// Shot name to recall.
        name: String,
        /// VISCA pan/tilt speed (1..=24, default 16).
        #[arg(long, default_value_t = 16)]
        speed: u8,
        /// Disable center-crossing singularity avoidance arc.
        #[arg(long)]
        no_arc: bool,
        /// Disable motor-encoder (`x_joint_angle`) roll trim.
        #[arg(long)]
        no_roll_trim: bool,
    },
    /// Nudge a single axis without affecting other axes.
    Nudge {
        /// Pan delta in degrees.
        #[arg(long, allow_hyphen_values = true)]
        pan: Option<f64>,
        /// Tilt delta in degrees.
        #[arg(long, allow_hyphen_values = true)]
        tilt: Option<f64>,
        /// Zoom ratio delta.
        #[arg(long, allow_hyphen_values = true)]
        zoom: Option<f64>,
        /// Roll trim delta in degrees.
        #[arg(long, allow_hyphen_values = true)]
        roll: Option<f64>,
        /// VISCA pan/tilt speed (1..=24, default 12).
        #[arg(long, default_value_t = 12)]
        speed: u8,
    },
    /// Save the current pose to camera slot 0..=2 and set it as boot-up Initial State.
    SetBootHome {
        /// Hardware preset slot (0..=2, default 0).
        #[arg(long, default_value_t = 0)]
        slot: u8,
        /// Preset label stored in the camera slot.
        #[arg(long, default_value = "Home")]
        name: String,
    },
    /// Put the camera into Ethernet soft-hibernate (`POST /camera/sdk/poweroff`).
    Sleep,
    /// Wake the camera from Ethernet soft-hibernate (`POST /camera/sdk/poweron`).
    Wake {
        /// Optional shot name to recall automatically once un-stow finishes.
        #[arg(long)]
        recall: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let store_path = match args.file {
        Some(p) => p,
        None => ShotStore::default_path()?,
    };

    match args.cmd {
        Command::List => {
            let store = ShotStore::open(&store_path)?;
            if store.shots().is_empty() {
                println!("No shots saved in {}", store.path().display());
            } else {
                for (idx, s) in store.shots().iter().enumerate() {
                    let joint_str = s
                        .roll_joint_deg
                        .map(|j| format!("  x_joint={j:+6.2}°"))
                        .unwrap_or_default();
                    println!(
                        "{}. {:<18} pan={:+7.2}°  tilt={:+7.2}°  zoom={:4.2}x  roll_bias={:+5.1}°{joint_str}",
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
        Command::Capture { name, with_image } => {
            let ctrl = CameraController::connect(args.ip).await?;
            let shot = ctrl.capture_shot(name, with_image).await?;
            let mut store = ShotStore::open(&store_path)?;
            let saved = store.upsert(shot)?;
            println!(
                "Saved {:?} ({}): pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}° roll_joint={:?}",
                saved.name,
                saved.id,
                saved.pan_deg,
                saved.tilt_deg,
                saved.zoom,
                saved.roll_bias,
                saved.roll_joint_deg
            );
        }
        Command::Recall {
            name,
            speed,
            no_arc,
            no_roll_trim,
        } => {
            let store = ShotStore::open(&store_path)?;
            let shot = store
                .get_by_name(&name)
                .with_context(|| format!("shot {name:?} not found in {}", store.path().display()))?
                .clone();

            let ctrl = CameraController::connect(args.ip).await?;
            let opts = RecallOptions {
                speed,
                singularity_arc: !no_arc,
                roll_encoder_trim: !no_roll_trim,
                ..RecallOptions::default()
            };
            let report = ctrl.recall_shot(&shot, &opts).await?;
            let joint_info = match (shot.roll_joint_deg, report.roll_joint_deg) {
                (Some(t), Some(a)) => format!(
                    " (x_joint target={t:+.2}° actual={a:+.2}°, trim_steps={})",
                    report.roll_trim_steps
                ),
                _ => String::new(),
            };
            println!(
                "Recalled {:?} in {:.0} ms (arced={}):\n  target: pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}°\n  actual: pan={:+.3}° tilt={:+.3}° zoom={:.2}x roll_bias={:+.1}°{joint_info}",
                shot.name,
                report.elapsed.as_secs_f64() * 1000.0,
                report.arced,
                shot.pan_deg,
                shot.tilt_deg,
                shot.zoom,
                shot.roll_bias,
                report.pan_deg,
                report.tilt_deg,
                report.zoom,
                report.roll_bias
            );
        }
        Command::Nudge {
            pan,
            tilt,
            zoom,
            roll,
            speed,
        } => {
            if pan.is_none() && tilt.is_none() && zoom.is_none() && roll.is_none() {
                bail!("specify at least one of --pan, --tilt, --zoom, or --roll");
            }
            let ctrl = CameraController::connect(args.ip).await?;
            if let Some(dp) = pan {
                let pos = ctrl.nudge_pan(dp, speed).await?;
                println!(
                    "Nudged pan by {dp:+.2}° -> pan={:+.3}° tilt={:+.3}°",
                    pos.pan_deg(),
                    pos.tilt_deg()
                );
            }
            if let Some(dt) = tilt {
                let pos = ctrl.nudge_tilt(dt, speed).await?;
                println!(
                    "Nudged tilt by {dt:+.2}° -> pan={:+.3}° tilt={:+.3}°",
                    pos.pan_deg(),
                    pos.tilt_deg()
                );
            }
            if let Some(dz) = zoom {
                let z = ctrl.nudge_zoom(dz, 6).await?;
                println!("Nudged zoom by {dz:+.2}x -> zoom={z:.2}x");
            }
            if let Some(dr) = roll {
                let r = ctrl.nudge_roll_bias(dr).await?;
                println!("Nudged roll_bias by {dr:+.1}° -> roll_bias={r:+.1}°");
            }
        }
        Command::SetBootHome { slot, name } => {
            let ctrl = CameraController::connect(args.ip).await?;
            ctrl.set_current_as_boot_home(slot, &name).await?;
            println!("Saved current pose to slot {slot} ({name:?}) and set as boot Initial State.");
        }
        Command::Sleep => {
            let ctrl = CameraController::connect(args.ip).await?;
            ctrl.sleep().await?;
            println!("Camera is now in Ethernet soft-hibernate.");
        }
        Command::Wake { recall } => {
            let http = HttpClient::new(args.ip)?;
            let telemetry = wake_camera(&http, true).await?;
            println!(
                "Camera awake and un-stowed: pan={:+.2}° tilt={:+.2}° roll_joint={:+.2}°",
                telemetry.z_joint_deg, telemetry.y_joint_deg, telemetry.x_joint_deg
            );
            if let Some(name) = recall {
                let store = ShotStore::open(&store_path)?;
                let shot = store
                    .get_by_name(&name)
                    .with_context(|| {
                        format!("shot {name:?} not found in {}", store.path().display())
                    })?
                    .clone();
                let ctrl = CameraController::connect(args.ip).await?;
                let report = ctrl.recall_shot(&shot, &RecallOptions::default()).await?;
                println!(
                    "Recalled {:?} in {:.0} ms: pan={:+.2}° tilt={:+.2}° zoom={:.2}x roll_bias={:+.1}°",
                    shot.name,
                    report.elapsed.as_secs_f64() * 1000.0,
                    report.pan_deg,
                    report.tilt_deg,
                    report.zoom,
                    report.roll_bias
                );
            }
        }
    }

    Ok(())
}
