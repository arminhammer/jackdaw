//! # Jackdaw
//!
//! Durable workflows in Rust. Write workflows as ordinary async functions, or in the
//! [Open Workflow](https://open-workflow-specification.org/) YAML DSL (formerly Serverless Workflow), and run both on one engine that records every step,
//! so a workflow that is interrupted continues where it stopped.
//!
//! - **Strongly typed.** Tasks and workflows have typed inputs and outputs, checked by the compiler. Signals, queries,
//!   child workflows and catalog imports are typed the same way.
//! - **Plain Rust.** Control flow is `if`, `match`, loops and `?`. Macros name things; they do not define a DSL.
//! - **Durable.** Steps are journaled. A crashed or restarted process resumes its workflows from the journal, and
//!   [`Engine::replay_all`](api::Engine::replay_all) tells you before you deploy whether a change would break them.
//! - **Checked at compile time.** Calls that would make a workflow non-deterministic, like `SystemTime::now()`, are
//!   compile errors with the fix in the message.
//! - **One engine for Rust and YAML.** They share events and storage and can call each other: Rust runs YAML
//!   workflows, and YAML calls Rust tasks.
//! - **Testable.** [`testing::TestEngine`] runs workflows on a virtual clock and replays each run to verify it.
//!
//! ## A workflow in a minute
//!
//! A workflow's input is its configuration: one struct that says everything a run needs. `#[derive(Config)]` turns it
//! into command line flags, and the same fields can be read from environment variables and files. It also derives `JsonSchema`, which every workflow input, and every signal and update argument, must implement, so that a bad value is rejected with the field's name.
//!
//! ```no_run
//! use jackdaw::prelude::*;
//! use jackdaw::runner::Program;
//! use serde::{Deserialize, Serialize};
//!
//! // The workflow's input describes everything a run needs. `Config` turns it into command line flags; the same
//! // fields can come from `ORDER_`-prefixed environment variables or from `--config order.toml`.
//! #[derive(Serialize, Deserialize, Config, JsonSchema)]
//! struct Order {
//!     /// The order to ship
//!     id: String,
//!     /// What to charge, in cents
//!     cents: u64,
//! }
//!
//! #[derive(Debug, PartialEq, Serialize, Deserialize)]
//! struct Shipment {
//!     tracking: String,
//! }
//!
//! // A task is a typed function with side effects. Its result is recorded. `#[task]` also creates a
//! // marker named `Charge` that carries the types, which is what the workflow and the engine refer to.
//! #[task]
//! async fn charge(order: Order) -> Result<String, TaskError> {
//!     Ok(format!("ch-{}", order.id))
//! }
//!
//! #[task]
//! async fn ship(charge_id: String) -> Result<Shipment, TaskError> {
//!     Ok(Shipment { tracking: format!("trk-{charge_id}") })
//! }
//!
//! // A workflow decides which tasks run. It is deterministic, and it can be resumed.
//! #[workflow(namespace = "shop", name = "order", version = "1.0.0")]
//! struct OrderWorkflow;
//!
//! #[workflow_methods]
//! impl OrderWorkflow {
//!     #[run]
//!     async fn run(ctx: &mut WorkflowContext<Self>, order: Order) -> WorkflowResult<Shipment> {
//!         let charge_id = ctx
//!             .call(Charge, &order)
//!             .retry(Retry::exponential(5))
//!             .timeout(30.secs())
//!             .await?;
//!         Ok(ctx.call(Ship, &charge_id).await?)
//!     }
//! }
//!
//! /// Run it as `order --id o-1 --cents 500`; `order --help` lists the flags. The same input can come from
//! /// `ORDER_ID=o-1 ORDER_CENTS=500 order` or from `order --config order.toml`.
//! #[tokio::main]
//! async fn main() -> Result<std::process::ExitCode, Error> {
//!     let engine = Engine::builder()
//!         .task(Charge)
//!         .task(Ship)
//!         .workflow::<OrderWorkflow>()
//!         .build()?;
//!     // Reads the input, runs the workflow, shows its progress and prints the shipment as JSON.
//!     Ok(Program::<OrderWorkflow>::new(engine).main().await)
//! }
//! ```
//!
//! Add `.store(Redb::open("jackdaw.redb")?)` to the builder and the workflow survives the process.
//!
//! ## Where to go next
//!
//! The [`guide`] walks through the library chapter by chapter:
//!
//! - [`guide::tasks`]: `#[task]`, `#[tasks]`, retries, timeouts, caching
//! - [`guide::workflows`]: steps, parallelism, signals, queries, child workflows
//! - [`guide::durability`]: how replay works, the rules, and changing a running workflow
//! - [`guide::catalogs`]: importing tasks and workflows with types
//! - [`guide::yaml`]: running YAML workflows from Rust
//! - `guide::config`: a workflow's input as one config struct, read from flags, the environment and files
//! - [`guide::runner`]: running a workflow as a program
//! - [`guide::testing`], [`guide::errors`], [`guide::events`]
//!
//! The reference lives in [`api`] (the engine, handles, errors, events) and [`prelude`] (the one `use` most programs
//! need).
//!
//! ## Command line
//!
//! The `jackdaw-cli` crate installs a `jackdaw` binary that runs, validates and visualizes YAML workflows:
//!
//! ```bash
//! cargo install jackdaw-cli --locked
//! jackdaw run workflow.yaml
//! jackdaw validate workflow.yaml
//! ```
//!
//! ## Features
//!
//! | Feature | Default | What it adds |
//! |---|---|---|
//! | `yaml` | yes | The Open Workflow interpreter: `dsl`, `api::Workflow` (`from_yaml`, `validate`), `ctx.run_definition`, catalogs (`#[catalog]`). Includes `http-client`. |
//! | `redb` | yes | The `Redb` store. |
//! | `http-client` | yes | `ctx.http`, YAML `call: http`, remote catalogs. |
//! | `sqlite`, `postgres` | | The `Sqlite` and `Postgres` stores. |
//! | `docker` | | `ctx.run_container` and YAML `run: container`. |
//! | `openapi` | | YAML `call: openapi`. |
//! | `mcp` | | YAML `call: mcp`: a client (the official `rmcp` SDK) for Model Context Protocol servers over stdio and HTTP. |
//! | `http-listener`, `grpc-listener` | | `api::Listener`: the engine serves an OpenAPI document's operations or a gRPC service, each request starting a workflow. Also YAML `listen` tasks on HTTP and gRPC. |
//! | `server` | | `server`: the `Control` trait (start, inspect, list, signal and cancel runs by name and id; `Engine` implements it) and a JSON API over it as an axum `Router`. |
//! | `mcp-server` | | `server::mcp`: the control plane as an MCP server, with tools to submit, inspect, list, signal and cancel runs, over Streamable HTTP (`/mcp` on `server::router`) or stdio. Includes `server`. |
//! | `ui` | | `server::ui`: the server's web UI, to merge with `server::router`. Embedded from `ui-dist/`, which `web/` builds. Includes `server`. |
//! | `config` | | `config::Layers` and `#[derive(Config)]`: a workflow's input from defaults, files (toml, json, yaml), environment variables and flags. |
//! | `terminal` | | `runner::Terminal`: progress bars for a run in a terminal. |
//! | `cli` | | `runner::Program` and `RunnerArgs`: a workflow as a program with flags (includes `config` and `terminal`). |
//! | `metrics` | | Counters and histograms through the `metrics` facade (see the observability guide). |
//! | `otel` | | OpenTelemetry trace context: a listener request with a W3C `traceparent` continues the caller's trace, and HTTP calls carry it on. |
//! | `full` | | All of the above. |
//!
//! Without `yaml`, the native Rust API (tasks, workflows, the engine, the in-memory store, `testing`) still works:
//! `default-features = false` builds about 70 crates instead of about 150. A YAML workflow that needs a feature the build
//! lacks, such as a `listen` task without `http-listener`, fails with an error that names the feature.
//!
//! The library also builds for `wasm32-wasip2`, with the default features; see [`guide::wasm`] for what works there.
//!
//! ## Extending jackdaw
//!
//! - A store of your own: implement [`PersistenceProvider`] (see the `custom_persistence` example), or [`api::Store`]
//!   for a typed store. The built-in providers are in [`providers`].
//! - A cache of your own: implement [`CacheProvider`].
//! - A call type of your own: implement [`Executor`] (see the `custom_executor` example).
//!
//! The YAML interpreter that [`api`] is built on is private to the crate.
// Outside tests, refuse arithmetic that can overflow, `as` casts that can cut a value down, and thrown-away errors.
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::let_underscore_future,
        clippy::let_underscore_must_use,
        clippy::unused_result_ok
    )
)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod api;
pub mod cache;
/// The Open Workflow DSL (1.0.3) as Rust types.
///
/// [`dsl::workflow::WorkflowDefinition`] is the root: what [`api::Workflow::from_yaml`] parses a document into and
/// [`api::Workflow::definition`] hands back. The types mirror the
/// [DSL reference](https://github.com/open-workflow-specification/specification/blob/main/dsl-reference.md) field for field.
///
/// Vendored verbatim from `core/src/models` of the
/// [Open Workflow Specification Rust SDK](https://github.com/open-workflow-specification/sdk-rust) (Apache-2.0, copyright The
/// Serverless Workflow Authors; see `src/dsl/LICENSE`, and `src/dsl/UPSTREAM` for the commit). Do not edit these
/// files; run `mise run update-dsl` to pull a new revision.
#[cfg(feature = "yaml")]
#[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
#[allow(missing_docs, rustdoc::all, clippy::all, clippy::pedantic, clippy::restriction)]
#[rustfmt::skip]
pub mod dsl;
// The SDK's own unit tests, vendored from its lib.rs by `mise run update-dsl`.
#[cfg(all(test, feature = "yaml"))]
#[allow(unused, clippy::all, clippy::pedantic, clippy::restriction)]
#[rustfmt::skip]
#[path = "dsl/unit_tests.rs"]
mod dsl_unit_tests;
#[cfg(feature = "config")]
pub mod config;
pub mod guide;
pub mod persistence;
pub mod prelude;
pub mod providers;
pub mod runner;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod server;
pub mod testing;
pub mod workflow;

