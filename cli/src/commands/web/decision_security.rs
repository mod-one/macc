//! Remote browser pairing and script authentication.
use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, Method, Request, StatusCode},
    middleware::{from_fn_with_state, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Router,
};
use macc_core::{MaccError, Result};
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::IsTerminal,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const PAIR_TTL: Duration = Duration::from_secs(300);
const SESSION_SECONDS: u64 = 86400;
const MAX_ATTEMPTS: u8 = 5;
const COOKIE: &str = "__Host-macc_session";
const TOKEN_HELP: &str = "Set a remote credential before starting MACC: export MACC_WEB_ACCESS_TOKEN=\"$(openssl rand -hex 32)\"";

pub(super) struct Access {
    token: Option<String>,
    pairing: bool,
    code: Option<String>,
    window: Instant,
    failures: u8,
    sessions: HashMap<String, Instant>,
}

impl Access {
    pub fn interactive() -> Result<Self> {
        Self::from_env(std::io::stderr().is_terminal())
    }

    pub fn from_env(interactive: bool) -> Result<Self> {
        let token = std::env::var("MACC_WEB_ACCESS_TOKEN").ok();
        if let Some(value) = &token {
            if !(32..=128).contains(&value.len())
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(MaccError::Validation(format!(
                    "Invalid MACC_WEB_ACCESS_TOKEN. {TOKEN_HELP}"
                )));
            }
        } else if !interactive {
            return Err(MaccError::Validation(TOKEN_HELP.into()));
        }
        Ok(Self {
            token,
            pairing: interactive,
            code: None,
            window: Instant::now(),
            failures: 0,
            sessions: HashMap::new(),
        })
    }

    fn refresh(&mut self, now: Instant) {
        self.sessions.retain(|_, expiry| *expiry > now);
        if now.duration_since(self.window) >= PAIR_TTL {
            self.window = now;
            self.failures = 0;
            self.code = None;
        }
        if self.pairing && self.failures < MAX_ATTEMPTS && self.code.is_none() {
            let code = Uuid::new_v4().simple().to_string()[..10].to_owned();
            eprintln!("Connect this device · pairing code: {code} (single use, up to 5 minutes)");
            self.code = Some(code);
        }
    }

    fn authenticate(&mut self, input: &str, now: Instant) -> Option<String> {
        self.refresh(now);
        if self.failures >= MAX_ATTEMPTS {
            return None;
        }
        let paired = matches_secret(&self.code, input);
        if !paired && !matches_secret(&self.token, input) {
            self.failures += 1;
            return None;
        }
        if paired {
            self.code = None;
        }
        let session = Uuid::new_v4().simple().to_string();
        self.sessions
            .insert(session.clone(), now + Duration::from_secs(SESSION_SECONDS));
        Some(session)
    }
}

fn matches_secret(secret: &Option<String>, input: &str) -> bool {
    secret.as_ref().is_some_and(|s| {
        s.len() == input.len()
            && s.bytes()
                .zip(input.bytes())
                .fold(0u8, |d, (a, b)| d | (a ^ b))
                == 0
    })
}

#[derive(Clone)]
struct Gate {
    access: Arc<Mutex<Access>>,
    origin: String,
}

pub(super) fn protect(app: Router, mut access: Access, origin: String) -> Router {
    access.refresh(Instant::now());
    let gate = Gate {
        access: Arc::new(Mutex::new(access)),
        origin,
    };
    let auth = Router::new()
        .route("/connection", get(connection).post(login))
        .route("/connection/logout", post(logout))
        .with_state(gate.clone());
    app.layer(from_fn_with_state(gate, authorize)).merge(auth)
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|s| s.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v)
}

fn same_origin(headers: &HeaderMap, gate: &Gate) -> bool {
    headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(gate.origin.as_str())
}

async fn authorize(State(gate): State<Gate>, req: Request<Body>, next: Next) -> Response {
    let h = req.headers();
    let (bearer, session) = {
        let access = gate.access.lock().unwrap();
        let bearer = h
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .is_some_and(|token| matches_secret(&access.token, token));
        (
            bearer,
            cookie(h)
                .and_then(|c| access.sessions.get(c))
                .is_some_and(|e| *e > Instant::now()),
        )
    };
    if !session && !bearer {
        if req.method() == Method::GET && !req.uri().path().starts_with("/api/") {
            return Redirect::to("/connection").into_response();
        }
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({"error":{"code":"AUTH_REQUIRED","category":"authentication","message":"Connect this device at /connection"}})),
        )
            .into_response();
    }
    if (h.contains_key(header::ORIGIN)
        || (!bearer && !matches!(*req.method(), Method::GET | Method::HEAD)))
        && !same_origin(h, &gate)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

