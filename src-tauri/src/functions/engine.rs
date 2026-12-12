use super::models::{
    ActionStep, FunctionAction, FunctionCondition, FunctionTimer, FunctionTrigger,
    FunctionsSnapshot,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter};

#[derive(Clone)]
pub struct Engine {
    pub(crate) data: Arc<RwLock<FunctionsSnapshot>>,
    persist_lock: Arc<Mutex<()>>,
    path: PathBuf,
}

impl Engine {
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let mut snapshot = if path.is_file() {
            let bytes = fs::read(&path)
                .map_err(|error| format!("Could not read Functions data: {error}"))?;
            serde_json::from_slice(&bytes)
                .map_err(|error| format!("Functions data is invalid: {error}"))?
        } else {
            FunctionsSnapshot::default()
        };
        for timer in &mut snapshot.timers {
            timer.running = false;
            timer.anchor_ms = None;
        }
        for (key, value) in FunctionsSnapshot::default().variables {
            snapshot.variables.entry(key).or_insert(value);
        }
        Ok(Self {
            data: Arc::new(RwLock::new(snapshot)),
            persist_lock: Arc::new(Mutex::new(())),
            path,
        })
    }

    pub fn snapshot(&self) -> Result<FunctionsSnapshot, String> {
        self.data
            .read()
            .map(|data| data.clone())
            .map_err(|_| "Functions state is unavailable.".into())
    }

    fn persist(&self) -> Result<(), String> {
        let _guard = self
            .persist_lock
            .lock()
            .map_err(|_| "Functions storage is unavailable.".to_string())?;
        let data = self.snapshot()?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Could not create Functions data folder: {error}"))?;
        }
        let bytes = serde_json::to_vec_pretty(&data)
            .map_err(|error| format!("Could not encode Functions data: {error}"))?;
        fs::write(&self.path, bytes)
            .map_err(|error| format!("Could not save Functions data: {error}"))
    }

    pub fn delete_variable(&self, key: &str) -> Result<(), String> {
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if is_builtin_variable(key) {
            return Err("Built-in live variables cannot be deleted.".into());
        }
        data.variables.remove(key);
        drop(data);
        self.persist()
    }

    pub fn save_timer(&self, mut timer: FunctionTimer) -> Result<(), String> {
        timer.name = timer.name.trim().to_string();
        if timer.id.is_empty()
            || timer.id.len() > 80
            || timer.name.is_empty()
            || timer.name.len() > 80
        {
            return Err("Enter a timer name.".into());
        }
        if !matches!(timer.mode.as_str(), "countdown" | "stopwatch") {
            return Err("Choose countdown or stopwatch mode.".into());
        }
        if timer.mode == "countdown" && !(1..=86400).contains(&timer.duration_seconds) {
            return Err("Countdowns must be between 1 second and 24 hours.".into());
        }
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if let Some(current) = data
            .timers
            .iter_mut()
            .find(|current| current.id == timer.id)
        {
            timer.running = current.running;
            timer.anchor_ms = current.anchor_ms;
            if timer.mode != current.mode
                || (timer.mode == "countdown" && timer.duration_seconds != current.duration_seconds)
            {
                timer.remaining_seconds = timer.duration_seconds;
                timer.elapsed_seconds = 0;
                timer.running = false;
                timer.anchor_ms = None;
            }
            *current = timer;
        } else {
            timer.remaining_seconds = timer.duration_seconds;
            timer.elapsed_seconds = 0;
            timer.running = false;
            timer.anchor_ms = None;
            data.timers.push(timer);
        }
        drop(data);
        self.persist()
    }

    pub fn delete_timer(&self, id: &str) -> Result<(), String> {
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if data.actions.iter().any(|action| action.steps.iter().any(|step| matches!(step, ActionStep::StartTimer { timer_id } | ActionStep::PauseTimer { timer_id } if timer_id == id))) {
            return Err("Remove this timer from actions before deleting it.".into());
        }
        data.timers.retain(|timer| timer.id != id);
        drop(data);
        self.persist()
    }

    pub fn set_timer_running(&self, id: &str, running: bool, reset: bool) -> Result<(), String> {
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        let now = now_ms();
        let timer = data
            .timers
            .iter_mut()
            .find(|timer| timer.id == id)
            .ok_or_else(|| "Timer was not found.".to_string())?;
        if reset {
            timer.remaining_seconds = timer.duration_seconds;
            timer.elapsed_seconds = 0;
            timer.running = false;
            timer.anchor_ms = None;
        } else if running && !timer.running {
            timer.anchor_ms = Some(if timer.mode == "stopwatch" {
                now.saturating_sub(timer.elapsed_seconds.saturating_mul(1000))
            } else {
                now.saturating_add(timer.remaining_seconds.saturating_mul(1000))
            });
            timer.running = true;
        } else if !running && timer.running {
            if let Some(anchor) = timer.anchor_ms {
                if timer.mode == "stopwatch" {
                    timer.elapsed_seconds = now.saturating_sub(anchor) / 1000;
                } else {
                    timer.remaining_seconds = anchor.saturating_sub(now).div_ceil(1000);
                }
            }
            timer.running = false;
            timer.anchor_ms = None;
        }
        drop(data);
        self.persist()
    }

    pub fn save_action(&self, mut action: FunctionAction) -> Result<(), String> {
        action.name = action.name.trim().to_string();
        if action.id.is_empty()
            || action.name.is_empty()
            || action.name.len() > 80
            || action.steps.is_empty()
            || action.steps.len() > 50
        {
            return Err("Actions need a name and between 1 and 50 steps.".into());
        }
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        for step in &action.steps {
            match step {
                ActionStep::SendToLive { reference } | ActionStep::SendToPreview { reference }
                    if reference.trim().is_empty() =>
                {
                    return Err("Add a Bible reference or variable to each send step.".into());
                }
                ActionStep::StartTimer { timer_id } | ActionStep::PauseTimer { timer_id }
                    if !data
                        .timers
                        .iter()
                        .any(|timer| timer.id.as_str() == timer_id.as_str()) =>
                {
                    return Err("Choose an existing timer for each timer action.".into());
                }
                ActionStep::ClearOutput { target }
                    if !matches!(target.as_str(), "preview" | "live" | "both") =>
                {
                    return Err("Choose Preview, Live, or both for a clear action.".into());
                }
                ActionStep::SetVariable { key, .. } if !valid_variable_key(key) => {
                    return Err(
                        "Variable names may contain letters, numbers, underscores, and hyphens."
                            .into(),
                    );
                }
                ActionStep::Delay { milliseconds } if *milliseconds > 120_000 => {
                    return Err("Action delays cannot exceed two minutes.".into());
                }
                _ => {}
            }
        }
        if let Some(current) = data
            .actions
            .iter_mut()
            .find(|current| current.id == action.id)
        {
            *current = action;
        } else {
            data.actions.push(action);
        }
        drop(data);
        self.persist()
    }

    pub fn delete_action(&self, id: &str) -> Result<(), String> {
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if data.triggers.iter().any(|trigger| trigger.action_id == id) {
            return Err("Remove or update triggers that use this action first.".into());
        }
        data.actions.retain(|action| action.id != id);
        drop(data);
        self.persist()
    }

    pub fn save_trigger(&self, mut trigger: FunctionTrigger) -> Result<(), String> {
        trigger.name = trigger.name.trim().to_string();
        if trigger.id.is_empty()
            || trigger.name.is_empty()
            || trigger.name.len() > 80
            || trigger.conditions.len() > 20
        {
            return Err("Triggers need a name and no more than 20 conditions.".into());
        }
        if !matches!(
            trigger.event.as_str(),
            "SCRIPTURE_DETECTED"
                | "SPEECH_TRANSCRIPT"
                | "TIMER_TICK"
                | "TIMER_COMPLETE"
                | "VARIABLE_CHANGED"
                | "HOTKEY"
                | "MIDI"
        ) {
            return Err("Choose a supported trigger event.".into());
        }
        for condition in &trigger.conditions {
            if !valid_variable_key(&condition.key)
                || !matches!(
                    condition.operator.as_str(),
                    "exists"
                        | "equals"
                        | "notEquals"
                        | "contains"
                        | "greaterThan"
                        | "atLeast"
                        | "lessThan"
                )
            {
                return Err("Choose a valid variable and condition for each trigger rule.".into());
            }
        }
        if trigger.event == "MIDI" && trigger.conditions.is_empty() {
            return Err(
                "Add at least one MIDI condition, such as a note number or channel, before saving."
                    .into(),
            );
        }
        let mut data = self
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if !data
            .actions
            .iter()
            .any(|action| action.id == trigger.action_id)
        {
            return Err("Choose an existing action for this trigger.".into());
        }
        if let Some(current) = data
            .triggers
            .iter_mut()
            .find(|current| current.id == trigger.id)
        {
            *current = trigger;
        } else {
            data.triggers.push(trigger);
        }
        drop(data);
        self.persist()
    }

    pub fn delete_trigger(&self, id: &str) -> Result<(), String> {
        self.data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?
            .triggers
            .retain(|trigger| trigger.id != id);
        self.persist()
    }

    pub fn dispatch(&self, app: &AppHandle, event: &str, payload: Value) -> Result<(), String> {
        dispatch_event(app, self, event, payload, 0)
    }

    pub fn run_action(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        let action = self
            .snapshot()?
            .actions
            .into_iter()
            .find(|action| action.id == id)
            .ok_or_else(|| "Action was not found.".to_string())?;
        let app = app.clone();
        let engine = self.clone();
        thread::spawn(move || execute_action(&app, &engine, action, 0));
        Ok(())
    }

    pub fn tick(&self, app: &AppHandle) {
        let now = now_ms();
        let mut changed = false;
        let mut ticks = Vec::new();
        let mut complete = Vec::new();
        if let Ok(mut data) = self.data.write() {
            for timer in data.timers.iter_mut().filter(|timer| timer.running) {
                let Some(anchor) = timer.anchor_ms else {
                    continue;
                };
                let previous = if timer.mode == "stopwatch" {
                    timer.elapsed_seconds
                } else {
                    timer.remaining_seconds
                };
                if timer.mode == "stopwatch" {
                    timer.elapsed_seconds = now.saturating_sub(anchor) / 1000;
                    if timer.elapsed_seconds != previous {
                        ticks.push(timer.clone());
                        changed = true;
                    }
                } else {
                    timer.remaining_seconds = anchor.saturating_sub(now).div_ceil(1000);
                    if timer.remaining_seconds != previous {
                        ticks.push(timer.clone());
                        changed = true;
                    }
                    if timer.remaining_seconds == 0 {
                        timer.running = false;
                        timer.anchor_ms = None;
                        complete.push(timer.clone());
                    }
                }
            }
        }
        if changed {
            let _ = self.persist();
            emit_state(app, self);
        }
        for timer in ticks {
            let _ = app.emit("functions:timer-tick", &timer);
            let _ = self.dispatch(app, "TIMER_TICK", json!({"variables":{"timer_id":timer.id,"timer_name":timer.name,"remaining_seconds":timer.remaining_seconds,"elapsed_seconds":timer.elapsed_seconds}}));
        }
        for timer in complete {
            let _ = app.emit("functions:timer-complete", &timer);
            let _ = self.persist();
            let _ = self.dispatch(app, "TIMER_COMPLETE", json!({"variables":{"timer_id":timer.id,"timer_name":timer.name,"remaining_seconds":0}}));
        }
    }
}

