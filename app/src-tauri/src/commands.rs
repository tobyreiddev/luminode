//! Tauri commands — the UI's entire surface area into the core. The UI
//! stays a thin layer: every command delegates to the store, trigger
//! engine, or device manager.

use crate::store::{
    ImportAnimation, ImportBundle, ImportSchedule, ImportTrigger, MAX_ANIMATIONS, MAX_SCHEDULES,
    MAX_TRIGGERS,
};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use tauri::State;
use tauri_plugin_dialog::DialogExt;

use crate::animation::AnimSpec;
use crate::device::{DeviceMsg, DeviceStatus, PortCandidate};
use crate::events::Event;
use crate::store::{Animation, Schedule, Trigger, TriggerPolicy};
use crate::triggers::ActiveState;
use crate::AppState;

const MAX_NAME_LEN: usize = 100;
const MAX_EVENT_LEN: usize = 64;
const MAX_DURATION_MS: i64 = 86_400_000;

fn validate_text(value: &str, label: &str, max: usize) -> Result<(), String> {
    let len = value.chars().count();
    if value.trim().is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if len > max || value.chars().any(char::is_control) {
        return Err(format!(
            "{label} must be at most {max} printable characters"
        ));
    }
    Ok(())
}

fn validate_duration(value: Option<i64>, label: &str) -> Result<(), String> {
    if value.is_some_and(|v| !(1..=MAX_DURATION_MS).contains(&v)) {
        return Err(format!("{label} must be between 1 ms and 24 hours"));
    }
    Ok(())
}

fn validate_animation_input(
    name: &str,
    spec: &AnimSpec,
    duration: Option<i64>,
) -> Result<(), String> {
    validate_text(name, "animation name", MAX_NAME_LEN)?;
    validate_duration(duration, "animation duration")?;
    spec.validate()
}

fn validate_trigger_input(state: &AppState, trigger: &Trigger) -> Result<(), String> {
    validate_text(&trigger.name, "trigger name", MAX_NAME_LEN)?;
    validate_text(&trigger.source, "event source", MAX_EVENT_LEN)?;
    validate_text(&trigger.event_type, "event type", MAX_EVENT_LEN)?;
    if let Some(clear) = trigger.clear_event_type.as_deref() {
        validate_text(clear, "clear event type", MAX_EVENT_LEN)?;
    }
    validate_duration(trigger.duration_ms, "trigger duration")?;
    validate_policy(&trigger.policy, trigger.priority)?;
    if state.store.animation(trigger.animation_id).is_none() {
        return Err("trigger references an unknown animation".into());
    }
    Ok(())
}

fn validate_policy(policy: &TriggerPolicy, priority: i32) -> Result<(), String> {
    validate_text(&policy.profile, "profile", MAX_NAME_LEN)?;
    if let Some(path) = policy.payload_path.as_deref() {
        validate_text(path, "payload path", 200)?;
        if policy.payload_equals.is_none() {
            return Err("payload conditions need an expected value".into());
        }
    }
    validate_duration(policy.cooldown_ms, "trigger cooldown")?;
    if !(-10_000..=10_000).contains(&priority) {
        return Err("trigger priority is outside the supported range".into());
    }

    Ok(())
}

#[tauri::command]
pub fn list_profiles(state: State<AppState>) -> Vec<String> {
    let mut profiles = vec!["Default".to_string()];
    profiles.extend(
        state
            .store
            .list_triggers()
            .into_iter()
            .map(|t| t.policy.profile)
            .filter(|p| p != "*"),
    );
    if let Some(active) = state.store.setting("active_profile") {
        profiles.push(active);
    }
    profiles.sort();
    profiles.dedup();
    profiles
}

#[tauri::command]
pub fn get_active_profile(state: State<AppState>) -> String {
    state
        .store
        .setting("active_profile")
        .unwrap_or_else(|| "Default".into())
}

#[tauri::command]
pub fn set_active_profile(state: State<AppState>, profile: String) -> Result<(), String> {
    validate_text(&profile, "profile", MAX_NAME_LEN)?;
    state
        .store
        .set_setting("active_profile", &profile)
        .map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(())
}

