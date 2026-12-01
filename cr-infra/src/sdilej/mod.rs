//! Authenticated sdilej.cz client (issue #799).
//!
//! Films we uploaded to sdilej.cz are streamed through our premium account:
//! the authenticated file detail page embeds a range-capable
//! `https://dataN.sdilej.cz/sdilej_profi.php?id=<id>&stream=1&session=<token>`
//! URL that is not bound to the requesting IP. The anonymous
//! `download_free_stream.php` variant is unusable for whole films (after one IP
//! downloads ~50 % of a file it receives empty responses for that file), and
//! anonymous detail pages redirect to the homepage from datacenter IPs.
//!
//! Only the `SDILEJ` cookie returned by the login form is needed; it is cached
//! and refreshed transparently when a detail page shows a logged-out view.

use std::time::Duration;

use tokio::sync::Mutex;

const BASE_URL: &str = "https://sdilej.cz";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/145.0.0.0 Safari/537.36";
const SESSION_COOKIE: &str = "SDILEJ";
const UNAVAILABLE_MARKER: &str = "Detail souboru se nepodařilo načíst";

#[derive(Debug, thiserror::Error)]
pub enum SdilejError {
    #[error("sdilej.cz request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("sdilej.cz login failed: {0}")]
    LoginFailed(String),
    #[error("sdilej.cz detail page has no stream for file {0}")]
    NoStream(i32),
}

/// Outcome of resolving one file id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamResolution {
    /// Direct, range-capable premium stream URL (expires after a while).
    Stream(String),
    /// sdilej.cz shows "file detail could not be loaded" — deleted or
    /// temporarily unavailable; callers should not treat it as permanent.
    Unavailable,
}

/// What a fetched detail page tells us.
#[derive(Debug, PartialEq, Eq)]
enum DetailPage {
    Stream(String),
    Unavailable,
    LoggedOut,
}

pub struct SdilejClient {
    http: reqwest::Client,
    email: String,
    password: String,
    /// Cached `SDILEJ` cookie value. The mutex also serialises logins.
    session: Mutex<Option<String>>,
}

impl std::fmt::Debug for SdilejClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SdilejClient")
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

