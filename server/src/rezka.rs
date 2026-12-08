use crate::{
    browser::{Browser, Session},
    media,
    progress::{self, Progress, Stage},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, alphabet, engine::general_purpose::GeneralPurpose};
use regex::Regex;
use reqwest::{Client, RequestBuilder, Response, Url, header};
use scraper::{Html, Selector};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::task::JoinSet;
use tokio::{fs::File, io::AsyncWriteExt, process::Command, time::timeout};

const USER_AGENT: &str = "Mozilla/5.0";
const METADATA_TIMEOUT: Duration = Duration::from_secs(12);
const MOVIE_TIMEOUT: Duration = Duration::from_secs(45 * 60);

#[derive(Clone)]
pub struct Movie {
    pub title: String,
    pub poster: Option<Url>,
    pub details: String,
    pub series: bool,
    path: String,
    route: usize,
    other_paths: Vec<(usize, String)>,
    track_sources: BTreeMap<String, Vec<TrackSource>>,
}

impl Movie {
    pub fn has_other_mirrors(&self) -> bool {
        !self.other_paths.is_empty()
    }
}

#[derive(Clone)]
pub struct Dubbing {
    pub id: u64,
    pub name: String,
}

#[derive(Clone)]
struct TrackSource {
    route: usize,
    dubbing: Dubbing,
    seasons: Seasons,
}

#[derive(Clone)]
pub struct Route {
    base: Url,
    client: Client,
    proxy: Option<Url>,
    browser: Option<Arc<Browser>>,
}

pub struct Rezka(Vec<Route>, Mutex<BTreeMap<(Url, Access), (usize, Instant)>>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Access {
    Search,
    Tracks,
    Playback,
}

#[derive(Debug, PartialEq)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("movie exceeds Telegram upload limit")
    }
}
impl std::error::Error for TooLarge {}

#[derive(Deserialize)]
struct PlayerResponse {
    success: bool,
    url: Option<String>,
    episodes: Option<String>,
}

pub type Seasons = BTreeMap<u32, Vec<u32>>;
pub type SeriesTracks = Vec<(Dubbing, Seasons)>;
type Streams = Vec<(String, Vec<Url>)>;

#[derive(Clone)]
pub struct Playback {
    route: usize,
    referer: Url,
    streams: Streams,
    fetched: Instant,
}

impl Playback {
    pub fn qualities(&self) -> impl Iterator<Item = &str> {
        self.streams.iter().map(|(quality, _)| quality.as_str())
    }
}

#[derive(Clone, Copy)]
pub struct Episode {
    pub season: u32,
    pub number: u32,
}

#[derive(Clone, Copy)]
pub struct Transfer<'a> {
    pub path: &'a Path,
    pub max: u64,
    pub progress: &'a Progress,
}

impl Rezka {
    pub fn title_url(&self, movie: &Movie) -> Url {
        self.0[movie.route]
            .base
            .join(&movie.path)
            .expect("catalog path")
    }

