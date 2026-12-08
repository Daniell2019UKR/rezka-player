#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod media;
#[allow(dead_code)]
mod progress;
#[allow(dead_code)]
mod rezka;

use std::{
    collections::BTreeMap,
    io::{Read, Seek},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as RoutePath, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rezka::{Episode, Rezka};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
    time::{sleep, timeout},
};
use tower::ServiceExt;
use tower_http::services::ServeFile;

const MAX_JOBS: usize = 12;
const GIB: u64 = 1024 * 1024 * 1024;

struct App {
    rezka: Rezka,
    token: String,
    root: PathBuf,
    cache_limit: u64,
    item_limit: u64,
    jobs: Mutex<BTreeMap<String, Job>>,
    rezka_ingest: Semaphore,
    youtube_ingest: Semaphore,
    youtube_search: Semaphore,
    catalog: Mutex<BTreeMap<String, CatalogTitle>>,
    playback: Mutex<Option<(Selection, rezka::Playback, Instant)>>,
}

struct CatalogTitle {
    found: rezka::Movie,
    checked: Option<(rezka::Movie, rezka::SeriesTracks, Instant)>,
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

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Selection {
    url: String,
    dubbing: String,
    season: Option<u32>,
    episode: Option<u32>,
    quality: String,
}

enum Source {
    Rezka(Selection),
    YouTube(String),
}

#[derive(Deserialize)]
struct YouTubeSelection {
    video_id: String,
}

#[derive(Serialize)]
struct JobStatus {
    id: String,
    phase: Phase,
    duration_ms: Option<u64>,
}

type ApiResult<T> = std::result::Result<Json<T>, (StatusCode, Json<Value>)>;

fn error(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

fn limit(env_name: &str, default: u64) -> Result<u64> {
    let value = match std::env::var(env_name) {
        Ok(value) => value
            .parse::<u64>()
            .with_context(|| format!("invalid {env_name}"))?,
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => return Err(error.into()),
    };
    value
        .checked_mul(GIB)
        .with_context(|| format!("{env_name} overflows"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let token = std::env::var("PLAYER_TOKEN").context("missing PLAYER_TOKEN")?;
    ensure!(
        token.len() >= 32,
        "PLAYER_TOKEN requires at least 32 characters"
    );
    let item_limit = limit("PLAYER_ITEM_GIB", 32)?;
    let cache_limit = limit("PLAYER_CACHE_GIB", 128)?;
    ensure!(
        item_limit > 0 && item_limit <= cache_limit / 2,
        "cache must fit at least two items"
    );
    let root = PathBuf::from(std::env::var("PLAYER_CACHE").unwrap_or_else(|_| "/cache".into()));
    fs::create_dir_all(&root).await?;
    let mut jobs = BTreeMap::new();
    let mut dirs = fs::read_dir(&root).await?;
    while let Some(entry) = dirs.next_entry().await? {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !valid_id(&id) || !entry.file_type().await?.is_dir() {
            continue;
        }
        if fs::try_exists(entry.path().join(".complete-v1")).await? {
            jobs.insert(
                id,
                Job {
                    phase: Phase::Complete,
                    used: Instant::now(),
                    bytes: cache_size(&entry.path()).await?,
                },
            );
        } else {
            fs::remove_dir_all(entry.path()).await?;
        }
    }
    let app = Arc::new(App {
        rezka: Rezka::new(
            &std::env::var("REZKA_MIRRORS")?,
            &std::env::var("REZKA_PROXIES").unwrap_or_default(),
        )?,
        token,
        root,
        cache_limit,
        item_limit,
        jobs: Mutex::new(jobs),
        rezka_ingest: Semaphore::new(1),
        youtube_ingest: Semaphore::new(1),
        youtube_search: Semaphore::new(2),
        catalog: Mutex::default(),
        playback: Mutex::default(),
    });
    let protected = Router::new()
        .route("/api/search", get(search))
        .route("/api/tracks", get(tracks))
        .route("/api/qualities", post(qualities))
        .route("/api/jobs", post(prepare))
        .route("/api/youtube/jobs", post(prepare_youtube))
        .route("/api/youtube/search", get(search_youtube))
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
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    if token != Some(app.token.as_str()) {
        return error(StatusCode::UNAUTHORIZED, "Нужен ключ доступа").into_response();
    }
    next.run(request).await
}

async fn search(State(app): State<Arc<App>>, Query(query): Query<Search>) -> ApiResult<Value> {
    if query.q.trim().is_empty() || query.q.len() > 300 {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Введите название или ссылку",
        ));
    }
    let result = if query.q.starts_with("https://") || query.q.starts_with("http://") {
        app.rezka
            .title_from_url(query.q.trim())
            .map(|movie| vec![movie])
    } else {
        app.rezka.search(query.q.trim()).await
    };
    let movies = result.map_err(|_| {
        error(
            StatusCode::BAD_GATEWAY,
            "Каталог недоступен или ссылка не подходит",
        )
    })?;
    let mut catalog = app.catalog.lock().await;
    if catalog.len() > 100 {
        catalog.clear();
    }
    let mut matches = Vec::new();
    for movie in movies {
        let url = app.rezka.title_url(&movie).to_string();
        matches.push(json!({"title": movie.title, "details": movie.details, "url": url, "poster": movie.poster.as_ref().map(reqwest::Url::as_str)}));
        catalog.entry(url).or_insert(CatalogTitle {
            found: movie,
            checked: None,
        });
    }
    Ok(Json(json!(matches)))
}

async fn load_tracks(app: &App, url: &str) -> Result<(rezka::Movie, rezka::SeriesTracks)> {
    let alternatives = {
        let catalog = app.catalog.lock().await;
        let record = catalog.get(url);
        if let Some((movie, tracks, at)) = record.and_then(|record| record.checked.as_ref()) {
            if at.elapsed() < Duration::from_secs(300) {
                return Ok((movie.clone(), tracks.clone()));
            }
        }
        record
            .filter(|record| record.found.has_other_mirrors())
            .map(|record| record.found.clone())
    };
    let mut movie = app.rezka.title_from_url(url)?;
    let tracks = match app.rezka.tracks(&mut movie).await {
        Ok(tracks) => tracks,
        Err(err) => {
            let Some(found) = alternatives else {
                return Err(err);
            };
            movie = found;
            app.rezka.tracks(&mut movie).await?
        }
    };
    let mut catalog = app.catalog.lock().await;
    if catalog.len() > 100 {
        catalog.clear();
    }
    catalog
        .entry(url.to_owned())
        .or_insert_with(|| CatalogTitle {
            found: movie.clone(),
            checked: None,
        })
        .checked = Some((movie.clone(), tracks.clone(), Instant::now()));
    Ok((movie, tracks))
}

async fn tracks(State(app): State<Arc<App>>, Query(title): Query<Title>) -> ApiResult<Value> {
    let (_, tracks) = load_tracks(&app, &title.url)
        .await
        .map_err(|_| error(StatusCode::BAD_GATEWAY, "Не удалось получить озвучки"))?;
    Ok(Json(json!(
        tracks
            .into_iter()
            .map(|(dubbing, seasons)| json!({
                "name": dubbing.name, "seasons": seasons,
            }))
            .collect::<Vec<_>>()
    )))
}

async fn resolve(app: &App, selection: &Selection) -> Result<rezka::Playback> {
    let mut key = selection.clone();
    key.quality.clear();
    {
        let cache = app.playback.lock().await;
        if let Some((cached, playback, at)) = cache.as_ref() {
            if *cached == key && at.elapsed() < Duration::from_secs(30) {
                return Ok(playback.clone());
            }
        }
    }
    let (movie, tracks) = load_tracks(app, &selection.url).await?;
    let (dubbing, seasons) = tracks
        .into_iter()
        .find(|(dubbing, _)| dubbing.name == selection.dubbing)
        .context("dub not found")?;
    let episode = match (selection.season, selection.episode) {
        (Some(season), Some(number))
            if seasons
                .get(&season)
                .is_some_and(|episodes| episodes.contains(&number)) =>
        {
            Some(Episode { season, number })
        }
        (None, None) if seasons.is_empty() => None,
        _ => bail!("episode not found"),
    };
    let playback = app.rezka.playback(&movie, &dubbing, episode).await?;
    *app.playback.lock().await = Some((key, playback.clone(), Instant::now()));
    Ok(playback)
}

async fn qualities(
    State(app): State<Arc<App>>,
    Json(selection): Json<Selection>,
) -> ApiResult<Value> {
    let playback = resolve(&app, &selection).await.map_err(|_| {
        error(
            StatusCode::BAD_GATEWAY,
            "Не удалось получить варианты качества",
        )
    })?;
    Ok(Json(json!(playback.qualities().collect::<Vec<_>>())))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn valid_file(name: &str) -> bool {
    matches!(name, "index.m3u8" | "init.mp4")
        || name
            .strip_prefix("segment-")
            .and_then(|name| name.strip_suffix(".m4s"))
            .is_some_and(|i| !i.is_empty() && i.bytes().all(|byte| byte.is_ascii_digit()))
}

async fn prepare(
    State(app): State<Arc<App>>,
    Json(selection): Json<Selection>,
) -> ApiResult<JobStatus> {
    if selection.quality.trim().is_empty()
        || selection.quality.len() > 32
        || app.rezka.title_from_url(&selection.url).is_err()
    {
        return Err(error(StatusCode::BAD_REQUEST, "Укажите видео и качество"));
    }
    let id = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&selection).expect("serialize selection"))
    );
    queue(app, id, Source::Rezka(selection)).await
}

