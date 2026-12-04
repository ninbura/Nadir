# OBSBOT Tail 2 Protocol Findings (Phase 0)

Hardware-verified against an **OBSBOT Tail 2** (original model, firmware **`7.2.14.1`**),
mounted **inverted / upside down** (`invert_status: 1`, `attitude: "REMO_BASE_HOOKS"`),
controlled over wired Ethernet.

All results below are reproducible with the cargo examples in `crates/nadir-core`:

```sh
cargo run -p nadir-core --example probe_readonly -- --ip <camera-ip>
cargo run -p nadir-core --example probe_motion -- --ip <camera-ip> <subcommand>
cargo run -p nadir-core --example shots -- --ip <camera-ip> --file shots.json list
```

> All addresses below use RFC 5737 / placeholder notation (`<camera-ip>`).

---

## Summary & Chosen Motion Strategy

1. **VISCA absolute pan/tilt obeys well past ±60°** — tested to `-63°`, `-70°`, `-78°`, and `-85°` tilt, settling within **1 VISCA step (`0.075°`)** in ~0.6–2.1 s.
2. **VISCA `Completion` (`90 51 FF`) arrives early (~10 ms)** before physical gimbal motion finishes. Arrival must be detected by polling VISCA pan/tilt inquiry (~0.8 ms RTT) until the position stabilizes.
3. **Roll trim (`PUT /camera/sdk/ptz/rollbias`)** is strictly clamped by firmware to **`[-10.0, 10.0]`** (out-of-range values return HTTP 400). It is global on the camera, so Nadir sends it alongside the final pan/tilt move and verifies it by readback after settling.
4. **VISCA pan/tilt cancels in-flight zoom:** Any VISCA absolute pan/tilt command (`81 01 06 02`) arriving *after* a zoom command (whether VISCA direct zoom or HTTP `PUT /camera/sdk/ptz/zoom`) cancels the zoom move in firmware. Always send the final VISCA pan/tilt command **before** sending zoom.
5. **Gravity singularity & cross-center roll wrapping:** Near `-90°` world pitch (`y_euler_angle` within ~5–8° of gravity), the gimbal's horizon-leveling loop hunts in roll. On a forward-tilted mount, slewing straight across `pan = 0°` through `-90°` world pitch can flip the roll motor into its `+135°` mechanical end-stop. Arcing through a shallower center waypoint (`pan = 0°, tilt = -15°`) avoids the pole and unwinds roll cleanly every time.
6. **Shot recall strategy for `nadir-core`:**
   - Check whether the move crosses `pan = 0°` with steep interpolated tilt (`< -22°`); if so, pass through a shallower waypoint (`pan = 0°, tilt = -15°`) until clear (`tilt >= -20°` and `|pan| <= 8°`).
   - Send the **final** VISCA absolute pan/tilt (`81 01 06 02`) **first**, followed immediately by VISCA direct zoom (`81 01 04 47`) and HTTP `PUT /camera/sdk/ptz/rollbias` (clamped to `[-10.0, 10.0]`) so all four axes move simultaneously.
   - Poll VISCA pan/tilt inquiry (`81 09 06 12 FF`) until stable (3 consecutive readings within `±1` step / `0.075°`), wait briefly for zoom to finish ramping (retrying if short), and verify `roll_bias` via `GET /camera/sdk/ptz/rollbias` (retrying if dropped).
   - Apply optional exposure, white balance, and focus settings when stored on the shot.
   - Use VISCA inquiries rather than OSC for position feedback so no inbound UDP firewall rule (port 57120) is needed on Windows/macOS.
   - Use `POST /camera/sdk/ptz/gimbalcontrol` (with guaranteed stop-on-error/timeout cleanup) for continuous jogs, and deterministic VISCA absolute steps for Stream Deck nudges.

---

## Detailed Test Results

### 1. HTTP Connectivity, Ranges, and Status WebSocket

All `/camera/sdk/*` endpoints responded HTTP 200 with no authentication:

- `GET /camera/sdk/device_info`: returns `device_name`, `mac`, `wired_ip`, `wireless_ip`.
- `GET /camera/sdk/setting_info`: confirmed firmware `soft.cur_ver = "7.2.14.1"` (`update_avail: false`).
- `GET /camera/sdk/range`:
  - `zoom`: `1.0`–`12.0`
  - `focus`: `1`–`100`
  - `exposure`: ISO `100`–`6400`, shutter index `9`–`34`
  - `balance`: `2000`–`10000` K
  - `screen` (luma/contrast/saturation/sharpness/tone): `0`–`100`
- `GET /camera/sdk/image`: returns full exposure, white balance, focus, HDR, night mode, mirror, anti-flicker, and screen state in one JSON document.
- `ws://<camera-ip>/ws/`: connected in ~5–6.5 ms; first status JSON push (~2 KB, 25 top-level keys) arrived in ~15–18 ms with no subscription message. Includes `roll_bias`, `zoom_ratio`, `preset_info`, `focus_mode`, `ai_mode`, `usb_mode`, `power_on`, `device_status`, but **no live pan/tilt**.

### 2. VISCA over IP (UDP 52381)

- **Sony 8-byte header verified:**
  - Sequence reset (`0x0200`, payload `0x01`) replies with `ControlReply` (`0x0201`, seq `0`, payload `0x01`) in 0.8–2.5 ms.
  - Inquiry (`0x0110`) replies with `Reply` (`0x0111`).
  - Command (`0x0100`) replies with `Ack` (`90 41 FF`) and `Completion` (`90 51 FF`).
- **Inquiry latency:** Pan/tilt inquiry (`81 09 06 12 FF`) averaged **0.73–1.06 ms** across 10-sample batches (min 0.65 ms, max 2.04 ms).
- **Zoom inquiry (`81 09 04 47 FF`):** returned `2400` (`0x0960`) for `2.400x`, matching HTTP `GET /camera/sdk/ptz/zoom`.
- **Sign convention (inverted mount):** Negative VISCA tilt corresponds to pitching down toward the desk (`-800` steps = `0xFCE0` = `-60.000°`, `-1040` steps = `0xFBF0` = `-78.000°`), matching HTTP preset `pitch` and OBSBOT Center's UI. Pan matches HTTP preset `yaw` (`-821` steps = `-61.575°` vs. HTTP yaw `-61.6`).

### 3. OSC (`GetGimbalPosInfo`, UDP 57110 -> 57120)

- Sending `/OBSBOT/WebCam/General/GetGimbalPosInfo` (no args) to UDP 57110 returned `/OBSBOT/WebCam/General/GetGimbalPosInfoResp` on UDP 57120 in **0.86–0.90 ms avg** (5 samples).
- **Discrepancy vs. OBSBOT docs:** The reply contains **2 integers (`ii`: `[pitch, yaw]`)**, not 3 (`iii`: `[roll, pitch, yaw]`). Values are truncated toward zero to whole degrees (e.g. `-77.925°` reported as `-77`).

### 4. VISCA Absolute Pan/Tilt Past ±60°

Commanded with `81 01 06 02 0C 0C <pan> <tilt> FF` from starting pose `(-60.975°, -60.000°)`:

| Target (pan, tilt) | Raw tilt (`hex`) | VISCA Ack+Comp | Settle time | Settled VISCA (pan, tilt) | OSC `[pitch, yaw]` | Result |
|---|---|---|---|---|---|---|
| `(0.0°, -30.0°)` | `-400` (`0xFE70`) | 11 ms | 2103 ms | `(0.000°, -30.000°)` | `[-30, 0]` | Obeyed (0.000° err) |
| `(0.0°, -63.0°)` | `-840` (`0xFCB8`) | 12 ms | 1241 ms | `(0.000°, -62.925°)` | `[-62, 0]` | Obeyed (0.075° err) |
| `(0.0°, -70.0°)` | `-933` (`0xFC5B`) | 10 ms | 625 ms | `(0.000°, -69.900°)` | `[-69, 0]` | Obeyed (0.100° err) |
| `(0.0°, -78.0°)` | `-1040` (`0xFBF0`) | 9 ms | 747 ms | `(0.000°, -77.925°)` | `[-77, 0]` | Obeyed (0.075° err) |
| `(0.0°, -85.0°)` | `-1133` (`0xFB93`) | 10 ms | 625 ms | `(0.000°, -84.900°)` | `[-84, 0]` | Obeyed (0.100° err) |

