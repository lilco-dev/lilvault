use crate::{
    MAX_FILE_BYTES,
    base::Query as BaseQuery,
    error::Error,
    service::{Agent, Service, work},
    vault::{Condition, valid_revision},
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Json as JsonBody, Path, Query, Request, State,
        rejection::{BytesRejection, JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};

type FilePath = Result<Path<(String, String)>, PathRejection>;

pub fn router(service: Arc<Service>) -> Router {
    let api = Router::new()
        .route("/auth/agents", get(list_agents).post(mint_agent))
        .route("/auth/agents/{name}", axum::routing::delete(revoke_agent))
        .route("/auth/vaults", get(grantable_vaults))
        .route("/vaults", get(vaults))
        .route("/vaults/{vault}/status", get(status))
        .route("/vaults/{vault}/search", get(search))
        .route("/vaults/{vault}/base", get(query_base))
        .route("/vaults/{vault}/files", get(list))
        .route(
            "/vaults/{vault}/files/{*path}",
            get(read).put(write).delete(delete),
        )
        .route_layer(middleware::from_fn_with_state(
            service.clone(),
            authenticate,
        ));
    let mcp = Router::new()
        .route_service("/mcp", crate::mcp::transport(service.clone()))
        .route_layer(middleware::from_fn_with_state(
            service.clone(),
            authenticate,
        ));
    Router::new()
        .merge(mcp)
        .route("/healthz", get(|| async { Json(json!({"status":"ok"})) }))
        .route("/readyz", get(ready))
        .nest("/v1", api)
        .fallback(|| async { Error::NotFound })
        .method_not_allowed_fallback(|| async {
            (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(
                    json!({"error":{"code":"method_not_allowed","message":"method not supported"}}),
                ),
            )
        })
        .layer(DefaultBodyLimit::max(MAX_FILE_BYTES))
        .layer(middleware::from_fn(deadline))
        .with_state(service)
}

async fn authenticate(
    State(service): State<Arc<Service>>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let agent = if headers.get_all(header::AUTHORIZATION).iter().count() == 1 {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .and_then(|token| service.authenticate(token))
    } else {
        None
    };
    let Some(agent) = agent else {
        return Error::Unauthorized.into_response();
    };
    // The SDK receives HTTP Parts; never forward the bearer into tool context/logs.
    request.headers_mut().remove(header::AUTHORIZATION);
    request.extensions_mut().insert(agent);
    next.run(request).await
}

async fn deadline(request: Request, next: Next) -> Response {
    match tokio::time::timeout(Duration::from_secs(30), next.run(request)).await {
        Ok(response) => response,
        Err(_) => Error::Timeout.into_response(),
    }
}

async fn ready(State(service): State<Arc<Service>>) -> Result<Response, Error> {
    let ready = work(move || Ok(service.ready())).await?;
    Ok((
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"ready":ready,"sync":"unknown"})),
    )
        .into_response())
}

async fn vaults(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
) -> Result<Json<serde_json::Value>, Error> {
    Ok(Json(json!({"vaults":service.list_vaults(&agent)?})))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    #[serde(default)]
    path: String,
}

async fn list(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    vault: Result<Path<String>, PathRejection>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, Error> {
    let Path(vault) = vault.map_err(|_| Error::BadPath)?;
    let Query(query) = query.map_err(|_| Error::BadRequest)?;
    let entries = work(move || service.list(&agent, &vault, &query.path)).await?;
    Ok(Json(json!({"files":entries})))
}

async fn read(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    path: FilePath,
) -> Result<Response, Error> {
    let Path((vault, path)) = path.map_err(|_| Error::BadPath)?;
    let is_base = path.ends_with(".base");
    let note = work(move || service.read(&agent, &vault, &path)).await?;
    let mut response = note.content.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if is_base {
            "application/yaml; charset=utf-8"
        } else {
            "text/markdown; charset=utf-8"
        }),
    );
    response.headers_mut().insert(
        header::ETAG,
        format!("\"{}\"", note.revision)
            .parse()
            .map_err(|_| Error::Unavailable)?,
    );
    Ok(response)
}

fn precondition(headers: &HeaderMap) -> Result<Condition, Error> {
    for name in [header::IF_MATCH, header::IF_NONE_MATCH] {
        if headers.get_all(name).iter().count() > 1 {
            return Err(Error::BadRequest);
        }
    }
    match (
        headers.get(header::IF_MATCH),
        headers.get(header::IF_NONE_MATCH),
    ) {
        (None, None) => Err(Error::PreconditionRequired),
        (None, Some(value)) if value == "*" => Ok(Condition::Create),
        (Some(value), None) => {
            let value = value.to_str().map_err(|_| Error::BadRequest)?;
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .ok_or(Error::BadRequest)?;
            if !valid_revision(value) {
                return Err(Error::BadRequest);
            }
            Ok(Condition::Match(value.to_owned()))
        }
        _ => Err(Error::BadRequest),
    }
}

