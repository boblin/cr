//! A single administrator identity supplied through secrets, separate from
//! future public user registration. Every /admin route, including the fallback,
//! passes through this middleware before its handler can run.
//!
//! Browsers only resend Basic credentials below `/admin`, so a successful
//! administrator request also receives a signed, HttpOnly `cr_admin` cookie.
//! Public pages use [`AdminAuth::is_admin`] to show administrator-only
//! extras (issue #799) without ever challenging anonymous visitors.

use std::sync::Arc;

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct AdminAuth {
    credentials: Option<Arc<Credentials>>,
    verifications: Arc<Semaphore>,
}

struct Credentials {
    username_digest: [u8; 32],
    password_hash: String,
    /// HMAC key for the session cookie. Derived from the secret password
    /// hash, so changing the password invalidates every issued cookie.
    session_key: [u8; 32],
}

const SESSION_COOKIE: &str = "cr_admin";
const SESSION_TTL_SECS: u64 = 30 * 24 * 3600;
/// Script-readable hint that only toggles the header logout button. It grants
/// nothing: every privileged check uses the signed HttpOnly session cookie.
const UI_HINT_COOKIE: &str = "cr_admin_ui";
/// Set by logout. Browsers keep resending cached Basic credentials, so the
/// next /admin request shows a plain "logged out" page (clearing the marker)
/// instead of silently starting a new session. It must not answer 401: Chrome
/// does not store cookies from a 401 that opens the password dialog, so the
/// marker would survive and lock the administrator out.
const LOGOUT_MARKER_COOKIE: &str = "cr_admin_logout";

impl std::fmt::Debug for AdminAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminAuth")
            .field("configured", &self.credentials.is_some())
            .finish()
    }
}

impl AdminAuth {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::new(
            &std::env::var("ADMIN_AUTH_USERNAME").unwrap_or_default(),
            &std::env::var("ADMIN_AUTH_PASSWORD_HASH").unwrap_or_default(),
        )
    }

    fn new(username: &str, password_hash: &str) -> anyhow::Result<Self> {
        let credentials = if username.is_empty() && password_hash.is_empty() {
            None
        } else {
            anyhow::ensure!(
                !username.is_empty() && !username.contains(':') && !password_hash.is_empty(),
                "ADMIN_AUTH_USERNAME and ADMIN_AUTH_PASSWORD_HASH must both be configured"
            );
            let parsed = PasswordHash::new(password_hash).map_err(|_| {
                anyhow::anyhow!("ADMIN_AUTH_PASSWORD_HASH must be a valid Argon2id hash")
            })?;
            anyhow::ensure!(
                parsed.algorithm.as_str() == "argon2id"
                    && parsed.salt.is_some()
                    && parsed.hash.is_some(),
                "ADMIN_AUTH_PASSWORD_HASH must be a complete Argon2id hash"
            );
            Some(Arc::new(Credentials {
                username_digest: Sha256::digest(username.as_bytes()).into(),
                password_hash: password_hash.to_string(),
                session_key: Sha256::new()
                    .chain_update(b"cr-admin-session\0")
                    .chain_update(password_hash.as_bytes())
                    .finalize()
                    .into(),
            }))
        };
        Ok(Self {
            credentials,
            // Bound memory-intensive verification on the small production host.
            verifications: Arc::new(Semaphore::new(2)),
        })
    }
}

impl AdminAuth {
    /// True when the request carries a valid, unexpired administrator
    /// session cookie. Never challenges; anonymous visitors simply get false.
    pub fn is_admin(&self, headers: &HeaderMap) -> bool {
        let Some(credentials) = &self.credentials else {
            return false;
        };
        cookie_values(headers, SESSION_COOKIE)
            .any(|token| verify_session(&credentials.session_key, token, unix_now()))
    }
}

/// Values of every cookie called `name` in the request's `Cookie` headers.
fn cookie_values<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(move |pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn session_mac(key: &[u8; 32], expires: u64) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(format!("cr-admin:{expires}").as_bytes());
    mac
}