fn valid_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn prepare_youtube(
    State(app): State<Arc<App>>,
    Json(selection): Json<YouTubeSelection>,
) -> ApiResult<JobStatus> {
    if !valid_youtube_id(&selection.video_id) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Некорректный идентификатор YouTube",
        ));
    }
    let id = format!(
        "{:x}",
        Sha256::digest(format!("youtube:h264-v1:{}", selection.video_id))
    );
    queue(app, id, Source::YouTube(selection.video_id)).await
}

async fn queue(app: Arc<App>, id: String, source: Source) -> ApiResult<JobStatus> {
    let mut jobs = app.jobs.lock().await;
    if let Some(job) = jobs.get_mut(&id) {
        if job.phase != Phase::Failed {
            job.used = Instant::now();
            return Ok(Json(JobStatus {
                id,
                phase: job.phase,
                duration_ms: None,
            }));
        }
        fs::remove_dir_all(app.root.join(&id)).await.ok();
        jobs.remove(&id);
    }

    while jobs.len() >= MAX_JOBS
        || jobs.values().map(|job| job.bytes).sum::<u64>() > app.cache_limit - app.item_limit
    {
        let candidate = jobs
            .iter()
            .filter(|(_, job)| {
                job.phase == Phase::Failed
                    || (job.phase == Phase::Complete
                        && job.used.elapsed() > Duration::from_secs(120))
            })
            .min_by_key(|(_, job)| job.used)
            .map(|(id, _)| id.clone());
        let Some(candidate) = candidate else {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "Кэш занят, попробуйте чуть позже",
            ));
        };
        if let Err(err) = fs::remove_dir_all(app.root.join(&candidate)).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Кэш недоступен"));
            }
        }
        jobs.remove(&candidate);
    }

    jobs.insert(
        id.clone(),
        Job {
            phase: Phase::Queued,
            used: Instant::now(),
            bytes: app.item_limit,
        },
    );
    drop(jobs);
    let new_id = id.clone();
    tokio::spawn(async move {
        let capacity = match &source {
            Source::Rezka(_) => &app.rezka_ingest,
            Source::YouTube(_) => &app.youtube_ingest,
        };
        let _permit = capacity
            .acquire()
            .await
            .expect("ingest semaphore lives with app");
        set_phase(&app, &new_id, Phase::Preparing).await;
        let result = timeout(
            Duration::from_secs(6 * 60 * 60),
            ingest(&app, &new_id, &source),
        )
        .await;
        let path = app.root.join(&new_id);
        if matches!(result, Ok(Ok(()))) {
            let bytes = cache_size(&path).await.unwrap_or(app.item_limit);
            if let Some(job) = app.jobs.lock().await.get_mut(&new_id) {
                job.phase = Phase::Complete;
                job.bytes = bytes;
                job.used = Instant::now();
            }
        } else {
            set_phase(&app, &new_id, Phase::Failed).await;
        }
    });
    Ok(Json(JobStatus {
        id,
        phase: Phase::Queued,
        duration_ms: None,
    }))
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
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "tmp")
        {
            continue;
        }
        match entry.metadata().await {
            Ok(metadata) => total += metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(total)
}

