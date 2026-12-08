#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod media;
#[allow(dead_code)]
mod progress;
#[allow(dead_code)]
mod rezka;

use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as RoutePath, Query, State, Request},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rezka::{Episode, Rezka};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{fs, sync::{Mutex, Semaphore}, time::{sleep, timeout}};
use tower::ServiceExt;
use tower_http::services::ServeFile;

const MAX_JOBS: usize = 12;
const CACHE_LIMIT: u64 = 16 * 1024 * 1024 * 1024;
const MAX_ITEM: u64 = 4 * 1024 * 1024 * 1024;

struct App {
    rezka: Rezka,
    token: String,
    root: PathBuf,
    jobs: Mutex<BTreeMap<String, Job>>,
    ingest: Semaphore,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Queued,
    Preparing,
    Streaming,
    Complete,
    Failed,
}

struct Job {
    phase: Phase,
    used: Instant,
    bytes: u64,
}

#[derive(Deserialize)]
struct Search {
    q: String,
}

#[derive(Deserialize)]
struct Title {
    url: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct Selection {
    url: String,
    dubbing: String,
    season: Option<u32>,
    episode: Option<u32>,
    quality: String,
}

#[derive(Serialize)]
struct JobStatus {
    id: String,
    phase: Phase,
}

type ApiResult<T> = std::result::Result<Json<T>, (StatusCode, Json<Value>)>;

fn error(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

#[tokio::main]
async fn main() -> Result<()> {
    let token = std::env::var("PLAYER_TOKEN").context("missing PLAYER_TOKEN")?;
    ensure!(token.len() >= 32, "PLAYER_TOKEN requires at least 32 characters");
    let root = PathBuf::from(std::env::var("PLAYER_CACHE").unwrap_or_else(|_| "/cache".into()));
    fs::create_dir_all(&root).await?;
    let mut jobs = BTreeMap::new();
    let mut dirs = fs::read_dir(&root).await?;
    while let Some(entry) = dirs.next_entry().await? {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !valid_id(&id) || !entry.file_type().await?.is_dir() {
            continue;
        }
        if fs::try_exists(entry.path().join(".complete")).await? {
            jobs.insert(id, Job { phase: Phase::Complete, used: Instant::now(), bytes: cache_size(&entry.path()).await? });
        } else {
            fs::remove_dir_all(entry.path()).await?;
        }
    }
    let app = Arc::new(App {
        rezka: Rezka::new(&std::env::var("REZKA_MIRRORS")?, &std::env::var("REZKA_PROXIES").unwrap_or_default())?,
        token,
        root,
        jobs: Mutex::new(jobs),
        ingest: Semaphore::new(1),
    });
    let protected = Router::new()
        .route("/api/search", get(search))
        .route("/api/tracks", get(tracks))
        .route("/api/qualities", post(qualities))
        .route("/api/jobs", post(prepare))
        .route("/api/jobs/{id}", get(status))
        .route("/media/{id}/{file}", get(media_file))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
        .with_state(app);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    axum::serve(listener, router).await?;
    Ok(())
}

async fn authorize(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let token = request.headers().get(header::AUTHORIZATION).and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    if token != Some(app.token.as_str()) {
        return error(StatusCode::UNAUTHORIZED, "Нужен ключ доступа").into_response();
    }
    next.run(request).await
}

async fn search(State(app): State<Arc<App>>, Query(query): Query<Search>) -> ApiResult<Value> {
    if query.q.trim().is_empty() || query.q.len() > 300 {
        return Err(error(StatusCode::BAD_REQUEST, "Введите название или ссылку"));
    }
    let result = if query.q.starts_with("https://") || query.q.starts_with("http://") {
        app.rezka.title_from_url(query.q.trim()).map(|movie| vec![movie])
    } else {
        app.rezka.search(query.q.trim()).await
    };
    let movies = result.map_err(|_| error(StatusCode::BAD_GATEWAY, "Каталог недоступен или ссылка не подходит"))?;
    Ok(Json(json!(movies.iter().take(30).map(|movie| json!({
        "title": movie.title,
        "details": movie.details,
        "url": app.rezka.title_url(movie).as_str(),
    })).collect::<Vec<_>>())))
}

async fn tracks(State(app): State<Arc<App>>, Query(title): Query<Title>) -> ApiResult<Value> {
    let mut movie = app.rezka.title_from_url(&title.url)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Некорректная ссылка"))?;
    let tracks = app.rezka.tracks(&mut movie).await
        .map_err(|_| error(StatusCode::BAD_GATEWAY, "Не удалось получить озвучки"))?;
    Ok(Json(json!(tracks.into_iter().map(|(dubbing, seasons)| json!({
        "name": dubbing.name, "seasons": seasons,
    })).collect::<Vec<_>>())))
}

async fn resolve(app: &App, selection: &Selection) -> Result<rezka::Playback> {
    let mut movie = app.rezka.title_from_url(&selection.url)?;
    let tracks = app.rezka.tracks(&mut movie).await?;
    let (dubbing, seasons) = tracks.into_iter()
        .find(|(dubbing, _)| dubbing.name == selection.dubbing)
        .context("dub not found")?;
    let episode = match (selection.season, selection.episode) {
        (Some(season), Some(number)) if seasons.get(&season).is_some_and(|episodes| episodes.contains(&number)) => {
            Some(Episode { season, number })
        }
        (None, None) if seasons.is_empty() => None,
        _ => bail!("episode not found"),
    };
    app.rezka.playback(&movie, &dubbing, episode).await
}

async fn qualities(State(app): State<Arc<App>>, Json(selection): Json<Selection>) -> ApiResult<Value> {
    let playback = resolve(&app, &selection).await
        .map_err(|_| error(StatusCode::BAD_GATEWAY, "Не удалось получить варианты качества"))?;
    Ok(Json(json!(playback.qualities().collect::<Vec<_>>())))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn valid_file(name: &str) -> bool {
    matches!(name, "index.m3u8" | "init.mp4") || name.strip_prefix("segment-")
        .and_then(|name| name.strip_suffix(".m4s"))
        .is_some_and(|i| !i.is_empty() && i.bytes().all(|byte| byte.is_ascii_digit()))
}

async fn prepare(State(app): State<Arc<App>>, Json(selection): Json<Selection>) -> ApiResult<JobStatus> {
    if selection.quality.trim().is_empty()
        || selection.quality.len() > 32
        || app.rezka.title_from_url(&selection.url).is_err()
    {
        return Err(error(StatusCode::BAD_REQUEST, "Укажите видео и качество"));
    }
    let id = format!("{:x}", Sha256::digest(serde_json::to_vec(&selection).expect("serialize selection")));
    let mut jobs = app.jobs.lock().await;
    if let Some(job) = jobs.get_mut(&id) {
        if job.phase != Phase::Failed {
            job.used = Instant::now();
            return Ok(Json(JobStatus { id, phase: job.phase }));
        }
        fs::remove_dir_all(app.root.join(&id)).await.ok();
        jobs.remove(&id);
    }

    while jobs.len() >= MAX_JOBS || jobs.values().map(|job| job.bytes).sum::<u64>() > CACHE_LIMIT - MAX_ITEM {
        let candidate = jobs.iter()
            .filter(|(_, job)| job.phase == Phase::Failed || (job.phase == Phase::Complete && job.used.elapsed() > Duration::from_secs(120)))
            .min_by_key(|(_, job)| job.used)
            .map(|(id, _)| id.clone());
        let Some(candidate) = candidate else {
            return Err(error(StatusCode::TOO_MANY_REQUESTS, "Кэш занят, попробуйте чуть позже"));
        };
        if let Err(err) = fs::remove_dir_all(app.root.join(&candidate)).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Кэш недоступен"));
            }
        }
        jobs.remove(&candidate);
    }

    jobs.insert(id.clone(), Job { phase: Phase::Queued, used: Instant::now(), bytes: MAX_ITEM });
    drop(jobs);
    let new_id = id.clone();
    tokio::spawn(async move {
        let _permit = app.ingest.acquire().await.expect("ingest semaphore lives with app");
        set_phase(&app, &new_id, Phase::Preparing).await;
        let result = timeout(Duration::from_secs(60 * 60), ingest(&app, &new_id, &selection)).await;
        let path = app.root.join(&new_id);
        if matches!(result, Ok(Ok(()))) {
            let bytes = cache_size(&path).await.unwrap_or(MAX_ITEM);
            if let Some(job) = app.jobs.lock().await.get_mut(&new_id) {
                job.phase = Phase::Complete;
                job.bytes = bytes;
                job.used = Instant::now();
            }
        } else {
            set_phase(&app, &new_id, Phase::Failed).await;
        }
    });
    Ok(Json(JobStatus { id, phase: Phase::Queued }))
}

async fn set_phase(app: &App, id: &str, phase: Phase) {
    if let Some(job) = app.jobs.lock().await.get_mut(id) {
        job.phase = phase;
    }
}

async fn cache_size(path: &Path) -> Result<u64> {
    let mut total = 0;
    let mut entries = fs::read_dir(path).await?;
    while let Some(entry) = entries.next_entry().await? {
        total += entry.metadata().await?.len();
    }
    Ok(total)
}

async fn ingest(app: &App, id: &str, selection: &Selection) -> Result<()> {
    let playback = resolve(app, selection).await?;
    let path = app.root.join(id);
    fs::create_dir(&path).await?;
    for mut command in app.rezka.stream_input(&playback, &selection.quality)? {
        command.current_dir(&path).stderr(std::process::Stdio::null()).args([
            "-map", "0:v:0", "-map", "0:a:0?", "-c", "copy", "-f", "hls",
            "-hls_segment_type", "fmp4", "-hls_time", "2",
            "-hls_playlist_type", "event", "-hls_flags", "temp_file",
            "-hls_fmp4_init_filename", "init.mp4", "-hls_segment_filename",
            "segment-%07d.m4s", "index.m3u8",
        ]);
        let mut child = command.spawn()?;
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() && fs::try_exists(path.join("segment-0000000.m4s")).await? {
                    ensure!(cache_size(&path).await? <= MAX_ITEM, "media exceeds cache item limit");
                    fs::write(path.join(".complete"), b"").await?;
                    return Ok(());
                }
                break;
            }
            if fs::try_exists(path.join("index.m3u8")).await? {
                ensure!(cache_size(&path).await? <= MAX_ITEM, "media exceeds cache item limit");
                set_phase(app, id, Phase::Streaming).await;
            }
            sleep(Duration::from_secs(1)).await;
        }
        ensure!(!fs::try_exists(path.join("index.m3u8")).await?, "stream interrupted after publication");
        let mut entries = fs::read_dir(&path).await?;
        while let Some(entry) = entries.next_entry().await? {
            fs::remove_file(entry.path()).await?;
        }
    }
    bail!("no available CDN for selected quality")
}

