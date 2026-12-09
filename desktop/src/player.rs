use crate::api::{Api, Job, Source, valid_id};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    env,
    io::{Cursor, Read},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    thread,
    time::Duration,
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub struct Playback {
    process: Child,
    running: Arc<AtomicBool>,
    pub duration_ms: Option<u64>,
}

struct Episode {
    title: String,
    source: Source,
    job: Mutex<Option<Job>>,
    prefetched_next: AtomicBool,
}

struct Session {
    api: Api,
    root: String,
    secret_path: String,
    episodes: Vec<Episode>,
}

impl Playback {
    pub fn open(api: Api, entries: Vec<(String, Source)>, ahead: u32, start: u32) -> Result<Self> {
        let executable = mpv_path()
            .context("Установите mpv и добавьте его в PATH или положите рядом с приложением")?;
        let episodes: Vec<_> = entries
            .into_iter()
            .map(|(title, source)| Episode {
                title,
                source,
                job: Mutex::new(None),
                prefetched_next: AtomicBool::new(false),
            })
            .collect();
        let first = episodes.first().context("Выберите видео")?;
        let job = api.ready(api.queue(&first.source)?)?;
        let duration_ms = job.duration_ms;
        *first.job.lock().unwrap() = Some(job);

        let mut random = [0u8; 24];
        getrandom::fill(&mut random)
            .map_err(|_| anyhow!("Не удалось открыть локальный проигрыватель"))?;
        let key: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let server = Server::http("127.0.0.1:0")
            .map_err(|_| anyhow!("Не удалось открыть локальный проигрыватель"))?;
        let addr = server
            .server_addr()
            .to_ip()
            .context("Неверный адрес проигрывателя")?;
        let secret_path = format!("/{key}/");
        let root = format!("http://{addr}{secret_path}");
        let session = Arc::new(Session {
            api,
            root,
            secret_path,
            episodes,
        });
        let running = Arc::new(AtomicBool::new(true));
        let loop_running = running.clone();
        let stream = format!("{}queue.m3u", session.root);
        thread::spawn(move || serve(server, session, loop_running));
        let process = Command::new(executable)
            .args(["--no-config", "--no-terminal", "--ytdl=no", "--hwdec=auto-safe",
                "--cache=yes", "--cache-on-disk=yes", "--demuxer-max-bytes=128MiB",
                "--cache-pause=yes", "--cache-pause-initial=yes", "--network-timeout=20",
                "--force-window=immediate", "--no-resume-playback",
                "--demuxer-lavf-o=reconnect=1,reconnect_on_network_error=1,reconnect_on_http_error=5xx,reconnect_delay_max=4"])
            .arg(format!("--cache-secs={}", ahead.clamp(30, 1200)))
            .arg(format!("--cache-pause-wait={}", start.clamp(2, 30)))
            .arg(format!("--playlist={stream}"))
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        match process {
            Ok(process) => Ok(Self {
                process,
                running,
                duration_ms,
            }),
            Err(error) => {
                running.store(false, Relaxed);
                Err(error).context("Не удалось запустить mpv")
            }
        }
    }