fn page(form: &str) -> Response {
    ([(header::CACHE_CONTROL,"no-store"),(header::CONTENT_SECURITY_POLICY,"default-src 'none'; form-action 'self'; frame-ancestors 'none'; style-src 'unsafe-inline'")],
        Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Connect to MACC</title><style>body{{font:1rem system-ui;max-width:28rem;margin:14vh auto;padding:1.5rem;color-scheme:light dark}}input,button{{font:inherit;padding:.6rem;margin:.5rem 0}}input{{display:block;width:90%}}</style><main><h1>Connect to MACC</h1>{form}</main></html>"#))).into_response()
}
const LOGIN: &str = r#"<form method="post" action="/connection"><label>Terminal pairing code or access token<input type="password" name="credential" maxlength="128" autocomplete="one-time-code" autofocus required></label><button>Connect this device</button></form>"#;

async fn connection(State(gate): State<Gate>, headers: HeaderMap) -> Response {
    let mut access = gate.access.lock().unwrap();
    access.refresh(Instant::now());
    if cookie(&headers).is_some_and(|id| access.sessions.contains_key(id)) {
        page(
            r#"<p>This device is connected.</p><a href="/">Open project</a><form method="post" action="/connection/logout"><button>Disconnect this device</button></form>"#,
        )
    } else {
        page(LOGIN)
    }
}

#[derive(Deserialize)]
struct Credential {
    credential: String,
}
async fn login(
    State(gate): State<Gate>,
    headers: HeaderMap,
    Form(form): Form<Credential>,
) -> Response {
    if !same_origin(&headers, &gate) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut access = gate.access.lock().unwrap();
    let Some(id) = access.authenticate(form.credential.trim(), Instant::now()) else {
        let (status, msg) = if access.failures >= MAX_ATTEMPTS {
            (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Wait five minutes and reopen this page.",
            )
        } else {
            (
                StatusCode::UNAUTHORIZED,
                "Code or token invalid. Check the latest code in the terminal.",
            )
        };
        return (status, page(&format!("<p>{msg}</p>{LOGIN}"))).into_response();
    };
    ([(header::SET_COOKIE,format!("{COOKIE}={id}; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_SECONDS}"))], Redirect::to("/")).into_response()
}

async fn logout(State(gate): State<Gate>, headers: HeaderMap) -> Response {
    if !same_origin(&headers, &gate) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(id) = cookie(&headers) {
        gate.access.lock().unwrap().sessions.remove(id);
    }
    (
        [(
            header::SET_COOKIE,
            format!("{COOKIE}=; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"),
        )],
        Redirect::to("/connection"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;
    fn access() -> Access {
        Access {
            token: Some("t".repeat(32)),
            pairing: true,
            code: Some("fresh".into()),
            window: Instant::now(),
            failures: 0,
            sessions: HashMap::new(),
        }
    }
    #[test]
    fn code_expires_is_rate_limited_and_is_single_use() {
        let mut a = access();
        let now = a.window;
        assert!(a.authenticate("fresh", now).is_some());
        assert!(a.authenticate("fresh", now).is_none());
        let next = a.code.clone().unwrap();
        for _ in 1..MAX_ATTEMPTS {
            assert!(a.authenticate("wrong", now).is_none());
        }
        assert!(a.authenticate(&next, now).is_none());
        assert!(a.authenticate(&next, now + PAIR_TTL).is_none());
    }
    #[tokio::test]
    async fn remote_gate_guards_api_and_pages_and_revokes_browser_sessions() {
        let origin = "https://project.test";
        let app = protect(
            Router::new()
                .route("/api/test", get(|| async { "ok" }))
                .fallback(|| async { "assets" }),
            access(),
            origin.into(),
        );
        let call = |method, uri, origin: &str, cookie: &str, body: &str| {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::ORIGIN, origin)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))
                .unwrap();
            app.clone().oneshot(req)
        };
        assert_eq!(
            call("GET", "/", origin, "", "").await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            call("GET", "/api/test", origin, "", "")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                "POST",
                "/connection",
                "https://other.test",
                "",
                "credential=fresh"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        let response = call("POST", "/connection", origin, "", "credential=fresh")
            .await
            .unwrap();
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert_eq!(
            call("GET", "/api/test", origin, cookie, "")
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            call("GET", "/api/test", "https://other.test", cookie, "")
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call("POST", "/connection/logout", origin, cookie, "")
                .await
                .unwrap()
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            call("GET", "/api/test", origin, cookie, "")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/test")
                    .header(header::AUTHORIZATION, format!("Bearer {}", "t".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
    }
}