pub use api::{Engine, EngineBuilder, Error, ExecutionHandle, Executor};
pub use cache::CacheProvider;
pub use persistence::PersistenceProvider;
/// The `schemars` crate, for `#[schemars(crate = "jackdaw::schemars")]` when the derive cannot find it.
pub use schemars;

// The YAML interpreter that `api` is built on.
// Features that need an operating system. On wasm their dependencies are not built (see Cargo.toml), so the build stops
// here, with a message that names the feature, instead of failing inside a dependency.
macro_rules! not_on_wasm {
    ($($feature:literal: $why:literal,)*) => {$(
        #[cfg(all(target_family = "wasm", feature = $feature))]
        compile_error!(concat!(
            "the `", $feature, "` feature is not available on wasm: ", $why
        ));
    )*};
}

not_on_wasm! {
    "sqlite": "SQLite is a C library that needs an operating system; use `redb`, or your own `Store`",
    "postgres": "it needs sockets; use `redb`, or your own `Store`",
    "docker": "it needs to reach the Docker daemon",
    "http-listener": "it needs sockets to listen on",
    "grpc-listener": "it needs sockets to listen on",
    "server": "it needs sockets to serve on",
    "mcp-server": "it needs sockets to serve on",
    "ui": "it needs sockets to serve on",
    "mcp": "`call: mcp` starts child processes and opens sockets",
    "openapi": "`call: openapi` needs an HTTP client, and wasm has none yet",
    "terminal": "it draws to a terminal, which wasm has none of",
    "cli": "it reads a command line, which wasm has none of",
}

