//! Administrator-only sdilej.cz source (issue #799).
//!
//! `GET /api/sdilej/resolve?id=<file_id>` returns the premium stream URL of
//! one of our own sdilej.cz uploads. The URL embeds our account's session
//! token, so the endpoint answers only requests carrying the administrator
//! session cookie; everyone else gets the same 404 as for an unknown file.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use cr_infra::sdilej::StreamResolution;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

#[derive(Deserialize)]
pub struct ResolveQuery {
    #[serde(default)]
    id: String,
}

#[derive(Serialize)]
struct ResolveResponse {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    video_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

fn reply(status: StatusCode, body: ResolveResponse) -> Response {
    let mut response = (status, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        "X-Robots-Tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    response
}

fn failure(status: StatusCode, error: &'static str) -> Response {
    reply(
        status,
        ResolveResponse {
            success: false,
            video_url: None,
            error: Some(error),
        },
    )
}

pub async fn sdilej_resolve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ResolveQuery>,
) -> Response {
    let not_found = || failure(StatusCode::NOT_FOUND, "Zdroj nenalezen");
    if !state.config.admin_auth.is_admin(&headers) {
        return not_found();
    }
    let (Some(client), Ok(file_id)) = (state.sdilej.as_ref(), params.id.parse::<i32>()) else {
        return not_found();
    };

    // Only our own imported uploads can be resolved.
    let known = sqlx::query_scalar::<_, i32>(
        "SELECT file_id FROM film_sdilej_files WHERE file_id = $1 AND is_alive",
    )
    .bind(file_id)
    .fetch_optional(&state.db)
    .await;
    match known {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(file_id, error = ?e, "film_sdilej_files lookup failed");
            return failure(StatusCode::INTERNAL_SERVER_ERROR, "Chyba databáze");
        }
    }

    if let Some(url) = state.sdilej_stream_cache.get(&file_id).await {
        return reply(
            StatusCode::OK,
            ResolveResponse {
                success: true,
                video_url: Some(url),
                error: None,
            },
        );
    }

    match client.resolve_stream(file_id).await {
        Ok(StreamResolution::Stream(url)) => {
            state.sdilej_stream_cache.insert(file_id, url.clone()).await;
            reply(
                StatusCode::OK,
                ResolveResponse {
                    success: true,
                    video_url: Some(url),
                    error: None,
                },
            )
        }
        // sdilej.cz labels this "temporarily unavailable"; keep the row and
        // let the next attempt try again.
        Ok(StreamResolution::Unavailable) => {
            failure(StatusCode::NOT_FOUND, "Soubor je dočasně nedostupný")
        }
        Err(e) => {
            tracing::warn!(file_id, error = %e, "sdilej.cz stream resolution failed");
            failure(StatusCode::BAD_GATEWAY, "Zdroj se nepodařilo načíst")
        }
    }
}
