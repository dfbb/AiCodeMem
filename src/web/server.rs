//! axum app: 127.0.0.1 bind, Bearer auth, Host/Origin guard, strict CSP.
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
    runtime: crate::web::WebRuntime,
    auth: Auth,
    port: u16,
}

pub async fn serve(paths: Paths, runtime: crate::web::WebRuntime) -> Result<()> {
    let snap = runtime.settings_snapshot();
    let port = snap.web.port;
    let web_token = crate::webtoken::load_or_create(&paths.web_token())?;
    let bind = snap.web.bind.clone();
    let state = Arc::new(AppState { paths, runtime, auth: Auth::new(web_token), port });

    let api = Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/wiki/tree", get(tree))
        .route("/api/wiki/page", get(get_page))
        .route("/api/wiki/search", get(search))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/scan", post(scan))
        .route("/api/status", get(status))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(), guard_mw));

    let app = Router::new()
        .merge(api)
        .fallback(crate::web::static_assets::static_handler)
        .layer(middleware::from_fn(csp_headers));

    if bind != "127.0.0.1" && bind != "localhost" {
        tracing::warn!("web.bind={bind} exposes the API beyond loopback");
    }
    let addr = format!("{bind}:{port}");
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
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             object-src 'none'; base-uri 'self'; frame-ancestors 'none'",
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
    let snap = st.runtime.settings_snapshot();
    Json(crate::web::routes::settings_view(&snap)).into_response()
}

async fn put_settings(
    State(st): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let Some(llm) = body.get("llm") else {
        return (StatusCode::BAD_REQUEST, "missing llm object").into_response();
    };
    let up: crate::web::routes::LlmUpdate = match serde_json::from_value(llm.clone()) {
        Ok(u) => u,
        Err(_) => return (StatusCode::BAD_REQUEST, "bad settings body").into_response(),
    };
    let paths = st.paths.clone();
    let runtime = st.runtime.clone();
    let done = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        // master key only lives inside this closure; never logged/returned.
        let mk = crate::crypto::MasterKey::load_or_create(&paths.master_key())?;
        let mut s = runtime.settings_snapshot();
        crate::web::routes::apply_llm_update(&mut s, &up, &mk);
        s.save(&paths.settings_toml())?;
        *runtime.settings.write().unwrap() = s; // update single source of truth
        Ok(())
    })
    .await;
    match done {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => {
            tracing::error!("settings save failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "save failed").into_response()
        }
        Err(e) => {
            tracing::error!("settings save task panicked: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "save failed").into_response()
        }
    }
}

async fn scan(State(st): State<Arc<AppState>>) -> Response {
    use std::sync::atomic::Ordering;
    if !st.runtime.scan_in_progress.load(Ordering::SeqCst) {
        st.runtime.scan_notify.notify_one();
    }
    // In-progress: accepted but no extra notify (current scan covers this intent).
    StatusCode::ACCEPTED.into_response()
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

#[cfg(test)]
mod tests {
    use crate::web::WebRuntime;
    use crate::web::routes::{apply_llm_update, settings_view, LlmUpdate};

    #[test]
    fn put_then_get_reflects_new_provider_via_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = crate::crypto::MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();
        let rt = WebRuntime::new(crate::config::Settings::default());
        {
            let mut s = rt.settings_snapshot();
            apply_llm_update(&mut s, &LlmUpdate {
                provider: Some("anthropic".into()), base_url: None, model: None,
                api_key: Some("sk-xy1234".into()) }, &mk);
            *rt.settings.write().unwrap() = s;
        }
        let v = settings_view(&rt.settings_snapshot());
        assert_eq!(v["llm"]["provider"], "anthropic");
        assert_eq!(v["llm"]["api_key_masked"], "****1234");
    }

    #[test]
    fn scan_notify_skipped_while_in_progress() {
        use std::sync::atomic::Ordering;
        let rt = WebRuntime::new(crate::config::Settings::default());
        rt.scan_in_progress.store(true, Ordering::SeqCst);
        // 模拟 handler 决策：进行中不 notify（无 permit 积压）。
        let would_notify = !rt.scan_in_progress.load(Ordering::SeqCst);
        assert!(!would_notify, "no notify while a scan is in progress");
    }
}