    pub fn stream_input(&self, playback: &Playback, quality: &str) -> Result<Vec<Command>> {
        let (_, urls) = playback
            .streams
            .iter()
            .find(|(name, _)| name == quality)
            .context("requested quality unavailable")?;
        let mut inputs = Vec::new();
        for url in urls {
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }
            for filter_aac in [true, false] {
                let mut command = Command::new("ffmpeg");
                command.kill_on_drop(true).args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-y",
                    "-protocol_whitelist",
                    "http,https,tcp,tls,crypto,httpproxy",
                    "-rw_timeout",
                    "15000000",
                    "-reconnect",
                    "1",
                    "-reconnect_on_network_error",
                    "1",
                    "-reconnect_on_http_error",
                    "429,5xx",
                    "-reconnect_streamed",
                    "1",
                    "-reconnect_delay_max",
                    "8",
                    "-user_agent",
                    USER_AGENT,
                    "-referer",
                    playback.referer.as_str(),
                ]);
                if let Some(proxy) = &self.0[playback.route].proxy {
                    if proxy.scheme() == "http" {
                        command.arg("-http_proxy").arg(proxy.as_str());
                    }
                }
                command.arg("-i").arg(url.as_str());
                if filter_aac {
                    command.args(["-bsf:a", "aac_adtstoasc"]);
                }
                inputs.push(command);
            }
        }
        Ok(inputs)
    }

    pub fn new(mirrors: &str, proxies: &str) -> Result<Self> {
        let browser = std::env::var("REZKA_BROWSER_URL")
            .ok()
            .filter(|value| !value.is_empty())
            .map(|url| Browser::new(&url).map(Arc::new))
            .transpose()?;
        let mirrors: Vec<_> = values(mirrors).map(Url::parse).collect::<Result<_, _>>()?;
        ensure!(!mirrors.is_empty(), "REZKA_MIRRORS is empty");
        for mirror in &mirrors {
            ensure!(
                matches!(mirror.scheme(), "http" | "https")
                    && mirror.path() == "/"
                    && mirror.query().is_none()
                    && mirror.fragment().is_none()
                    && mirror.username().is_empty()
                    && mirror.password().is_none(),
                "REZKA_MIRRORS must contain HTTP(S) origins"
            );
        }

        let mut routes = Vec::new();
        for proxy in std::iter::once(None).chain(values(proxies).map(Some)) {
            let proxy = proxy
                .map(Url::parse)
                .transpose()
                .context("invalid proxy URL")?;
            if let Some(proxy) = &proxy {
                ensure!(
                    matches!(proxy.scheme(), "http" | "socks5" | "socks5h"),
                    "supported proxies: http://, socks5://, socks5h://"
                );
            }
            for base in &mirrors {
                let mut builder = Client::builder()
                    .no_proxy()
                    .cookie_store(true)
                    .user_agent(USER_AGENT)
                    .connect_timeout(Duration::from_secs(6))
                    .read_timeout(Duration::from_secs(20));
                if let Some(proxy) = &proxy {
                    builder = builder.proxy(reqwest::Proxy::all(proxy.as_str())?);
                }
                routes.push(Route {
                    base: base.clone(),
                    client: builder.build()?,
                    proxy: proxy.clone(),
                    browser: None,
                });
            }
        }
        if let Some(browser) = browser {
            let browser_routes: Vec<_> = routes
                .iter()
                .filter(|route| {
                    route.proxy.as_ref().is_none_or(|proxy| {
                        proxy.scheme() == "http"
                            && proxy.username().is_empty()
                            && proxy.password().is_none()
                    })
                })
                .cloned()
                .map(|mut route| {
                    route.browser = Some(browser.clone());
                    route
                })
                .collect();
            routes.extend(browser_routes);
        }
        Ok(Self(routes, Mutex::default()))
    }

    fn preferred(&self, base: &Url, access: Access) -> Option<usize> {
        let routes = self.1.lock().unwrap_or_else(|error| error.into_inner());
        let (index, seen) = routes.get(&(base.clone(), access))?;
        (seen.elapsed() < Duration::from_secs(15 * 60)).then_some(*index)
    }

    fn remember(&self, index: usize, access: Access) {
        self.1
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                (self.0[index].base.clone(), access),
                (index, Instant::now()),
            );
    }

    fn routes(&self, preferred: usize) -> impl Iterator<Item = (usize, &Route)> {
        self.0
            .get(preferred)
            .map(|route| (preferred, route))
            .into_iter()
            .chain(
                self.0
                    .iter()
                    .enumerate()
                    .filter(move |(i, _)| *i != preferred),
            )
    }

    fn title_routes<'a>(
        &'a self,
        movie: &'a Movie,
    ) -> impl Iterator<Item = (usize, &'a Route, &'a str)> {
        self.routes(movie.route).filter_map(move |(index, route)| {
            let path = if route.base == self.0[movie.route].base {
                &movie.path
            } else {
                &movie
                    .other_paths
                    .iter()
                    .find(|(origin, _)| self.0[*origin].base == route.base)?
                    .1
            };
            Some((index, route, path.as_str()))
        })
    }

    pub fn title_from_url(&self, input: &str) -> Result<Movie> {
        let url = Url::parse(input).context("invalid title URL")?;
        let path = url.path();
        ensure!(
            is_title_path(path) && url.username().is_empty() && url.password().is_none(),
            "invalid title URL"
        );
        let route = self
            .0
            .iter()
            .position(|route| route.base.origin() == url.origin())
            .context("mirror is not configured")?;
        let title = path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .trim_end_matches(".html");
        let title = title
            .split_once('-')
            .map_or(title, |(_, title)| title)
            .replace('-', " ");
        Ok(Movie {
            title,
            poster: None,
            details: self.0[route].base.host_str().unwrap_or_default().into(),
            series: false,
            path: path.into(),
            route,
            other_paths: Vec::new(),
            track_sources: BTreeMap::new(),
        })
    }

    pub async fn search(&self, title: &str) -> Result<Vec<Movie>> {
        let mut catalogs = JoinSet::new();
        for (index, route) in self.routes(0) {
            if self.0[..index]
                .iter()
                .any(|earlier| earlier.base == route.base)
            {
                continue;
            }
            let mut routes: Vec<_> = self
                .routes(index)
                .filter(|(_, candidate)| candidate.base == route.base)
                .map(|(index, route)| (index, route.clone()))
                .collect();
            let preferred = self.preferred(&route.base, Access::Search);
            routes.sort_by_key(|(index, _)| Some(*index) != preferred);
            let title = title.to_owned();
            catalogs.spawn(async move {
                for (index, route) in routes {
                    if let Ok(movies) = route.search(&title, index).await {
                        return Some((index, movies));
                    }
                }
                None
            });
        }
        let mut found = Vec::new();
        let mut available = false;
        while let Some(result) = catalogs.join_next().await {
            if let Ok(Some((index, movies))) = result {
                self.remember(index, Access::Search);
                available = true;
                found.extend(movies);
            }
        }
        ensure!(available, "no working catalog route");
        found.sort_by_key(|movie| {
            self.0
                .iter()
                .position(|route| route.base == self.0[movie.route].base)
        });
        let mut movies: Vec<Movie> = Vec::new();
        for movie in found {
            if let Some(first) = movies.iter_mut().find(|first| same_title(first, &movie)) {
                if first.poster.is_none() {
                    first.poster.clone_from(&movie.poster);
                }
                if self.0[first.route].base != self.0[movie.route].base
                    && !first
                        .other_paths
                        .iter()
                        .any(|(route, _)| self.0[*route].base == self.0[movie.route].base)
                {
                    first.other_paths.push((movie.route, movie.path));
                }
            } else {
                movies.push(movie);
            }
        }
        movies.truncate(10);
        Ok(movies)
    }

    pub async fn tracks(&self, movie: &mut Movie) -> Result<SeriesTracks> {
        let mut mirrors: Vec<Vec<(usize, Route, String)>> = Vec::new();
        for (index, route, path) in self.title_routes(movie) {
            let source = (index, route.clone(), path.to_owned());
            if let Some(routes) = mirrors
                .iter_mut()
                .find(|routes| routes[0].1.base == route.base)
            {
                routes.push(source);
            } else {
                mirrors.push(vec![source]);
            }
        }
        let mut requests = JoinSet::new();
        for (order, mut routes) in mirrors.into_iter().enumerate() {
            let mirror = &routes[0].1.base;
            let preferred = std::iter::once(movie.route)
                .chain(movie.other_paths.iter().map(|(index, _)| *index))
                .find(|&index| self.0[index].base == *mirror);
            let remembered = self.preferred(mirror, Access::Tracks);
            routes.sort_by_key(|(index, route, _)| {
                (
                    Some(*index) != remembered,
                    Some(*index) != preferred,
                    preferred.is_some_and(|preferred| self.0[preferred].proxy != route.proxy),
                )
            });
            requests.spawn(async move {
                for (index, route, path) in routes {
                    match route.tracks(&path).await {
                        Ok((series, tracks)) if !tracks.is_empty() => {
                            return Some((order, index, series, tracks));
                        }
                        Err(error) if route.browser.is_some() => {
                            eprintln!(
                                "browser tracks unavailable on route {}: {error:#}",
                                index + 1
                            );
                        }
                        _ => eprintln!("tracks unavailable on route {}", index + 1),
                    }
                }
                None
            });
        }
        let mut results = Vec::new();
        while let Some(result) = requests.join_next().await {
            if let Ok(Some(result)) = result {
                results.push(result);
            }
        }
        results.sort_by_key(|(order, _, _, _)| *order);
        movie.series = results.first().context("tracks unavailable")?.2;
        movie.track_sources.clear();
        let mut tracks = Vec::new();
        for (_, index, series, source) in results {
            if series == movie.series {
                for (dubbing, seasons) in &source {
                    movie
                        .track_sources
                        .entry(dubbing_key(&dubbing.name))
                        .or_default()
                        .push(TrackSource {
                            route: index,
                            dubbing: dubbing.clone(),
                            seasons: seasons.clone(),
                        });
                }
                self.remember(index, Access::Tracks);
                merge_tracks(&mut tracks, source);
            }
        }
        tracks.sort_by_key(|(dubbing, _)| !name_key(&dubbing.name).starts_with("flowersmedia"));
        Ok(tracks)
    }

    fn playback_routes<'a>(
        &'a self,
        movie: &'a Movie,
        dubbing: &Dubbing,
        episode: Option<Episode>,
    ) -> Vec<(usize, &'a Route, &'a str, &'a Dubbing)> {
        let sources = movie.track_sources.get(&dubbing_key(&dubbing.name));
        let mut routes: Vec<_> = self
            .title_routes(movie)
            .filter_map(|(index, route, path)| {
                let source = sources?.iter().find(|source| {
                    self.0[source.route].base == route.base
                        && episode.is_none_or(|episode| {
                            source.seasons.get(&episode.season).is_some_and(|episodes| {
                                episodes.binary_search(&episode.number).is_ok()
                            })
                        })
                })?;
                Some((index != source.route, index, route, path, &source.dubbing))
            })
            .collect();
        routes.sort_by_key(|&(fallback, index, route, _, _)| {
            (
                Some(index) != self.preferred(&route.base, Access::Playback),
                fallback,
            )
        });
        routes
            .into_iter()
            .map(|(_, index, route, path, dubbing)| (index, route, path, dubbing))
            .collect()
    }

    pub async fn playback(
        &self,
        movie: &Movie,
        dubbing: &Dubbing,
        episode: Option<Episode>,
    ) -> Result<Playback> {
        for (index, route, title_path, source) in self.playback_routes(movie, dubbing, episode) {
            if let Ok((referer, streams)) = route.streams(title_path, source, episode).await {
                self.remember(index, Access::Playback);
                return Ok(Playback {
                    route: index,
                    referer,
                    streams,
                    fetched: Instant::now(),
                });
            }
            eprintln!("player unavailable on route {}", index + 1);
        }
        bail!("player unavailable")
    }

    pub async fn download(
        &self,
        movie: &Movie,
        dubbing: &Dubbing,
        episode: Option<Episode>,
        quality: &str,
        transfer: Transfer<'_>,
        cached: Option<&Playback>,
    ) -> Result<u64> {
        let mut oversized = false;
        if let Some(cached) =
            cached.filter(|cached| cached.fetched.elapsed() < Duration::from_secs(60))
        {
            match self.0[cached.route]
                .save_streams(&cached.referer, cached.streams.clone(), quality, transfer)
                .await
            {
                Ok(size) => return Ok(size),
                Err(err) => oversized = err.is::<TooLarge>(),
            }
        }
        for (index, route, title_path, source) in self.playback_routes(movie, dubbing, episode) {
            transfer
                .progress
                .set(Stage::Source, route.base.host_str().unwrap_or_default());
            let Ok((referer, streams)) = route.streams(title_path, source, episode).await else {
                continue;
            };
            match route
                .save_streams(&referer, streams, quality, transfer)
                .await
            {
                Ok(size) => {
                    self.remember(index, Access::Playback);
                    return Ok(size);
                }
                Err(err) if err.is::<TooLarge>() => oversized = true,
                Err(_) => eprintln!("media transfer failed on route {}", index + 1),
            }
        }
        if oversized {
            return Err(TooLarge.into());
        }
        bail!("selected stream unavailable")
    }
}

