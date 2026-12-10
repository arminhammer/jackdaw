//! Kubernetes integration for jackdaw.
//!
//! This crate holds everything that is specific to Kubernetes, so that `jackdaw` itself stays portable:
//!
//! - [`api`]: the `WorkflowRun` resource, served as an aggregated API extension. Runs live in the jackdaw store
//!   (Postgres), not in etcd, and the extension makes them look like any other Kubernetes resource. So far: get,
//!   list, watch, create and delete, without authentication or TLS.
//!
//! The `WorkflowTemplate`, `CronWorkflow` and `WorkTask` resources and their controllers are not written yet. See
//! `docs/design.md`.
#![warn(missing_docs)]

pub mod api;
