# Nadir Local WebSocket API (v1)

Nadir exposes a local WebSocket API so desktop integrations (such as `nadir-streamdeck`, Stream Deck Property Inspectors, OpenDeck, or external scripts) can control the connected OBSBOT Tail 2 camera through `nadir-app` without speaking camera protocols directly.

All message types and validation rules live in the [`nadir-protocol`](../crates/nadir-protocol) crate, which also exports Draft 2020-12 JSON Schemas:

- Client → Server: [`docs/schema/client-message.v1.schema.json`](schema/client-message.v1.schema.json)
- Server → Client: [`docs/schema/server-message.v1.schema.json`](schema/server-message.v1.schema.json)

Regenerate schemas after changing `nadir-protocol`:

```sh
cargo run -p nadir-protocol --example export_schema
```

---

## Transport and Security

- **Default URL:** `ws://127.0.0.1:17942/ws`
- **Loopback only:** `nadir-app` binds strictly to `127.0.0.1`. The API is never exposed on LAN or wildcard interfaces, and never proxies the camera's unauthenticated HTTP/VISCA endpoints outside the local machine.
- **Origin validation:** Native clients (`nadir-streamdeck`, CLI tools, Python plugins) omit the HTTP `Origin` header and are accepted. When an `Origin` header is present (browser or embedded webview contexts such as a Stream Deck Property Inspector), only `null`, `file://`, and loopback origins (`127.0.0.1`, `localhost`, `[::1]`) are accepted; remote web origins are rejected with HTTP `403 Forbidden`.
- **Port override:** Configure `api_port` in `config.toml` or set `NADIR_API_PORT`.
- **Framing:** UTF-8 JSON text frames, one message per WebSocket text frame.

---

## Versioning and Envelope

Every message in both directions is a JSON object with a required integer `"v": 1` field and a `snake_case` `"type"` discriminant.

| Field | Direction | Type | Required | Description |
|---|---|---|---|---|
| `v` | Both | integer (`1`) | Yes | Wire protocol version. Must be `1`. Missing `v` returns `missing_version`; any other integer returns `unsupported_version`. |
| `type` | Both | string | Yes | Command or event name (`snake_case`). |
| `request_id` | Both | string (`1..=128` chars) | No | Optional client-chosen non-whitespace correlation ID echoed on the resulting `ack` or `error` frame. |

**Compatibility policy (v1, starting with `0.1.0`):** Adding new optional fields to existing objects is backwards-compatible — clients must ignore unknown fields. Adding new command/event `"type"` variants or new enum values is a breaking change that increments `v`.

**Schema vs. runtime validation:** The exported Draft 2020-12 JSON Schemas enforce structure, types, required keys, `uniqueItems` on `reorder_shots`, and static numeric bounds. The server additionally enforces semantic and cross-field rules at runtime: rejecting duplicate JSON keys and float `"v"` values (e.g. `1.0`), rejecting whitespace-only names or `request_id`s, requiring at least one group in `set_image`, enforcing per-axis `nudge.speed` limits, requiring `focus_position` in `1..=100` for manual (`"mf"`) focus, and rejecting non-finite numbers.

---

## Connection Lifecycle

1. Client opens a WebSocket connection to `ws://127.0.0.1:<port>/ws`.
2. Server immediately sends the initial state sequence:
   1. `hello` (server version)
   2. `shots` (ordered shot list and optional `boot_shot_id`)
   3. `active_shot` (current active shot UUID or `null`)
   4. `camera_status` (connection, power state, pose, roll trim, IMU telemetry, image state)
   5. `moving` (whether motion or a power transition is active)
3. While connected, the server broadcasts `shots`, `active_shot`, `camera_status`, and `moving` events to all clients whenever state changes.
4. Direct command replies (`ack` and `error`) are sent only to the originating client, echoing `request_id` when supplied.
5. If `nadir-app` is not running or restarts, clients should reconnect with exponential backoff (e.g. 500 ms up to 5 s) and wait for the fresh initial state snapshot.