fn sign_session(key: &[u8; 32], expires: u64) -> String {
    let tag = session_mac(key, expires).finalize().into_bytes();
    let hex: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{expires}.{hex}")
}

fn verify_session(key: &[u8; 32], token: &str, now: u64) -> bool {
    let Some((expires, hex)) = token.split_once('.') else {
        return false;
    };
    let Ok(expires) = expires.parse::<u64>() else {
        return false;
    };
    if expires <= now || hex.len() != 64 {
        return false;
    }
    let Some(tag) = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    session_mac(key, expires).verify_slice(&tag).is_ok()
}

fn ui_hint_cookie() -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{UI_HINT_COOKIE}=1; Path=/; Max-Age={SESSION_TTL_SECS}; Secure; SameSite=Lax"
    ))
    .expect("UI hint cookie is ASCII")
}

/// `POST /odhlasit` — ends the administrator session and returns to `next`.
pub async fn logout(
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<LogoutForm>,
) -> Response {
    if headers
        .get("Sec-Fetch-Site")
        .is_some_and(|value| value == "cross-site")
    {
        return private((
            StatusCode::FORBIDDEN,
            "Odhlášení musí proběhnout z tohoto webu.",
        ));
    }
    let mut response = private((
        StatusCode::SEE_OTHER,
        [(header::LOCATION, safe_return_path(form.next.as_deref()))],
    ));
    let cookies = response.headers_mut();
    for cookie in [
        format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax"),
        format!("{UI_HINT_COOKIE}=; Path=/; Max-Age=0; Secure; SameSite=Lax"),
        format!(
            "{LOGOUT_MARKER_COOKIE}=1; Path=/admin; Max-Age=31536000; HttpOnly; Secure; SameSite=Lax"
        ),
    ] {
        cookies.append(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("logout cookies are ASCII"),
        );
    }
    response
}

#[derive(serde::Deserialize)]
pub struct LogoutForm {
    next: Option<String>,
}

/// Only same-site absolute paths; anything else (including `//host` and
/// `/\host`, which browsers treat as other origins) falls back to `/`.
fn safe_return_path(next: Option<&str>) -> String {
    match next {
        Some(path)
            if path.starts_with('/')
                && !path.starts_with("//")
                && !path.starts_with("/\\")
                && !path.chars().any(|c| c.is_control())
                && !is_admin_path(path.split(['?', '#']).next().unwrap_or(path)) =>
        {
            path.to_string()
        }
        _ => "/".to_string(),
    }
}

fn session_cookie(key: &[u8; 32]) -> HeaderValue {
    let token = sign_session(key, unix_now() + SESSION_TTL_SECS);
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; Path=/; Max-Age={SESSION_TTL_SECS}; HttpOnly; Secure; SameSite=Lax"
    ))
    .expect("session cookie is ASCII")
}

/// Used by the stdin-only setup command; never accepts a password in argv.
pub fn hash_password(password: &[u8]) -> anyhow::Result<String> {
    anyhow::ensure!(
        !password.is_empty(),
        "The administrator password cannot be empty"
    );
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
        .map_err(|_| anyhow::anyhow!("Cannot generate administrator password salt"))?;
    Argon2::default()
        .hash_password(password, &salt)
        .map(|hash| hash.to_string())
        .map_err(|_| anyhow::anyhow!("Cannot hash administrator password"))
}

fn is_admin_path(path: &str) -> bool {
    let matches = |path: &str| path == "/admin" || path.starts_with("/admin/");
    if matches(path) {
        return true;
    }
    // Protect encoded spellings as well, even when they reach the fallback.
    urlencoding::decode(path).is_ok_and(|decoded| matches(&decoded))
}

fn credentials(headers: &HeaderMap) -> Option<(Vec<u8>, Vec<u8>)> {
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return None;
    }
    let (scheme, value) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") || value.len() > 4096 {
        return None;
    }
    let decoded = STANDARD.decode(value).ok()?;
    let delimiter = decoded.iter().position(|byte| *byte == b':')?;
    Some((
        decoded[..delimiter].to_vec(),
        decoded[delimiter + 1..].to_vec(),
    ))
}