async fn playlist_ready(path: &Path) -> bool {
    fs::read_to_string(path.join("index.m3u8"))
        .await
        .is_ok_and(|playlist| {
            playlist.lines().any(|line| {
                line.strip_prefix("#EXT-X-TARGETDURATION:")
                    .and_then(|duration| duration.parse::<u32>().ok())
                    .is_some_and(|seconds| seconds > 0)
            })
        })
}

fn ffmpeg_duration_ms(log: &str) -> Option<u64> {
    let time = log
        .lines()
        .find_map(|line| line.trim().strip_prefix("Duration: "))?
        .split(',')
        .next()?;
    let mut parts = time.split(':');
    let hours = parts.next()?.parse::<u64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    let total = (hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds) * 1000.0;
    (total.is_finite() && total > 0.0).then_some(total.round() as u64)
}

fn store_duration(log: &tempfile::NamedTempFile, path: &Path) -> Result<()> {
    let mut prefix = Vec::new();
    log.reopen()?.take(32768).read_to_end(&mut prefix)?;
    if let Some(duration) = ffmpeg_duration_ms(&String::from_utf8_lossy(&prefix)) {
        std::fs::write(path.join(".duration-ms"), duration.to_string())?;
    }
    Ok(())
}

fn youtube_media_url(value: &Value) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value["url"].as_str().context("missing media URL")?)?;
    ensure!(
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(".googlevideo.com"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none(),
        "unexpected YouTube media host"
    );
    Ok(url)
}