fn valid_clock(value: &str) -> bool {
    matches!(
        value.as_bytes(),
        [b'0'..=b'1', b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9']
            | [b'2', b'0'..=b'3', b':', b'0'..=b'5', b'0'..=b'9']
    )
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuietHours {
    enabled: bool,
    start: String,
    end: String,
}

#[tauri::command]
pub fn get_quiet_hours(state: State<AppState>) -> QuietHours {
    QuietHours {
        enabled: state.store.setting("quiet_enabled").as_deref() == Some("true"),
        start: state
            .store
            .setting("quiet_start")
            .unwrap_or_else(|| "22:00".into()),
        end: state
            .store
            .setting("quiet_end")
            .unwrap_or_else(|| "07:00".into()),
    }
}

#[tauri::command]
pub fn set_quiet_hours(
    state: State<AppState>,
    enabled: bool,
    start: String,
    end: String,
) -> Result<(), String> {
    if !valid_clock(&start) || !valid_clock(&end) || (enabled && start == end) {
        return Err("quiet hours must use different, valid HH:MM times".into());
    }
    state
        .store
        .set_settings(&[
            ("quiet_enabled", if enabled { "true" } else { "false" }),
            ("quiet_start", &start),
            ("quiet_end", &end),
        ])
        .map_err(|e| e.to_string())?;
    state.triggers.recompute();
    Ok(())
}

fn validate_schedule_input(state: &AppState, schedule: &Schedule) -> Result<(), String> {
    validate_text(&schedule.name, "schedule name", MAX_NAME_LEN)?;
    if !valid_clock(&schedule.time) {
        return Err("schedule time must be HH:MM in 24-hour time".into());
    }
    match schedule.action.as_str() {
        "emit" => validate_text(
            schedule.event_type.as_deref().unwrap_or(""),
            "schedule event type",
            MAX_EVENT_LEN,
        )?,
        "idle" => {
            let id = schedule
                .animation_id
                .ok_or("idle schedules need an animation")?;
            if state.store.animation(id).is_none() {
                return Err("schedule references an unknown animation".into());
            }
        }
        _ => return Err("schedule action must be 'emit' or 'idle'".into()),
    }
    Ok(())
}

#[tauri::command]
pub fn get_status(state: State<AppState>) -> DeviceStatus {
    state.device_status.lock().unwrap().clone()
}

#[tauri::command]
pub fn list_candidates(state: State<AppState>) -> Vec<PortCandidate> {
    state.candidates.lock().unwrap().clone()
}

#[tauri::command]
pub fn adopt_device(state: State<AppState>, port: String) -> Result<(), String> {
    validate_text(&port, "device port", 512)?;
    if !state
        .candidates
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.port == port)
    {
        return Err("Select a currently detected USB device".into());
    }
    state
        .device_tx
        .try_send(DeviceMsg::Adopt(port))
        .map_err(|_| "Device is busy. Try again.".into())
}

#[tauri::command]
pub fn forget_device(state: State<AppState>) -> Result<(), String> {
    state
        .device_tx
        .try_send(DeviceMsg::Forget)
        .map_err(|_| "Device is busy. Try again.".into())
}

#[tauri::command]
pub fn set_manual(state: State<AppState>, spec: AnimSpec) -> Result<(), String> {
    spec.validate()?;
    // Hand-built manual state pins until released; only animation Apply
    // (below) picks up an intrinsic duration.
    state.triggers.set_manual(spec, None);
    Ok(())
}

#[tauri::command]
pub fn clear_manual(state: State<AppState>) {
    state.triggers.clear_manual();
}

#[tauri::command]
pub fn set_brightness(state: State<AppState>, value: u8) -> Result<(), String> {
    // The user-set value is stored as given; the brightness *cap* (Devices ›
    // Power & Calibration) is applied on top so the strip never exceeds it.
    let capped = value.min(state.store.brightness_cap());
    state
        .store
        .set_setting("brightness", &value.to_string())
        .map_err(|e| e.to_string())?;
    state.engine.set_brightness(capped);
    state.triggers.note_activity();
    Ok(())
}

#[tauri::command]
pub fn get_brightness(state: State<AppState>) -> u8 {
    // Report the user's set value (may exceed the live capped output), so the
    // slider position is stable when the cap changes.
    state.store.brightness()
}

/// Master power. Off drives the device to brightness 0 (darkening native
/// effects too) while the stored brightness value survives for power-on.
#[tauri::command]
pub fn set_power(state: State<AppState>, on: bool) -> Result<(), String> {
    state
        .store
        .set_setting("power", if on { "true" } else { "false" })
        .map_err(|e| e.to_string())?;
    state.engine.set_power(on);
    state.triggers.note_activity();
    Ok(())
}

/// Upper bound on strip brightness (10–255). Re-applies to the live output.
#[tauri::command]
pub fn set_brightness_cap(state: State<AppState>, value: u8) -> Result<(), String> {
    if value < 10 {
        return Err("brightness cap must be at least 10".into());
    }
    state
        .store
        .set_setting("brightness_cap", &value.to_string())
        .map_err(|e| e.to_string())?;
    // Re-clamp the current set brightness against the new cap.
    state.engine.set_brightness(state.store.capped_brightness());
    Ok(())
}

/// Persistent device calibration: per-channel gain (0–255) + orientation.
/// Persisted and pushed to the device (which applies it to all effects).
#[tauri::command]
pub fn set_calibration(
    state: State<AppState>,
    gain: [u8; 3],
    reversed: bool,
) -> Result<(), String> {
    state
        .store
        .set_settings(&[
            ("gain_r", &gain[0].to_string()),
            ("gain_g", &gain[1].to_string()),
            ("gain_b", &gain[2].to_string()),
            ("orientation", if reversed { "rtl" } else { "ltr" }),
        ])
        .map_err(|e| e.to_string())?;
    state
        .engine
        .set_calibration(crate::animation::Calibration { gain, reversed });
    Ok(())
}

/// Flash the whole strip white for ~1.4s, then revert — a "which strip is
/// this?" pulse. The preview expires without replacing manual control.
#[tauri::command]
pub fn identify(state: State<AppState>) {
    let white = AnimSpec {
        effect: "solid".into(),
        color: [255, 255, 255],
        ..AnimSpec::off()
    };
    state.triggers.preview(white, true);
}

#[tauri::command]
pub fn set_editor_preview(state: State<AppState>, spec: Option<AnimSpec>) -> Result<(), String> {
    if let Some(spec) = spec {
        spec.validate()?;
        state.triggers.preview(spec, false);
    } else {
        state.triggers.clear_preview();
    }
    Ok(())
}

/// Minutes of inactivity before the strip dims (0 = never).
#[tauri::command]
pub fn set_idle_dim(state: State<AppState>, minutes: u32) -> Result<(), String> {
    state
        .store
        .set_setting("idle_dim_minutes", &minutes.to_string())
        .map_err(|e| e.to_string())?;
    state.triggers.set_idle_dim_minutes(minutes);
    Ok(())
}

/// UI accent color (hex like "#E8A33D"). Purely cosmetic; persisted so it
/// survives restarts.
#[tauri::command]
pub fn set_accent(state: State<AppState>, hex: String) -> Result<(), String> {
    let ok =
        hex.len() == 7 && hex.starts_with('#') && hex[1..].chars().all(|c| c.is_ascii_hexdigit());
    if !ok {
        return Err("accent must be a #rrggbb hex color".into());
    }
    state
        .store
        .set_setting("accent", &hex)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Whether to keep the window hidden (tray-only) on launch.
#[tauri::command]
pub fn set_start_minimized(state: State<AppState>, enabled: bool) -> Result<(), String> {
    state
        .store
        .set_setting("start_minimized", if enabled { "true" } else { "false" })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Launch-at-login, backed by the autostart plugin (same state the tray
/// toggle shows). Returns the *actual* enabled state after the change.
#[tauri::command]
pub fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    use tauri::{Emitter, Manager};
    use tauri_plugin_autostart::ManagerExt as _;
    let launcher = app.autolaunch();
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|e| e.to_string())?;
    let actual = launcher.is_enabled().unwrap_or(enabled);
    let menu_item = app.state::<tauri::menu::CheckMenuItem<tauri::Wry>>();
    let _ = menu_item.set_checked(actual);
    let _ = app.emit("settings:autostart", actual);
    Ok(actual)
}

/// Everything the redesigned UI needs to render its controls in one call.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    power: bool,
    brightness: u8,
    brightness_cap: u8,
    gain: [u8; 3],
    reversed: bool,
    idle_dim_minutes: u32,
    start_minimized: bool,
    autostart: bool,
    accent: String,
}

#[tauri::command]
pub fn get_app_settings(app: tauri::AppHandle, state: State<AppState>) -> AppSettings {
    use tauri_plugin_autostart::ManagerExt as _;
    let get_u8 = |key: &str, default: u8| {
        state
            .store
            .setting(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    AppSettings {
        power: state.engine.power(),
        brightness: get_brightness(state.clone()),
        brightness_cap: state.store.brightness_cap(),
        gain: [
            get_u8("gain_r", 255),
            get_u8("gain_g", 255),
            get_u8("gain_b", 255),
        ],
        reversed: state.store.setting("orientation").as_deref() == Some("rtl"),
        idle_dim_minutes: state
            .store
            .setting("idle_dim_minutes")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        start_minimized: state.store.setting("start_minimized").as_deref() == Some("true"),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        accent: state
            .store
            .setting("accent")
            // Brand amber; matches the lit core of the mark.
            .unwrap_or_else(|| "#E8A33D".into()),
    }
}

#[tauri::command]
pub fn set_preview_visible(state: State<AppState>, visible: bool) {
    state
        .engine
        .preview_visible
        .store(visible, Ordering::Relaxed);
}

#[tauri::command]
pub fn list_animations(state: State<AppState>) -> Vec<Animation> {
    state.store.list_animations()
}

/// One loop of an animation, pre-rendered for the list thumbnails.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewClip {
    /// Hex frames (NUM_LEDS × 6 chars each), same encoding as engine:frame.
    pub frames: Vec<String>,
    pub duration_ms: u64,
}

#[tauri::command]
pub fn preview_animation(spec: AnimSpec) -> Result<PreviewClip, String> {
    spec.validate()?;
    let (frames, duration_ms) = crate::animation::preview_clip(&spec);
    Ok(PreviewClip {
        frames,
        duration_ms,
    })
}

#[tauri::command]
pub fn save_animation(
    state: State<AppState>,
    name: String,
    spec: AnimSpec,
    duration_ms: Option<i64>,
) -> Result<i64, String> {
    validate_animation_input(&name, &spec, duration_ms)?;
    state
        .store
        .save_animation(&name, &spec, false, duration_ms)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_animation(
    state: State<AppState>,
    id: i64,
    name: String,
    spec: AnimSpec,
    duration_ms: Option<i64>,
) -> Result<(), String> {
    validate_animation_input(&name, &spec, duration_ms)?;
    state
        .store
        .update_animation(id, &name, &spec, duration_ms)
        .map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(())
}

#[tauri::command]
pub fn delete_animation(state: State<AppState>, id: i64) -> Result<(), String> {
    state.store.delete_animation(id)?;
    state.triggers.sync_with_store();
    Ok(())
}

#[tauri::command]
pub fn apply_animation(state: State<AppState>, id: i64) -> Result<(), String> {
    let animation = state.store.animation(id).ok_or("no such animation")?;
    // An animation with its own length plays out and falls away, revealing
    // whatever was underneath — Apply on "Success Flash" is a 2s flash, not
    // a mode you have to release.
    let expires = animation
        .duration_ms
        .map(|ms| std::time::Duration::from_millis(ms.max(0) as u64));
    state.triggers.set_manual(animation.spec, expires);
    Ok(())
}

#[tauri::command]
pub fn set_idle_animation(state: State<AppState>, id: i64) -> Result<(), String> {
    state.store.select_idle_animation(id).map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => "unknown idle animation".to_owned(),
        err => err.to_string(),
    })?;
    state.triggers.recompute();
    Ok(())
}

#[tauri::command]
pub fn get_idle_animation(state: State<AppState>) -> Option<i64> {
    state
        .store
        .setting("idle_animation_id")
        .and_then(|v| v.parse().ok())
}

/// "animation" (default) shows the idle animation; "claude_usage" shows the
/// live Claude session/weekly gauge fed by the lightctl statusline bridge.
#[tauri::command]
pub fn set_idle_mode(state: State<AppState>, mode: String) -> Result<(), String> {
    if mode != "animation" && mode != "claude_usage" {
        return Err(format!("unknown idle mode: {mode}"));
    }
    state
        .store
        .set_setting("idle_mode", &mode)
        .map_err(|e| e.to_string())?;
    state.triggers.recompute();
    Ok(())
}

#[tauri::command]
pub fn get_idle_mode(state: State<AppState>) -> String {
    state
        .store
        .setting("idle_mode")
        .unwrap_or_else(|| "animation".into())
}

#[tauri::command]
pub fn list_triggers(state: State<AppState>) -> Vec<Trigger> {
    state.store.list_triggers()
}

#[tauri::command]
pub fn save_trigger(state: State<AppState>, trigger: Trigger) -> Result<i64, String> {
    validate_trigger_input(&state, &trigger)?;
    if state
        .store
        .list_triggers()
        .iter()
        .any(|other| other.id != trigger.id && other.name == trigger.name)
    {
        return Err("Choose a unique rule name for configuration export".into());
    }
    let id = state
        .store
        .save_trigger(&trigger)
        .map_err(|e| e.to_string())?;
    // Disabling a trigger must kill its live overlay, not just future fires.
    state.triggers.sync_with_store();
    Ok(id)
}

/// Persist a drag-reorder: `ids` in display order, first = highest priority.
#[tauri::command]
pub fn reorder_triggers(state: State<AppState>, ids: Vec<i64>) -> Result<(), String> {
    state
        .store
        .reorder_triggers(&ids)
        .map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(())
}

#[tauri::command]
pub fn delete_trigger(state: State<AppState>, id: i64) -> Result<(), String> {
    state.store.delete_trigger(id).map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(())
}

#[tauri::command]
pub fn recent_events(state: State<AppState>, limit: u32) -> Vec<Event> {
    state.store.recent_events(limit.min(500))
}

#[tauri::command]
pub fn clear_events(state: State<AppState>) -> Result<(), String> {
    state.store.clear_events().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_active(state: State<AppState>) -> ActiveState {
    state.triggers.active_state_snapshot()
}

#[tauri::command]
pub fn snooze(state: State<AppState>, minutes: u64) {
    state.triggers.snooze(minutes.min(24 * 60));
}

// -- schedules ---------------------------------------------------------------

#[tauri::command]
pub fn list_schedules(state: State<AppState>) -> Vec<Schedule> {
    state.store.list_schedules()
}

#[tauri::command]
pub fn save_schedule(state: State<AppState>, schedule: Schedule) -> Result<i64, String> {
    validate_schedule_input(&state, &schedule)?;
    if state
        .store
        .list_schedules()
        .iter()
        .any(|other| other.id != schedule.id && other.name == schedule.name)
    {
        return Err("Choose a unique schedule name for configuration export".into());
    }
    state
        .store
        .save_schedule(&schedule)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_schedule(state: State<AppState>, id: i64) -> Result<(), String> {
    state.store.delete_schedule(id).map_err(|e| e.to_string())
}

// -- export / import ----------------------------------------------------------
// Animations are referenced by *name* in the file, so a config moves between
// machines whose row ids differ. Import upserts by name — nothing is deleted.

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigFile {
    version: u32,
    #[serde(flatten)]
    bundle: ImportBundle,
}

const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;

fn json_path(path: &Path) -> Result<(), String> {
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        return Err("Choose a .json file".into());
    }
    Ok(())
}

fn save_json(app: &tauri::AppHandle, name: &str, json: &str) -> Result<bool, String> {
    let Some(file) = app
        .dialog()
        .file()
        .add_filter("JSON", &["json"])
        .set_file_name(name)
        .blocking_save_file()
    else {
        return Ok(false);
    };
    let path = file.into_path().map_err(|e| e.to_string())?;
    json_path(&path)?;
    let dir = path.parent().ok_or("missing export directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    tmp.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    tmp.persist(&path).map_err(|e| e.to_string())?;
    Ok(true)
}

#[tauri::command]
pub async fn export_config(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let json = config_json(&state.store)?;
    save_json(&app, "luminode-config.json", &json)
}

fn config_json(store: &crate::store::Store) -> Result<String, String> {
    let animations = store.list_animations();
    let name_of = |id: i64| {
        animations
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
    };
    let file = ConfigFile {
        version: 1,
        bundle: ImportBundle {
            animations: animations
                .iter()
                .map(|a| ImportAnimation {
                    name: a.name.clone(),
                    spec: a.spec.clone(),
                    builtin: a.builtin,
                    duration_ms: a.duration_ms,
                })
                .collect(),
            triggers: store
                .list_triggers()
                .into_iter()
                .map(|t| {
                    Ok(ImportTrigger {
                        animation: name_of(t.animation_id)
                            .ok_or("Rule references a missing animation")?,
                        name: t.name,
                        source: t.source,
                        event_type: t.event_type,
                        clear_event_type: t.clear_event_type,
                        priority: t.priority,
                        duration_ms: t.duration_ms,
                        enabled: t.enabled,
                        policy: t.policy,
                    })
                })
                .collect::<Result<_, &str>>()?,
            schedules: store
                .list_schedules()
                .into_iter()
                .map(|s| ImportSchedule {
                    animation: s.animation_id.and_then(name_of),
                    name: s.name,
                    time: s.time,
                    action: s.action,
                    event_type: s.event_type,
                    enabled: s.enabled,
                })
                .collect(),
            idle_animation: store
                .setting("idle_animation_id")
                .and_then(|v| v.parse().ok())
                .and_then(name_of),
            idle_mode: store.setting("idle_mode"),
        },
    };
    validate_config(&file, &animations)?;
    let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    if json.len() > MAX_CONFIG_BYTES as usize {
        return Err("Configuration exceeds the 2 MiB import limit".into());
    }
    Ok(json)
}

#[tauri::command]
pub async fn export_diagnostics(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let status = state
        .device_status
        .lock()
        .map_err(|_| "device status unavailable")?
        .clone();
    let diagnostics = serde_json::json!({
        "appVersion": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "device": {
            "connected": status.connected,
            "firmwareVersion": status.fw_version,
            "protocolVersion": status.protocol_version,
            "ledCount": status.led_count
        },
        "counts": {
            "animations": state.store.list_animations().len(),
            "triggers": state.store.list_triggers().len(),
            "schedules": state.store.list_schedules().len()
        },
        "recentEvents": state.store.recent_events(100).into_iter().map(|event| serde_json::json!({
            "source": event.source,
            "type": event.event_type,
            "ts": event.ts
        })).collect::<Vec<_>>()
    });
    let json = serde_json::to_string_pretty(&diagnostics).map_err(|e| e.to_string())?;
    save_json(&app, "luminode-diagnostics.json", &json)
}

#[tauri::command]
pub async fn import_config(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let Some(path) = app
        .dialog()
        .file()
        .add_filter("Luminode config", &["json"])
        .blocking_pick_file()
    else {
        return Ok(None);
    };
    let path = path.into_path().map_err(|e| e.to_string())?;
    let file = read_config(&path)?;
    validate_config(&file, &state.store.list_animations())?;
    let (animations, triggers, schedules) = state
        .store
        .import_bundle(&file.bundle)
        .map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(Some(format!(
        "Imported {animations} animations, {triggers} triggers, {schedules} schedules"
    )))
}

fn read_config(path: &Path) -> Result<ConfigFile, String> {
    json_path(path)?;
    if !path.is_file() {
        return Err("Select a regular JSON file".into());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() > MAX_CONFIG_BYTES as usize {
        return Err("config file is larger than 2 MiB".into());
    }
    serde_json::from_slice(&raw).map_err(|e| format!("not a Luminode config: {e}"))
}

fn validate_config(file: &ConfigFile, existing: &[Animation]) -> Result<(), String> {
    if file.version != 1 {
        return Err(format!("unsupported config version: {}", file.version));
    }
    let file = &file.bundle;
    if file.animations.len() > MAX_ANIMATIONS
        || file.triggers.len() > MAX_TRIGGERS
        || file.schedules.len() > MAX_SCHEDULES
    {
        return Err("config contains too many items".into());
    }
    for (label, names) in [
        (
            "animation",
            file.animations.iter().map(|a| &a.name).collect::<Vec<_>>(),
        ),
        ("trigger", file.triggers.iter().map(|t| &t.name).collect()),
        ("schedule", file.schedules.iter().map(|s| &s.name).collect()),
    ] {
        let mut seen = std::collections::HashSet::new();
        for name in names {
            if !seen.insert(name) {
                return Err(format!("duplicate {label} name: {name}"));
            }
        }
    }
    for a in &file.animations {
        validate_animation_input(&a.name, &a.spec, a.duration_ms)?;
    }
    let animation_names: std::collections::HashSet<&str> = file
        .animations
        .iter()
        .map(|a| a.name.as_str())
        .chain(existing.iter().map(|a| a.name.as_str()))
        .collect();
    if file
        .idle_animation
        .as_deref()
        .is_some_and(|name| !animation_names.contains(name))
    {
        return Err("unknown idle animation".into());
    }
    if !matches!(
        file.idle_mode.as_deref(),
        None | Some("animation" | "claude_usage")
    ) {
        return Err("unknown idle mode".into());
    }
    for t in &file.triggers {
        validate_text(&t.name, "trigger name", MAX_NAME_LEN)?;
        validate_text(&t.source, "event source", MAX_EVENT_LEN)?;
        validate_text(&t.event_type, "event type", MAX_EVENT_LEN)?;
        if let Some(clear) = t.clear_event_type.as_deref() {
            validate_text(clear, "clear event type", MAX_EVENT_LEN)?;
        }
        validate_duration(t.duration_ms, "trigger duration")?;
        validate_policy(&t.policy, t.priority)?;
        if !animation_names.contains(t.animation.as_str()) {
            return Err(format!(
                "trigger '{}' references an unknown animation",
                t.name
            ));
        }
    }
    for s in &file.schedules {
        validate_text(&s.name, "schedule name", MAX_NAME_LEN)?;
        if !valid_clock(&s.time) {
            return Err(format!("schedule '{}' has an invalid time", s.name));
        }
        match s.action.as_str() {
            "emit" => validate_text(
                s.event_type.as_deref().unwrap_or(""),
                "schedule event type",
                MAX_EVENT_LEN,
            )?,
            "idle"
                if s.animation
                    .as_deref()
                    .is_some_and(|name| animation_names.contains(name)) => {}
            "idle" => return Err(format!("schedule '{}' needs a known animation", s.name)),
            _ => return Err(format!("schedule '{}' has an invalid action", s.name)),
        }
    }

    Ok(())
}

#[tauri::command]
pub fn can_undo_import(state: State<AppState>) -> bool {
    state.store.can_undo_import()
}

#[tauri::command]
pub fn undo_import(state: State<AppState>) -> Result<(), String> {
    state.store.undo_import().map_err(|e| e.to_string())?;
    state.triggers.sync_with_store();
    Ok(())
}

/// Store (or, with an empty value, delete) an integration secret in the OS
/// keychain. Known names: "slack_token", "calendar_ics_url".
#[tauri::command]
pub fn set_secret(state: State<AppState>, name: String, value: String) -> Result<(), String> {
    crate::secrets::set(&name, &value)?;
    // Finish any event already being processed and clear the previous
    // account before the next poll can start, even if that poll fails.
    let (source, changes) = match name.as_str() {
        "slack_token" => ("slack", &crate::secrets::SLACK_CHANGED),
        "calendar_ics_url" => ("calendar", &crate::secrets::CALENDAR_CHANGED),
        _ => return Ok(()),
    };
    changes.send_modify(|_| {
        state.health.clear(source);
        state.triggers.clear_source(source);
    });
    Ok(())
}

#[tauri::command]
pub fn has_secret(name: String) -> Result<bool, String> {
    crate::secrets::get(&name).map(|v| v.is_some())
}

#[tauri::command]
pub fn integration_health(state: State<AppState>) -> Vec<crate::health::IntegrationHealth> {
    state.health.snapshot()
}

/// Whether the Claude Code / Codex hooks that feed `lightctl` events are
/// wired up, so Settings can say so instead of the README having to.
#[tauri::command]
pub fn hook_status(state: State<AppState>) -> Vec<crate::hooks::HookStatus> {
    crate::hooks::status_all(|source| state.store.last_event_ms(source))
}

/// Write the missing hooks for one agent ("claude" or "codex") and report
/// the resulting state.
#[tauri::command]
pub fn install_hooks(
    state: State<AppState>,
    agent: String,
) -> Result<Vec<crate::hooks::HookStatus>, String> {
    crate::hooks::install(&agent)?;
    Ok(crate::hooks::status_all(|source| {
        state.store.last_event_ms(source)
    }))
}

#[tauri::command]
pub fn integration_catalog() -> Vec<crate::catalog::IntegrationDescriptor> {
    crate::catalog::all()
}

#[tauri::command]
pub fn known_devices(state: State<AppState>) -> Vec<crate::store::KnownDevice> {
    state.store.known_devices()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FirmwareCompatibility {
    current_protocol: Option<u8>,
    required_protocol: u8,
    compatible: bool,
    guidance: &'static str,
}

#[tauri::command]
pub fn firmware_compatibility(state: State<AppState>) -> FirmwareCompatibility {
    let protocol = state
        .device_status
        .lock()
        .ok()
        .and_then(|s| s.protocol_version);
    FirmwareCompatibility {
        current_protocol: protocol,
        required_protocol: 2,
        compatible: protocol.is_none_or(|p| p >= 2),
        guidance: "Rebuild and flash firmware/luminode/luminode.ino; see README Firmware section.",
    }
}

/// Inject a synthetic event — lets users test triggers from the UI without
/// wiring up a real integration first.
#[tauri::command]
pub fn simulate_event(
    state: State<AppState>,
    source: String,
    event_type: String,
    payload: serde_json::Value,
) -> Result<(), String> {
    validate_text(&source, "event source", MAX_EVENT_LEN)?;
    validate_text(&event_type, "event type", MAX_EVENT_LEN)?;
    if serde_json::to_vec(&payload)
        .map_err(|e| e.to_string())?
        .len()
        > 65_536
    {
        return Err("event payload is larger than 64 KiB".into());
    }
    let _ = state.bus.send(Event::new(&source, &event_type, payload));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clocks_require_two_ascii_digits_per_component() {
        for time in ["00:00", "23:59"] {
            assert!(valid_clock(time));
        }
        for time in ["24:00", "01:60", "1:30", "+1:30", "00:+1", "あ:1"] {
            assert!(!valid_clock(time));
        }
    }

    #[test]
    fn portable_configs_check_policy_references_and_legacy_defaults() {
        let raw = json!({"version":1, "animations":[{"name":"Test","builtin":false,"spec":AnimSpec::default()}],
            "triggers":[{"name":"run","source":"cli","eventType":"run","animation":"Test","priority":1,"enabled":true}]});
        let validate = |raw| validate_config(&serde_json::from_value(raw).unwrap(), &[]);
        assert!(validate(raw.clone()).is_ok());
        for (path, value) in [
            ("idleMode", json!("bad")),
            ("idleAnimation", json!("missing")),
            (
                "schedules",
                json!([{"name":"at","time":"00:01","action":"idle","animation":"missing","enabled":true}]),
            ),
            (
                "animations",
                json!([raw["animations"][0], raw["animations"][0]]),
            ),
        ] {
            let mut input = raw.clone();
            input[path] = value;
            assert!(validate(input).is_err(), "{path}");
        }
        for (key, value) in [
            ("priority", json!(10001)),
            ("policy", json!({"payloadPath":"a"})),
            ("policy", json!({"cooldownMs":-1})),
        ] {
            let mut input = raw.clone();
            input["triggers"][0][key] = value;
            assert!(validate(input).is_err());
        }
    }

    #[test]
    fn selected_config_is_bounded_and_requires_json_extension() {
        assert!(json_path(Path::new("export.txt")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.JSON");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        assert!(matches!(read_config(&path), Err(e) if e.contains("2 MiB")));
    }

    #[test]
    fn merged_limits_preserve_export_reorder_and_the_previous_undo() {
        let store = crate::store::Store::open(Path::new(":memory:")).unwrap();
        let original = config_json(&store).unwrap();
        let mut file: ConfigFile = serde_json::from_str(&original).unwrap();
        let seed_count = file.bundle.triggers.len();
        file.bundle.triggers = (seed_count..MAX_TRIGGERS)
            .map(|i| ImportTrigger {
                name: format!("Rule {i}"),
                source: "cli".into(),
                event_type: "build".into(),
                clear_event_type: None,
                animation: "Off".into(),
                priority: 1,
                duration_ms: None,
                enabled: true,
                policy: TriggerPolicy::default(),
            })
            .collect();
        store.import_bundle(&file.bundle).unwrap();
        let at_limit = config_json(&store).unwrap();

        // The file fits on its own. One new name would push the merged
        // collection over capacity, after an earlier row was updated.
        file.bundle.triggers.truncate(2);
        file.bundle.triggers[0].enabled = false;
        file.bundle.triggers[1].name = "Extra".into();
        validate_config(&file, &store.list_animations()).unwrap();
        assert!(store.import_bundle(&file.bundle).is_err());
        assert_eq!(config_json(&store).unwrap(), at_limit);
        let rules = store.list_triggers();
        let mut extra = rules[0].clone();
        extra.id = 0;
        extra.name = "Extra".into();
        assert!(store.save_trigger(&extra).is_err());
        let ids: Vec<_> = rules.iter().map(|r| r.id).collect();
        store.reorder_triggers(&ids).unwrap();
        store.undo_import().unwrap();
        assert_eq!(config_json(&store).unwrap(), original);
    }

    #[test]
    fn seeded_config_round_trips_without_losing_metadata() {
        let store = crate::store::Store::open(Path::new(":memory:")).unwrap();
        let original = config_json(&store).unwrap();
        let decoded: ConfigFile = serde_json::from_str(&original).unwrap();
        store.import_bundle(&decoded.bundle).unwrap();
        assert_eq!(original, config_json(&store).unwrap());
    }
}