    pub fn exited(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.process.try_wait()
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.running.store(false, Relaxed);
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

pub fn mpv_path() -> Option<PathBuf> {
    let name = if cfg!(windows) { "mpv.exe" } else { "mpv" };
    let exe = env::current_exe().ok()?;
    let beside = exe.parent()?.join(name);
    if beside.is_file() {
        return Some(beside);
    }
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn media_route(path: &str, max: usize) -> Option<(usize, &str)> {
    let (slot, name) = path.split_once('/')?;
    let slot = slot.parse::<usize>().ok().filter(|slot| *slot < max)?;
    if matches!(name, "index.m3u8" | "init.mp4")
        || name
            .strip_prefix("segment-")
            .and_then(|s| s.strip_suffix(".m4s"))
            .is_some_and(|n| {
                !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit())
            })
    {
        return Some((slot, name));
    }
    None
}

fn serve(server: Server, session: Arc<Session>, running: Arc<AtomicBool>) {
    let workers = Arc::new(AtomicUsize::new(0));
    while running.load(Relaxed) {
        let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        if !matches!(request.method(), Method::Get | Method::Head)
            || !request.url().starts_with(&session.secret_path)
        {
            let _ = request.respond(Response::empty(404));
            continue;
        }
        if workers.load(Relaxed) >= 8 {
            let _ = request.respond(Response::empty(503));
            continue;
        }
        workers.fetch_add(1, Relaxed);
        let (workers, session) = (workers.clone(), session.clone());
        thread::spawn(move || {
            let response = session.respond(&request).unwrap_or_else(|_| {
                Response::new(
                    StatusCode(502),
                    vec![],
                    Box::new(Cursor::new(vec![])),
                    Some(0),
                    None,
                )
            });
            let _ = request.respond(response);
            workers.fetch_sub(1, Relaxed);
        });
    }
}

impl Session {
    fn respond(self: &Arc<Self>, request: &Request) -> Result<Response<Box<dyn Read + Send>>> {
        let path = request
            .url()
            .strip_prefix(&self.secret_path)
            .unwrap_or_default();
        if path == "queue.m3u" {
            let mut playlist = String::from("#EXTM3U\n");
            for (index, item) in self.episodes.iter().enumerate() {
                let title = item.title.replace(['\r', '\n'], " ");
                playlist.push_str(&format!(
                    "#EXTINF:-1,{title}\n{}{index}/index.m3u8\n",
                    self.root
                ));
            }
            return Ok(bytes(200, playlist.into_bytes(), "audio/x-mpegurl"));
        }
        let Some((index, name)) = media_route(path, self.episodes.len()) else {
            return Ok(bytes(404, Vec::new(), "text/plain"));
        };
        let episode = &self.episodes[index];
        let id = {
            let mut slot = episode.job.lock().unwrap();
            if slot.is_none() {
                *slot = Some(self.api.queue(&episode.source)?);
            }
            let job = slot.as_mut().unwrap();
            if name == "index.m3u8" && !matches!(job.phase.as_str(), "streaming" | "complete") {
                *job = self.api.ready(job.clone())?;
            }
            ensure!(valid_id(&job.id), "Неверный идентификатор видео");
            job.id.clone()
        };
        if name == "index.m3u8"
            && index + 1 < self.episodes.len()
            && !episode.prefetched_next.swap(true, Relaxed)
        {
            let session = self.clone();
            thread::spawn(move || {
                let next = &session.episodes[index + 1];
                let mut job = next.job.lock().unwrap();
                if job.is_none() {
                    *job = session.api.queue(&next.source).ok();
                }
            });
        }
        let mut upstream = self.api.get(&format!("/media/{id}/{name}"));
        if let Some(range) = request.headers().iter().find(|h| h.field.equiv("Range")) {
            upstream = upstream.header("range", range.value.as_str());
        }
        let upstream = upstream.send()?;
        // The backend generates a relative HLS playlist. Reject everything else before passing it to mpv.
        if name == "index.m3u8" && upstream.status().is_success() {
            let mut data = Vec::new();
            upstream.take(4 * 1024 * 1024).read_to_end(&mut data)?;
            let playlist = std::str::from_utf8(&data)?;
            ensure!(
                safe_manifest(playlist),
                "Сервер вернул неподдерживаемый плейлист"
            );
            return Ok(bytes(200, data, "application/vnd.apple.mpegurl"));
        }
        let status = upstream.status().as_u16();
        if !(200..300).contains(&status) {
            return Ok(bytes(
                if status < 400 { 502 } else { status },
                Vec::new(),
                "text/plain",
            ));
        }
        let headers = ["content-type", "content-range", "accept-ranges"]
            .into_iter()
            .filter_map(|name| {
                Header::from_bytes(name.as_bytes(), upstream.headers().get(name)?.as_bytes()).ok()
            })
            .collect();
        let length = upstream
            .content_length()
            .and_then(|len| len.try_into().ok());
        Ok(Response::new(
            StatusCode(status),
            headers,
            Box::new(upstream),
            length,
            None,
        ))
    }
}

fn bytes(status: u16, data: Vec<u8>, content_type: &str) -> Response<Box<dyn Read + Send>> {
    let len = data.len();
    let headers = vec![Header::from_bytes(b"Content-Type", content_type.as_bytes()).unwrap()];
    Response::new(
        StatusCode(status),
        headers,
        Box::new(Cursor::new(data)),
        Some(len),
        None,
    )
}

fn safe_manifest(text: &str) -> bool {
    text.starts_with("#EXTM3U")
        && text.lines().all(|line| {
            let line = line.trim();
            if line.starts_with("#EXT-X-MAP:") {
                return line == "#EXT-X-MAP:URI=\"init.mp4\"";
            }
            if line.starts_with('#') {
                return !line.contains("URI=") && !line.starts_with("#EXT-X-STREAM-INF");
            }
            line.is_empty()
                || (line.starts_with("segment-") && media_route(&format!("0/{line}"), 1).is_some())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_generated_media_has_a_local_route() {
        assert_eq!(
            media_route("1/segment-0000009.m4s", 2),
            Some((1, "segment-0000009.m4s"))
        );
        for path in [
            "2/init.mp4",
            "0/../init.mp4",
            "0/%2e%2e",
            "0/index.m3u8?url=https://x",
            "0/segment--2.m4s",
        ] {
            assert_eq!(media_route(path, 2), None);
        }
    }

    #[test]
    fn rejects_upstream_urls_in_manifests() {
        assert!(safe_manifest(
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nsegment-0000000.m4s\n"
        ));
        assert!(!safe_manifest(
            "#EXTM3U\n#EXT-X-MAP:URI=\"https://elsewhere.invalid/helper\"\n"
        ));
        assert!(!safe_manifest(
            "#EXTM3U\nhttps://elsewhere.invalid/segment.m4s\n"
        ));
    }
}