async fn youtube_metadata(args: &[&str], limit: Duration) -> Result<Value> {
    let output = timeout(
        limit,
        tokio::process::Command::new("python3")
            .kill_on_drop(true)
            .args([
                "/opt/youtube-dl",
                "--ignore-config",
                "--no-warnings",
                "--no-cache-dir",
                "--socket-timeout",
                "8",
                "--dump-single-json",
            ])
            .args(args)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "youtube-dl could not resolve the request"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[derive(Serialize)]
struct YouTubeResult<'a> {
    id: &'a str,
    title: &'a str,
    channel: Option<&'a str>,
    duration: Option<u64>,
}

fn youtube_results(metadata: &Value) -> Vec<YouTubeResult<'_>> {
    metadata["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["id"].as_str().filter(|id| valid_youtube_id(id))?;
            let title = item["title"]
                .as_str()
                .filter(|title| !title.trim().is_empty())?;
            if item["is_live"].as_bool() == Some(true) {
                return None;
            }
            Some(YouTubeResult {
                id,
                title,
                channel: item["channel"]
                    .as_str()
                    .or_else(|| item["uploader"].as_str()),
                duration: item["duration"]
                    .as_f64()
                    .filter(|value| *value > 0.0)
                    .map(|value| value as u64),
            })
        })
        .take(12)
        .collect()
}

async fn search_youtube(
    State(app): State<Arc<App>>,
    Query(query): Query<Search>,
) -> ApiResult<Value> {
    let query = query.q.trim();
    if query.is_empty() || query.len() > 300 {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Введите название видео YouTube",
        ));
    }
    let _permit = app.youtube_search.try_acquire().map_err(|_| {
        error(
            StatusCode::TOO_MANY_REQUESTS,
            "Поиск занят, попробуйте чуть позже",
        )
    })?;
    let metadata = youtube_metadata(
        &["--flat-playlist", "--", &format!("ytsearch12:{query}")],
        Duration::from_secs(20),
    )
    .await
    .map_err(|_| error(StatusCode::BAD_GATEWAY, "Поиск YouTube временно недоступен"))?;
    Ok(Json(json!(youtube_results(&metadata))))
}

