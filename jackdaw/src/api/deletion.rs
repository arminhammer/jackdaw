//! What a run carries besides its journal for a control plane: labels and annotations, and a request to delete it.
//!
//! Deleting a run that has not ended cancels it first. The request is a record of its own, because the engine that
//! runs the instance owns its journal. The one who asks writes the request and then reads the run; the engine that
//! ends the run writes the end and then reads the request. So at least one of them sees both, and removes the run.

use super::error::Error;
use super::runtime::Shared;
use crate::workflow::WorkflowCheckpoint;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// The prefix of the records that ask for a run to be deleted.
const PREFIX: &str = "__jackdaw_delete__/";

/// Labels and annotations on a run. The engine stores them and gives them back; it does not read them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMetadata {
    /// Short key-value pairs to find runs by.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Anything else a client keeps with the run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

impl RunMetadata {
    pub(crate) fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.annotations.is_empty()
    }
}

/// What came of asking for a run to be deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deletion {
    /// It is gone.
    Deleted,
    /// It had not ended: it is being cancelled, and is removed when it has.
    Pending,
}

/// A stored request to delete a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Request {
    /// When the run it is for was created: a request does not outlive its run into another with the same id.
    created_at: Option<DateTime<Utc>>,
    pub requested_at: DateTime<Utc>,
}

impl Request {
    /// When deletion was asked for, if this request is for the run created at `created_at`.
    pub(crate) fn applies_to(&self, created_at: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        (self.created_at == created_at).then_some(self.requested_at)
    }
}

impl Shared {
    async fn request_of(&self, id: &str) -> Result<Option<Request>, Error> {
        Ok(self
            .persistence
            .get_checkpoint(&format!("{PREFIX}{id}"))
            .await?
            .and_then(|checkpoint| serde_json::from_value(checkpoint.data).ok()))
    }

    /// When deletion of the run `id` created at `created_at` was asked for, if it was.
    pub(crate) async fn deletion_requested(
        &self,
        id: &str,
        created_at: Option<DateTime<Utc>>,
    ) -> Result<Option<DateTime<Utc>>, Error> {
        Ok(self
            .request_of(id)
            .await?
            .and_then(|request| request.applies_to(created_at)))
    }

    /// Every pending request, by run id.
    pub(crate) async fn deletion_requests(&self) -> Result<HashMap<String, Request>, Error> {
        let mut found = HashMap::new();
        for record in self.indexed().await? {
            if let Some(id) = record.strip_prefix(PREFIX)
                && let Some(request) = self.request_of(id).await?
            {
                found.insert(id.to_string(), request);
            }
        }
        Ok(found)
    }

    /// Writes the request, keeping the time of an earlier one for the same run.
    pub(crate) async fn save_deletion_request(
        &self,
        id: &str,
        created_at: Option<DateTime<Utc>>,
    ) -> Result<(), Error> {
        if self.deletion_requested(id, created_at).await?.is_some() {
            return Ok(());
        }
        let record = format!("{PREFIX}{id}");
        let request = Request {
            created_at,
            requested_at: self.clock.now(),
        };
        self.persistence
            .save_checkpoint(WorkflowCheckpoint {
                instance_id: record.clone(),
                current_task: String::new(),
                data: serde_json::to_value(request).map_err(|e| {
                    Error::Engine(format!("a deletion request could not be serialized: {e}"))
                })?,
                timestamp: Utc::now(),
            })
            .await?;
        if self.persistence.list_instances().await?.is_none() {
            self.add_to_index(&record).await?;
        }
        Ok(())
    }

    /// Removes the run and any request to delete it.
    pub(crate) async fn remove_run(&self, id: &str) -> Result<(), Error> {
        self.persistence.delete_instance(id).await?;
        let record = format!("{PREFIX}{id}");
        if self.persistence.get_checkpoint(&record).await?.is_some() {
            self.persistence.delete_instance(&record).await?;
        }
        Ok(())
    }

    /// Removes the run `id`, which has ended, if its deletion was asked for. Returns whether nothing is left to do:
    /// after `false` the run's lease is kept, so that another claim tries again.
    pub(crate) async fn finish_deletion(
        &self,
        id: &str,
        created_at: Option<DateTime<Utc>>,
    ) -> bool {
        let done = async {
            if self.deletion_requested(id, created_at).await?.is_some() {
                self.remove_run(id).await?;
            }
            Ok::<_, Error>(())
        }
        .await;
        if let Err(error) = &done {
            tracing::warn!(instance.id = %id, %error, "an ended run could not be deleted");
        }
        done.is_ok()
    }
}