pub fn start_timer_worker(app: AppHandle, engine: Engine) {
    thread::Builder::new()
        .name("bibleshow-function-timers".into())
        .spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(100));
                engine.tick(&app);
            }
        })
        .ok();
}

pub fn emit_state(app: &AppHandle, engine: &Engine) {
    if let Ok(snapshot) = engine.snapshot() {
        let _ = app.emit("functions:state", snapshot);
    }
}

fn dispatch_event(
    app: &AppHandle,
    engine: &Engine,
    event: &str,
    payload: Value,
    depth: u8,
) -> Result<(), String> {
    if depth > 16 {
        return Ok(());
    }
    let mut variables_changed = false;
    let actions: Vec<FunctionAction> = {
        let mut data = engine
            .data
            .write()
            .map_err(|_| "Functions state is unavailable.".to_string())?;
        if let Some(values) = payload.get("variables") {
            let values = values
                .as_object()
                .ok_or_else(|| "Event variables must be an object.".to_string())?;
            for (key, value) in values {
                if !valid_variable_key(key)
                    || serde_json::to_vec(value).map_or(true, |encoded| encoded.len() > 16_384)
                {
                    return Err("Event variables need valid names and values under 16 KB.".into());
                }
                if data.variables.get(key) != Some(value) {
                    data.variables.insert(key.clone(), value.clone());
                    variables_changed = true;
                }
            }
        }
        let mut action_ids = std::collections::HashSet::new();
        data
            .triggers
            .iter()
            .filter(|trigger| {
                trigger.enabled
                    && (trigger.event == event
                        || (variables_changed
                            && event != "VARIABLE_CHANGED"
                            && trigger.event == "VARIABLE_CHANGED"))
                    && trigger
                        .conditions
                        .iter()
                        .all(|condition| condition_matches(condition, &data.variables))
            })
            .filter_map(|trigger| {
                if !action_ids.insert(trigger.action_id.clone()) {
                    return None;
                }
                data.actions
                    .iter()
                    .find(|action| action.id == trigger.action_id)
                    .cloned()
            })
            .collect()
    };
    if event == "VARIABLE_CHANGED" && !variables_changed {
        return Ok(());
    }
    if variables_changed {
        if !matches!(event, "SPEECH_TRANSCRIPT" | "TIMER_TICK") {
            let _ = engine.persist();
        }
        emit_state(app, engine);
    }
    let _ = app.emit("functions:event", json!({"event":event,"payload":payload}));
    for action in actions {
        let engine = engine.clone();
        let app = app.clone();
        thread::spawn(move || execute_action(&app, &engine, action, depth + 1));
    }
    Ok(())
}

