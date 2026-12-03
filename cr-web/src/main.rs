use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use cr_infra::r2::{R2Client, R2Config};
use cr_infra::repositories::{
    PgLandmarkRepository, PgMunicipalityRepository, PgOrpRepository, PgPhotoRepository,
    PgPoolRepository, PgRegionRepository, PgVideoRepository,
};
use cr_infra::streamtape::{StreamtapeClient, StreamtapeConfig};
use cr_infra::video_library::VideoLibraryPipeline;
use sqlx::postgres::PgPoolOptions;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

mod admin_auth;
mod cache;
mod config;
mod error;
mod handlers;
mod img_proxy;
mod server;
mod state;

use state::{AppState, GeoJsonIndex};

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("hash-admin-password") {
        let mut password = String::new();
        std::io::stdin().read_line(&mut password)?;
        let password = password.trim_end_matches(['\r', '\n']);
        println!("{}", admin_auth::hash_password(password.as_bytes())?);
        return Ok(());
    }
    tracing_subscriber::fmt::init();

    dotenvy::dotenv().ok();
    let config = config::AppConfig::from_env().context("Failed to load AppConfig")?;

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.database_url)
        .await
        .context("Failed to connect to database")?;

    // Run migrations on startup
    sqlx::migrate!("../cr-infra/migrations")
        .run(&pool)
        .await
        .context("Failed to run database migrations")?;
    tracing::info!("Database migrations applied");

    let geojson_index =
        GeoJsonIndex::load(&config.geojson_dir).context("Failed to load GeoJSON index")?;

    if !config.image_base_url.is_empty() {
        tracing::info!("Dev mode: images proxied from {}", config.image_base_url);
    }

    // Streamtape + R2 credentials for the video library. Optional during
    // rollout — when env vars are unset, the rest of the app keeps running
    // and library-related endpoints will refuse the operation cleanly.
    let streamtape_config = StreamtapeConfig::from_env();
    let r2_config = R2Config::from_env();
    match (&streamtape_config, &r2_config) {
        (Some(_), Some(r2)) => {
            tracing::info!(
                "Video library: Streamtape + R2 configured (bucket: {})",
                r2.bucket
            )
        }
        (None, _) => tracing::warn!(
            "Video library: STREAMTAPE_LOGIN/STREAMTAPE_KEY missing — uploads disabled"
        ),
        (_, None) => {
            tracing::warn!("Video library: R2_* env vars missing — thumbnail upload disabled")
        }
    }

    let video_repo = Arc::new(PgVideoRepository::new(pool.clone()));

    // Build the orchestrator only when both halves of the config are present.
    // The handler treats `None` as "library disabled" and falls back to the
    // legacy local-only download flow.
    let video_library = match (streamtape_config.clone(), r2_config.clone()) {
        (Some(stc), Some(r2c)) => Some(VideoLibraryPipeline::new(
            StreamtapeClient::new(reqwest::Client::new(), stc),
            R2Client::new(r2c),
            video_repo.clone(),
            reqwest::Client::new(),
        )),
        _ => None,
    };

    let video_downloads: handlers::video_api::VideoDownloads =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));

    // #192 — periodic reaper for /tmp/cr-videos/. Deletes anything older
    // than 30 minutes so temp videos left behind by `publish_local_video`
    // (kept on disk on purpose for the /api/video/file/{token} ready-link,
    // see #363) don't accumulate and exhaust the VPS disk. Also prunes
    // matching in-memory `video_downloads` entries so `/status/{token}`
    // doesn't report `Ready` for a file that's already been reaped.
    let _cleanup_task = handlers::video_api::spawn_temp_video_cleanup_loop(video_downloads.clone());

    let sdilej = match &config.sdilej_credentials {
        Some(creds) => Some(Arc::new(cr_infra::sdilej::SdilejClient::new(
            creds.email.clone(),
            creds.password.clone(),
        )?)),
        None => None,
    };
    let state = AppState {
        image_base_url: config.image_base_url.clone(),
        config,
        region_repo: Arc::new(PgRegionRepository::new(pool.clone())),
        orp_repo: Arc::new(PgOrpRepository::new(pool.clone())),
        municipality_repo: Arc::new(PgMunicipalityRepository::new(pool.clone())),
        landmark_repo: Arc::new(PgLandmarkRepository::new(pool.clone())),
        pool_repo: Arc::new(PgPoolRepository::new(pool.clone())),
        photo_repo: Arc::new(PgPhotoRepository::new(pool.clone())),
        video_repo,
        db: pool,
        geojson_index: Arc::new(geojson_index),
        http_client: reqwest::Client::new(),
        video_downloads,
        streamtape_config: streamtape_config.map(Arc::new),
        r2_config: r2_config.map(Arc::new),
        video_library,
        streamtape_url_cache: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        // Filemoon playback URLs are cached for 30 min to match the
        // #443 acceptance criteria; prevents serving stale tokens even
        // though the underlying URL may appear valid longer.
        filemoon_cache: cache::BoundedTtlCache::new(500, std::time::Duration::from_secs(30 * 60)),
        // SK Torrent CDN scans are expensive (parallel HEADs); 6 h TTL and
        // 2000 entries leave headroom for the current catalogue.
        sktorrent_cache: cache::BoundedTtlCache::new(
            2000,
            std::time::Duration::from_secs(6 * 3600),
        ),
        // Prehraj.to tokens typically live ~2 h; the cache's own TTL is an
        // upper bound while each entry also carries its own deadline.
        prehrajto_stream_cache: cache::BoundedTtlCache::new(
            5000,
            std::time::Duration::from_secs(2 * 3600),
        ),
        prehrajto_in_flight: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        // Listing-page counts: 60 s TTL is well below the ~10 min cadence
        // of auto-import (one new film per cycle), so staleness is bounded
        // to a single import worth. 64 entries is enough for the realistic
        // filter cohort (default + genre + year combos seen in CF logs).
        listing_count_cache: cache::BoundedTtlCache::new(64, std::time::Duration::from_secs(60)),
        sdilej,
        sdilej_stream_cache: cache::BoundedTtlCache::new(
            2000,
            std::time::Duration::from_secs(20 * 60),
        ),
    };

    // API routes with CORS
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    let api_routes = Router::new()
        .route(
            "/geojson/municipality/{code}",
            axum::routing::get(handlers::geojson_municipality),
        )
        .route(
            "/geojson/orp/{code}",
            axum::routing::get(handlers::geojson_orp),
        )
        .route("/landmarks", axum::routing::get(handlers::api_landmarks))
        .route(
            "/csfd-watchlist.json",
            axum::routing::get(handlers::csfd_watchlist),
        )
        .route("/video/info", axum::routing::post(handlers::video_info))
        .route(
            "/video/prepare",
            axum::routing::post(handlers::video_prepare),
        )
        .route(
            "/video/status/{token}",
            axum::routing::get(handlers::video_status),
        )
        .route(
            "/video/file/{token}",
            axum::routing::get(handlers::video_file),
        )
        .route(
            "/video/file/{token}/{part_index}",
            axum::routing::get(handlers::video_file_part),
        )
        .route("/video/recent", axum::routing::get(handlers::video_recent))
        .route("/video/thumb", axum::routing::get(handlers::video_thumb))
        .route(
            "/video/cleanup",
            axum::routing::delete(handlers::video_cleanup),
        )
        // --- #321 Video library API ---
        .route("/video/library", axum::routing::get(handlers::library_list))
        .route(
            "/video/library/{id}/play",
            axum::routing::get(handlers::library_play),
        )
        .route(
            "/video/library/{id}/stream",
            axum::routing::get(handlers::library_stream),
        )
        .route(
            "/video/library/{id}/file",
            axum::routing::get(handlers::library_file),
        )
        .route(
            "/video/library/{id}",
            axum::routing::delete(handlers::library_delete),
        )
        .route(
            "/movies/search",
            axum::routing::get(handlers::movies_api::movies_search),
        )
        .route(
            "/movies/video-url",
            axum::routing::get(handlers::movies_api::movies_video_url),
        )
        .route(
            "/movies/validate",
            axum::routing::get(handlers::movies_api::movies_validate),
        )
        .route(
            "/movies/stream",
            axum::routing::get(handlers::movies_api::movies_stream),
        )
        .route(
            "/movies/stream/{upload_id}",
            axum::routing::get(handlers::movies_api::prehrajto_stream_upload),
        )
        .route(
            "/films/{film_id}/prehrajto-sources",
            axum::routing::get(handlers::movies_api::prehrajto_sources),
        )
        .route(
            "/films/{film_id}/sledujteto-sources",
            axum::routing::get(handlers::movies_api::sledujteto_sources),
        )
        .route(
            "/movies/thumb",
            axum::routing::get(handlers::movies_api::movies_thumb),
        )
        .route(
            "/movies/subtitle",
            axum::routing::get(handlers::movies_api::movies_subtitle),
        )
        .route(
            "/movies/filemoon-resolve",
            axum::routing::get(handlers::movies_api::filemoon_resolve),
        )
        .route(
            "/movies/stream-resolve",
            axum::routing::get(handlers::movies_api::stream_resolve),
        )
        .route(
            "/movies/proxy-stream",
            axum::routing::get(handlers::movies_api::movies_proxy_stream),
        )
        .route("/films/search", axum::routing::get(handlers::films_search))
        .route(
            "/series/search",
            axum::routing::get(handlers::series_search),
        )
        .route(
            "/tv-porady/search",
            axum::routing::get(handlers::tv_porady_search),
        )
        .route(
            "/films/sktorrent-resolve",
            axum::routing::get(handlers::sktorrent_resolve),
        );

    // The `/sledujteto/resolve` endpoint is always registered — it's the
    // production playback path that turns a `file_id` stored in
    // `film_sledujteto_uploads` into a hashed streaming URL via
    // `POST /services/add-file-link`. That call works from any ASN
    // (including Hetzner AS24940) so no proxy is needed and traffic is
    // driven by real user clicks, not a diagnostic page.
    let api_routes = api_routes
        .route(
            "/sledujteto/resolve",
            axum::routing::get(handlers::movies_api::sledujteto_resolve),
        )
        // Administrator-only sdilej.cz source (issue #799); 404 for everyone else.
        .route(
            "/sdilej/resolve",
            axum::routing::get(handlers::movies_api::sdilej_resolve),
        );

    // `/sledujteto/search` hits the sledujteto.cz search API on every call
    // and has no cache; keep it behind SLEDUJTETO_POC_ENABLED so only the
    // `/admin/test-sledujteto/` diagnostic page drives that upstream load.
    let api_routes = if state.config.sledujteto_poc_enabled {
        api_routes.route(
            "/sledujteto/search",
            axum::routing::get(handlers::movies_api::sledujteto_search),
        )
    } else {
        api_routes
    }
    .layer(cors);

    let app = Router::new()
        .route("/", axum::routing::get(handlers::homepage))
        .route("/health", axum::routing::get(handlers::health))
        .nest("/api", api_routes)
        .route(
            "/admin/",
            axum::routing::get(handlers::admin_dashboard::admin_dashboard),
        )
        .route(
            "/admin",
            axum::routing::get(handlers::admin_dashboard::admin_dashboard),
        )
        .route(
            "/admin/backups/",
            axum::routing::get(handlers::admin_backups::admin_backups_list),
        )
        .route(
            "/admin/backups",
            axum::routing::get(handlers::admin_backups::admin_backups_list),
        )
        .route(
            "/admin/cache/",
            axum::routing::get(handlers::admin_cache::admin_cache_form),
        )
        .route(
            "/admin/cache",
            axum::routing::get(handlers::admin_cache::admin_cache_form),
        )
        .route(
            "/admin/cache/purge",
            axum::routing::post(handlers::admin_cache::admin_cache_purge),
        )
        .route(
            "/admin/import/",
            axum::routing::get(handlers::admin_import::admin_import_list),
        )
        .route(
            "/admin/import",
            axum::routing::get(handlers::admin_import::admin_import_list),
        )
        .route(
            "/admin/import/failures",
            axum::routing::get(handlers::admin_import::admin_import_failures),
        )
        .route(
            "/admin/import/summary",
            axum::routing::get(handlers::admin_import::admin_import_summary),
        )
        .route(
            "/admin/import/summary/",
            axum::routing::get(handlers::admin_import::admin_import_summary),
        )
        .route(
            "/admin/import/run",
            axum::routing::post(handlers::admin_import::admin_import_run),
        )
        .route(
            "/admin/import/{run_id}",
            axum::routing::get(handlers::admin_import::admin_import_detail),
        )
        .route(
            "/admin/prehrajto/unmatched",
            axum::routing::get(handlers::admin_prehrajto::admin_prehrajto_unmatched),
        )
        .route(
            "/admin/prehrajto/unmatched/",
            axum::routing::get(handlers::admin_prehrajto::admin_prehrajto_unmatched),
        )
        .route(
            "/admin/prehrajto/unmatched.csv",
            axum::routing::get(handlers::admin_prehrajto::admin_prehrajto_unmatched_csv),
        )
        .route("/pamatky", axum::routing::get(handlers::landmarks_index))
        .route("/pamatky/", axum::routing::get(handlers::landmarks_index))
        .route("/audioknihy", axum::routing::get(handlers::audiobooks))
        .route("/audioknihy/", axum::routing::get(handlers::audiobooks))
        .route(
            "/prevod-textu-na-hlas",
            axum::routing::get(handlers::prevod_textu_na_hlas),
        )
        .route(
            "/prevod-textu-na-hlas/",
            axum::routing::get(handlers::prevod_textu_na_hlas),
        )
        .route(
            "/stahnout-video",
            axum::routing::get(handlers::download_video),
        )
        .route(
            "/stahnout-video/",
            axum::routing::get(handlers::download_video),
        )
        .route("/filmy-online", axum::routing::get(handlers::films_list))
        .route("/filmy-online/", axum::routing::get(handlers::films_list))
        .route(
            "/filmy-online/{slug}",
            axum::routing::get(handlers::films_detail),
        )
        .route(
            "/filmy-online/{slug}/",
            axum::routing::get(handlers::films_detail),
        )
        .route("/serialy-online", axum::routing::get(handlers::series_list))
        .route(
            "/serialy-online/",
            axum::routing::get(handlers::series_list),
        )
        .route(
            "/serialy-online/still/{filename}",
            axum::routing::get(handlers::series_episode_still),
        )
        .route(
            "/serialy-online/person/{filename}",
            axum::routing::get(handlers::series_person_image),
        )
        .route(
            "/filmy-online/person/{filename}",
            axum::routing::get(handlers::films_person_image),
        )
        .route(
            "/filmy-online/osoba/{id}",
            axum::routing::get(handlers::films_person),
        )
        .route(
            "/filmy-online/osoba/{id}/",
            axum::routing::get(handlers::films_person),
        )
        .route(
            "/serialy-online/{slug}/{ep}",
            axum::routing::get(handlers::episode_detail),
        )
        .route(
            "/serialy-online/{slug}/{ep}/",
            axum::routing::get(handlers::episode_detail),
        )
        .route(
            "/serialy-online/{slug}",
            axum::routing::get(handlers::series_resolve),
        )
        .route(
            "/serialy-online/{slug}/",
            axum::routing::get(handlers::series_resolve),
        )
        .route("/tv-porady", axum::routing::get(handlers::tv_porady_list))
        .route("/tv-porady/", axum::routing::get(handlers::tv_porady_list))
        .route(
            "/tv-porady/{slug}/{ep}",
            axum::routing::get(handlers::tv_epizoda_detail),
        )
        .route(
            "/tv-porady/{slug}/{ep}/",
            axum::routing::get(handlers::tv_epizoda_detail),
        )
        .route(
            "/tv-porady/{slug}",
            axum::routing::get(handlers::tv_porad_detail),
        )
        .route(
            "/tv-porady/{slug}/",
            axum::routing::get(handlers::tv_porad_detail),
        )
        .route(
            "/filmy-a-serialy",
            axum::routing::get(handlers::filmy_serialy),
        )
        .route(
            "/filmy-a-serialy/",
            axum::routing::get(handlers::filmy_serialy),
        )
        .route(
            "/admin/test-sledujteto",
            axum::routing::get(handlers::admin_test_sledujteto),
        )
        .route(
            "/admin/test-sledujteto/",
            axum::routing::get(handlers::admin_test_sledujteto),
        )
        .route("/koupani", axum::routing::get(handlers::pools_hub))
        .route("/koupani/", axum::routing::get(handlers::pools_hub))
        .route(
            "/aquaparky",
            axum::routing::get(handlers::pools_by_category),
        )
        .route(
            "/aquaparky/",
            axum::routing::get(handlers::pools_by_category),
        )
        .route("/bazeny", axum::routing::get(handlers::pools_by_category))
        .route("/bazeny/", axum::routing::get(handlers::pools_by_category))
        .route(
            "/koupaliste",
            axum::routing::get(handlers::pools_by_category),
        )
        .route(
            "/koupaliste/",
            axum::routing::get(handlers::pools_by_category),
        )
        .route(
            "/prirodni-koupaliste",
            axum::routing::get(handlers::pools_by_category),
        )
        .route(
            "/prirodni-koupaliste/",
            axum::routing::get(handlers::pools_by_category),
        )
        // Administrator logout (#803); outside /admin so it needs no Basic auth.
        .route("/odhlasit", axum::routing::post(admin_auth::logout))
        .route("/img/{*path}", axum::routing::get(img_proxy::img_proxy))
        .nest_service("/static", ServeDir::new(&state.config.static_dir))
        .fallback(axum::routing::get(handlers::resolve_path));
    let port = state.config.port;
    let app = app
        .layer(CompressionLayer::new())
        .layer(axum::middleware::from_fn_with_state(
            state.config.admin_auth.clone(),
            admin_auth::require_admin,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("Listening on {addr}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    server::serve(listener, app, shutdown_signal()).await;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Shutdown signal received, starting graceful shutdown");
}