async fn status(State(app): State<Arc<App>>, RoutePath(id): RoutePath<String>) -> ApiResult<JobStatus> {
    let mut jobs = app.jobs.lock().await;
    let job = jobs.get_mut(&id).ok_or_else(|| error(StatusCode::NOT_FOUND, "Загрузка не найдена"))?;
    job.used = Instant::now();
    Ok(Json(JobStatus { id, phase: job.phase }))
}

async fn media_file(State(app): State<Arc<App>>, RoutePath((id, file)): RoutePath<(String, String)>, request: Request) -> Response {
    if !valid_id(&id) || !valid_file(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    {
        let mut jobs = app.jobs.lock().await;
        let Some(job) = jobs.get_mut(&id) else { return StatusCode::NOT_FOUND.into_response() };
        job.used = Instant::now();
    }
    let path = app.root.join(id).join(&file);
    if file == "index.m3u8" {
        let Ok(playlist) = fs::read_to_string(path).await else { return StatusCode::NOT_FOUND.into_response() };
        let playlist = playlist.replacen("#EXTM3U\n", "#EXTM3U\n#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n", 1);
        return ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), (header::CACHE_CONTROL, "no-store")], playlist).into_response();
    }
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_paths_only_allow_generated_names() {
        assert!(valid_file("segment-0000000.m4s"));
        assert!(valid_file("index.m3u8"));
        assert!(!valid_file("index.m3u8.tmp"));
        assert!(!valid_file("../secret"));
        assert!(!valid_id(".."));
    }
}
