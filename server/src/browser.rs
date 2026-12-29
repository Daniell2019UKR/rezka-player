use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, Url, header::HOST};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

pub struct Browser {
    client: Client,
    endpoint: Url,
}

pub struct Session<'a> {
    browser: &'a Browser,
    path: String,
}

impl Browser {
    pub fn new(endpoint: &str) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(25));
        #[cfg(unix)]
        if endpoint.starts_with('/') {
            return Ok(Self {
                client: client.unix_socket(endpoint).build()?,
                endpoint: Url::parse("http://localhost/")?,
            });
        }
        Ok(Self {
            client: client.build()?,
            endpoint: Url::parse(endpoint)?,
        })
    }

    pub async fn session(&self, proxy: Option<&Url>) -> Result<Session<'_>> {
        let mut args = vec![
            "--disable-setuid-sandbox".to_owned(),
            "--remote-debugging-pipe".into(),
            "--mute-audio".into(),
            "--blink-settings=imagesEnabled=false".into(),
        ];
        if let Some(proxy) = proxy {
            args.push(format!(
                "--proxy-server={}",
                proxy.origin().ascii_serialization()
            ));
        }
        let result = self
            .request(
                Method::POST,
                "session",
                json!({
                    "capabilities": {"alwaysMatch": {
                        "browserName": "chrome",
                        "pageLoadStrategy": "none",
                        "goog:chromeOptions": {"args": args}
                    }}
                }),
            )
            .await?;
        let id = result["sessionId"]
            .as_str()
            .context("browser session missing")?;
        ensure!(
            id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "invalid session ID"
        );
        Ok(Session {
            browser: self,
            path: format!("session/{id}"),
        })
    }

    async fn request(&self, method: Method, path: &str, body: Value) -> Result<Value> {
        let mut request = self
            .client
            .request(method.clone(), self.endpoint.join(path)?)
            .header(HOST, "localhost");
        if method == Method::POST {
            request = request.json(&body);
        }
        let response = request.send().await?.error_for_status()?;
        let mut response = response.json::<Value>().await?;
        Ok(response["value"].take())
    }
}

impl Session<'_> {
    pub async fn open_title(&self, url: &Url) -> Result<String> {
        self.open_page(url, ".b-post__title, .js-player-container iframe")
            .await
    }

    pub async fn open_catalog(&self, url: &Url) -> Result<String> {
        self.open_page(
            url,
            ".b-content__inline_item, .b-content__search_wrapper .b-info__message, .postItem, main",
        )
        .await
    }

    async fn open_page(&self, url: &Url, selector: &str) -> Result<String> {
        self.call("url", json!({"url": url.as_str()})).await?;
        let deadline = Instant::now() + Duration::from_secs(18);
        while Instant::now() < deadline {
            let page = self.call("execute/sync", json!({
                "script": "if (location.protocol === 'chrome-error:' || document.title === 'О нет!') return [location.origin, null, true]; return document.readyState !== 'loading' && document.querySelector(arguments[0]) ? [location.origin, document.documentElement.outerHTML] : null;",
                "args": [selector]
            })).await?;
            ensure!(
                page[2].as_bool() != Some(true),
                "website denied browser access"
            );
            if let (Some(origin), Some(html)) = (page[0].as_str(), page[1].as_str()) {
                ensure!(
                    origin == url.origin().ascii_serialization(),
                    "page redirected to another origin"
                );
                return Ok(html.into());
            }
            sleep(Duration::from_millis(400)).await;
        }
        anyhow::bail!("browser did not receive the requested page")
    }

    pub async fn enter_cinemar(&self) -> Result<()> {
        let element = self.call(
            "execute/sync",
            json!({
                "script": r#"
                const frame = document.querySelector('.js-player-container iframe');
                const source = frame?.getAttribute('src') || frame?.dataset.src;
                if (!source) return null;
                const url = new URL(source, location.href);
                if (url.origin !== 'https://cinemar.cc' || !url.pathname.startsWith('/embed/')) return null;
                frame.scrollIntoView();
                if (!frame.getAttribute('src')) frame.src = url.href;
                return frame;
                "#,
                "args": []
            }),
        ).await?;
        ensure!(element.is_object(), "Cinemar frame missing");
        self.call("frame", json!({"id": element})).await?;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            let ready = self.call("execute/sync", json!({
                "script": "return location.origin === 'https://cinemar.cc' && document.readyState !== 'loading';",
                "args": []
            })).await;
            if ready.is_ok_and(|value| value == true) {
                return Ok(());
            }
            sleep(Duration::from_millis(200)).await;
        }
        anyhow::bail!("Cinemar frame did not load")
    }

    pub async fn cinemar(
        &self,
        mode: &str,
        season: u32,
        episode: u32,
        dubbing: &str,
    ) -> Result<Value> {
        let result = self
            .call(
                "execute/async",
                json!({
                    "script": include_str!("cinemar.js"),
                    "args": [mode, season, episode, dubbing]
                }),
            )
            .await?;
        ensure!(!result.is_null(), "Cinemar player unavailable");
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            anyhow::bail!("Cinemar player: {error}");
        }
        Ok(result)
    }

    pub async fn player(&self, origin: &str, fields: &[(&str, String)]) -> Result<Value> {
        let responses = self.players(origin, &[fields]).await?;
        let response = responses.into_iter().next().unwrap_or(Value::Null);
        ensure!(!response.is_null(), "browser player API unavailable");
        Ok(response)
    }

    pub async fn players(
        &self,
        origin: &str,
        requests: &[&[(&str, String)]],
    ) -> Result<Vec<Value>> {
        let response = self
            .call(
                "execute/async",
                json!({
                    "script": r#"
                const [origin, requests, done] = arguments;
                if (location.origin !== origin) { done(null); return; }
                const request = fields => fetch('/ajax/get_cdn_series/', {
                    method: 'POST', credentials: 'same-origin',
                    headers: {'X-Requested-With': 'XMLHttpRequest'},
                    body: new URLSearchParams(fields),
                    signal: AbortSignal.timeout(12000)
                }).then(response => response.ok ? response.json() : null).catch(() => null);
                Promise.all(requests.map(request)).then(done);
            "#,
                    "args": [origin, requests]
                }),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    async fn call(&self, command: &str, body: Value) -> Result<Value> {
        self.browser
            .request(Method::POST, &format!("{}/{command}", self.path), body)
            .await
    }

    pub async fn close(self) {
        let _ = self
            .browser
            .request(Method::DELETE, &self.path, Value::Null)
            .await;
    }
}
