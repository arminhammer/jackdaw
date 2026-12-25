//! Kubernetes integration for jackdaw.
//!
//! This crate holds everything that is specific to Kubernetes, so that `jackdaw` itself stays portable:
//!
//! - [`api`]: the `WorkflowRun` resource, served as an aggregated API extension. Runs live in the jackdaw store
//!   (Postgres), not in etcd, and the extension makes them look like any other Kubernetes resource. So far: get,
//!   list, watch, create and delete, without authentication.
//!
//! - [`template`]: the `WorkflowTemplate` resource, which names a workflow and the pool of workers that runs it, and
//!   how a run finds its template.
//! - [`pool`]: the controller that creates a template's pool as a Deployment and scales it from zero by the runs
//!   waiting for it.
//! - [`tls`]: HTTPS for the server, which the kube-apiserver needs to reach an aggregated API.
//!
//! The `CronWorkflow` and `WorkTask` resources and their controllers are not written yet. See
//! `docs/design.md`.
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

pub mod api;
pub mod pool;
pub mod template;
pub mod tls;
pub mod worktask;