fn private(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Authorization"));
    headers.insert(
        "X-Robots-Tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    headers.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    response
}

fn logged_out_page() -> Response {
    private((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><html lang=\"cs\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <link rel=\"icon\" href=\"/static/favicon.svg\" type=\"image/svg+xml\">\
         <title>Odhlášeno</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem\">\
         <h1>Byl jste odhlášen z administrace</h1>\
         <p><a href=\"/admin/\">Přihlásit znovu</a> · <a href=\"/\">Zpět na web</a></p>\
         </body></html>",
    ))
}

fn challenge() -> Response {
    let mut response = private((
        StatusCode::UNAUTHORIZED,
        "Pro vstup do administrace se přihlaste.",
    ));
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Administration\", charset=\"UTF-8\""),
    );
    response
}

fn same_origin_write(request: &Request) -> bool {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return true;
    }
    if request
        .headers()
        .get("Sec-Fetch-Site")
        .is_some_and(|value| value == "cross-site")
    {
        return false;
    }
    let Some(origin) = request.headers().get(header::ORIGIN) else {
        // Non-browser clients supply Basic credentials explicitly.
        return true;
    };
    let origin = origin
        .to_str()
        .ok()
        .and_then(|value| value.parse::<axum::http::Uri>().ok());
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    origin.is_some_and(|origin| {
        matches!(origin.scheme_str(), Some("http" | "https"))
            && origin.authority().map(|authority| authority.as_str()) == host
            && host.is_some()
    })
}