async fn status(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    vault: Result<Path<String>, PathRejection>,
) -> Result<Json<serde_json::Value>, Error> {
    let Path(vault) = vault.map_err(|_| Error::BadPath)?;
    let status = work(move || service.status(&agent, &vault)).await?;
    Ok(Json(
        serde_json::to_value(status).map_err(|_| Error::Unavailable)?,
    ))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    q: String,
    #[serde(default)]
    limit: Option<usize>,
}

async fn search(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    vault: Result<Path<String>, PathRejection>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, Error> {
    let Path(vault) = vault.map_err(|_| Error::BadPath)?;
    let Query(query) = query.map_err(|_| Error::BadRequest)?;
    let limit = query.limit.unwrap_or(20);
    if limit == 0 || limit > 100 {
        return Err(Error::BadRequest);
    }
    let matches = work(move || service.search(&agent, &vault, &query.q, limit)).await?;
    Ok(Json(json!({"matches":matches})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BaseQueryParams {
    path: String,
    view: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    cursor: Option<String>,
    #[serde(default)]
    include_properties: bool,
}

async fn query_base(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    vault: Result<Path<String>, PathRejection>,
    query: Result<Query<BaseQueryParams>, QueryRejection>,
) -> Result<Json<serde_json::Value>, Error> {
    let Path(vault) = vault.map_err(|_| Error::BadPath)?;
    let Query(query) = query.map_err(|_| Error::BadRequest)?;
    let query = BaseQuery {
        path: query.path,
        view: query.view,
        limit: query.limit.unwrap_or(100),
        cursor: query.cursor,
        include_properties: query.include_properties,
    };
    let result = work(move || service.query_base(&agent, &vault, &query)).await?;
    Ok(Json(
        serde_json::to_value(result).map_err(|_| Error::Unavailable)?,
    ))
}

async fn delete(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    path: FilePath,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Error> {
    let Path((vault, path)) = path.map_err(|_| Error::BadPath)?;
    // If-None-Match: * is meaningless for deletion; an exact If-Match is required.
    let condition = match precondition(&headers)? {
        Condition::Match(revision) => Condition::Match(revision),
        Condition::Create => return Err(Error::BadRequest),
    };
    work(move || service.delete(&agent, &vault, &path, &condition)).await?;
    Ok(Json(json!({"deleted":true,"cloud_sync":"unknown"})))
}

async fn write(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    path: FilePath,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let Path((vault, path)) = path.map_err(|_| Error::BadPath)?;
    let condition = precondition(&headers)?;
    let created = matches!(condition, Condition::Create);
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Error::TooLarge
        } else {
            Error::BadRequest
        }
    })?;
    let content = String::from_utf8(bytes.to_vec()).map_err(|_| Error::BadRequest)?;
    let revision = work(move || service.write(&agent, &vault, &path, &content, &condition)).await?;
    let etag = format!("\"{revision}\"")
        .parse::<HeaderValue>()
        .map_err(|_| Error::Unavailable)?;
    let mut response = (
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({"revision":revision,"local_write":true,"cloud_sync":"unknown"})),
    )
        .into_response();
    response.headers_mut().insert(header::ETAG, etag);
    Ok(response)
}

// --- agent minting (shared lilco surface; lilboard exposes the same JSON
// shape at /api/auth/agents) -----------------------------------------------

fn require_manager(agent: &Agent) -> Result<(), Error> {
    if agent.auth_manager() {
        Ok(())
    } else {
        Err(Error::NotManager)
    }
}

async fn list_agents(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
) -> Result<Json<serde_json::Value>, Error> {
    require_manager(&agent)?;
    let agents = work(move || service.list_agents()).await?;
    Ok(Json(json!({"agents": agents})))
}

async fn grantable_vaults(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
) -> Result<Json<serde_json::Value>, Error> {
    require_manager(&agent)?;
    let vaults = work(move || service.grantable_vaults()).await?;
    Ok(Json(json!({"vaults": vaults})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintAgent {
    name: String,
    #[serde(default)]
    permissions: Vec<String>,
}

async fn mint_agent(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    body: Result<JsonBody<MintAgent>, JsonRejection>,
) -> Result<Response, Error> {
    require_manager(&agent)?;
    let JsonBody(MintAgent { name, permissions }) = body.map_err(|_| Error::BadRequest)?;
    let token = work({
        let name = name.clone();
        let permissions = permissions.clone();
        move || service.mint_agent(&name, permissions)
    })
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({"name": name, "token": token, "permissions": permissions})),
    )
        .into_response())
}

async fn revoke_agent(
    State(service): State<Arc<Service>>,
    Extension(agent): Extension<Agent>,
    name: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, Error> {
    require_manager(&agent)?;
    let Path(name) = name.map_err(|_| Error::BadPath)?;
    // Self-revocation is refused so one bad request cannot lock every
    // manager out of the minting surface.
    if name == agent.name() {
        return Err(Error::BadRequest);
    }
    work(move || service.revoke_agent(&name)).await?;
    Ok(StatusCode::NO_CONTENT)
}