---

## Client → Server Commands

### Discovery and Sync

#### `list_shots`
Request the current ordered list of saved shots (triggers a `shots` event).

```json
{"v": 1, "type": "list_shots"}
```

#### `get_status`
Request a fresh `camera_status`, `active_shot`, and `moving` snapshot.

```json
{"v": 1, "type": "get_status"}
```

---

### Shots (Unlimited Presets)

Nadir stores unlimited shots in software (not limited to the camera's 3 hardware slots or OBSBOT Center's ±60° tilt cap). Each shot has a stable UUID (`id`), pan/tilt/zoom/`roll_bias`, optional owning `camera_id`, optional `linked_poses` for synchronized multi-camera recalls, optional motor-encoder `roll_joint_deg` and per-shot / per-linked-pose `roll_encoder_trim` override (absent/`null` = camera default, `false` = hold exact `roll_bias`, `true` = always trim when `roll_joint_deg` is saved; configured from the desktop app), and optional exposure/white balance/focus settings.

#### `recall_shot`
Recall a saved shot by UUID. Uses Nadir's hardware-verified motion sequence (optional fail-closed center-crossing arc over `(0°, -15°)`, final VISCA pan/tilt before zoom, simultaneous `roll_bias` with readback, and bounded motor-encoder roll trim).

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `id` | string (UUID) | Yes | Stable shot UUID |
| `speed` | integer | No | VISCA pan/tilt speed override (`1..=24`); uses config default if omitted |
| `apply_image_settings` | boolean | No | Override whether saved exposure/WB/focus settings are applied (defaults to `true`) |

```json
{"v": 1, "request_id": "sd-1", "type": "recall_shot", "id": "550e8400-e29b-41d4-a716-446655440000", "speed": 16}
```

#### `save_shot`
Capture the camera's current pose as a new shot (or update an existing shot with the same ASCII case-insensitive name, preserving its UUID).

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `name` | string | Yes | Non-empty after trimming |
| `include_image_settings` | boolean | No | Capture current exposure/WB/focus along with pose (default `false`) |

```json
{"v": 1, "type": "save_shot", "name": "Desk Top-Down", "include_image_settings": false}
```

#### `update_shot`
Overwrite an existing shot's saved pose with the camera's current pose.

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `id` | string (UUID) | Yes | Existing shot UUID |
| `include_image_settings` | boolean \| null | No | `true` captures current image settings, `false` clears saved image settings, omitted or `null` re-captures current image settings if the shot already stored them (otherwise keeps them unset) |

```json
{"v": 1, "type": "update_shot", "id": "550e8400-e29b-41d4-a716-446655440000"}
```

#### `rename_shot`
Rename an existing shot without changing its UUID or pose.

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `id` | string (UUID) | Yes | Existing shot UUID |
| `name` | string | Yes | Non-empty unique name (case-insensitive) |

```json
{"v": 1, "type": "rename_shot", "id": "550e8400-e29b-41d4-a716-446655440000", "name": "Overhead Wide"}
```

#### `delete_shot`
Delete a saved shot by UUID.

```json
{"v": 1, "type": "delete_shot", "id": "550e8400-e29b-41d4-a716-446655440000"}
```

#### `reorder_shots`
Reorder all saved shots to match `ids`. `ids` must contain no duplicates and must match the exact set of existing shot UUIDs.

```json
{"v": 1, "type": "reorder_shots", "ids": ["550e8400-e29b-41d4-a716-446655440000", "6ba7b810-9dad-11d1-80b4-00c04fd430c8"]}
```

#### `set_boot_shot`
Set or clear the shot recalled automatically when `wake` is called with `recall_boot_shot: true`. The `"id"` field is required: pass a shot UUID to set, or explicit `"id": null` to clear (omitting `"id"` is rejected so typos cannot silently clear the setting).

```json
{"v": 1, "type": "set_boot_shot", "id": "550e8400-e29b-41d4-a716-446655440000"}
```

