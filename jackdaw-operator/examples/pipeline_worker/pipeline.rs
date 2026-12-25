//! A workflow with two forks and a join, to see a pool of workers do more than one step.
//!
//! ```text
//!                 ┌─ fetch_reference ────────────────────────┐
//!   plan ── fork ─┤                                          ├─ merge ── fork ─┬─ render_report ─┐
//!                 └─ process_shard × N, `parallelism` at once ┘                 └─ index_results ─┴─ publish
//! ```
//!
//! `plan` checks the request and cuts the documents into shards. The first fork runs the reference lookup next to
//! the shards, which a [`for_each`](jackdaw::api::WorkflowContext::for_each) spreads over `parallelism` at a time. The
//! results are merged, and the second fork renders the report while the results are indexed. `publish` needs both.
//!
//! The shards are a fan-out, so each one is read outside the worker: in a `WorkTask` and a Pod of its own in a cluster
//! (`kubectl get worktasks -w`), in a child process elsewhere (see `Engine::run_task_if_requested`). The other steps stay
//! in the worker.
//!
//! Every step is a durable task: its result is journaled, so a worker that is stopped half way (a rolling update, or a
//! pool that scales down) leaves the run to another worker, which continues after the last step that finished.
//! `document_ms` says how long one document takes, which sets how long the whole run does: the defaults take about ten
//! seconds, enough to watch the stages in `kubectl get workflowruns -w` or in the UI.
use jackdaw::prelude::*;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const fn default_shard_size() -> u32 {
    10
}
const fn default_parallelism() -> u32 {
    3
}
const fn default_document_ms() -> u32 {
    250
}

/// What to process, and how.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "jackdaw::schemars")]
pub struct Request {
    /// How many documents to process (1 to 5000).
    pub documents: u32,
    /// How many documents make one shard.
    #[serde(default = "default_shard_size")]
    pub shard_size: u32,
    /// How many shards are processed at once (1 to 32).
    #[serde(default = "default_parallelism")]
    pub parallelism: u32,
    /// How long one document takes, in milliseconds. The reference lookup takes six times as long.
    #[serde(default = "default_document_ms")]
    pub document_ms: u32,
}

/// A slice of the documents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shard {
    pub index: u32,
    pub first: u32,
    pub count: u32,
    pub document_ms: u32,
}

/// What one shard came to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShardResult {
    pub index: u32,
    pub documents: u32,
    pub words: u64,
    pub checksum: u64,
}

/// The data every shard is read against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reference {
    pub dictionary: String,
    pub entries: u32,
}

/// The shards and the reference, ready to merge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeInput {
    pub reference: Reference,
    pub results: Vec<ShardResult>,
    pub document_ms: u32,
}

/// All shards, merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub shards: u32,
    pub documents: u32,
    pub words: u64,
    pub checksum: u64,
    pub dictionary: String,
    pub document_ms: u32,
}

/// The rendered report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub title: String,
    pub lines: Vec<String>,
}

/// What the index took.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Indexed {
    pub entries: u64,
}

/// The report and the index, ready to publish.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishInput {
    pub report: Report,
    pub indexed: Indexed,
    pub document_ms: u32,
}

/// What the run produces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "jackdaw::schemars")]
pub struct Outcome {
    pub shards: u32,
    pub documents: u32,
    pub words: u64,
    pub checksum: u64,
    pub indexed: u64,
    pub report_url: String,
}

/// The words in a document: a fixed function of its number, so that a run has an answer to check.
#[must_use]
pub fn words_in(document: u32) -> u64 {
    100 + u64::from(document.wrapping_mul(37) % 400)
}

async fn work(milliseconds: u64) {
    tokio::time::sleep(Duration::from_millis(milliseconds)).await;
}

/// Checks the request and cuts the documents into shards.
#[task]
pub async fn plan(request: Request) -> Result<Vec<Shard>, TaskError> {
    if !(1..=5000).contains(&request.documents) {
        return Err(TaskError::non_retryable(
            "documents must be between 1 and 5000",
        ));
    }
    if request.shard_size == 0 || !(1..=32).contains(&request.parallelism) {
        return Err(TaskError::non_retryable(
            "shard_size must be at least 1 and parallelism between 1 and 32",
        ));
    }
    if request.document_ms > 5000 {
        return Err(TaskError::non_retryable("document_ms must be at most 5000"));
    }
    let mut shards = Vec::new();
    let mut first = 0_u32;
    while first < request.documents {
        let count = request
            .shard_size
            .min(request.documents.saturating_sub(first));
        shards.push(Shard {
            index: u32::try_from(shards.len()).map_err(TaskError::non_retryable)?,
            first,
            count,
            document_ms: request.document_ms,
        });
        first = first.saturating_add(count);
    }
    Ok(shards)
}