fn values(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn selector(value: &str) -> Selector {
    Selector::parse(value).expect("static CSS selector")
}

fn label(element: scraper::ElementRef<'_>) -> String {
    element
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

async fn page(request: RequestBuilder) -> Result<String> {
    Ok(request
        .timeout(METADATA_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?)
}

fn is_title_path(path: &str) -> bool {
    let path = path
        .strip_prefix("/ua/")
        .or_else(|| path.strip_prefix("/ru/"))
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or("");
    path.ends_with(".html")
        && matches!(
            path.split('/').next(),
            Some("films" | "series" | "cartoons" | "animation" | "anime")
        )
}

fn name_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn dubbing_key(name: &str) -> String {
    let name = match name
        .trim()
        .strip_suffix(')')
        .and_then(|name| name.rsplit_once(" ("))
    {
        Some((label, alias))
            if label.chars().any(|c| matches!(c, 'А'..='я' | 'Ё' | 'ё'))
                && alias.chars().any(|c| c.is_ascii_alphabetic())
                && alias.is_ascii()
                && !alias.starts_with('+') =>
        {
            alias
        }
        _ => name,
    };
    let key = name_key(name);
    match key.as_str() {
        "anilibriatv" => "anilibria".into(),
        "octopusultradox" => "ultradox".into(),
        _ => key,
    }
}

fn same_title(first: &Movie, second: &Movie) -> bool {
    static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:18|19|20)\d{2}\b").unwrap());
    let first_year = YEAR.find(&first.details).map(|year| year.as_str());
    let second_year = YEAR.find(&second.details).map(|year| year.as_str());
    let first_path = first.path.rsplit('/').next();
    let second_path = second.path.rsplit('/').next();
    first_year == second_year
        && (first_path == second_path
            || (first_year.is_some() && name_key(&first.title) == name_key(&second.title)))
}

fn merge_tracks(tracks: &mut SeriesTracks, source: SeriesTracks) {
    for (dubbing, seasons) in source {
        let key = dubbing_key(&dubbing.name);
        if let Some((_, existing)) = tracks
            .iter_mut()
            .find(|(track, _)| dubbing_key(&track.name) == key)
        {
            for (season, episodes) in seasons {
                let merged = existing.entry(season).or_default();
                merged.extend(episodes);
                merged.sort_unstable();
                merged.dedup();
            }
        } else {
            tracks.push((dubbing, seasons));
        }
    }
}

fn parse_search(html: &str, base: &Url, route: usize) -> Result<Vec<Movie>> {
    let document = Html::parse_document(html);
    let item_selector = selector(".b-content__inline_item, .postItem");
    let mut items = document.select(&item_selector).peekable();
    ensure!(
        items.peek().is_some()
            || document
                .select(&selector(".b-content__search_wrapper .b-info__message"))
                .next()
                .is_some()
            || document
                .select(&selector("title"))
                .any(|title| label(title) == "Поиск по сайту"),
        "unknown search page"
    );
    let link = selector(".b-content__inline_item-link a, .postItem-title .postTitle a");
    let info = selector(".b-content__inline_item-link div, .postItem-title .misc");
    let poster = selector(".b-content__inline_item-cover img, .postItem-cover img, .postItem img");
    let mut movies = Vec::new();
    for item in items {
        let Some(anchor) = item.select(&link).next() else {
            continue;
        };
        let Some(href) = anchor.attr("href").and_then(|href| base.join(href).ok()) else {
            continue;
        };
        let path = href.path();
        if !matches!(href.scheme(), "http" | "https")
            || !is_title_path(path)
            || movies.iter().any(|movie: &Movie| movie.path == path)
        {
            continue;
        }
        let details = item.select(&info).next().map(label).unwrap_or_default();
        let poster = item.select(&poster).find_map(|image| {
            ["data-src", "data-original", "src"].into_iter().find_map(|attribute| {
                let url = base.join(image.attr(attribute)?).ok()?;
                (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
                    .then_some(url)
            })
        });
        movies.push(Movie {
            title: label(anchor),
            poster,
            details,
            series: path.starts_with("/series/")
                || item.select(&selector(".cat.series")).next().is_some(),
            path: path.into(),
            route,
            other_paths: Vec::new(),
            track_sources: BTreeMap::new(),
        });
    }
    Ok(movies)
}

fn parse_details(html: &str) -> Result<(u64, bool, Vec<Dubbing>)> {
    static PLAYER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"initCDN(Movies|Series)Events\s*\(\s*(\d+)\s*,\s*(\d+)").unwrap()
    });
    let captures = PLAYER.captures(html).context("movie player missing")?;
    let series = &captures[1] == "Series";
    let id = captures[2].parse()?;
    let default = captures[3].parse()?;
    let document = Html::parse_document(html);
    let mut dubbings = Vec::new();
    for item in document.select(&selector("#translators-list [data-translator_id]")) {
        let Some(id) = item
            .attr("data-translator_id")
            .and_then(|id| id.parse().ok())
        else {
            continue;
        };
        if item
            .value()
            .classes()
            .any(|class| class == "b-prem_translator")
        {
            continue;
        }
        let mut name = label(item);
        if let Some(language) = item
            .select(&selector("img[title]"))
            .next()
            .and_then(|img| img.attr("title"))
            && !name.contains(language)
        {
            name = format!("{name} ({language})");
        }
        if !name.is_empty() {
            dubbings.push(Dubbing { id, name });
        }
    }
    if dubbings.is_empty()
        && document
            .select(&selector("#translators-list [data-translator_id]"))
            .next()
            .is_none()
    {
        let name = document
            .select(&selector(".b-post__info tr"))
            .find_map(|row| {
                label(row)
                    .to_lowercase()
                    .contains("переводе")
                    .then(|| row.select(&selector("td")).last().map(label))
                    .flatten()
            });
        dubbings.push(Dubbing {
            id: default,
            name: name.unwrap_or_else(|| "По умолчанию".into()),
        });
    }
    ensure!(!dubbings.is_empty(), "no public dubbings");
    Ok((id, series, dubbings))
}