mod blocking;
#[cfg(feature = "yaml")]
mod net;
// The YAML interpreter.
#[cfg(any(feature = "yaml", feature = "docker"))]
mod container;
#[cfg(feature = "yaml")]
mod context;
#[cfg(feature = "yaml")]
mod descriptors;
#[cfg(feature = "yaml")]
mod durableengine;
#[cfg(feature = "yaml")]
mod execution_handle;
#[cfg(feature = "yaml")]
mod executionhistory;
#[cfg(feature = "yaml")]
mod executor;
#[cfg(feature = "yaml")]
mod expressions;
#[cfg(any(feature = "yaml", feature = "http-listener", feature = "grpc-listener"))]
mod listeners;
#[cfg(feature = "yaml")]
mod output;
#[cfg(feature = "yaml")]
mod task_ext;
#[cfg(feature = "yaml")]
mod task_output;

// Compiles the README's examples as doctests, so it cannot drift from the API.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

// `#[catalog]` wraps its expansion in this, so a build without `yaml` gets one error naming the feature instead of
// errors about missing `__private` items.
#[cfg(feature = "yaml")]
#[doc(hidden)]
#[macro_export]
macro_rules! __catalog {
    ($($item:tt)*) => { $($item)* };
}

#[cfg(not(feature = "yaml"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __catalog {
    ($($item:tt)*) => {
        ::core::compile_error!(
            "`#[catalog]` needs the `yaml` feature of `jackdaw-wf`: catalog entries are YAML workflow definitions"
        );
    };
}

// The vendored DSL refers to its own modules as `crate::models::...`.
#[cfg(feature = "yaml")]
use dsl as models;

/// What the macros' generated code refers to. Not part of the API: it changes without notice.
#[doc(hidden)]
pub mod __private {
    pub use crate::__catalog as catalog;
    pub use crate::api::plumbing::*;
    #[cfg(feature = "yaml")]
    pub use crate::api::{CatalogDef, CatalogTaskRef, CatalogWorkflowRef};
    pub use crate::api::{
        QueryRef, SignalRef, SyncWorkflowContext, TaskDef, UpdateRef, WorkflowContext,
        WorkflowContextView, WorkflowDef, WorkflowRef, WorkflowResult,
    };
}