/// Looks up the data that the shards are read against.
#[task]
pub async fn fetch_reference(document_ms: u32) -> Result<Reference, TaskError> {
    work(u64::from(document_ms) * 6).await;
    Ok(Reference {
        dictionary: "en-v3".to_string(),
        entries: 48_000,
    })
}

/// Reads one shard.
#[task]
pub async fn process_shard(shard: Shard) -> Result<ShardResult, TaskError> {
    work(u64::from(shard.document_ms) * u64::from(shard.count)).await;
    let mut words = 0_u64;
    let mut checksum = 0_u64;
    for document in shard.first..shard.first.saturating_add(shard.count) {
        let in_document = words_in(document);
        words = words.saturating_add(in_document);
        checksum = checksum.wrapping_mul(31).wrapping_add(in_document);
    }
    Ok(ShardResult {
        index: shard.index,
        documents: shard.count,
        words,
        checksum,
    })
}

/// Joins the shards, in the order of their numbers.
#[task]
pub async fn merge(input: MergeInput) -> Result<Summary, TaskError> {
    let mut results = input.results;
    results.sort_by_key(|result| result.index);
    let mut summary = Summary {
        shards: u32::try_from(results.len()).map_err(TaskError::non_retryable)?,
        documents: 0,
        words: 0,
        checksum: 0,
        dictionary: input.reference.dictionary,
        document_ms: input.document_ms,
    };
    for result in &results {
        summary.documents = summary.documents.saturating_add(result.documents);
        summary.words = summary.words.saturating_add(result.words);
        summary.checksum = summary
            .checksum
            .wrapping_mul(31)
            .wrapping_add(result.checksum);
    }
    Ok(summary)
}

/// Writes the report.
#[task]
pub async fn render_report(summary: Summary) -> Result<Report, TaskError> {
    work(u64::from(summary.document_ms) * 2).await;
    Ok(Report {
        title: format!("{} documents", summary.documents),
        lines: vec![
            format!(
                "{} shards, read against {}",
                summary.shards, summary.dictionary
            ),
            format!("{} words", summary.words),
            format!("checksum {:016x}", summary.checksum),
        ],
    })
}

/// Indexes the results.
#[task]
pub async fn index_results(summary: Summary) -> Result<Indexed, TaskError> {
    work(u64::from(summary.document_ms) * 2).await;
    Ok(Indexed {
        entries: summary.words,
    })
}

/// Publishes the report, once the index is there.
#[task]
pub async fn publish(input: PublishInput) -> Result<String, TaskError> {
    work(u64::from(input.document_ms)).await;
    let slug: String = input
        .report
        .title
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Ok(format!(
        "https://reports.example.com/{slug}/{}",
        input.indexed.entries
    ))
}

/// Reads documents in shards, merges them and publishes a report of them.
#[workflow(namespace = "analytics", name = "pipeline", version = "1")]
pub struct Pipeline {
    stage: String,
}

#[workflow_methods]
impl Pipeline {
    #[init]
    fn new(_ctx: &WorkflowContextView) -> Self {
        Self {
            stage: "starting".to_string(),
        }
    }

    #[run]
    pub async fn run(ctx: &mut WorkflowContext<Self>, request: Request) -> WorkflowResult<Outcome> {
        ctx.state_mut(|state| state.stage = "planning".to_string());
        let shards = ctx.call(Plan, &request).await?;

        ctx.state_mut(|state| {
            state.stage = format!("reading {} shards, and the reference", shards.len());
        });
        let parallelism = usize::try_from(request.parallelism).unwrap_or(1);
        let (reference, results) = futures::try_join!(
            ctx.call(FetchReference, request.document_ms),
            ctx.for_each(&shards, ProcessShard).concurrency(parallelism),
        )?;

        ctx.state_mut(|state| state.stage = "merging".to_string());
        let summary = ctx
            .call(
                Merge,
                &MergeInput {
                    reference,
                    results,
                    document_ms: request.document_ms,
                },
            )
            .await?;

        ctx.state_mut(|state| state.stage = "rendering the report, and indexing".to_string());
        let (report, indexed) = futures::try_join!(
            ctx.call(RenderReport, &summary),
            ctx.call(IndexResults, &summary),
        )?;

        ctx.state_mut(|state| state.stage = "publishing".to_string());
        let report_url = ctx
            .call(
                Publish,
                &PublishInput {
                    report,
                    indexed: indexed.clone(),
                    document_ms: request.document_ms,
                },
            )
            .await?;

        ctx.state_mut(|state| state.stage = "done".to_string());
        Ok(Outcome {
            shards: summary.shards,
            documents: summary.documents,
            words: summary.words,
            checksum: summary.checksum,
            indexed: indexed.entries,
            report_url,
        })
    }

    /// Where the run is.
    #[query]
    pub fn stage(&self, _ctx: &WorkflowContextView) -> String {
        self.stage.clone()
    }
}
