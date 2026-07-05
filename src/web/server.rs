//! axum app: 127.0.0.1 bind, Bearer auth, Host/Origin guard, strict CSP.
use crate::config::Settings;
use crate::paths::Paths;
use crate::web::auth::Auth;
use crate::web::guard::{host_allowed, origin_allowed};
use anyhow::Result;
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use std::collections::HashMap;
use std::sync::Arc;

struct AppState {
    paths: Paths,
    settings: Settings,
    auth: Auth,
    port: u16,
}

pub async fn serve(paths: Paths, settings: Settings) -> Result<()> {
    let port = settings.web.port;
    let web_token = crate::webtoken::load_or_create(&paths.web_token())?;
    let state = Arc::new(AppState { paths, settings, auth: Auth::new(web_token), port });

    let api = Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/wiki/tree", get(tree))
        .route("/api/wiki/page", get(get_page).put(put_page))
        .route("/api/wiki/search", get(search))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/scan", post(scan))
        .route("/api/status", get(status))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(), guard_mw));

    let app = api.layer(middleware::from_fn(csp_headers));
    if state.settings.web.bind != "127.0.0.1" && state.settings.web.bind != "localhost" {
        tracing::warn!(
            "web.bind={} exposes the API beyond loopback; the login endpoint \
             becomes network-reachable",
            state.settings.web.bind
        );
    }
    let addr = format!("{}:{}", state.settings.web.bind, port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("web listening on {addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn guard_mw(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !host_allowed(host, st.port) {
        return (StatusCode::FORBIDDEN, "bad host").into_response();
    }
    let is_write = matches!(
        req.method(),
        &axum::http::Method::PUT | &axum::http::Method::POST
    );
    if req.uri().path() != "/api/login" {
        let ok = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(|t| st.auth.verify(t))
            .unwrap_or(false);
        if !ok {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
    }
    if is_write {
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        if !origin_allowed(origin, st.port) {
            return (StatusCode::FORBIDDEN, "bad origin").into_response();
        }
    }
    next.run(req).await
}

async fn csp_headers(req: axum::extract::Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(
            "default-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'",
        ),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    resp
}

async fn login(
    State(st): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let key = body.get("key").and_then(|k| k.as_str()).unwrap_or_default();
    match st.auth.login(key) {
        Some(token) => Json(serde_json::json!({ "token": token })).into_response(),
        None => (StatusCode::UNAUTHORIZED, "bad key").into_response(),
    }
}

async fn logout(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // guard_mw already verified the token; here we just revoke it.
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or_default();
    st.auth.logout(token);
    StatusCode::NO_CONTENT.into_response()
}

async fn tree(State(st): State<Arc<AppState>>) -> Response {
    let paths = st.paths.clone();
    match tokio::task::spawn_blocking(move || crate::web::routes::wiki_tree(&paths)).await {
        Ok(Ok(t)) => Json(t).into_response(),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "tree error").into_response(),
    }
}

async fn get_page(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    let paths = st.paths.clone();
    match tokio::task::spawn_blocking(move || crate::web::routes::read_wiki_page(&paths, &path)).await {
        Ok(Ok(md)) => md.into_response(),
        _ => (StatusCode::NOT_FOUND, "no page").into_response(),
    }
}

async fn put_page(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: String,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    let paths = st.paths.clone();
    match tokio::task::spawn_blocking(move || crate::web::routes::save_wiki_page(&paths, &path, &body)).await {
        Ok(Ok(_)) => StatusCode::NO_CONTENT.into_response(),
        _ => (StatusCode::BAD_REQUEST, "bad path").into_response(),
    }
}

async fn search(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let query = q.get("q").cloned().unwrap_or_default();
    let limit = q.get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(20);
    let paths = st.paths.clone();
    let hits = tokio::task::spawn_blocking(move || {
        let db = crate::db::Db::open(&paths.db())?;
        crate::retrieval::search_combined(&db, &paths, &query, limit)
    })
    .await;
    match hits {
        Ok(Ok(hits)) => Json(
            hits.into_iter()
                .map(|h| serde_json::json!({"path": h.path, "snippet": h.snippet, "score": h.score}))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "search error").into_response(),
    }
}

async fn get_settings(State(st): State<Arc<AppState>>) -> Response {
    // `api_key_masked` is pre-computed at `key-set` time; the web process
    // never loads the master key or decrypts the full key.
    Json(serde_json::json!({
        "llm": {
            "provider": st.settings.llm.provider,
            "model": st.settings.llm.model,
            "api_key_masked": st.settings.llm.api_key_masked
        }
    }))
    .into_response()
}

async fn put_settings(
    State(_st): State<Arc<AppState>>,
    Json(_body): Json<serde_json::Value>,
) -> Response {
    // Deferred: settings mutation via web is not implemented; use the
    // `aicodemem key-set` CLI. Kept 501 so clients get an honest signal.
    (StatusCode::NOT_IMPLEMENTED, "use the key-set CLI").into_response()
}

async fn scan(State(_st): State<Arc<AppState>>) -> Response {
    // Deferred: no trigger channel to the daemon loop yet; be honest instead
    // of returning a fake success.
    (StatusCode::NOT_IMPLEMENTED, "manual trigger not wired; daemon scans on its interval")
        .into_response()
}

async fn status(State(st): State<Arc<AppState>>) -> Response {
    let paths = st.paths.clone();
    let gathered = tokio::task::spawn_blocking(move || -> anyhow::Result<(usize, i64, i64, i64)> {
        let wiki_pages = crate::web::routes::wiki_tree(&paths)?.len();
        let db = crate::db::Db::open(&paths.db())?;
        let count_marker = |m: &str| -> anyhow::Result<i64> {
            Ok(db.conn().query_row(
                "SELECT count(*) FROM reeval WHERE marker=?1",
                [m],
                |r| r.get(0),
            )?)
        };
        Ok((
            wiki_pages,
            count_marker("improved")?,
            count_marker("unchanged")?,
            count_marker("regressed")?,
        ))
    })
    .await;
    match gathered {
        Ok(Ok((wiki_pages, improved, unchanged, regressed))) => Json(serde_json::json!({
            "initialized": true,
            "wiki_pages": wiki_pages,
            "markers_summary": {
                "improved": improved,
                "unchanged": unchanged,
                "regressed": regressed
            },
            "version": env!("CARGO_PKG_VERSION")
        }))
        .into_response(),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "status error").into_response(),
    }
}