#### `set_boot_home`
Save the camera's current pose into hardware preset slot `0..=2` and promote it to Boot Initial State (`asInitialState`).

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `slot` | integer | Yes | Hardware preset slot `0..=2` |
| `name` | string | Yes | Non-empty preset label stored on camera |

```json
{"v": 1, "type": "set_boot_home", "slot": 0, "name": "Safe Home"}
```

---

### Continuous Jog, Single-Axis Lock, Nudge, and Stop

#### `jog`
Send a normalized continuous pan/tilt vector (`-1.0..=1.0` per axis). Convention: `+pan` = right, `+tilt` = up.

- **Deadman safety:** While holding a stick or button off-center, clients must resend `jog` updates faster than the server's deadman timeout (default 600 ms). If updates stop arriving or the client disconnects, the server automatically sends a guaranteed gimbal stop with retries.
- **Stopping:** Sending `{"v": 1, "type": "jog", "pan": 0.0, "tilt": 0.0}` or `{"v": 1, "type": "stop"}` stops continuous motion.
- **Roll trim:** Tail 2 levels the horizon continuously against gravity; roll trim is adjusted via `set_roll` or `nudge` with `"axis": "roll"`, not continuous `jog`.

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `pan` | number | Yes | Finite, `-1.0..=1.0` |
| `tilt` | number | Yes | Finite, `-1.0..=1.0` |
| `axis_lock` | string | No | Optional per-update override: `"free"`, `"pan_only"`, `"tilt_only"` |

```json
{"v": 1, "type": "jog", "pan": 0.45, "tilt": 0.0, "axis_lock": "pan_only"}
```

#### `set_axis_lock`
Set the active default single-axis lock mode (`"free"`, `"pan_only"`, or `"tilt_only"`) applied when `jog.axis_lock` is omitted.

```json
{"v": 1, "type": "set_axis_lock", "axis_lock": "tilt_only"}
```

#### `nudge`
Execute a deterministic single-axis step (recommended for Stream Deck keys and fine UI nudge buttons). Pan and tilt nudges use VISCA absolute positioning so the orthogonal axis never drifts.

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `axis` | string | Yes | `"pan"`, `"tilt"`, `"roll"`, or `"zoom"` |
| `delta` | number | Yes | Finite step amount (degrees for pan/tilt/roll; zoom ratio delta for zoom) |
| `speed` | integer | No | `1..=24` for `pan`/`tilt`; `0..=10` for `zoom`; must be omitted for `roll` |

```json
{"v": 1, "type": "nudge", "axis": "tilt", "delta": -1.0, "speed": 12}
```

#### `stop`
Immediately stop any active continuous gimbal motion (guaranteed stop with retries).

```json
{"v": 1, "type": "stop"}
```

---

### Pan/Tilt, Zoom, and Roll Trim

#### `set_pan_tilt`
Move pan and tilt to exact absolute angles in degrees over VISCA (respecting the configured center-crossing singularity arc).

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `pan_deg` | number | Yes | Finite, `-150.0..=150.0` |
| `tilt_deg` | number | Yes | Finite, `-90.0..=90.0` |
| `speed` | integer | No | VISCA pan/tilt speed override (`1..=24`); uses config default if omitted |

```json
{"v": 1, "type": "set_pan_tilt", "pan_deg": 0.0, "tilt_deg": -30.0, "speed": 14}
```

#### `set_zoom`
Set camera zoom ratio (`1.0..=12.0`).

- Omit `speed` for VISCA direct zoom with readback verification.
- Provide `speed` (`0..=10`) for smooth HTTP zoom at that speed.

```json
{"v": 1, "type": "set_zoom", "ratio": 2.4, "speed": 5}
```

#### `set_roll`
Set global roll trim (`-10.0..=10.0` degrees). Firmware rounds to `0.1°` and Nadir verifies by readback.

```json
{"v": 1, "type": "set_roll", "angle": -1.5}
```

---

### Image Controls

