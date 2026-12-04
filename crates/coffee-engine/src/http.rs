//! HTTP plumbing: `/api/ws` streams node events; every other `/api/*` request is
//! passed verbatim to `Node::handle_http` (the same function the firmware uses);
//! anything else is the static UI.

use crate::App;
use anyhow::Result;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get};
use coffee_api::ServerMsg;
use tower_http::services::{ServeDir, ServeFile};

pub async fn serve(app: App) -> Result<()> {
    let ui = app.args.ui.clone();
    let mut router = Router::new()
        .route("/api/ws", get(ws))
        .route("/api/{*rest}", any(api))
        .with_state(app.clone());
    if ui.join("index.html").exists() {
        router = router
            .fallback_service(ServeDir::new(&ui).fallback(ServeFile::new(ui.join("index.html"))));
    } else {
        router = router.fallback(get(no_ui));
    }
    // index.html must never be served stale (it names the hashed wasm/js bundles,
    // which are immutable and can be cached forever).
    let router = router
        .layer(axum::middleware::map_response(cache_headers))
        .layer(axum::middleware::from_fn(guard));
    let listener = tokio::net::TcpListener::bind(&app.args.http).await?;
    eprintln!("[engine] UI + API on http://{}", app.args.http);
    axum::serve(listener, router).await?;
    Ok(())
}

/// The same protections as the board (`coffee_board::http::check`), for a server on localhost:
/// the API has no authentication, so a web page in the user's browser must not be able to drive
/// it (CSRF) or reach it through a hostname it controls (DNS rebinding).
/// - Host: an IP literal, `localhost`, or a `.local` name (or absent);
/// - Origin, if sent: the same as Host, or a localhost origin (any port: the emulator's lab);
/// - POST/PUT/PATCH/DELETE: `Content-Type: application/json` (a browser can't send that
///   cross-origin without a preflight, which gets no CORS grant here).
async fn guard(req: Request, next: Next) -> Response {
    match check(req.method(), req.headers()) {
        Ok(()) => next.run(req).await,
        Err((code, why)) => (code, why).into_response(),
    }
}

fn host_only(h: &str) -> &str {
    if let Some(rest) = h.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    h.rsplit_once(':').map_or(h, |(a, port)| if port.chars().all(|c| c.is_ascii_digit()) { a } else { h })
}

fn local_host(h: &str) -> bool {
    let h = host_only(h).to_ascii_lowercase();
    h == "localhost" || h.parse::<std::net::IpAddr>().is_ok() || h.ends_with(".local")
}

fn check(method: &Method, headers: &HeaderMap) -> Result<(), (StatusCode, &'static str)> {
    let get = |k: header::HeaderName| headers.get(k).and_then(|v| v.to_str().ok());
    let host = get(header::HOST);
    if host.is_some_and(|h| !local_host(h)) {
        return Err((StatusCode::MISDIRECTED_REQUEST, "unknown Host"));
    }
    if let Some(origin) = get(header::ORIGIN) {
        let o = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        let ok = o.is_some_and(|o| {
            Some(o) == host || matches!(host_only(o), "localhost" | "127.0.0.1" | "::1")
        });
        if !ok {
            return Err((StatusCode::FORBIDDEN, "cross-origin request refused"));
        }
    }
    if matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) {
        let json = get(header::CONTENT_TYPE)
            .is_some_and(|c| c.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"));
        if !json {
            return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "send Content-Type: application/json"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(header::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        m
    }

    #[test]
    fn same_origin_ui_and_tools_pass() {
        assert!(check(&Method::GET, &h(&[("host", "127.0.0.1:8080")])).is_ok());
        assert!(check(&Method::GET, &h(&[])).is_ok());
        let post = h(&[("host", "localhost:8080"), ("origin", "http://localhost:8080"), ("content-type", "application/json")]);
        assert!(check(&Method::POST, &post).is_ok());
        // the emulator's lab page on another localhost port
        let lab = h(&[("host", "127.0.0.1:8080"), ("origin", "http://127.0.0.1:8081"), ("content-type", "application/json; charset=utf-8")]);
        assert!(check(&Method::PUT, &lab).is_ok());
        assert!(check(&Method::GET, &h(&[("host", "[::1]:8080")])).is_ok());
        assert!(check(&Method::GET, &h(&[("host", "coffee.local")])).is_ok());
    }

    #[test]
    fn csrf_and_rebinding_refused() {
        let evil = h(&[("host", "127.0.0.1:8080"), ("origin", "https://evil.example"), ("content-type", "application/json")]);
        assert_eq!(check(&Method::POST, &evil).unwrap_err().0, StatusCode::FORBIDDEN);
        let simple = h(&[("host", "127.0.0.1:8080"), ("content-type", "text/plain")]);
        assert_eq!(check(&Method::POST, &simple).unwrap_err().0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let rebound = h(&[("host", "attacker.example:8080")]);
        assert_eq!(check(&Method::GET, &rebound).unwrap_err().0, StatusCode::MISDIRECTED_REQUEST);
        let null = h(&[("host", "127.0.0.1:8080"), ("origin", "null")]);
        assert!(check(&Method::GET, &null).is_err());
    }
}

async fn cache_headers(uri: Uri, mut resp: Response) -> Response {
    let p = uri.path();
    let v = if p.starts_with("/api/") {
        "no-store"
    } else if p.ends_with(".wasm") || p.ends_with(".js") || p.ends_with(".css") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static(v));
    resp
}

async fn no_ui() -> Html<&'static str> {
    Html(
        "<!doctype html><title>coffee</title><body style='font-family:system-ui;padding:2rem'>\
         <h1>coffee-engine is running</h1><p>The UI isn't built yet. Run <code>trunk build --release</code> \
         in <code>ui/</code>, or use the API at <a href='/api/status'>/api/status</a>.</p>",
    )
}

async fn api(State(app): State<App>, method: Method, uri: Uri, body: Bytes) -> Response {
    let r = app
        .node
        .lock()
        .unwrap()
        // with the query: `/api/telemetry/history?seconds=600` must reach the node as sent
        .handle_http(method.as_str(), uri.path_and_query().map_or(uri.path(), |p| p.as_str()), &body);
    Response::builder()
        .status(StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r.body))
        .unwrap()
        .into_response()
}

async fn ws(State(app): State<App>, up: WebSocketUpgrade) -> Response {
    up.on_upgrade(move |sock| ws_session(app, sock))
}

async fn ws_session(app: App, mut sock: WebSocket) {
    let mut rx = app.tx.subscribe();
    let first = serde_json::to_string(&ServerMsg::Telemetry(
        app.node.lock().unwrap().telemetry().clone(),
    ))
    .unwrap();
    if sock.send(WsMsg::Text(first.into())).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Ok(s) => if sock.send(WsMsg::Text(s.into())).await.is_err() { return },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            },
            incoming = sock.recv() => match incoming {
                Some(Ok(WsMsg::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            }
        }
    }
}