impl SdilejClient {
    pub fn new(email: String, password: String) -> Result<Self, SdilejError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            // The login response carries the session cookie on a 302, and a
            // logged-out detail page from a datacenter IP redirects home.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            email,
            password,
            session: Mutex::new(None),
        })
    }

    /// Resolve the premium stream URL for `file_id`, logging in (again) when
    /// needed.
    pub async fn resolve_stream(&self, file_id: i32) -> Result<StreamResolution, SdilejError> {
        let mut session = self.session.lock().await;
        let had_session = session.is_some();
        if session.is_none() {
            *session = Some(self.login().await?);
        }
        let cookie = session.clone().unwrap_or_default();
        match self.fetch_detail(file_id, &cookie).await? {
            DetailPage::Stream(url) => return Ok(StreamResolution::Stream(url)),
            DetailPage::Unavailable => return Ok(StreamResolution::Unavailable),
            DetailPage::LoggedOut if !had_session => return Err(SdilejError::NoStream(file_id)),
            DetailPage::LoggedOut => {}
        }
        tracing::info!("sdilej.cz session expired, logging in again");
        let fresh = self.login().await?;
        *session = Some(fresh.clone());
        match self.fetch_detail(file_id, &fresh).await? {
            DetailPage::Stream(url) => Ok(StreamResolution::Stream(url)),
            DetailPage::Unavailable => Ok(StreamResolution::Unavailable),
            DetailPage::LoggedOut => Err(SdilejError::NoStream(file_id)),
        }
    }

    async fn fetch_detail(&self, file_id: i32, cookie: &str) -> Result<DetailPage, SdilejError> {
        // The slug segment is ignored by sdilej.cz; any value works.
        let response = self
            .http
            .get(format!("{BASE_URL}/{file_id}/video"))
            .header(
                reqwest::header::COOKIE,
                format!("{SESSION_COOKIE}={cookie}"),
            )
            .send()
            .await?;
        if response.status().is_redirection() {
            return Ok(DetailPage::LoggedOut);
        }
        let body = response.error_for_status()?.text().await?;
        Ok(parse_detail(&body, file_id))
    }

    async fn login(&self) -> Result<String, SdilejError> {
        let prime = self
            .http
            .get(format!("{BASE_URL}/prihlasit"))
            .send()
            .await?;
        let prime_cookies = cookie_pairs(prime.headers()).join("; ");
        let response = self
            .http
            .post(format!("{BASE_URL}/sql.php"))
            .header(reqwest::header::REFERER, format!("{BASE_URL}/prihlasit"))
            .header(reqwest::header::COOKIE, prime_cookies)
            .form(&[
                ("login", self.email.as_str()),
                ("heslo", self.password.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        cookie_pairs(response.headers())
            .into_iter()
            .find_map(|pair| {
                pair.strip_prefix(SESSION_COOKIE)
                    .and_then(|rest| rest.strip_prefix('='))
                    .filter(|value| !value.is_empty() && *value != "deleted")
                    .map(str::to_string)
            })
            .ok_or_else(|| SdilejError::LoginFailed(format!("no session cookie (HTTP {status})")))
    }
}

/// `name=value` pairs from every `Set-Cookie` header.
fn cookie_pairs(headers: &reqwest::header::HeaderMap) -> Vec<String> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(|pair| pair.trim().to_string())
        .collect()
}

fn parse_detail(body: &str, file_id: i32) -> DetailPage {
    if let Some(url) = extract_profi_url(body, file_id) {
        return DetailPage::Stream(url);
    }
    if body.contains(UNAVAILABLE_MARKER) {
        return DetailPage::Unavailable;
    }
    DetailPage::LoggedOut
}

/// Find `https://dataN.sdilej.cz/sdilej_profi.php?id=<file_id>&stream=1&session=<hex>`.
fn extract_profi_url(body: &str, file_id: i32) -> Option<String> {
    let needle = format!("/sdilej_profi.php?id={file_id}&stream=1&session=");
    let mut offset = 0;
    while let Some(found) = body[offset..].find(&needle) {
        let at = offset + found;
        offset = at + needle.len();
        let start = body[..at].rfind("https://")?;
        let host = &body[start + "https://".len()..at];
        let valid_host = host
            .strip_prefix("data")
            .and_then(|rest| rest.strip_suffix(".sdilej.cz"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        let token_len = body[offset..]
            .bytes()
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if valid_host && token_len >= 32 {
            return Some(body[start..offset + token_len].to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "88816cb26656ec0dcae1e3ad154af41dca2ce30eb0d0f515";

    #[test]
    fn extracts_premium_stream_url_for_the_requested_file() {
        let body = format!(
            r#"<a href="https://data4.sdilej.cz/sdilej_profi.php?id=34661854&amp;x.mp4">
               <source src="https://data4.sdilej.cz/sdilej_profi.php?id=34661854&stream=1&session={TOKEN}" type="video/mp4" />"#
        );
        assert_eq!(
            parse_detail(&body, 34661854),
            DetailPage::Stream(format!(
                "https://data4.sdilej.cz/sdilej_profi.php?id=34661854&stream=1&session={TOKEN}"
            ))
        );
    }

    #[test]
    fn ignores_other_files_foreign_hosts_and_empty_tokens() {
        let other = format!(
            r#"src="https://data4.sdilej.cz/sdilej_profi.php?id=1&stream=1&session={TOKEN}""#
        );
        assert_eq!(parse_detail(&other, 2), DetailPage::LoggedOut);
        let foreign =
            format!(r#"src="https://evil.example/sdilej_profi.php?id=2&stream=1&session={TOKEN}""#);
        assert_eq!(parse_detail(&foreign, 2), DetailPage::LoggedOut);
        let empty = r#"src="https://data4.sdilej.cz/sdilej_profi.php?id=2&stream=1&session=""#;
        assert_eq!(parse_detail(empty, 2), DetailPage::LoggedOut);
    }

    #[test]
    fn anonymous_page_counts_as_logged_out_and_missing_file_as_unavailable() {
        let anonymous = r#"<source src="https://data4.sdilej.cz/download_free_stream.php?id=5&stream=1&session=" />"#;
        assert_eq!(parse_detail(anonymous, 5), DetailPage::LoggedOut);
        let missing = "<p>Detail souboru se nepodařilo načíst (dočasně nedostupné).</p>";
        assert_eq!(parse_detail(missing, 5), DetailPage::Unavailable);
    }

    #[test]
    fn collects_cookie_pairs_from_set_cookie_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            reqwest::header::SET_COOKIE,
            "PHPSESSID=abc; path=/; HttpOnly".parse().unwrap(),
        );
        headers.append(
            reqwest::header::SET_COOKIE,
            "SDILEJ=xyz; expires=Fri, 28 Nov 2036 22:16:59 GMT"
                .parse()
                .unwrap(),
        );
        assert_eq!(cookie_pairs(&headers), vec!["PHPSESSID=abc", "SDILEJ=xyz"]);
    }
}