fn execute_action(app: &AppHandle, engine: &Engine, action: FunctionAction, depth: u8) {
    if depth > 16 {
        return;
    }
    let _ = app.emit(
        "functions:action-started",
        json!({"id":action.id,"name":action.name}),
    );
    for step in action.steps {
        match step {
            ActionStep::Delay { milliseconds } => {
                thread::sleep(Duration::from_millis(milliseconds.min(120_000)))
            }
            ActionStep::SetVariable { key, value } => {
                let value = resolve_value(
                    value,
                    &engine
                        .snapshot()
                        .map(|state| state.variables)
                        .unwrap_or_default(),
                );
                let _ = dispatch_event(
                    app,
                    engine,
                    "VARIABLE_CHANGED",
                    json!({"variables":{(key):value}}),
                    depth + 1,
                );
            }
            ActionStep::StartTimer { timer_id } => {
                let _ = engine.set_timer_running(&timer_id, true, false);
                emit_state(app, engine);
            }
            ActionStep::PauseTimer { timer_id } => {
                let _ = engine.set_timer_running(&timer_id, false, false);
                emit_state(app, engine);
            }
            output_step => {
                let variables = engine
                    .snapshot()
                    .map(|state| state.variables)
                    .unwrap_or_default();
                let output_step = interpolate_step(output_step, &variables);
                let _ = app.emit(
                    "functions:action-step",
                    json!({"actionId":action.id,"step":output_step}),
                );
            }
        }
    }
    let _ = app.emit("functions:action-complete", json!({"id":action.id}));
}

