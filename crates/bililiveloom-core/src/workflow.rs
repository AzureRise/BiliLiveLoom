//! Read-only types for archived workflow snapshots. No planner or executor.

use crate::models::TaskSpec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Workflow {
    pub steps: Vec<WorkflowStep>,
    #[serde(default)]
    pub minimum_mib: u32,
    #[serde(default)]
    pub cleanup: WorkflowCleanup,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkflowCleanup {
    pub small_files: bool,
    pub remux_source: bool,
    pub video_source: bool,
    pub danmaku_source: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CleanupState {
    Pending,
    Moving,
    Recovered { path: String },
    Kept { reason: String },
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub id: String,
    pub name: String,
    pub action: WorkflowAction,
    #[serde(default)]
    pub after: Vec<String>,
    pub input: WorkflowInput,
    #[serde(default)]
    pub synchronizer_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowAction {
    Task { spec: TaskSpec },
    Notify { title: String, body: String, external: bool, on_failure: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    Dispatching { origin: String },
    Queued { task_id: String },
    Complete { outputs: Vec<String>, #[serde(default)] task_id: Option<String> },
    Failed { reason: String, #[serde(default)] blocked: bool, #[serde(default)] task_id: Option<String> },
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowInput {
    Configured,
    EventFile,
    Output { step: String, index: Option<usize> },
}
