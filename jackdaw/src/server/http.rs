use super::control::ListParams;
use super::{Control, SubmitRequest};
use crate::api::Deletion;
use crate::api::Error;
use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// How [`router_with`] builds the router.
#[derive(Debug, Clone)]
pub struct Options {
    /// The `Host` header values the MCP service at `/mcp` accepts. Without the `mcp-server` feature this is unused.
    pub mcp_allowed_hosts: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mcp_allowed_hosts: ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec(),
        }
    }
}

/// The JSON API (see the [module](super) for its routes) over `control`, with MCP at `/mcp` when the `mcp-server`
/// feature is on.
pub fn router(control: Arc<dyn Control>) -> Router {
    router_with(control, &Options::default())
}

/// [`router`] with options.
pub fn router_with(control: Arc<dyn Control>, options: &Options) -> Router {
    #[cfg(not(feature = "mcp-server"))]
    let _ = options;
    #[cfg(feature = "mcp-server")]
    let mcp = super::mcp::http_service(Arc::clone(&control), options.mcp_allowed_hosts.clone());
    let router = Router::new()
        .route("/v1/runs", post(submit).get(list))
        .route("/v1/counts", get(counts))
        .route("/v1/changes", get(changes))
        .route("/v1/workflows", get(workflows))
        .route("/v1/workers", get(workers))
        .route("/v1/runs/{id}", get(get_run).delete(delete_run))
        .route("/v1/runs/{id}/history", get(history))
        .route("/v1/runs/{id}/signals/{name}", post(signal))
        .route("/v1/runs/{id}/cancel", post(cancel))
        .with_state(control)
        .route_layer(axum::middleware::from_fn(refuse_cross_site));
    #[cfg(feature = "mcp-server")]
    let router = router.nest_service("/mcp", mcp);
    router
}

/// Refuses a change a browser says another site asked for: a form on any page can send a `POST` to a server its
/// visitor can reach. Clients that are not browsers send no `Sec-Fetch-Site`.
async fn refuse_cross_site(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let reads = request.method().is_safe();
    let from_elsewhere = request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site == "cross-site" || site == "same-site");
    if !reads && from_elsewhere {
        return ApiError {
            status: StatusCode::FORBIDDEN,
            kind: "forbidden",
            message: "a change cannot be requested from another site".to_string(),
        }
        .into_response();
    }
    next.run(request).await
}

type Shared = State<Arc<dyn Control>>;

/// An error in the API's shape.
struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: "invalid",
            message: message.into(),
        }
    }
}

impl From<JsonRejection> for ApiError {
    /// A body of the wrong shape is `400` like any other invalid request: `422` is for what a workflow rejects.
    fn from(rejection: JsonRejection) -> Self {
        let status = match rejection.status() {
            StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
            other => other,
        };
        Self {
            status,
            kind: "invalid",
            message: rejection.body_text(),
        }
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        let (status, kind) = match &error {
            Error::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            Error::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid"),
            Error::Rejected(_) => (StatusCode::UNPROCESSABLE_ENTITY, "rejected"),
            Error::Persistence(_) | Error::Cache(_) => {
                (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
            }
            Error::Faulted(_)
            | Error::Cancelled
            | Error::Timeout { .. }
            | Error::NonDeterminism(_)
            | Error::Engine(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        Self {
            status,
            kind,
            message: error.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": {"kind": self.kind, "message": self.message}})),
        )
            .into_response()
    }
}

async fn submit(
    State(control): Shared,
    body: Result<Json<SubmitRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = body?;
    let submitted = control.submit(request).await?;
    let status = if submitted.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(json!({"id": submitted.id, "created": submitted.created})),
    )
        .into_response())
}

async fn list(
    State(control): Shared,
    Query(query): Query<ListParams>,
) -> Result<Json<super::RunPage>, ApiError> {
    let filter = query.filter().map_err(ApiError::bad_request)?;
    Ok(Json(control.list(&filter).await?))
}

/// Counts take the conditions of a list; its order and paging parameters do not apply.
async fn counts(
    State(control): Shared,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let filter = query.filter().map_err(ApiError::bad_request)?;
    Ok(Json(json!({ "items": control.count(&filter).await? })))
}

async fn get_run(
    State(control): Shared,
    Path(id): Path<String>,
) -> Result<Json<super::RunDetails>, ApiError> {
    Ok(Json(control.get(&id).await?))
}

async fn history(State(control): Shared, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "items": control.history(&id).await? })))
}

async fn signal(
    State(control): Shared,
    Path((id, name)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(argument) = body?;
    control.signal(&id, &name, argument).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn cancel(State(control): Shared, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    control.cancel(&id).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn delete_run(State(control): Shared, Path(id): Path<String>) -> Result<Response, ApiError> {
    let (status, deleted) = match control.delete(&id).await? {
        Deletion::Deleted => (StatusCode::OK, true),
        Deletion::Pending => (StatusCode::ACCEPTED, false),
    };
    Ok((status, Json(json!({ "deleted": deleted }))).into_response())
}

#[derive(Debug, Deserialize)]
struct ChangesQuery {
    since: Option<u64>,
    limit: Option<usize>,
}

async fn changes(
    State(control): Shared,
    Query(query): Query<ChangesQuery>,
) -> Result<Json<super::Changes>, ApiError> {
    let limit = query.limit.unwrap_or(super::control::CHANGE_PAGE);
    Ok(Json(control.changes(query.since, limit).await?))
}

async fn workflows(State(control): Shared) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "items": control.workflows().await? })))
}

async fn workers(State(control): Shared) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "items": control.workers().await? })))
}
