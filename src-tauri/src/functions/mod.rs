mod engine;
pub mod models;

pub use engine::{Engine, start_timer_worker};
use models::{FunctionAction, FunctionTimer, FunctionTrigger};
use serde_json::Value;
use tauri::{AppHandle, State};

#[tauri::command]
pub fn get_functions_state(state: State<'_, Engine>) -> Result<models::FunctionsSnapshot, String> {
    state.snapshot()
}

#[tauri::command]
pub fn save_function_variable(
    app: AppHandle,
    state: State<'_, Engine>,
    key: String,
    value: Value,
) -> Result<(), String> {
    state.dispatch(
        &app,
        "VARIABLE_CHANGED",
        serde_json::json!({"variables":{(key):value}}),
    )
}

#[tauri::command]
pub fn delete_function_variable(
    app: AppHandle,
    state: State<'_, Engine>,
    key: String,
) -> Result<(), String> {
    state.delete_variable(&key)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn save_function_timer(
    app: AppHandle,
    state: State<'_, Engine>,
    timer: FunctionTimer,
) -> Result<(), String> {
    state.save_timer(timer)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn delete_function_timer(
    app: AppHandle,
    state: State<'_, Engine>,
    id: String,
) -> Result<(), String> {
    state.delete_timer(&id)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn set_function_timer_state(
    app: AppHandle,
    state: State<'_, Engine>,
    id: String,
    running: bool,
    reset: bool,
) -> Result<(), String> {
    state.set_timer_running(&id, running, reset)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn save_function_action(
    app: AppHandle,
    state: State<'_, Engine>,
    action: FunctionAction,
) -> Result<(), String> {
    state.save_action(action)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn delete_function_action(
    app: AppHandle,
    state: State<'_, Engine>,
    id: String,
) -> Result<(), String> {
    state.delete_action(&id)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn save_function_trigger(
    app: AppHandle,
    state: State<'_, Engine>,
    trigger: FunctionTrigger,
) -> Result<(), String> {
    state.save_trigger(trigger)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn delete_function_trigger(
    app: AppHandle,
    state: State<'_, Engine>,
    id: String,
) -> Result<(), String> {
    state.delete_trigger(&id)?;
    engine::emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn run_function_action(
    app: AppHandle,
    state: State<'_, Engine>,
    id: String,
) -> Result<(), String> {
    state.run_action(&app, &id)
}

#[tauri::command]
pub fn dispatch_function_event(
    app: AppHandle,
    state: State<'_, Engine>,
    event_name: String,
    payload: Value,
) -> Result<(), String> {
    if !matches!(
        event_name.as_str(),
        "SCRIPTURE_DETECTED"
            | "SPEECH_TRANSCRIPT"
            | "TIMER_TICK"
            | "TIMER_COMPLETE"
            | "VARIABLE_CHANGED"
            | "HOTKEY"
            | "MIDI"
    ) {
        return Err("Choose a supported Functions event.".into());
    }
    state.dispatch(&app, &event_name, payload)
}
