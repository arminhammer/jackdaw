//! The `pipeline_worker` example's workflow, run in memory with small times.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../examples/pipeline_worker/pipeline.rs"]
mod pipeline;

use jackdaw::prelude::*;
use pipeline::{Pipeline, Request, words_in};
use std::time::{Duration, Instant};

fn engine() -> Engine {
    Engine::builder()
        .task(pipeline::Plan)
        .task(pipeline::FetchReference)
        .task(pipeline::ProcessShard)
        .task(pipeline::Merge)
        .task(pipeline::RenderReport)
        .task(pipeline::IndexResults)
        .task(pipeline::Publish)
        .workflow::<Pipeline>()
        .build()
        .unwrap()
}

fn request(documents: u32, shard_size: u32, parallelism: u32, document_ms: u32) -> Request {
    Request {
        documents,
        shard_size,
        parallelism,
        document_ms,
    }
}

#[tokio::test]
async fn every_document_is_read_once_and_the_answer_does_not_depend_on_the_shards() {
    let engine = engine();
    let by_five = engine
        .execute(Pipeline::run, request(23, 5, 3, 1))
        .await
        .unwrap()
        .await
        .unwrap();
    let by_seven = engine
        .execute(Pipeline::run, request(23, 7, 1, 1))
        .await
        .unwrap()
        .await
        .unwrap();

    assert_eq!((by_five.shards, by_seven.shards), (5, 4));
    assert_eq!(by_five.documents, 23);
    assert_eq!(by_five.words, (0..23).map(words_in).sum::<u64>());
    assert_eq!(by_five.indexed, by_five.words);
    assert_eq!(by_five.words, by_seven.words);
    assert!(by_five.report_url.ends_with(&format!("/{}", by_five.words)));
}

#[tokio::test]
async fn the_shards_and_the_reference_run_together() {
    // Serially this takes the reference (600ms), the four shards (4 x 500ms), the report and the index (2 x 200ms)
    // and the publication (100ms): 3.1 seconds. With the forks it takes about 0.9.
    let started = Instant::now();
    let run = engine()
        .execute(Pipeline::run, request(20, 5, 4, 100))
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(run.shards, 4);
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_request_that_cannot_be_planned_fails_at_once() {
    for bad in [
        request(0, 5, 3, 1),
        request(6000, 5, 3, 1),
        request(10, 0, 3, 1),
        request(10, 5, 0, 1),
        request(10, 5, 33, 1),
        request(10, 5, 3, 9000),
    ] {
        let started = Instant::now();
        let outcome = engine()
            .execute(Pipeline::run, bad.clone())
            .await
            .unwrap()
            .await;
        assert!(outcome.is_err(), "{bad:?} should be refused");
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}

#[tokio::test]
async fn the_stage_says_where_the_run_is() {
    let engine = engine();
    let run = engine
        .execute(Pipeline::run, request(10, 5, 2, 60))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let stage = run.query(Pipeline::stage).await.unwrap();
    assert!(stage.starts_with("reading 2 shards"), "{stage}");
    run.await.unwrap();
}