fn parse_episodes(html: &str) -> Result<Seasons> {
    let document = Html::parse_fragment(html);
    let mut seasons = Seasons::new();
    for item in document.select(&selector(
        ".b-simple_episode__item[data-season_id][data-episode_id]",
    )) {
        if let (Some(season), Some(number)) = (
            item.attr("data-season_id")
                .and_then(|value| value.parse::<u32>().ok()),
            item.attr("data-episode_id")
                .and_then(|value| value.parse::<u32>().ok()),
        ) {
            seasons.entry(season).or_default().push(number);
        }
    }
    ensure!(!seasons.is_empty(), "no available episodes");
    for episodes in seasons.values_mut() {
        episodes.sort_unstable();
        episodes.dedup();
    }
    Ok(seasons)
}

fn parse_streams(value: &str) -> Result<Streams> {
    static NOISE: LazyLock<Vec<String>> = LazyLock::new(|| {
        let mut codes = Vec::new();
        for a in b"@#!^$" {
            for b in b"@#!^$" {
                for c in b"@#!^$" {
                    codes.push(base64::engine::general_purpose::STANDARD.encode([*a, *b, *c]));
                }
            }
        }
        for a in b"@#!^$" {
            for b in b"@#!^$" {
                codes.push(base64::engine::general_purpose::STANDARD.encode([*a, *b]));
            }
        }
        codes
    });
    static QUALITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b\d{3,4}p(?:\s+ultra)?\b|\b[248]k\b").unwrap());
    let decoded;
    let value = if let Some(encoded) = value.strip_prefix("#h") {
        let mut clean = encoded.replace("//_//", "");
        for code in NOISE.iter() {
            clean = clean.replace(code, "");
        }
        let decoder = GeneralPurpose::new(
            &alphabet::STANDARD,
            base64::engine::general_purpose::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
        );
        decoded = String::from_utf8(decoder.decode(clean)?)?;
        decoded.as_str()
    } else {
        value
    };
    let mut streams: Vec<(String, Vec<Url>)> = Vec::new();
    for entry in value.split(',') {
        let Some((quality, links)) = entry
            .trim()
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
        else {
            continue;
        };
        let Some(quality) = QUALITY.find(quality) else {
            continue;
        };
        let quality = quality.as_str().to_ascii_lowercase();
        let urls: Vec<_> = links
            .split(" or ")
            .filter_map(|url| Url::parse(url.trim()).ok())
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && (url.path().ends_with(".mp4") || is_hls(url))
            })
            .collect();
        if urls.is_empty() {
            continue;
        }
        if let Some((_, existing)) = streams.iter_mut().find(|(key, _)| *key == quality) {
            existing.extend(urls);
        } else {
            streams.push((quality, urls));
        }
    }
    ensure!(!streams.is_empty(), "no usable streams");
    Ok(streams)
}

fn is_hls(url: &Url) -> bool {
    url.path().ends_with(".m3u8")
}

fn quality_height(quality: &str) -> Option<u32> {
    quality.strip_suffix('p')?.parse().ok()
}

fn cinemar_streams(master: &Url, manifest: &str) -> Result<Streams> {
    ensure!(manifest.starts_with("#EXTM3U"), "invalid Cinemar manifest");
    let mut quality = None;
    let mut streams = Vec::new();
    for line in manifest
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            quality = info.split(',').find_map(|field| {
                field
                    .strip_prefix("RESOLUTION=")?
                    .split_once('x')?
                    .1
                    .parse::<u32>()
                    .ok()
            });
        } else if !line.starts_with('#')
            && let Some(height) = quality.take()
        {
            let stream = master.join(line)?;
            if stream.origin() == master.origin() && is_hls(&stream) {
                streams.push((format!("{height}p"), vec![stream]));
            }
        }
    }
    ensure!(!streams.is_empty(), "Cinemar returned no qualities");
    Ok(streams)
}