pub async fn require_admin(
    State(auth): State<AdminAuth>,
    request: Request,
    next: Next,
) -> Response {
    if !is_admin_path(request.uri().path()) {
        return next.run(request).await;
    }
    let Some(expected) = auth.credentials.clone() else {
        return private((
            StatusCode::SERVICE_UNAVAILABLE,
            "Přihlášení do administrace zatím není nastavené.",
        ));
    };
    if cookie_values(request.headers(), LOGOUT_MARKER_COOKIE)
        .next()
        .is_some()
    {
        let mut response = logged_out_page();
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "cr_admin_logout=; Path=/admin; Max-Age=0; HttpOnly; Secure; SameSite=Lax",
            ),
        );
        return response;
    }
    let Some((username, password)) = credentials(request.headers()) else {
        return challenge();
    };
    let Ok(permit) = auth.verifications.try_acquire_owned() else {
        let mut response = private((
            StatusCode::SERVICE_UNAVAILABLE,
            "Přihlášení právě zpracovává jiný požadavek. Zkuste to znovu.",
        ));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return response;
    };
    let session_key = expected.session_key;
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let digest: [u8; 32] = Sha256::digest(username).into();
        let valid_username = bool::from(digest.ct_eq(&expected.username_digest));
        let valid_password = PasswordHash::new(&expected.password_hash)
            .is_ok_and(|hash| Argon2::default().verify_password(&password, &hash).is_ok());
        valid_username && valid_password
    })
    .await
    .unwrap_or(false);
    if !verified {
        return challenge();
    }
    if !same_origin_write(&request) {
        return private((
            StatusCode::FORBIDDEN,
            "Požadavek musí pocházet z administrace tohoto webu.",
        ));
    }
    let mut response = private(next.run(request).await);
    response
        .headers_mut()
        .append(header::SET_COOKIE, session_cookie(&session_key));
    response
        .headers_mut()
        .append(header::SET_COOKIE, ui_hint_cookie());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware, routing::get};
    use tower::ServiceExt;

    const USERNAME: &str = "admin@example.test";
    const PASSWORD: &str = "a-password-used-only-in-tests";

    fn configured() -> AdminAuth {
        static HASH: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| hash_password(PASSWORD.as_bytes()).unwrap());
        AdminAuth::new(USERNAME, &HASH).unwrap()
    }

    fn app(auth: AdminAuth) -> Router {
        Router::new()
            .route("/", get(|| async { "public" }))
            .route("/administrator", get(|| async { "public" }))
            .route(
                "/admin",
                get(|| async { "private" }).post(|| async { "changed" }),
            )
            .route("/admin/data.json", get(|| async { "private" }))
            .fallback(|| async { (StatusCode::NOT_FOUND, "missing") })
            .layer(middleware::from_fn_with_state(auth, require_admin))
    }

    fn authenticated(path: &str, username: &str, password: &str) -> axum::http::request::Builder {
        axum::http::Request::builder().uri(path).header(
            header::AUTHORIZATION,
            format!(
                "Basic {}",
                STANDARD.encode(format!("{username}:{password}"))
            ),
        )
    }

    #[tokio::test]
    async fn every_admin_path_and_method_is_protected_including_unknown_and_encoded_paths() {
        let app = app(configured());
        for path in [
            "/admin",
            "/admin/",
            "/admin/data.json",
            "/admin/future/nested",
            "/admin%2Fdata.json",
            "/%61dmin",
        ] {
            for method in [
                Method::GET,
                Method::POST,
                Method::HEAD,
                Method::DELETE,
                Method::OPTIONS,
            ] {
                let request = axum::http::Request::builder()
                    .uri(path)
                    .method(method)
                    .body(Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "private, no-store"
                );
                assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
            }
        }
    }

    fn cookie_headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        headers
    }

    #[tokio::test]
    async fn successful_admin_login_issues_a_session_cookie_recognised_site_wide() {
        let auth = configured();
        let response = app(auth.clone())
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("Secure"));
        let pair = set_cookie.split(';').next().unwrap();
        assert!(auth.is_admin(&cookie_headers(&format!("theme=dark; {pair}"))));

        let failed = app(auth)
            .oneshot(
                authenticated("/admin", USERNAME, "wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!failed.headers().contains_key(header::SET_COOKIE));
    }

    fn set_cookies(response: &Response) -> Vec<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn login_also_sets_the_ui_hint_cookie() {
        let response = app(configured())
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookies = set_cookies(&response);
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("cr_admin=") && c.contains("HttpOnly"))
        );
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("cr_admin_ui=1") && !c.contains("HttpOnly"))
        );
    }

    #[tokio::test]
    async fn logout_clears_the_session_and_forces_one_fresh_password_prompt() {
        let auth = configured();
        let logout_app = Router::new().route("/odhlasit", axum::routing::post(logout));
        let response = logout_app
            .clone()
            .oneshot(
                axum::http::Request::post("/odhlasit")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("next=%2Ffilmy-online%2Flvi-kral%2F"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/filmy-online/lvi-kral/"
        );
        let cookies = set_cookies(&response);
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("cr_admin=;") && c.contains("Max-Age=0"))
        );
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("cr_admin_ui=;") && c.contains("Max-Age=0"))
        );
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("cr_admin_logout=1") && c.contains("Path=/admin"))
        );

        // While the marker exists, cached Basic credentials only reach a
        // "logged out" page (no new session) that clears the marker…
        let challenged = app(auth.clone())
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .header(header::COOKIE, "cr_admin_logout=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Never 401 here: Chrome drops cookies from a 401 that opens the
        // password dialog, which would keep the marker forever (lockout).
        assert_eq!(challenged.status(), StatusCode::OK);
        assert!(!challenged.headers().contains_key(header::WWW_AUTHENTICATE));
        let marker_page = set_cookies(&challenged);
        assert!(
            marker_page
                .iter()
                .any(|c| c.starts_with("cr_admin_logout=;"))
        );
        assert!(
            !marker_page
                .iter()
                .any(|c| c.starts_with("cr_admin=") || c.starts_with("cr_admin_ui=1"))
        );
        // …so the next /admin request logs in normally.
        let again = app(auth)
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::OK);

        let cross_site = logout_app
            .oneshot(
                axum::http::Request::post("/odhlasit")
                    .header("Sec-Fetch-Site", "cross-site")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn logout_returns_only_to_safe_same_site_paths() {
        assert_eq!(
            safe_return_path(Some("/filmy-online/x/?a=1")),
            "/filmy-online/x/?a=1"
        );
        for unsafe_next in [
            None,
            Some(""),
            Some("https://evil.example/"),
            Some("//evil.example/"),
            Some("/\\evil.example/"),
            Some("/admin/"),
            Some("/admin?x=1"),
            Some("/a\nb"),
        ] {
            assert_eq!(safe_return_path(unsafe_next), "/", "{unsafe_next:?}");
        }
    }

    #[test]
    fn forged_expired_or_foreign_session_cookies_are_rejected() {
        let auth = configured();
        let key = auth.credentials.as_ref().unwrap().session_key;
        let now = unix_now();
        let valid = sign_session(&key, now + 60);
        assert!(verify_session(&key, &valid, now));
        assert!(!verify_session(&key, &sign_session(&key, now - 1), now));
        let (expires, tag) = valid.split_once('.').unwrap();
        let later = format!("{}.{tag}", expires.parse::<u64>().unwrap() + 1);
        assert!(!verify_session(&key, &later, now));
        assert!(!verify_session(&[7; 32], &valid, now));
        for garbage in ["", "abc", "1.2", "9999999999.zz"] {
            assert!(!verify_session(&key, garbage, now));
        }
        let other = AdminAuth::new(USERNAME, &hash_password(b"another").unwrap()).unwrap();
        assert!(!other.is_admin(&cookie_headers(&format!("cr_admin={valid}"))));
        let unconfigured = AdminAuth::new("", "").unwrap();
        assert!(!unconfigured.is_admin(&cookie_headers(&format!("cr_admin={valid}"))));
    }

    #[tokio::test]
    async fn correct_credentials_unlock_admin_and_incorrect_credentials_do_not() {
        let app = app(configured());
        for (username, password, status) in [
            (USERNAME, PASSWORD, StatusCode::OK),
            (USERNAME, "wrong", StatusCode::UNAUTHORIZED),
            ("other", PASSWORD, StatusCode::UNAUTHORIZED),
        ] {
            let response = app
                .clone()
                .oneshot(
                    authenticated("/admin", username, password)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
        }
    }

    #[tokio::test]
    async fn malformed_or_ambiguous_authorization_never_reaches_admin() {
        let app = app(configured());
        for authorization in ["Basic !!!", "Bearer abc", "Basic ", "Basic bm8tY29sb24="] {
            let request = axum::http::Request::builder()
                .uri("/admin")
                .header(header::AUTHORIZATION, authorization)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let mut request = authenticated("/admin", USERNAME, PASSWORD)
            .body(Body::empty())
            .unwrap();
        request
            .headers_mut()
            .append(header::AUTHORIZATION, HeaderValue::from_static("Basic !!!"));
        assert_eq!(
            app.oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn excess_verifications_are_bounded_without_blocking_public_requests() {
        let auth = configured();
        let _first = auth.verifications.clone().acquire_owned().await.unwrap();
        let _second = auth.verifications.clone().acquire_owned().await.unwrap();
        let app = app(auth);
        let response = app
            .clone()
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_pages_stay_public_and_missing_secrets_never_open_admin() {
        let app = app(AdminAuth::new("", "").unwrap());
        for path in ["/", "/administrator"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
        }
        let response = app
            .oneshot(
                authenticated("/admin", USERNAME, PASSWORD)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn cross_site_writes_are_rejected_even_with_valid_browser_credentials() {
        let app = app(configured());
        for (origin, status) in [
            ("https://example.test", StatusCode::OK),
            ("https://other.test", StatusCode::FORBIDDEN),
            ("null", StatusCode::FORBIDDEN),
        ] {
            let request = authenticated("/admin", USERNAME, PASSWORD)
                .method(Method::POST)
                .header(header::HOST, "example.test")
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
    }

    #[test]
    fn configuration_requires_a_complete_argon2id_hash_and_debug_redacts_credentials() {
        assert!(AdminAuth::new(USERNAME, "plaintext-is-not-a-hash").is_err());
        assert!(AdminAuth::new("", &hash_password(PASSWORD.as_bytes()).unwrap()).is_err());
        let debug = format!("{:?}", configured());
        assert!(!debug.contains(USERNAME));
        assert!(!debug.contains("argon2id"));
        assert!(!debug.contains(PASSWORD));
    }
}