No clamping or rejection occurred anywhere down to `-85°`.

### 5. Roll Trim (`PUT /camera/sdk/ptz/rollbias`)

| Value sent | HTTP response | Readback (`GET`) |
|---|---|---|
| `3.0` | `200 OK` | `{"angle": 3.0}` |
| `10.0` | `200 OK` | `{"angle": 10.0}` |
| `12.0` | `400 Bad Request` (`"12.000000 out of range, [-10.0, 10.0]"`) | `{"angle": 10.0}` |
| `-10.0` | `200 OK` | `{"angle": -10.0}` |
| `0.0` (restore) | `200 OK` | `{"angle": 0.0}` |

Firmware strictly enforces `[-10.0, 10.0]`. Visual picture check at `3.0°` was not performed interactively during the automated run; readback and motor response confirmed the range.

### 6. HTTP Preset Past ±60°

- Positioned at `(0.0°, -77.92°)` and called `PUT /camera/sdk/ptz/preset` (`operation: "set"`): returned `200 OK`, and `GET /camera/sdk/ptz/preset` recorded `pitch: -78.0, yaw: -0.08`.
- Moved away to `(0.0°, -30.0°)`; calling `operation: "call"` returned the gimbal to `(0.00°, -77.92°)` (OSC `[-77, 0]`).
- **Conclusion:** The ±60° tilt limit is enforced only by OBSBOT Center's UI, not by firmware 7.2.14.1.
- **Note on preset `roll`:** The `roll` field in `GET /camera/sdk/ptz/preset` reflects the coupled mechanical roll joint angle for that pan/tilt orientation (not `roll_bias`).

### 7. VISCA Preset Slots Above 2

Tested `81 01 04 3F 01|02|00 pp FF` on slots `3` and `5`:

- **Slot 3:** saved `(15.00°, -20.02°)` -> moved to `(-14.92°, -44.92°)` -> recalled `(14.92°, -20.02°)` -> reset OK.
- **Slot 5:** saved `(14.92°, -19.95°)` -> moved to `(-14.92°, -44.92°)` -> recalled `(14.92°, -19.95°)` -> reset OK.

Slots above 2 work on firmware 7.2.14.1. Nadir still stores unlimited shots in software so each shot can include `roll_bias` and optional exposure/WB/focus settings.

### 8. Closed-Loop `gimbalcontrol` + VISCA Feedback (10 Runs)

- **Axis signs (inverted mount):**
  - Positive HTTP `pitch` (`+15` for 350 ms) decreased VISCA tilt by `-3.6°` to `-3.9°` (pitches further down).
  - Positive HTTP `yaw` (`+15` for 350 ms) increased VISCA pan by `+3.38°` to `+3.67°`.
- **10 consecutive runs** from `(15.0°, -45.0°)` to `(0.0°, -78.0°)` using stepped speed control with VISCA inquiry feedback (`~45 ms` loop period) and guaranteed stop cleanup:
  - **10/10 converged**
  - Max `|pan error|`: **`0.150°`** (2 steps)
  - Max `|tilt error|`: **`0.150°`** (2 steps)
  - Elapsed time: **2790–2932 ms** (avg **2876 ms**, 49–52 iterations)

### 9. Concurrent UVC Video Activity

Verified on macOS while `OBSBOT Tail 2 Camera` was enumerated and actively streaming 4K60 UVC over USB-C: VISCA inquiries/moves, HTTP zoom/roll trim, and `poweroff`/`poweron` over Ethernet all operated cleanly with zero interference.

### 10. Gravity Singularity, Roll End-Stop Wrapping, Motor-Encoder Roll Trim, and Zoom Ordering

Live multi-shot testing (`examples/shots.rs`) on a forward-tilted inverted overhead mount uncovered four important firmware behaviors:

1. **Gravity singularity near `-90°` world pitch (`y_euler_angle`):**
   - The Tail 2 gimbal continuously levels the horizon against gravity (no FPV / roll-lock mode).
   - At `y_euler_angle = -85.1°`, the roll motor (`x_joint_angle`) hunted continuously (`-16°/s`). At `-83.2°`, world roll drifted `±0.5°`. At `-81.1°` and above, velocity stayed at `0.00°/s` with no hunting.