fn local_cinemar_playlist(url: &Url, manifest: &str) -> Result<(String, Vec<Url>)> {
    ensure!(
        manifest.starts_with("#EXTM3U")
            && manifest.lines().any(|line| line.trim() == "#EXT-X-ENDLIST"),
        "Cinemar did not return a complete playlist"
    );
    let mut local = String::new();
    let mut segments = Vec::new();
    for line in manifest.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            match line.split(':').next().unwrap_or_default() {
                "#EXTM3U"
                | "#EXT-X-TARGETDURATION"
                | "#EXT-X-MEDIA-SEQUENCE"
                | "#EXT-X-VERSION"
                | "#EXT-X-PLAYLIST-TYPE"
                | "#EXT-X-DISCONTINUITY"
                | "#EXT-X-DISCONTINUITY-SEQUENCE"
                | "#EXT-X-ENDLIST"
                | "#EXTINF" => local.push_str(line),
                "#EXT-X-BYTERANGE" | "#EXT-X-KEY" | "#EXT-X-MAP" | "#EXT-X-STREAM-INF" => {
                    bail!("unsupported Cinemar playlist tag")
                }
                _ => continue,
            }
        } else {
            let segment = url.join(line)?;
            ensure!(
                segment.origin() == url.origin() && segment.path().ends_with(".ts"),
                "unexpected Cinemar segment"
            );
            local.push_str(&format!("{}.ts", segments.len()));
            segments.push(segment);
        }
        local.push('\n');
    }
    ensure!(
        !segments.is_empty(),
        "Cinemar playlist contains no segments"
    );
    Ok((local, segments))
}

async fn cinemar_segment(client: &Client, url: Url, file: &Path) -> Result<u64> {
    for _ in 0..3 {
        let attempt = async {
            let mut response = client
                .get(url.clone())
                .header(header::REFERER, "https://cinemar.cc/")
                .timeout(METADATA_TIMEOUT)
                .send()
                .await?
                .error_for_status()?;
            ensure!(
                response.status() == reqwest::StatusCode::OK,
                "partial Cinemar segment"
            );
            let mut file = File::create(file).await?;
            let mut size = 0;
            while let Some(chunk) = response.chunk().await? {
                if size == 0 {
                    ensure!(chunk.first() == Some(&0x47), "invalid Cinemar segment");
                }
                size += chunk.len() as u64;
                ensure!(size <= 32 * 1024 * 1024, "Cinemar segment is too large");
                file.write_all(&chunk).await?;
            }
            ensure!(size > 0 && size % 188 == 0, "incomplete Cinemar segment");
            file.flush().await?;
            Ok::<_, anyhow::Error>(size)
        }
        .await;
        if let Ok(size) = attempt {
            return Ok(size);
        }
    }
    bail!("Cinemar segment unavailable after three attempts")
}

async fn cinemar_tracks(session: &Session<'_>) -> Result<SeriesTracks> {
    session
        .enter_cinemar()
        .await
        .context("opening Cinemar frame")?;
    let seasons: Vec<u32> = serde_json::from_value(
        session
            .cinemar("seasons", 0, 0, "")
            .await
            .context("reading Cinemar seasons")?,
    )
    .context("invalid Cinemar season list")?;
    let mut tracks = Vec::new();
    for season in seasons {
        let episodes: Vec<(u32, Vec<String>)> = serde_json::from_value(
            session
                .cinemar("tracks", season, 0, "")
                .await
                .with_context(|| format!("reading Cinemar season {season}"))?,
        )
        .context("invalid Cinemar episode list")?;
        for (episode, names) in episodes {
            for name in names {
                merge_tracks(
                    &mut tracks,
                    vec![(
                        Dubbing { id: 0, name },
                        Seasons::from([(season, vec![episode])]),
                    )],
                );
            }
        }
    }
    Ok(tracks)
}

impl Route {
    async fn search(&self, title: &str, index: usize) -> Result<Vec<Movie>> {
        let mut url = self.base.join("search/")?;
        url.query_pairs_mut().extend_pairs([
            ("do", "search"),
            ("subaction", "search"),
            ("q", title),
        ]);
        let html = if let Some(browser) = &self.browser {
            let session = browser.session(self.proxy.as_ref()).await?;
            let result = session.open_catalog(&url).await;
            session.close().await;
            result?
        } else {
            page(self.client.get(url)).await?
        };
        parse_search(&html, &self.base, index)
    }

    async fn details(&self, url: &Url) -> Result<(u64, bool, Vec<Dubbing>)> {
        if let Some(browser) = &self.browser {
            let session = browser.session(self.proxy.as_ref()).await?;
            let result = session
                .open_title(url)
                .await
                .and_then(|html| parse_details(&html));
            session.close().await;
            return result;
        }
        parse_details(&page(self.client.get(url.clone())).await?)
    }

    async fn streams(
        &self,
        path: &str,
        dubbing: &Dubbing,
        episode: Option<Episode>,
    ) -> Result<(Url, Streams)> {
        let url = self.base.join(path)?;
        let fields = |(id, series, dubbings): (u64, bool, Vec<Dubbing>)| -> Result<_> {
            let current = find_dubbing(&dubbings, dubbing)?;
            ensure!(
                series == episode.is_some(),
                "player type changed across mirrors"
            );
            let action = if series { "get_stream" } else { "get_movie" };
            let mut fields = vec![
                ("action", action.into()),
                ("id", id.to_string()),
                ("translator_id", current.id.to_string()),
            ];
            if let Some(episode) = episode {
                fields.extend([
                    ("season", episode.season.to_string()),
                    ("episode", episode.number.to_string()),
                ]);
            }
            Ok(fields)
        };
        let parse = |payload: PlayerResponse| -> Result<Streams> {
            ensure!(payload.success, "player rejected request");
            parse_streams(&payload.url.context("missing media URL")?)
        };
        if let Some(browser) = &self.browser {
            let session = browser.session(self.proxy.as_ref()).await?;
            let result = async {
                let html = session.open_title(&url).await?;
                if let Ok(details) = parse_details(&html) {
                    let payload = session
                        .player(&url.origin().ascii_serialization(), &fields(details)?)
                        .await?;
                    return Ok((url.clone(), parse(serde_json::from_value(payload)?)?));
                }
                let episode = episode.context("Cinemar movie playback unavailable")?;
                session.enter_cinemar().await?;
                let (master, manifest): (Url, String) = {
                    let (url, manifest): (String, String) = serde_json::from_value(
                        session
                            .cinemar("stream", episode.season, episode.number, &dubbing.name)
                            .await?,
                    )?;
                    (Url::parse(&url)?, manifest)
                };
                ensure!(
                    master.scheme() == "https"
                        && master
                            .host_str()
                            .is_some_and(|host| host.ends_with(".cinemap.cc")),
                    "unexpected Cinemar media host"
                );
                Ok((
                    Url::parse("https://cinemar.cc/")?,
                    cinemar_streams(&master, &manifest)?,
                ))
            }
            .await;
            session.close().await;
            result
        } else {
            let fields = fields(self.details(&url).await?)?;
            let streams = parse(self.request_player(&url, &fields).await?)?;
            Ok((url, streams))
        }
    }