async fn youtube_input(id: &str) -> Result<tokio::process::Command> {
    let metadata = youtube_metadata(
        &[
            "--no-playlist",
            "-f",
            "bestvideo[vcodec^=avc1][ext=mp4]+bestaudio[ext=m4a]/best[vcodec^=avc1][ext=mp4]",
            "--",
            &format!("https://www.youtube.com/watch?v={id}"),
        ],
        Duration::from_secs(45),
    )
    .await?;
    ensure!(
        metadata["id"].as_str() == Some(id)
            && metadata["duration"]
                .as_f64()
                .is_some_and(|duration| duration > 0.0)
            && metadata["is_live"].as_bool() != Some(true),
        "YouTube video is not a single recorded item"
    );
    let formats = metadata["requested_formats"]
        .as_array()
        .map_or_else(|| std::slice::from_ref(&metadata), Vec::as_slice);
    ensure!(
        (1..=2).contains(&formats.len()),
        "unexpected number of YouTube tracks"
    );
    let mut command = tokio::process::Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .args(["-nostdin", "-loglevel", "error", "-y"]);
    for format in formats {
        let url = youtube_media_url(format)?;
        command.args([
            "-protocol_whitelist",
            "https,tcp,tls",
            "-rw_timeout",
            "15000000",
            "-reconnect",
            "1",
            "-reconnect_on_network_error",
            "1",
            "-reconnect_on_http_error",
            "429,5xx",
            "-reconnect_delay_max",
            "8",
            "-i",
            url.as_str(),
        ]);
    }
    command.args([
        "-map",
        "0:v:0",
        "-map",
        if formats.len() == 2 {
            "1:a:0"
        } else {
            "0:a:0?"
        },
    ]);
    Ok(command)
}

async fn ingest(app: &App, id: &str, source: &Source) -> Result<()> {
    let commands = match source {
        Source::Rezka(selection) => {
            let playback = resolve(app, selection).await?;
            let mut commands = app.rezka.stream_input(&playback, &selection.quality)?;
            for command in &mut commands {
                command.args(["-map", "0:v:0", "-map", "0:a:0?"]);
            }
            commands
        }
        Source::YouTube(video_id) => vec![youtube_input(video_id).await?],
    };
    let path = app.root.join(id);
    fs::create_dir(&path).await?;
    for mut command in commands {
        let diagnostics = tempfile::NamedTempFile::new()?;
        command
            .current_dir(&path)
            .stderr(diagnostics.reopen()?)
            .args([
                "-loglevel",
                "info",
                "-nostats",
                "-c",
                "copy",
                "-f",
                "hls",
                "-hls_segment_type",
                "fmp4",
                "-hls_time",
                "2",
                "-hls_playlist_type",
                "event",
                "-hls_flags",
                "temp_file",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_segment_filename",
                "segment-%07d.m4s",
                "index.m3u8",
            ]);
        let mut child = command.spawn()?;
        let mut published = false;
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() && playlist_ready(&path).await {
                    if !published {
                        store_duration(&diagnostics, &path)?;
                    }
                    ensure!(
                        cache_size(&path).await? <= app.item_limit,
                        "media exceeds cache item limit"
                    );
                    fs::write(path.join(".complete-v1"), b"").await?;
                    return Ok(());
                }
                let mut detail = Vec::new();
                let mut reader = diagnostics.reopen()?;
                let tail_bytes = reader.metadata()?.len().min(4096) as i64;
                reader.seek(std::io::SeekFrom::End(-tail_bytes))?;
                reader.take(4096).read_to_end(&mut detail)?;
                let detail = String::from_utf8_lossy(&detail);
                let safe = regex::Regex::new(r#"https?://[^\s\]<>"]+"#).expect("URL redaction");
                eprintln!(
                    "media preparation exited {status}: {}",
                    safe.replace_all(detail.trim(), "[upstream]")
                );
                break;
            }
            if playlist_ready(&path).await {
                if !published {
                    store_duration(&diagnostics, &path)?;
                }
                ensure!(
                    cache_size(&path).await? <= app.item_limit,
                    "media exceeds cache item limit"
                );
                set_phase(app, id, Phase::Streaming).await;
                published = true;
            }
            sleep(if published {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(250)
            })
            .await;
        }
        ensure!(!published, "stream interrupted after publication");
        let mut entries = fs::read_dir(&path).await?;
        while let Some(entry) = entries.next_entry().await? {
            fs::remove_file(entry.path()).await?;
        }
    }
    bail!("no available CDN for selected quality")
}

