use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder},
    redirect::Policy,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Api {
    pub http: Client,
    base: Url,
    token: String,
}

#[derive(Clone, Deserialize)]
pub struct Movie {
    pub title: String,
    pub details: String,
    pub url: String,
    pub poster: Option<String>,
}

#[derive(Deserialize)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: Option<String>,
    pub duration: Option<u64>,
}

#[derive(Deserialize)]
pub struct Dub {
    pub name: String,
    pub seasons: BTreeMap<u32, Vec<u32>>,
}

#[derive(Clone, Serialize)]
pub struct Selection {
    pub url: String,
    pub dubbing: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub quality: String,
}

#[derive(Clone)]
pub enum Source {
    Rezka(Selection),
    YouTube(String),
}

#[derive(Clone, Deserialize)]
pub struct Job {
    pub id: String,
    pub phase: String,
    pub duration_ms: Option<u64>,
}

impl Api {
    pub fn new(address: &str, token: &str) -> Result<Self> {
        let base = Url::parse(address.trim()).context("Укажите HTTPS-адрес сервера")?;
        ensure!(
            base.scheme() == "https"
                && base.host().is_some()
                && base.username().is_empty()
                && base.password().is_none()
                && base.path() == "/"
                && base.query().is_none()
                && base.fragment().is_none(),
            "Укажите HTTPS-адрес сервера без пути"
        );
        let token = token.trim();
        ensure!(
            token.len() >= 32 && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Введите ключ доступа"
        );
        let http = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            base,
            token: token.into(),
        })
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.http
            .get(self.base.join(path).expect("internal server path"))
            .bearer_auth(&self.token)
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.http
            .post(self.base.join(path).expect("internal server path"))
            .bearer_auth(&self.token)
    }

    pub fn search(&self, query: &str) -> Result<Vec<Movie>> {
        decode(self.get("/api/search").query(&[("q", query)]))
    }

    pub fn search_youtube(&self, query: &str) -> Result<Vec<Video>> {
        decode(self.get("/api/youtube/search").query(&[("q", query)]))
    }

    pub fn tracks(&self, url: &str) -> Result<Vec<Dub>> {
        decode(self.get("/api/tracks").query(&[("url", url)]))
    }

    pub fn qualities(&self, selection: &Selection) -> Result<Vec<String>> {
        decode(self.post("/api/qualities").json(selection))
    }

    pub fn queue(&self, source: &Source) -> Result<Job> {
        let job: Job = match source {
            Source::Rezka(selection) => decode(self.post("/api/jobs").json(selection)),
            Source::YouTube(id) => decode(
                self.post("/api/youtube/jobs")
                    .json(&json!({"video_id": id})),
            ),
        }?;
        ensure!(valid_id(&job.id), "Сервер вернул неверный идентификатор");
        Ok(job)
    }

    pub fn ready(&self, mut job: Job) -> Result<Job> {
        let deadline = Instant::now() + Duration::from_secs(180);
        let path = format!("/api/jobs/{}", job.id);
        loop {
            match job.phase.as_str() {
                "streaming" | "complete" => {
                    if job.duration_ms.is_none() {
                        job = decode(self.get(&path)).unwrap_or(job);
                    }
                    return Ok(job);
                }
                "failed" => bail!("Сервер не смог подготовить видео"),
                _ if Instant::now() >= deadline => {
                    bail!("Сервер ещё готовит видео. Повторите попытку.")
                }
                _ => thread::sleep(Duration::from_secs(1)),
            }
            job = decode(self.get(&path))?;
            ensure!(valid_id(&job.id), "Сервер вернул неверный идентификатор");
        }
    }
}

fn decode<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let response = request.send().context("Ошибка соединения с сервером")?;
    let status = response.status();
    if !status.is_success() {
        let message = response
            .json::<serde_json::Value>()
            .ok()
            .and_then(|body| body["error"].as_str().map(str::to_owned));
        bail!(
            "{}",
            message.unwrap_or_else(|| format!("Сервер ответил {status}"))
        );
    }
    response.json().context("Сервер вернул неожиданный ответ")
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn youtube_id(input: &str) -> Option<String> {
    let url = Url::parse(input.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let mut parts = url.path_segments()?;
    let first = parts.next()?;
    let candidate = match url.host_str()? {
        "youtu.be" => first.to_owned(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" => match first {
            "watch" => url
                .query_pairs()
                .find(|(key, _)| key == "v")?
                .1
                .into_owned(),
            "shorts" | "live" | "embed" => parts.next()?.to_owned(),
            _ => return None,
        },
        _ => return None,
    };
    (candidate.len() == 11
        && candidate
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_youtube_links_and_rejects_lookalike_hosts() {
        assert_eq!(
            youtube_id("https://www.youtube.com/watch?v=aqz-KE-bpKQ&t=12").as_deref(),
            Some("aqz-KE-bpKQ")
        );
        assert_eq!(
            youtube_id("https://youtu.be/aqz-KE-bpKQ?si=1").as_deref(),
            Some("aqz-KE-bpKQ")
        );
        assert_eq!(
            youtube_id("https://youtube.com.evil.invalid/watch?v=aqz-KE-bpKQ"),
            None
        );
        assert_eq!(youtube_id("https://youtu.be/%2e%2e"), None);
    }
}