fn interpolate_step(step: ActionStep, variables: &BTreeMap<String, Value>) -> ActionStep {
    match step {
        ActionStep::SendToLive { reference } => ActionStep::SendToLive {
            reference: interpolate(&reference, variables),
        },
        ActionStep::SendToPreview { reference } => ActionStep::SendToPreview {
            reference: interpolate(&reference, variables),
        },
        ActionStep::ClearOutput { target } => ActionStep::ClearOutput { target },
        other => other,
    }
}

fn resolve_value(value: Value, variables: &BTreeMap<String, Value>) -> Value {
    match value {
        Value::String(text) => Value::String(interpolate(&text, variables)),
        other => other,
    }
}

fn interpolate(text: &str, variables: &BTreeMap<String, Value>) -> String {
    variables
        .iter()
        .fold(text.to_string(), |value, (key, replacement)| {
            let replacement = replacement
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| replacement.to_string());
            value.replace(&format!("{{{{{key}}}}}"), &replacement)
        })
}

fn condition_matches(condition: &FunctionCondition, variables: &BTreeMap<String, Value>) -> bool {
    let current = variables.get(&condition.key);
    match condition.operator.as_str() {
        "exists" => current.is_some(),
        "equals" => current == Some(&condition.value),
        "notEquals" => current != Some(&condition.value),
        "contains" => current
            .and_then(Value::as_str)
            .zip(condition.value.as_str())
            .is_some_and(|(a, b)| a.contains(b)),
        "greaterThan" => current
            .and_then(Value::as_f64)
            .zip(condition.value.as_f64())
            .is_some_and(|(a, b)| a > b),
        "atLeast" => current
            .and_then(Value::as_f64)
            .zip(condition.value.as_f64())
            .is_some_and(|(a, b)| a >= b),
        "lessThan" => current
            .and_then(Value::as_f64)
            .zip(condition.value.as_f64())
            .is_some_and(|(a, b)| a < b),
        _ => false,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn valid_variable_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 80
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_builtin_variable(key: &str) -> bool {
    matches!(
        key,
        "last_detected_verse"
            | "confidence_score"
            | "is_live_mode"
            | "last_speech_transcript"
            | "speech_engine"
            | "last_hotkey"
            | "last_midi_event"
            | "midi_device"
            | "midi_status"
            | "midi_channel"
            | "midi_data1"
            | "midi_data2"
            | "timer_id"
            | "timer_name"
            | "remaining_seconds"
            | "elapsed_seconds"
    )
}
