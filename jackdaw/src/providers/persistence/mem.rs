//! A store in process memory, lost when the process ends. Several engines in one process can share it (it supports leases).
use crate::persistence::{
    Change, ClaimSummary, IndexedCount, IndexedRun, JournalRecord, Lease, PersistenceProvider,
    Result, RunKey, RunQuery, parked_forever,
};
use crate::workflow::{WorkflowCheckpoint, WorkflowEvent};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
/// A store in process memory.
pub struct InMemoryPersistence {
    events: Arc<Mutex<HashMap<String, Vec<WorkflowEvent>>>>,
    checkpoints: Arc<Mutex<HashMap<String, WorkflowCheckpoint>>>,
    journals: Arc<Mutex<HashMap<String, Vec<JournalRecord>>>>,
    leases: Arc<Mutex<HashMap<String, Lease>>>,
    offered: Arc<Mutex<HashMap<String, String>>>,
    messages: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    attempts: Arc<Mutex<Vec<crate::persistence::TaskAttempt>>>,
    changes: Arc<Mutex<Feed>>,
}

#[derive(Debug, Default)]
struct Feed {
    revision: u64,
    latest: HashMap<String, Change>,
    runs: HashMap<String, IndexedRun>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Default for InMemoryPersistence {
    fn default() -> Self {
        Self {
            events: Arc::new(Mutex::new(HashMap::new())),
            checkpoints: Arc::new(Mutex::new(HashMap::new())),
            journals: Arc::new(Mutex::new(HashMap::new())),
            leases: Arc::new(Mutex::new(HashMap::new())),
            offered: Arc::new(Mutex::new(HashMap::new())),
            messages: Arc::new(Mutex::new(Vec::new())),
            attempts: Arc::new(Mutex::new(Vec::new())),
            changes: Arc::new(Mutex::new(Feed::default())),
        }
    }
}

impl InMemoryPersistence {
    #[must_use]
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl PersistenceProvider for InMemoryPersistence {
    async fn save_event(&self, event: WorkflowEvent) -> Result<()> {
        let instance_id = event.instance_id().to_string();
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        events.entry(instance_id).or_default().push(event);

        Ok(())
    }

    async fn get_events(&self, instance_id: &str) -> Result<Vec<WorkflowEvent>> {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        Ok(events.get(instance_id).cloned().unwrap_or_default())
    }

    async fn save_checkpoint(&self, checkpoint: WorkflowCheckpoint) -> Result<()> {
        let instance_id = checkpoint.instance_id.clone();
        let mut checkpoints = self
            .checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        checkpoints.insert(instance_id, checkpoint);

        Ok(())
    }

    async fn get_checkpoint(&self, instance_id: &str) -> Result<Option<WorkflowCheckpoint>> {
        let checkpoints = self
            .checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        Ok(checkpoints.get(instance_id).cloned())
    }

    async fn append_journal(&self, instance_id: &str, records: Vec<JournalRecord>) -> Result<()> {
        lock(&self.journals)
            .entry(instance_id.to_string())
            .or_default()
            .extend(records);
        Ok(())
    }

    async fn load_journal(&self, instance_id: &str) -> Result<Vec<JournalRecord>> {
        Ok(lock(&self.journals)
            .get(instance_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn prune_journal(&self, instance_id: &str, before: u64) -> Result<()> {
        if let Some(records) = lock(&self.journals).get_mut(instance_id) {
            records.retain(|(position, _)| *position >= before);
        }
        Ok(())
    }

    async fn create_checkpoint(&self, checkpoint: WorkflowCheckpoint) -> Result<bool> {
        let mut checkpoints = lock(&self.checkpoints);
        if checkpoints.contains_key(&checkpoint.instance_id) {
            return Ok(false);
        }
        checkpoints.insert(checkpoint.instance_id.clone(), checkpoint);
        Ok(true)
    }

    async fn list_instances(&self) -> Result<Option<Vec<String>>> {
        Ok(Some(lock(&self.checkpoints).keys().cloned().collect()))
    }

    async fn delete_instance(&self, instance_id: &str) -> Result<()> {
        lock(&self.checkpoints).remove(instance_id);
        lock(&self.events).remove(instance_id);
        lock(&self.journals).remove(instance_id);
        lock(&self.leases).remove(instance_id);
        lock(&self.offered).remove(instance_id);
        lock(&self.messages).retain(|(id, _)| id != instance_id);
        let mut feed = lock(&self.changes);
        feed.runs.remove(instance_id);
        let revision = feed.revision.saturating_add(1);
        if let Some(change) = feed.latest.get_mut(instance_id)
            && !change.deleted
        {
            change.deleted = true;
            change.revision = revision;
            feed.revision = revision;
        }
        Ok(())
    }

    async fn record_change(&self, instance_id: &str, run: &IndexedRun) -> Result<()> {
        let mut feed = lock(&self.changes);
        let started_at = feed
            .runs
            .get(instance_id)
            .map_or(run.started_at, |known| known.started_at);
        feed.runs.insert(
            instance_id.to_string(),
            IndexedRun {
                started_at,
                ..run.clone()
            },
        );
        feed.revision = feed.revision.saturating_add(1);
        let revision = feed.revision;
        let change = feed
            .latest
            .entry(instance_id.to_string())
            .or_insert_with(|| Change {
                instance_id: instance_id.to_string(),
                revision,
                created: revision,
                deleted: false,
            });
        if change.deleted {
            change.created = revision;
        }
        change.revision = revision;
        change.deleted = false;
        Ok(())
    }

    async fn list_changes(&self, since: u64, limit: usize) -> Result<Option<Vec<Change>>> {
        let mut changes: Vec<Change> = lock(&self.changes)
            .latest
            .values()
            .filter(|change| change.revision > since)
            .cloned()
            .collect();
        changes.sort_by_key(|change| change.revision);
        changes.truncate(limit);
        Ok(Some(changes))
    }

    async fn query_runs(&self, query: &RunQuery) -> Result<Option<Vec<RunKey>>> {
        let mut found: Vec<RunKey> = lock(&self.changes)
            .runs
            .iter()
            .filter(|(id, run)| query.matches(id, run))
            .map(|(id, run)| RunKey {
                instance_id: id.clone(),
                started_at: run.started_at,
            })
            .collect();
        found.sort_by(|a, b| query.compare(a, b));
        found.truncate(query.limit.unwrap_or(usize::MAX));
        Ok(Some(found))
    }

    async fn count_runs(&self, query: &RunQuery) -> Result<Option<Vec<IndexedCount>>> {
        let query = RunQuery {
            after: None,
            ..query.clone()
        };
        let mut counts: BTreeMap<(String, String, String, String), u64> = BTreeMap::new();
        for (id, run) in &lock(&self.changes).runs {
            if query.matches(id, run) {
                let group = (
                    run.namespace.clone(),
                    run.name.clone(),
                    run.version.clone(),
                    run.status.clone(),
                );
                let count = counts.entry(group).or_default();
                *count = count.saturating_add(1);
            }
        }
        Ok(Some(
            counts
                .into_iter()
                .map(|((namespace, name, version, status), count)| IndexedCount {
                    namespace,
                    name,
                    version,
                    status,
                    count,
                })
                .collect(),
        ))
    }

    async fn current_revision(&self) -> Result<Option<u64>> {
        Ok(Some(lock(&self.changes).revision))
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn acquire_lease(
        &self,
        instance_id: &str,
        owner: &str,
        now: chrono::DateTime<chrono::Utc>,
        until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Lease> {
        let mut leases = lock(&self.leases);
        let lease = leases
            .entry(instance_id.to_string())
            .or_insert_with(|| Lease {
                owner: owner.to_string(),
                expires_at: until,
            });
        if lease.owner == owner || lease.expires_at <= now {
            *lease = Lease {
                owner: owner.to_string(),
                expires_at: until,
            };
        }
        Ok(lease.clone())
    }

    async fn release_lease(&self, instance_id: &str, owner: &str) -> Result<()> {
        let mut leases = lock(&self.leases);
        if leases
            .get(instance_id)
            .is_some_and(|lease| lease.owner == owner)
        {
            leases.remove(instance_id);
            lock(&self.offered).remove(instance_id);
        }
        Ok(())
    }

    async fn offer(&self, instance_id: &str, workflow: &str) -> Result<()> {
        lock(&self.leases)
            .entry(instance_id.to_string())
            .or_insert_with(|| Lease {
                owner: String::new(),
                expires_at: chrono::DateTime::UNIX_EPOCH,
            });
        lock(&self.offered).insert(instance_id.to_string(), workflow.to_string());
        Ok(())
    }

    async fn yield_lease(&self, instance_id: &str, owner: &str) -> Result<()> {
        if let Some(lease) = lock(&self.leases)
            .get_mut(instance_id)
            .filter(|lease| lease.owner == owner)
        {
            *lease = Lease {
                owner: String::new(),
                expires_at: chrono::DateTime::UNIX_EPOCH,
            };
        }
        Ok(())
    }

    fn supports_task_attempts(&self) -> bool {
        true
    }

    async fn enqueue_task_attempt(&self, attempt: &crate::persistence::TaskAttempt) -> Result<()> {
        let mut attempts = lock(&self.attempts);
        if !attempts.iter().any(|a| a.id == attempt.id) {
            attempts.push(attempt.clone());
        }
        Ok(())
    }

    async fn get_task_attempt(&self, id: &str) -> Result<Option<crate::persistence::TaskAttempt>> {
        Ok(lock(&self.attempts).iter().find(|a| a.id == id).cloned())
    }

    async fn finish_task_attempt(&self, id: &str, reply: &serde_json::Value) -> Result<bool> {
        let mut attempts = lock(&self.attempts);
        Ok(attempts
            .iter_mut()
            .find(|a| a.id == id && a.reply.is_none())
            .map(|a| a.reply = Some(reply.clone()))
            .is_some())
    }

    async fn list_task_attempts(&self) -> Result<Vec<crate::persistence::TaskAttempt>> {
        let mut attempts = lock(&self.attempts).clone();
        attempts.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(attempts)
    }

    async fn remove_task_attempt(&self, id: &str) -> Result<()> {
        lock(&self.attempts).retain(|a| a.id != id);
        Ok(())
    }

    fn supports_parking(&self) -> bool {
        true
    }

    async fn park(
        &self,
        instance_id: &str,
        owner: &str,
        wake_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        if let Some(lease) = lock(&self.leases)
            .get_mut(instance_id)
            .filter(|lease| lease.owner == owner)
        {
            // A message that is already waiting for the instance wakes it: nobody would read it before the wake time.
            let waiting = lock(&self.messages).iter().any(|(id, _)| id == instance_id);
            *lease = Lease {
                owner: String::new(),
                expires_at: if waiting {
                    chrono::DateTime::UNIX_EPOCH
                } else {
                    wake_at.unwrap_or_else(parked_forever)
                },
            };
        }
        Ok(())
    }

    async fn claim_summary(
        &self,
        workflows: &[String],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<Vec<ClaimSummary>>> {
        let leases = lock(&self.leases);
        let mut by_workflow: BTreeMap<String, ClaimSummary> = BTreeMap::new();
        for (id, workflow) in lock(&self.offered).iter() {
            if !workflows.contains(workflow) {
                continue;
            }
            let tally = by_workflow
                .entry(workflow.clone())
                .or_insert_with(|| ClaimSummary {
                    workflow: workflow.clone(),
                    ready: 0,
                    held: 0,
                    parked: 0,
                    next_wake: None,
                });
            match leases.get(id) {
                Some(lease) if lease.expires_at > now && lease.owner.is_empty() => {
                    tally.parked = tally.parked.saturating_add(1);
                    if lease.expires_at < parked_forever() {
                        tally.next_wake = Some(
                            tally
                                .next_wake
                                .map_or(lease.expires_at, |first| first.min(lease.expires_at)),
                        );
                    }
                }
                Some(lease) if lease.expires_at > now => {
                    tally.held = tally.held.saturating_add(1);
                }
                _ => tally.ready = tally.ready.saturating_add(1),
            }
        }
        Ok(Some(by_workflow.into_values().collect()))
    }

    async fn list_claimable(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        workflows: &[String],
        limit: usize,
    ) -> Result<Option<Vec<String>>> {
        let leases = lock(&self.leases);
        let mut ids: Vec<String> = lock(&self.offered)
            .iter()
            .filter(|(id, workflow)| {
                workflows.contains(workflow)
                    && leases.get(*id).is_none_or(|lease| lease.expires_at <= now)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids.truncate(limit);
        Ok(Some(ids))
    }

    async fn post_message(&self, instance_id: &str, message: serde_json::Value) -> Result<()> {
        // The message first, then the wake: a park that sees no message has then not happened yet, and the wake that
        // follows finds the instance parked.
        lock(&self.messages).push((instance_id.to_string(), message));
        // A parked instance (no owner, a wake time ahead) is claimable now.
        if let Some(lease) = lock(&self.leases)
            .get_mut(instance_id)
            .filter(|lease| lease.owner.is_empty())
        {
            lease.expires_at = chrono::DateTime::UNIX_EPOCH;
        }
        Ok(())
    }

    async fn take_messages(&self, owner: &str) -> Result<Vec<(String, serde_json::Value)>> {
        let leases = lock(&self.leases);
        let mut messages = lock(&self.messages);
        let (mine, others): (Vec<_>, Vec<_>) = messages
            .drain(..)
            .partition(|(id, _)| leases.get(id).is_some_and(|lease| lease.owner == owner));
        *messages = others;
        Ok(mine)
    }
}