    async fn request_player(&self, url: &Url, fields: &[(&str, String)]) -> Result<PlayerResponse> {
        Ok(self
            .client
            .post(self.base.join("ajax/get_cdn_series/")?)
            .header("X-Requested-With", "XMLHttpRequest")
            .header(header::REFERER, url.as_str())
            .header(header::ORIGIN, self.base.origin().ascii_serialization())
            .form(fields)
            .timeout(METADATA_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn tracks(&self, path: &str) -> Result<(bool, SeriesTracks)> {
        let url = self.base.join(path)?;
        let fields = |id: u64, dubbing: &Dubbing| {
            [
                ("action", "get_episodes".into()),
                ("id", id.to_string()),
                ("translator_id", dubbing.id.to_string()),
            ]
        };
        let parse = |response: PlayerResponse| {
            response
                .episodes
                .filter(|_| response.success)
                .and_then(|html| parse_episodes(&html).ok())
        };
        if let Some(browser) = &self.browser {
            let session = browser.session(self.proxy.as_ref()).await?;
            let result = async {
                let html = session.open_title(&url).await?;
                let Ok((id, series, dubbings)) = parse_details(&html) else {
                    return Ok((true, cinemar_tracks(&session).await?));
                };
                if !series {
                    return Ok((false, movie_tracks(dubbings)));
                }
                let mut tracks = Vec::new();
                let origin = url.origin().ascii_serialization();
                for batch in dubbings.chunks(6) {
                    let requests: Vec<_> =
                        batch.iter().map(|dubbing| fields(id, dubbing)).collect();
                    let slices: Vec<_> =
                        requests.iter().map(|request| request.as_slice()).collect();
                    for (dubbing, payload) in
                        batch.iter().zip(session.players(&origin, &slices).await?)
                    {
                        if let Some(seasons) = serde_json::from_value(payload).ok().and_then(parse)
                        {
                            tracks.push((dubbing.clone(), seasons));
                        }
                    }
                }
                Ok((true, tracks))
            }
            .await;
            session.close().await;
            result
        } else {
            let (id, series, dubbings) = self.details(&url).await?;
            if !series {
                return Ok((false, movie_tracks(dubbings)));
            }
            let mut tracks = Vec::new();
            for batch in dubbings.chunks(6) {
                let mut requests = JoinSet::new();
                for (position, dubbing) in batch.iter().enumerate() {
                    let dubbing = dubbing.clone();
                    let route = self.clone();
                    let url = url.clone();
                    requests.spawn(async move {
                        let response = route.request_player(&url, &fields(id, &dubbing)).await;
                        (position, dubbing, response.ok().and_then(parse))
                    });
                }
                let mut results = requests.join_all().await;
                results.sort_by_key(|(position, _, _)| *position);
                tracks.extend(
                    results
                        .into_iter()
                        .filter_map(|(_, dubbing, seasons)| Some((dubbing, seasons?))),
                );
            }
            Ok((true, tracks))
        }
    }

    async fn save_streams(
        &self,
        referer: &Url,
        streams: Streams,
        quality: &str,
        transfer: Transfer<'_>,
    ) -> Result<u64> {
        let fallback = if referer.host_str() == Some("cinemar.cc") {
            quality_height(quality).and_then(|target| {
                streams
                    .iter()
                    .filter_map(|(name, urls)| Some((quality_height(name)?, urls.first()?)))
                    .filter(|(height, _)| *height > target)
                    .min_by_key(|(height, _)| *height)
                    .map(|(_, url)| (url.clone(), Some(target)))
            })
        } else {
            None
        };
        let (_, mut sources) = streams
            .into_iter()
            .find(|(name, _)| name == quality)
            .context("requested quality unavailable")?;
        sources.sort_by_key(is_hls);
        for (url, scale) in sources.into_iter().map(|url| (url, None)).chain(fallback) {
            match timeout(MOVIE_TIMEOUT, self.save(referer, &url, transfer, scale)).await {
                Ok(Ok(size)) => return Ok(size),
                Ok(Err(err)) if err.is::<TooLarge>() => return Err(err),
                _ => (),
            }
        }
        bail!("media transfer failed")
    }

    async fn save(
        &self,
        referer: &Url,
        url: &Url,
        Transfer {
            path,
            max,
            progress,
        }: Transfer<'_>,
        scale: Option<u32>,
    ) -> Result<u64> {
        progress.set(
            Stage::Download,
            if scale.is_some() {
                "Подключаю резервный поток"
            } else {
                "Подключаюсь к источнику"
            },
        );
        if !is_hls(url) {
            let response = self
                .client
                .get(url.clone())
                .header(header::REFERER, referer.as_str())
                .send()
                .await?
                .error_for_status()?;
            return save_mp4(response, path, max, progress).await;
        }
        let output = path.with_extension("hls.mp4");
        if output.exists() {
            tokio::fs::remove_file(&output).await?;
        }
        let mut duration = None;
        let local = if referer.host_str() == Some("cinemar.cc") {
            let temp = tempfile::tempdir_in(path.parent().context("media directory unavailable")?)?;
            let manifest = page(
                self.client
                    .get(url.clone())
                    .header(header::REFERER, referer.as_str()),
            )
            .await?;
            let (playlist, segments) = local_cinemar_playlist(url, &manifest)?;
            let seconds: f64 = playlist
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("#EXTINF:")?
                        .split(',')
                        .next()?
                        .parse::<f64>()
                        .ok()
                })
                .sum();
            duration = Some((seconds * 1_000_000.0) as u64);
            let total = segments.len() as u64;
            let mut done = 0;
            progress.set(
                Stage::Download,
                progress::amount(done, Some(total), "фрагм."),
            );
            let mut size = 0;
            for (batch, urls) in segments.chunks(8).enumerate() {
                let mut requests = JoinSet::new();
                for (offset, url) in urls.iter().enumerate() {
                    let path = temp.path().join(format!("{}.ts", batch * 8 + offset));
                    let client = self.client.clone();
                    let url = url.clone();
                    requests.spawn(async move { cinemar_segment(&client, url, &path).await });
                }
                while let Some(result) = requests.join_next().await {
                    size += result??;
                    if size > max {
                        return Err(TooLarge.into());
                    }
                    done += 1;
                    progress.set(
                        Stage::Download,
                        progress::amount(done, Some(total), "фрагм."),
                    );
                }
            }
            tokio::fs::write(temp.path().join("playlist.m3u8"), playlist).await?;
            Some(temp)
        } else {
            None
        };
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg
            .kill_on_drop(true)
            .args(["-nostdin", "-loglevel", "error", "-xerror", "-y"]);
        ffmpeg
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY");
        if let Some(local) = &local {
            ffmpeg
                .args(["-protocol_whitelist", "file", "-i"])
                .arg(local.path().join("playlist.m3u8"));
        } else {
            ffmpeg.args([
                "-protocol_whitelist",
                "http,https,tcp,tls,crypto,httpproxy",
                "-rw_timeout",
                "20000000",
                "-user_agent",
                USER_AGENT,
                "-referer",
                referer.as_str(),
            ]);
            if let Some(proxy) = &self.proxy {
                ensure!(
                    proxy.scheme() == "http",
                    "FFmpeg HLS requires an HTTP proxy"
                );
                ffmpeg
                    .args(["-http_proxy", proxy.as_str()])
                    .env("http_proxy", proxy.as_str());
            }
            ffmpeg.args(["-i", url.as_str()]);
        }
        ffmpeg.args(["-map", "0:v:0", "-map", "0:a:0?"]);
        if let Some(height) = scale {
            ffmpeg.args([
                "-vf",
                &format!("scale=-2:{height}"),
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "24",
                "-c:a",
                "copy",
            ]);
        } else {
            ffmpeg.args(["-c", "copy"]);
        }
        let (stage, label) = match (local.is_some(), scale) {
            (true, Some(_)) => (Stage::Prepare, "Перекодирую в выбранное качество"),
            (true, None) => (Stage::Prepare, "Собираю MP4"),
            (false, _) => (Stage::Download, "Скачиваю и собираю MP4"),
        };
        progress.set(stage, label);
        ffmpeg
            .args(["-fs", &(max + 1).to_string(), "-f", "mp4"])
            .arg(&output);
        let status = media::run_ffmpeg(&mut ffmpeg, |micros| {
            progress.set(
                stage,
                format!("{label} · {}", progress::elapsed(micros, duration)),
            );
        })
        .await?;
        let size = tokio::fs::metadata(&output).await?.len();
        if size > max {
            return Err(TooLarge.into());
        }
        ensure!(status.success() && size > 0, "HLS remux failed");
        if path.exists() {
            tokio::fs::remove_file(path).await?;
        }
        tokio::fs::rename(output, path).await?;
        Ok(size)
    }
}

fn movie_tracks(dubbings: Vec<Dubbing>) -> SeriesTracks {
    dubbings
        .into_iter()
        .map(|dubbing| (dubbing, Seasons::new()))
        .collect()
}

fn find_dubbing<'a>(dubbings: &'a [Dubbing], selected: &Dubbing) -> Result<&'a Dubbing> {
    dubbings
        .iter()
        .find(|candidate| candidate.id == selected.id && candidate.name == selected.name)
        .or_else(|| {
            let key = dubbing_key(&selected.name);
            dubbings
                .iter()
                .find(|candidate| dubbing_key(&candidate.name) == key)
        })
        .context("selected dubbing is unavailable")
}