#### `set_image`
Update one or more camera image controls (`exposure`, `white_balance`, `focus`, `picture`, `mirror`, `anti_flicker`, `hdr`). At least one top-level field must be present. Each supplied object group replaces that full group on the camera (omitted top-level fields are left unchanged); read the current `image` snapshot from `camera_status` first if you only want to change one field within a group.

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `exposure` | object | No | `{ auto, mode, compensate, iso_min?, iso_max?, shutter_max?, shutter_value?, iso? }` (`auto`, `mode`, and finite `compensate` required) |
| `white_balance` | object | No | `{ mode, color }` (`mode: 0` = auto; in manual mode `color` must be in `2000..=10000` K) |
| `focus` | object | No | `{ focus_mode, auto_focus_mode, focus_position }` (all three required; `focus_mode` non-empty e.g. `"afs"`, `"afc"`, `"mf"`; `focus_position` in `1..=100` for `"mf"`, `0..=100` otherwise) |
| `picture` | object | No | `{ mode, luma, contrast, saturation, sharpness, tone }` (all six required, each in `0..=100`; `mode` selects style preset / manual tuning) |
| `mirror` | boolean | No | Horizontal flip toggle |
| `anti_flicker` | string | No | Line-frequency mode: `"off"`, `"hz50"`, or `"hz60"` |
| `hdr` | boolean | No | HDR toggle. On Tail 2 firmware, HDR is mutually exclusive with Night View (`night_mode`, reported read-only in `camera_status.image`) and requires frame rate ≤ 30 fps; enabling `hdr` while either interlock is active fails with `camera_error`. |

```json
{
  "v": 1,
  "type": "set_image",
  "white_balance": {"mode": 1, "color": 5200},
  "picture": {"mode": 1, "luma": 52, "contrast": 50, "saturation": 50, "sharpness": 55, "tone": 50},
  "mirror": false,
  "anti_flicker": "hz60"
}
```

---

### Orientation and AI Tracking

#### `set_orientation`
Rotate the Tail 2's motorized lens barrel 90° between landscape and portrait (`"landscape"` or `"portrait"`). This rotates the physical PTZR head (it does not change USB/output mode); saved shots assume the orientation they were captured in.

```json
{"v": 1, "type": "set_orientation", "orientation": "portrait"}
```

#### `set_ai_mode`
Set the camera's AI tracking mode (`1..=64` non-whitespace characters; e.g. `"none"` to turn tracking off). Enabling an active AI tracking mode lets camera firmware drive the gimbal autonomously; `nadir-app` disables AI tracking before shot recalls or continuous jogs so firmware tracking does not fight manual moves.

```json
{"v": 1, "type": "set_ai_mode", "mode": "none"}
```

---

### Power (Ethernet Hibernate and Wake)

> **Hardware safety:** Only send `sleep` or `wake` when explicitly requested by the user.

#### `sleep`
Put the camera into Ethernet soft-hibernate (`POST /camera/sdk/poweroff`) and wait for hibernation confirmation (SDK returns HTTP `405` while the embedded web server remains reachable for remote wake).

```json
{"v": 1, "type": "sleep"}
```

#### `wake`
Wake the camera from Ethernet soft-hibernate (`POST /camera/sdk/poweron`), waiting for `READY` (~16–19 s) and optionally for the gimbal's physical un-stow slew (~4–5 s).

| Field | Type | Required | Constraints / Notes |
|---|---|---|---|
| `wait_for_unstow` | boolean | No | Wait for gimbal un-stow velocities to settle after `READY` (default `true`) |
| `recall_boot_shot` | boolean | No | Recall configured `boot_shot_id` after waking (default `false`) |

```json
{"v": 1, "type": "wake", "wait_for_unstow": true, "recall_boot_shot": true}
```

---

## Server → Client Events

#### `hello`
Sent once immediately on WebSocket connect.

```json
{"v": 1, "type": "hello", "server_version": "0.1.0"}
```

