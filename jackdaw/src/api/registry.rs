//! What the workers on a store can run. Each serving engine writes a record of its workflows (their input and signal
//! schemas) to the store and renews it; a control plane reads the live ones.
use super::error::Error;
use super::runtime::{Registry, Shared};
use super::workflow::{SignalHandler, UpdateHandler, WorkflowDef, WorkflowId};
use crate::workflow::WorkflowCheckpoint;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// How often a serving engine renews its record.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(10);
/// How long a record counts as live without a renewal.
pub(crate) const LIVE_FOR: Duration = Duration::from_secs(30);

const PREFIX: &str = "__jackdaw_worker__/";

fn record_id(engine_id: &str) -> String {
    format!("{PREFIX}{engine_id}")
}

/// A signal or an update: its name and the JSON Schema of its argument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandlerDescription {
    /// The handler's name.
    pub name: String,
    /// The JSON Schema of its argument.
    pub schema: Value,
}

/// A workflow as a worker registers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDescription {
    /// Its identity.
    pub id: WorkflowId,
    /// The JSON Schema of its input.
    pub input_schema: Value,
    /// Its signals.
    pub signals: Vec<HandlerDescription>,
    /// Its updates.
    pub updates: Vec<HandlerDescription>,
}

impl WorkflowDescription {
    pub(crate) fn of<W: WorkflowDef>() -> Self {
        fn signal<W>(handler: SignalHandler<W>) -> HandlerDescription {
            HandlerDescription {
                name: handler.name().to_string(),
                schema: handler.schema().clone(),
            }
        }
        fn update<W>(handler: UpdateHandler<W>) -> HandlerDescription {
            HandlerDescription {
                name: handler.name().to_string(),
                schema: handler.schema().clone(),
            }
        }
        Self {
            id: WorkflowId::of::<W>(),
            input_schema: W::input_schema(),
            signals: W::signals().into_iter().map(signal).collect(),
            updates: W::updates().into_iter().map(update).collect(),
        }
    }
}

/// A serving engine and the workflows it registers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfo {
    /// The engine's id.
    pub engine_id: String,
    /// The workflows it can run.
    pub workflows: Vec<WorkflowDescription>,
    /// When it last renewed its record.
    pub heartbeat_at: DateTime<Utc>,
}

/// A workflow some live worker registers, with how many do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowCatalogEntry {
    /// The workflow, as one of the workers describes it.
    #[serde(flatten)]
    pub description: WorkflowDescription,
    /// How many live workers register it.
    pub workers: usize,
}

impl Registry {
    pub(crate) fn describe(&self) -> Vec<WorkflowDescription> {
        let mut all: Vec<WorkflowDescription> = self
            .workflows
            .values()
            .map(|entry| entry.description.clone())
            .collect();
        all.sort_by_key(|description| description.id.key());
        all
    }
}

impl Shared {
    /// Writes (or renews) this engine's record. Does nothing for an engine with no workflows.
    pub(crate) async fn register_worker(&self, engine_id: &str) -> Result<(), Error> {
        let workflows = self.registry.describe();
        if workflows.is_empty() {
            return Ok(());
        }
        let now = self.clock.now();
        let info = WorkerInfo {
            engine_id: engine_id.to_string(),
            workflows,
            heartbeat_at: now,
        };
        let id = record_id(engine_id);
        self.persistence
            .save_checkpoint(WorkflowCheckpoint {
                instance_id: id.clone(),
                current_task: String::new(),
                data: json!({ "worker": info }),
                timestamp: now,
            })
            .await?;
        if self.persistence.list_instances().await?.is_none() {
            self.add_to_index(&id).await?;
        }
        Ok(())
    }

    /// Removes this engine's record, so that the control plane stops counting it at once.
    pub(crate) async fn deregister_worker(&self, engine_id: &str) {
        if let Err(error) = self
            .persistence
            .delete_instance(&record_id(engine_id))
            .await
        {
            tracing::warn!(%error, "the worker record could not be removed");
        }
    }

    /// The workers whose record was renewed within [`LIVE_FOR`], by engine id.
    pub(crate) async fn live_workers(&self) -> Result<Vec<WorkerInfo>, Error> {
        let now = self.clock.now();
        let mut workers = Vec::new();
        for id in self.indexed().await? {
            if !id.starts_with(PREFIX) {
                continue;
            }
            let Some(checkpoint) = self.persistence.get_checkpoint(&id).await? else {
                continue;
            };
            let Some(info) = checkpoint
                .data
                .get("worker")
                .and_then(|value| serde_json::from_value::<WorkerInfo>(value.clone()).ok())
            else {
                continue;
            };
            let age = now
                .signed_duration_since(info.heartbeat_at)
                .to_std()
                .unwrap_or_default();
            if age <= LIVE_FOR {
                workers.push(info);
            }
        }
        workers.sort_by(|a, b| a.engine_id.cmp(&b.engine_id));
        Ok(workers)
    }
}

/// The workflows the live `workers` register, one entry per workflow.
pub(crate) fn catalog(workers: &[WorkerInfo]) -> Vec<WorkflowCatalogEntry> {
    let mut by_key: BTreeMap<String, WorkflowCatalogEntry> = BTreeMap::new();
    for worker in workers {
        for description in &worker.workflows {
            by_key
                .entry(description.id.key())
                .and_modify(|entry| entry.workers = entry.workers.saturating_add(1))
                .or_insert_with(|| WorkflowCatalogEntry {
                    description: description.clone(),
                    workers: 1,
                });
        }
    }
    by_key.into_values().collect()
}