async fn save_mp4(
    mut response: Response,
    path: &Path,
    max: u64,
    progress: &Progress,
) -> Result<u64> {
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "unexpected partial response"
    );
    let total = response.content_length();
    if total.is_some_and(|size| size > max) {
        return Err(TooLarge.into());
    }
    let mut file = File::create(path).await?;
    let mut size = 0u64;
    progress.set(Stage::Download, progress::bytes(size, total));
    let mut header = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if header.len() < 8 {
            let count = chunk.len().min(8 - header.len());
            header.extend_from_slice(&chunk[..count]);
            if header.len() == 8
                && !matches!(
                    &header[4..8],
                    b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide"
                )
            {
                return Err(anyhow!("CDN response is not an MP4"));
            }
        }
        size += chunk.len() as u64;
        if size > max {
            return Err(TooLarge.into());
        }
        file.write_all(&chunk).await?;
        progress.set(Stage::Download, progress::bytes(size, total));
    }
    ensure!(header.len() == 8, "empty or incomplete MP4");
    file.flush().await?;
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_preferences_are_per_mirror_and_operation_and_expire() {
        let rezka =
            Rezka::new("https://one.test,https://two.test", "http://127.0.0.1:1234").unwrap();
        let base = &rezka.0[0].base;
        rezka.remember(2, Access::Tracks);
        assert_eq!(rezka.preferred(base, Access::Tracks), Some(2));
        assert_eq!(rezka.preferred(base, Access::Search), None);
        assert_eq!(rezka.preferred(&rezka.0[1].base, Access::Tracks), None);
        rezka.1.lock().unwrap().insert(
            (base.clone(), Access::Tracks),
            (2, Instant::now() - Duration::from_secs(901)),
        );
        assert_eq!(rezka.preferred(base, Access::Tracks), None);
    }

    #[test]
    fn catalog_uses_year_and_rebases_mirror_links() {
        let html = r#"<div class="b-content__inline_item">
        <div class="b-content__inline_item-cover"><img data-src="//covers.test/matrix.jpg" src="/placeholder.jpg"></div>
        <div class="b-content__inline_item-link">
        <a href="https://mirror.invalid/films/action/5-matrix.html">Матрица</a>
        <div>1999, США, Фантастика</div></div></div>
        <div class="b-content__inline_item"><div class="b-content__inline_item-link">
        <a href="/series/5-test.html">Сериал</a></div></div>"#;
        let movies = parse_search(html, &Url::parse("https://mirror.test/").unwrap(), 1).unwrap();
        assert_eq!(movies.len(), 2);
        assert!(!movies[0].series);
        assert!(movies[1].series);
        assert_eq!(movies[0].path, "/films/action/5-matrix.html");
        assert_eq!(movies[0].details, "1999, США, Фантастика");
        assert_eq!(movies[0].route, 1);
        assert_eq!(movies[0].poster.as_ref().unwrap().as_str(), "https://covers.test/matrix.jpg");
        assert!(movies[1].poster.is_none());
    }

    #[test]
    fn accepts_anime_links_and_keeps_exact_links_on_the_selected_mirror() {
        let rezka = Rezka::new("https://kinopub.me,https://hdrezka.inc", "").unwrap();
        let movie = rezka
            .title_from_url("https://hdrezka.inc/anime/56897-kiberpank-beguschie-po-kraju.html")
            .unwrap();
        assert_eq!(movie.path, "/anime/56897-kiberpank-beguschie-po-kraju.html");
        assert!(
            rezka
                .title_routes(&movie)
                .all(|(_, route, _)| route.base.host_str() == Some("hdrezka.inc"))
        );
        assert!(
            rezka
                .title_from_url("https://other.test/anime/56897-cyberpunk.html")
                .is_err()
        );
        assert!(is_title_path("/ua/animation/fiction/51066-cyberpunk.html"));
        assert!(is_title_path("/ru/anime/56897-cyberpunk.html"));
        assert!(!is_title_path("/ua/account/profile.html"));
    }

    #[test]
    fn merges_equivalent_cards_and_tracks_but_routes_each_episode_to_its_mirror() {
        let rezka = Rezka::new("https://one.test,https://two.test", "").unwrap();
        let first = r#"<div class="b-content__inline_item"><div class="b-content__inline_item-link">
            <a href="/animation/fiction/51066-name.html">Киберпанк: Бегущие по краю</a><div>2022 - ...</div></div></div>"#;
        let second = r#"<div class="postItem"><div class="postItem-title">
            <h2 class="postTitle"><a href="/anime/56897-name.html">Киберпанк: Бегущие по краю</a></h2><span class="misc">2022, аниме</span></div></div>"#;
        let mut movie = parse_search(first, &rezka.0[0].base, 0).unwrap().remove(0);
        let other = parse_search(second, &rezka.0[1].base, 1).unwrap().remove(0);
        assert!(same_title(&movie, &other));
        let different_year = parse_search(&second.replace("2022", "2026"), &rezka.0[1].base, 1)
            .unwrap()
            .remove(0);
        assert!(!same_title(&movie, &different_year));
        movie.other_paths.push((1, other.path.clone()));

        let first_track = Dubbing {
            id: 1,
            name: "Flowers Media".into(),
        };
        let second_track = Dubbing {
            id: 23,
            name: "flowers-media".into(),
        };
        let first_coverage = Seasons::from([(2, vec![1, 2])]);
        let second_coverage = Seasons::from([(2, vec![2, 3])]);
        let mut tracks = vec![(first_track.clone(), first_coverage.clone())];
        merge_tracks(
            &mut tracks,
            vec![(second_track.clone(), second_coverage.clone())],
        );
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].1, Seasons::from([(2, vec![1, 2, 3])]));
        assert_eq!(
            find_dubbing(std::slice::from_ref(&second_track), &first_track)
                .unwrap()
                .id,
            23
        );
        assert_eq!(dubbing_key("лостфильм (LostFilm)"), dubbing_key("LostFilm"));
        assert_ne!(
            dubbing_key("Netflix (Русский)"),
            dubbing_key("Netflix (Украинский)")
        );
        movie.track_sources.insert(
            "flowersmedia".into(),
            vec![
                TrackSource {
                    route: 0,
                    dubbing: first_track.clone(),
                    seasons: first_coverage,
                },
                TrackSource {
                    route: 1,
                    dubbing: second_track,
                    seasons: second_coverage,
                },
            ],
        );
        let routes = rezka.playback_routes(
            &movie,
            &first_track,
            Some(Episode {
                season: 2,
                number: 3,
            }),
        );
        assert_eq!(routes.len(), 1);
        assert_eq!((routes[0].0, routes[0].2), (1, other.path.as_str()));
        assert_eq!(routes[0].3.id, 23);
    }

    #[test]
    fn reads_cinemar_quality_variants_relative_to_the_master() {
        let master = Url::parse("https://cfnd.cinemap.cc/video/hls.m3u8").unwrap();
        let manifest = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=12,RESOLUTION=1280x720\n720/index.m3u8\n#EXT-X-STREAM-INF:RESOLUTION=1920x1080\nhttps://unrelated.test/stream.m3u8\n";
        let streams = cinemar_streams(&master, manifest).unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].0, "720p");
        assert_eq!(
            streams[0].1[0].as_str(),
            "https://cfnd.cinemap.cc/video/720/index.m3u8"
        );
        let variant = &streams[0].1[0];
        let (local, segments) =
            local_cinemar_playlist(variant, "#EXTM3U\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n")
                .unwrap();
        assert!(local.contains("\n0.ts\n"));
        assert_eq!(segments[0].path(), "/video/720/seg.ts");
        assert!(
            local_cinemar_playlist(
                variant,
                "#EXTM3U\n#EXT-X-KEY:URI=\"file:///secret\"\nseg.ts\n#EXT-X-ENDLIST\n"
            )
            .is_err()
        );
    }

    #[test]
    fn reads_dubbings_and_plain_or_encoded_media() {
        let (id, series, dubbings) = parse_details(
            r#"
            <script>sof.tv.initCDNMoviesEvents(5, 56, {});</script>
            <ul id="translators-list">
            <li data-translator_id="56">Дубляж</li>
            <li data-translator_id="57" class="b-prem_translator">Премиум</li></ul>"#,
        )
        .unwrap();
        assert!(!series);
        assert_eq!((id, dubbings.len(), dubbings[0].id), (5, 1, 56));
        let plain = "[720p]https://cdn.test/a.mp4?token=1 or https://cdn.test/b.m3u8,[1080p Ultra]https://cdn.test/c.mp4";
        let encoded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(plain);
        let encoded = format!("#h{}//_//ISE={} ", &encoded[..8], &encoded[8..]);
        let streams = parse_streams(encoded.trim()).unwrap();
        assert_eq!(streams, parse_streams(plain).unwrap());
        assert_eq!(streams[0].1.len(), 2);
        assert_eq!(streams[1].0, "1080p ultra");
    }

    #[test]
    fn reads_series_and_groups_available_episodes() {
        let (id, series, _) =
            parse_details("<script>sof.tv.initCDNSeriesEvents(7, 3, 1, 2, {});</script>").unwrap();
        assert_eq!((id, series), (7, true));
        let html = r#"<li class="b-simple_episode__item" data-episode_id="3" data-season_id="1"></li>
        <li class="b-simple_episode__item" data-episode_id="1" data-season_id="2"></li>
        <li class="b-simple_episode__item" data-episode_id="1" data-season_id="1"></li>
        <li class="b-simple_episode__item" data-episode_id="1" data-season_id="1"></li>"#;
        assert_eq!(
            parse_episodes(html).unwrap(),
            Seasons::from([(1, vec![1, 3]), (2, vec![1])])
        );
    }
}
