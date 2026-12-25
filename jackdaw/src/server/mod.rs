//! A control plane for workflow runs: start, inspect, signal and cancel runs by name and id, without the workflows'
//! Rust types.
//!
//! The server is two layers:
//!
//! - [`Control`], the operations, as a trait. [`Engine`](crate::api::Engine) implements it, so a process that holds an
//!   engine on the shared store is a control plane already. Another implementation (a client of a remote server, a
//!   test double) can stand in for it.
//! - [`router`], a JSON API over HTTP written against `Control` and returned as an [`axum::Router`], to mount in your
//!   own server or to serve on its own.
//!
//! Workers publish what they can run (see [`Engine::workflow_catalog`](crate::api::Engine::workflow_catalog)), and the
//! control plane checks against it: a [`submit`](Control::submit) whose input does not match the workflow's input schema
//! is refused, and so is a [`signal`](Control::signal) the workflow does not have or whose argument does not match. With no
//! live worker for a workflow (they may be restarting) a request is accepted unchecked and waits for one.
//!
//! The control engine needs no workflows registered: [`submit`](Control::submit) only records the request, and
//! workers on the same store (see [`Engine::serve`](crate::api::Engine::serve)) claim and run it.
//!
//! ```no_run
//! # use jackdaw::api::Engine;
//! # use std::{sync::Arc, time::Duration};
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let control = Engine::builder()
//!     .store(jackdaw::api::Postgres::connect("postgres://jackdaw@db/jackdaw").await?)
//!     .lease(Duration::from_secs(30))
//!     .build()?;
//! let app = jackdaw::server::router(Arc::new(control));
//! let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
//! axum::serve(listener, app).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # The HTTP API
//!
//! All bodies are JSON. Errors are `{"error": {"kind": "...", "message": "..."}}`, with `404` for an unknown run, `400`
//! for a request that is invalid (including a signal or cancel for a run that has ended), `422` for a rejected argument, and `503` when the
//! store fails.
//!
//! | Request | Does |
//! |---|---|
//! | `POST /v1/runs` `{"workflow": {"namespace", "name", "version"}, "id"?, "input"?}` | [`submit`](Control::submit): `201` with `{"id", "created": true}`, or `200` with `created: false` if the id exists |
//! | `GET /v1/runs?status=&workflow=&search=&order=&limit=&after=` | [`list`](Control::list): `{"items": [...], "next"}`, a page of 50 (at most 500), oldest first unless `order=newest`; ask again with `after=<next>` until `next` is `null` |
//! | `GET /v1/counts?status=&workflow=&search=` | [`count`](Control::count): `{"items": [{"workflow", "status", "count"}]}` |
//! | `GET /v1/workflows` | [`workflows`](Control::workflows): what live workers register, with each workflow's input and signal JSON Schemas and how many workers register it |
//! | `GET /v1/workers` | [`workers`](Control::workers): the live workers and their workflows |
//! | `GET /v1/runs/{id}` | [`get`](Control::get) |
//! | `GET /v1/runs/{id}/history` | [`history`](Control::history): `{"items": [...]}`, oldest first |
//! | `DELETE /v1/runs/{id}` | [`delete`](Control::delete): `200`, or `202` while the run is being cancelled |
//! | `GET /v1/changes?since=&limit=` | [`changes`](Control::changes): what happened to runs after a revision |
//! | `POST /v1/runs/{id}/signals/{name}` (the argument as a JSON body, `null` for none) | [`signal`](Control::signal): `202` |
//! | `POST /v1/runs/{id}/cancel` | [`cancel`](Control::cancel): `202` |
//!
//! With the `mcp-server` feature the same router also serves the operations as [MCP](https://modelcontextprotocol.io)
//! tools at `/mcp` (Streamable HTTP): `submit_run`, `get_run`, `list_runs`, `count_runs`, `signal_run`, `cancel_run`
//! and the rest, so an agent can drive runs. [`mcp::ControlServer::serve_stdio`] serves one client over standard input and output instead. The
//! MCP service checks the `Host` header of each request against [`Options::mcp_allowed_hosts`] (the loopback names by
//! default): set it to the names clients reach the server by.
//!
//! With the `ui` feature, [`ui`] is a web UI to merge with the router.
//!
//! A request that would change something and that a browser marks as coming from another site is refused (`403`), so
//! that a web page cannot drive a server its visitor can reach.
//!
//! A server has no authentication of its own: put it behind something that does (a middleware layer on the router, or a
//! gateway).

mod control;
mod http;
#[cfg(feature = "mcp-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "mcp-server")))]
pub mod mcp;
#[cfg(feature = "ui")]
mod ui;

pub use control::{
    ChangeKind, Changes, Control, RunChange, RunDemand, RunDetails, RunEvent, RunPage, RunSummary,
    RunTally, SubmitRequest,
};
pub use http::{Options, router, router_with};
#[cfg(feature = "ui")]
#[cfg_attr(docsrs, doc(cfg(feature = "ui")))]
pub use ui::ui;