async fn status(
    State(app): State<Arc<App>>,
    RoutePath(id): RoutePath<String>,
) -> ApiResult<JobStatus> {
    let mut jobs = app.jobs.lock().await;
    let job = jobs
        .get_mut(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "Загрузка не найдена"))?;
    job.used = Instant::now();
    let phase = job.phase;
    drop(jobs);
    let duration_ms = fs::read_to_string(app.root.join(&id).join(".duration-ms"))
        .await
        .ok()
        .and_then(|value| value.parse().ok());
    Ok(Json(JobStatus {
        id,
        phase,
        duration_ms,
    }))
}

async fn media_file(
    State(app): State<Arc<App>>,
    RoutePath((id, file)): RoutePath<(String, String)>,
    request: Request,
) -> Response {
    if !valid_id(&id) || !valid_file(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let phase = {
        let mut jobs = app.jobs.lock().await;
        let Some(job) = jobs.get_mut(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        job.used = Instant::now();
        job.phase
    };
    let path = app.root.join(id).join(&file);
    if file == "index.m3u8" {
        if phase == Phase::Failed {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        let Ok(playlist) = fs::read_to_string(path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let playlist = if phase == Phase::Complete {
            playlist
        } else {
            playlist.replace("#EXT-X-ENDLIST\n", "")
        };
        let playlist = playlist.replacen(
            "#EXTM3U\n",
            "#EXTM3U\n#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n",
            1,
        );
        return (
            [
                (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            playlist,
        )
            .into_response();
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
    fn reads_full_duration_from_demuxer() {
        assert_eq!(ffmpeg_duration_ms("  Duration: 01:30:05.25, start: 0.000"), Some(5_405_250));
        assert_eq!(ffmpeg_duration_ms("  Duration: N/A, start: 0.000"), None);
    }

    #[test]
    fn youtube_search_returns_only_playable_result_fields() {
        let data = json!({"entries": [
            {"id":"aqz-KE-bpKQ","title":"Big Buck Bunny","uploader":"Blender","duration":634.8,"url":"internal"},
            {"id":"YE7VzlLtp-4","title":"Live", "is_live":true},
            {"id":"https://example.org","title":"Invalid"}
        ]});
        assert_eq!(
            json!(youtube_results(&data)),
            json!([
                {"id":"aqz-KE-bpKQ","title":"Big Buck Bunny","channel":"Blender","duration":634}
            ])
        );
    }

    #[test]
    fn youtube_accepts_only_a_video_id_and_https_cdn_streams() {
        assert!(valid_youtube_id("aqz-KE-bpKQ"));
        assert!(!valid_youtube_id("https://youtu.be/aqz-KE-bpKQ"));
        for invalid in [
            "http://rr1.googlevideo.com/v",
            "https://googlevideo.com.example.org/v",
            "https://x.googlevideo.com:8443/v",
            "https://a@x.googlevideo.com/v",
        ] {
            assert!(youtube_media_url(&json!({"url": invalid})).is_err());
        }
        assert!(youtube_media_url(&json!({"url": "https://rr1.googlevideo.com/v"})).is_ok());
    }

    #[test]
    fn media_paths_only_allow_generated_names() {
        assert!(valid_file("segment-0000000.m4s"));
        assert!(valid_file("index.m3u8"));
        assert!(!valid_file("index.m3u8.tmp"));
        assert!(!valid_file("../secret"));
        assert!(!valid_id(".."));
    }

    #[tokio::test]
    async fn incomplete_header_is_not_a_playable_playlist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.m3u8");
        fs::write(&path, "#EXTM3U\n#EXT-X-TARGETDURATION:0\n")
            .await
            .unwrap();
        assert!(!playlist_ready(dir.path()).await);
        fs::write(&path, "#EXTM3U\n#EXT-X-TARGETDURATION:2\n")
            .await
            .unwrap();
        assert!(playlist_ready(dir.path()).await);
    }

    #[tokio::test]
    async fn cache_size_reads_only_published_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("segment-0000000.m4s"), b"done")
            .await
            .unwrap();
        fs::write(dir.path().join("segment-0000001.m4s.tmp"), b"still writing")
            .await
            .unwrap();
        assert_eq!(cache_size(dir.path()).await.unwrap(), 4);
    }
}
