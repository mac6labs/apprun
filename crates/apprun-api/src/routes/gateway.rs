use super::processes::{internal, Error};
use crate::app_state::SharedState;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/ports", get(ports))
        .route("/processes/:id/port", post(reserve).delete(release))
        .route("/routes", get(routes))
        .route("/route-inventory", get(route_inventory))
}
#[derive(Deserialize)]
struct Reservation {
    port: Option<u16>,
}
async fn reserve(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<Reservation>,
) -> Result<Json<Value>, Error> {
    let port = state
        .gateway
        .reserve(&id, req.port)
        .await
        .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;
    Ok(Json(
        json!({"port":port,"upstream":format!("{}:{}",state.config.gateway.advertised_host,port)}),
    ))
}
async fn release(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    let p = super::processes::find(&state, &id).await?;
    if p.enabled && p.active_release_id.is_some() {
        return Err((
            StatusCode::CONFLICT,
            "Stop process before releasing port".into(),
        ));
    }
    state.gateway.release(&id).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Serialize, sqlx::FromRow)]
struct Port {
    process_id: String,
    server_id: String,
    port: i64,
}
async fn ports(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let ports: Vec<Port> = sqlx::query_as("SELECT * FROM port_reservations ORDER BY port")
        .fetch_all(&state.db)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"ports":ports})))
}
#[derive(Serialize, sqlx::FromRow)]
struct Route {
    application: String,
    process: String,
    domain: String,
    port: i64,
    enabled: bool,
    wildcard: bool,
}
async fn routes(State(state): State<SharedState>) -> Result<(HeaderMap, Json<Value>), Error> {
    let rows:Vec<Route>=sqlx::query_as("SELECT a.name application,p.name process,d.domain,r.port,p.enabled,d.wildcard FROM domains d JOIN applications a ON a.id=d.application_id JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id) JOIN port_reservations r ON r.process_id=p.id ORDER BY d.domain").fetch_all(&state.db).await.map_err(internal)?;
    let routes:Vec<Value>=rows.into_iter().map(|r|json!({"application":r.application,"process":r.process,"domain":r.domain,"upstream":format!("{}:{}",state.config.gateway.advertised_host,r.port),"port":r.port,"enabled":r.enabled,"wildcard":r.wildcard})).collect();
    let revision = hex::encode(Sha256::digest(
        serde_json::to_vec(&routes).map_err(internal)?,
    ));
    let mut headers = HeaderMap::new();
    headers.insert("etag", format!("\"{revision}\"").parse().map_err(internal)?);
    Ok((headers, Json(json!({"revision":revision,"routes":routes}))))
}


/// Administrator inventory includes domains that have no reserved upstream yet.
/// The machine-facing discovery snapshot remains limited to published routes.
#[derive(sqlx::FromRow)]
struct InventoryRoute {
    application_id: String,
    application: String,
    process: Option<String>,
    domain: String,
    port: Option<i64>,
    enabled: Option<bool>,
    wildcard: bool,
}

async fn route_inventory(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let rows: Vec<InventoryRoute> = sqlx::query_as(
        "SELECT a.id application_id,a.name application,p.name process,d.domain,r.port,p.enabled,d.wildcard
         FROM domains d
         JOIN applications a ON a.id=d.application_id
         LEFT JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id)
         LEFT JOIN port_reservations r ON r.process_id=p.id
         ORDER BY d.domain",
    )
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;
    let routes: Vec<Value> = rows.into_iter().map(|route| json!({
        "application_id": route.application_id,
        "application": route.application,
        "process": route.process,
        "domain": route.domain,
        "port": route.port,
        "upstream": route.port.map(|port| format!("{}:{port}", state.config.gateway.advertised_host)),
        "enabled": route.enabled.unwrap_or(false),
        "wildcard": route.wildcard,
    })).collect();
    Ok(Json(json!({"routes": routes})))
}
