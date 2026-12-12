use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionsSnapshot {
    #[serde(default)]
    pub variables: BTreeMap<String, Value>,
    #[serde(default)]
    pub timers: Vec<FunctionTimer>,
    #[serde(default)]
    pub actions: Vec<FunctionAction>,
    #[serde(default)]
    pub triggers: Vec<FunctionTrigger>,
}

impl Default for FunctionsSnapshot {
    fn default() -> Self {
        Self {
            variables: BTreeMap::from([
                ("last_detected_verse".into(), json!("")),
                ("confidence_score".into(), json!(0.0)),
                ("is_live_mode".into(), json!(false)),
                ("last_speech_transcript".into(), json!("")),
                ("speech_engine".into(), json!("")),
                ("last_hotkey".into(), json!("")),
                ("last_midi_event".into(), json!("")),
                ("midi_device".into(), json!("")),
                ("midi_status".into(), json!(0)),
                ("midi_channel".into(), json!(1)),
                ("midi_data1".into(), json!(0)),
                ("midi_data2".into(), json!(0)),
                ("timer_id".into(), json!("")),
                ("timer_name".into(), json!("")),
                ("remaining_seconds".into(), json!(0)),
                ("elapsed_seconds".into(), json!(0)),
            ]),
            timers: Vec::new(),
            actions: Vec::new(),
            triggers: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionTimer {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub duration_seconds: u64,
    pub remaining_seconds: u64,
    pub elapsed_seconds: u64,
    pub running: bool,
    pub anchor_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionAction {
    pub id: String,
    pub name: String,
    pub steps: Vec<ActionStep>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ActionStep {
    SendToLive { reference: String },
    SendToPreview { reference: String },
    ClearOutput { target: String },
    StartTimer { timer_id: String },
    PauseTimer { timer_id: String },
    SetVariable { key: String, value: Value },
    Delay { milliseconds: u64 },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionCondition {
    pub key: String,
    pub operator: String,
    pub value: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionTrigger {
    pub id: String,
    pub name: String,
    pub event: String,
    pub conditions: Vec<FunctionCondition>,
    pub action_id: String,
    pub enabled: bool,
}