#### `shots`
Full ordered list of saved shots plus optional `boot_shot_id`. Emitted on connect, in response to `list_shots`, and after any shot mutation.

```json
{
  "v": 1,
  "type": "shots",
  "boot_shot_id": "550e8400-e29b-41d4-a716-446655440000",
  "shots": [
    {
      "id": "550e8400-e29b-41d4-a716-446655440000",
      "name": "Desk Top-Down",
      "pan_deg": 0.0,
      "tilt_deg": -78.0,
      "zoom": 2.4,
      "roll_bias": -1.5,
      "roll_joint_deg": -2.1
    }
  ]
}
```

#### `active_shot`
Currently active shot UUID (`null` after manual jog/nudge away from a shot or before any recall). Includes verified `recall` readback when emitted after a `recall_shot`.

```json
{
  "v": 1,
  "type": "active_shot",
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "recall": {
    "elapsed_ms": 1420,
    "arced": true,
    "pan_deg": 0.0,
    "tilt_deg": -77.925,
    "zoom": 2.4,
    "roll_bias": -1.5,
    "roll_joint_deg": -2.1,
    "roll_trim_steps": 1
  }
}
```

#### `camera_status`
Live camera connection, power state (`"awake"`, `"hibernating"`, `"unreachable"`), pose, roll trim, active `axis_lock`, optional IMU/encoder `telemetry`, and optional `image` settings.

```json
{
  "v": 1,
  "type": "camera_status",
  "connected": true,
  "power_state": "awake",
  "camera_name": "Tail 2",
  "pan_deg": 0.0,
  "tilt_deg": -78.0,
  "zoom": 2.4,
  "roll_bias": -1.5,
  "axis_lock": "free",
  "telemetry": {
    "x_euler_deg": -1.5,
    "y_euler_deg": -78.0,
    "z_euler_deg": 0.0,
    "x_joint_deg": -2.1,
    "y_joint_deg": -78.0,
    "z_joint_deg": 0.0,
    "x_velo": 0.0,
    "y_velo": 0.0,
    "z_velo": 0.0,
    "near_gravity_singularity": false,
    "warn_flag": 0,
    "error_flag": 0,
    "power_status": "REMO_CAMERA_POWER_STATUS_READY",
    "attitude": "REMO_BASE_HOOKS"
  },
  "focus_mode": "afs",
  "ai_mode": "none",
  "orientation": "landscape"
}
```

#### `moving`
Indicates whether camera motion or a power transition is currently in progress. `reason` is one of `"recall"`, `"jog"`, `"nudge"`, `"zoom"`, `"roll"`, `"orientation"`, `"wake"`, `"sleep"` (omitted when `moving` is `false`).

```json
{"v": 1, "type": "moving", "moving": true, "reason": "recall"}
```

#### `ack`
Sent to the originating client when a command succeeds.

```json
{"v": 1, "request_id": "sd-1", "type": "ack", "command": "recall_shot"}
```

#### `error`
Sent to the originating client when parsing, validation, or execution fails.

```json
{
  "v": 1,
  "request_id": "sd-1",
  "type": "error",
  "code": "camera_hibernating",
  "message": "camera is hibernating; send wake first"
}
```

### Error Codes

| Code | Meaning |
|---|---|
| `invalid_json` | Frame could not be parsed as JSON or did not match the v1 schema |
| `missing_version` | Message JSON object omitted the required `"v"` field |
| `unsupported_version` | Message `"v"` integer was not `1` |
| `invalid_parameter` | Field value failed range or semantic validation |
| `shot_not_found` | Referenced shot UUID does not exist |
| `camera_disconnected` | Camera IP is not configured or control transports are disconnected |
| `camera_hibernating` | Camera is in Ethernet soft-hibernate; send `wake` first |
| `camera_error` | Camera rejected or failed to apply the requested operation |
| `timeout` | Camera did not respond or settle within the deadline |
| `busy` | Another conflicting motion or power operation is in progress |
| `internal` | Unexpected internal server error |