2. **Cross-center roll wrapping into `+135°` mechanical stop:**
   - On a mount tilted ~51° forward, slewing directly between opposite pan sides at steep tilt (`pan +38.3°, tilt -38.7°` -> `pan -27.4°, tilt -43.1°`) swept `(pan = 0°, tilt ≈ -41°)` straight through `-90°` world pitch, flipping the roll motor into its `+135.35°` end-stop (`x_euler_angle = -131.5°`).
   - **Mitigation verified (7/7 transitions):** Passing through a shallower waypoint (`pan = 0°, tilt = -15°`, handing off as soon as `tilt >= -20°` and `|pan| <= 8°`) adds only ~0.35 s, eliminates roll wrapping, and achieved **`0.00°` roll-joint spread** (`-81.68°` on 3/3 recalls from different starting shots; `0.13°` max spread on `x_euler_angle`).
3. **Cold-wake IMU drift & motor-encoder roll lock (`x_joint_angle`):**
   - At steep downward world pitch (`-73°` to `-81°`), tiny cold-boot MEMS IMU biases (`~0.1°`) are magnified by `1 / cos(pitch)` (`3.4×–6.5×`) into `0.3°–0.6°` visible roll shifts, and large opposite-direction roll slews can add `~0.2°` hysteresis.
   - `roll_bias` maps cleanly `+1:1` onto the physical roll motor encoder (`x_joint_angle`). Saving `roll_joint_deg` alongside `roll_bias` and running a bounded post-settle trim loop (`0.15°` deadband, clamped to `[-10.0, 10.0]`) cancels cold-wake drift and directional hysteresis down to `0.00°–0.07°` error.
4. **VISCA pan/tilt cancels in-flight zoom (command ordering):**
   - Sending VISCA direct zoom (`81 01 04 47`) *before* VISCA absolute pan/tilt (`81 01 06 02`) — or sending HTTP `PUT /camera/sdk/ptz/zoom` before VISCA pan/tilt — resulted in firmware cancelling the zoom move (`2.3x -> 2.0x` stayed stuck at `2.3x`).
   - Sending the **final VISCA pan/tilt command first**, followed immediately by VISCA direct zoom and HTTP `PUT /camera/sdk/ptz/rollbias`, executed all four axes simultaneously and hit `2.00x`, `2.60x`, and `2.30x` accurately on the first attempt.
   - Note on HTTP zoom: `PUT /camera/sdk/ptz/zoom` requires both `ratio` and `speed` (`0..=10`); omitting `speed` or passing `>10` returns HTTP 400.

### 11. Remote Hibernate / Wake (`poweroff` / `poweron`) and Boot Initial State

- **No Wake-on-LAN (WOL):** After a hard shutdown, the network interface powers off and magic packets do not wake the camera.
- **HTTP soft-hibernate works over Ethernet:**
  - `POST /camera/sdk/poweroff` (`200 OK`, requires `Content-Length: 0` or lighttpd returns `411`) transitions `power_status` through `REMO_CAMERA_POWER_STATUS_SUSPENDING`, stows the gimbal, and suspends the camera/video pipeline (`GET /camera/sdk/device_info` returns HTTP `405`) while keeping the embedded web server alive (`GET /` continues returning HTTP `200`).
  - `POST /camera/sdk/poweron` (`200 OK`) wakes the unit over Ethernet: `power_status` reaches `REMO_CAMERA_POWER_STATUS_READY` in ~16–19 s, followed by ~4–5 s for the gimbal's physical un-stow routine. Wait for gimbal velocities to settle (~22–25 s total) before recalling a shot.
- **Boot Initial State (`asInitialState`):** Calling `PUT /camera/sdk/ptz/preset` with `operation: "asInitialState"` promotes a saved preset slot (`0..=2`) to the boot-up home pose (avoiding factory boot-pose roll-stop wrapping on steeply tilted overhead mounts). Note that firmware resets `roll_bias` to `0.0°` on boot.
- **OSC `WakeSleep` ignored:** Sending `/OBSBOT/WebCam/General/WakeSleep` (`0` or `0, 0`) to UDP 57110 had no effect on firmware `7.2.14.1`.
