use crate::{
    api::{Api, Dub, Movie, Selection, Source, Video, youtube_id},
    player::{Playback, mpv_path},
};
use anyhow::{Context, Result};
use eframe::egui::{self, Color32, Frame, RichText, Vec2};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{Cursor, Read},
    ops::RangeInclusive,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

const PRIMARY: Color32 = Color32::from_rgb(160, 224, 197);
const INK: Color32 = Color32::from_rgb(0, 56, 39);
const BACKGROUND: Color32 = Color32::from_rgb(15, 23, 20);
const SURFACE: Color32 = Color32::from_rgb(29, 42, 37);
const FIELD: Color32 = Color32::from_rgb(19, 31, 26);
const TEXT: Color32 = Color32::from_rgb(233, 244, 238);
const MUTED: Color32 = Color32::from_rgb(189, 208, 197);
const OUTLINE: Color32 = Color32::from_rgb(117, 148, 132);
const ERROR: Color32 = Color32::from_rgb(255, 180, 170);

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    server: String,
    ahead: u32,
    start: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "https://player.goida.pp.ua".into(),
            ahead: 120,
            start: 12,
        }
    }
}

fn settings_file() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("RezkaPlayer")
            .join("settings.json"),
    )
}

#[cfg(windows)]
fn key_entry(server: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new("Rezka Player server", server.trim().trim_end_matches('/'))
}

fn saved_token(server: &str) -> String {
    #[cfg(windows)]
    if let Ok(token) = key_entry(server).and_then(|entry| entry.get_password()) {
        return token;
    }
    let _ = server;
    String::new()
}

enum Response {
    Movies(Vec<Movie>),
    Videos(Vec<Video>),
    Tracks(Movie, Vec<Dub>),
    Qualities(Selection, Vec<String>),
    Playback(Playback),
    Poster(String, egui::ColorImage),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Rezka,
    YouTube,
    Settings,
}

struct Film {
    movie: Movie,
    tracks: Vec<Dub>,
    dub: usize,
    episode: usize,
    qualities: Vec<String>,
    selection: Option<Selection>,
}

pub struct App {
    page: Page,
    settings: Settings,
    token: String,
    search_rezka: String,
    search_youtube: String,
    movies: Vec<Movie>,
    videos: Vec<Video>,
    film: Option<Film>,
    posters: HashMap<String, egui::TextureHandle>,
    player: Option<Playback>,
    sender: Sender<(u64, Result<Response>)>,
    receiver: Receiver<(u64, Result<Response>)>,
    generation: u64,
    busy: bool,
    status: String,
    error: bool,
    mpv_available: bool,
}

impl App {
    pub fn new(ctx: &egui::Context) -> Self {
        let mut style = (*ctx.style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = BACKGROUND;
        style.visuals.window_fill = SURFACE;
        style.visuals.extreme_bg_color = FIELD;
        style.visuals.widgets.noninteractive.fg_stroke.color = TEXT;
        style.visuals.selection.bg_fill = Color32::from_rgb(38, 75, 61);
        style.visuals.selection.stroke.color = PRIMARY;
        style.visuals.hyperlink_color = PRIMARY;
        style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(43, 62, 53);
        style.visuals.widgets.inactive.weak_bg_fill = style.visuals.widgets.inactive.bg_fill;
        style.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, OUTLINE);
        style.visuals.widgets.inactive.fg_stroke.color = TEXT;
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(45, 70, 59);
        style.visuals.widgets.hovered.weak_bg_fill = style.visuals.widgets.hovered.bg_fill;
        style.visuals.widgets.hovered.fg_stroke.color = TEXT;
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(57, 87, 75);
        style.visuals.widgets.active.weak_bg_fill = style.visuals.widgets.active.bg_fill;
        style.visuals.widgets.active.fg_stroke.color = TEXT;
        style.visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, PRIMARY);
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.interact_size = Vec2::new(40.0, 34.0);
        style.spacing.scroll = egui::style::ScrollStyle {
            foreground_color: true,
            ..egui::style::ScrollStyle::solid()
        };
        for (text_style, size) in [
            (egui::TextStyle::Body, 15.0),
            (egui::TextStyle::Button, 15.0),
            (egui::TextStyle::Heading, 26.0),
        ] {
            style.text_styles.get_mut(&text_style).unwrap().size = size;
        }
        ctx.set_style(style);
        let settings: Settings = settings_file()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let token = saved_token(&settings.server);
        let (sender, receiver) = mpsc::channel();
        Self {
            page: if token.is_empty() {
                Page::Settings
            } else {
                Page::Rezka
            },
            settings,
            token,
            search_rezka: String::new(),
            search_youtube: String::new(),
            movies: vec![],
            videos: vec![],
            film: None,
            posters: HashMap::new(),
            player: None,
            sender,
            receiver,
            generation: 0,
            busy: false,
            status: String::new(),
            error: false,
            mpv_available: mpv_path().is_some(),
        }
    }

    fn reset_status(&mut self) {
        self.generation += 1;
        self.busy = false;
        self.status.clear();
        self.error = false;
    }

    fn run(
        &mut self,
        ctx: &egui::Context,
        status: &str,
        work: impl FnOnce(Api) -> Result<Response> + Send + 'static,
    ) {
        self.reset_status();
        let api = match Api::new(&self.settings.server, &self.token) {
            Ok(api) => api,
            Err(error) => {
                self.status = error.to_string();
                self.error = true;
                return;
            }
        };
        self.status = status.into();
        self.busy = true;
        let (sender, generation, ctx) = (self.sender.clone(), self.generation, ctx.clone());
        thread::spawn(move || {
            let _ = sender.send((generation, work(api)));
            ctx.request_repaint();
        });
    }

    fn handle_responses(&mut self, ctx: &egui::Context) {
        while let Ok((generation, response)) = self.receiver.try_recv() {
            if let Ok(Response::Poster(url, image)) = response {
                if self
                    .movies
                    .iter()
                    .any(|movie| movie.poster.as_ref() == Some(&url))
                {
                    self.posters.insert(
                        url.clone(),
                        ctx.load_texture(url, image, egui::TextureOptions::LINEAR),
                    );
                }
                continue;
            }
            if generation != self.generation {
                continue;
            }
            self.busy = false;
            self.status.clear();
            match response {
                Ok(Response::Movies(movies)) => {
                    self.posters.clear();
                    self.load_posters(ctx, &movies);
                    self.movies = movies;
                    if self.movies.is_empty() {
                        self.status = "Ничего не найдено".into();
                    }
                }
                Ok(Response::Videos(videos)) => {
                    self.videos = videos;
                    if self.videos.is_empty() {
                        self.status = "Ничего не найдено".into();
                    }
                }
                Ok(Response::Tracks(movie, tracks)) => {
                    self.film = Some(Film {
                        movie,
                        tracks,
                        dub: 0,
                        episode: 0,
                        qualities: vec![],
                        selection: None,
                    });
                }
                Ok(Response::Qualities(selection, qualities)) => {
                    if let Some(film) = &mut self.film {
                        film.qualities = qualities;
                        film.selection = Some(selection);
                    }
                }
                Ok(Response::Playback(player)) => {
                    self.status = player.duration_ms.map_or_else(
                        || "Воспроизведение в окне mpv".into(),
                        |duration| {
                            format!(
                                "Воспроизведение в окне mpv · всего {}",
                                clock(duration / 1000)
                            )
                        },
                    );
                    self.player = Some(player);
                }
                Ok(Response::Poster(_, _)) => {}
                Err(error) => {
                    self.status = error.to_string();
                    self.error = true;
                }
            }
        }
    }

    fn load_posters(&self, ctx: &egui::Context, movies: &[Movie]) {
        if let Ok(api) = Api::new(&self.settings.server, &self.token) {
            let urls: Vec<_> = movies
                .iter()
                .filter_map(|movie| movie.poster.clone())
                .take(24)
                .collect();
            let (sender, ctx) = (self.sender.clone(), ctx.clone());
            thread::spawn(move || {
                for url in urls {
                    if let Ok(image) = poster(&api, &url) {
                        if sender.send((0, Ok(Response::Poster(url, image)))).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                }
            });
        }
    }

    fn search(&mut self, ctx: &egui::Context) {
        let q = match self.page {
            Page::Rezka => &self.search_rezka,
            _ => &self.search_youtube,
        }
        .trim()
        .to_owned();
        if q.is_empty() {
            return;
        }
        if self.page == Page::YouTube {
            if let Some(id) = youtube_id(&q) {
                self.play(ctx, vec![("YouTube".into(), Source::YouTube(id))]);
                return;
            }
            if q.contains("://") {
                self.reset_status();
                self.error = true;
                self.status = "Проверьте ссылку на видео YouTube".into();
                return;
            }
            self.run(ctx, "Ищем на YouTube…", move |api| {
                Ok(Response::Videos(api.search_youtube(&q)?))
            });
        } else {
            self.film = None;
            self.run(ctx, "Ищем на Резке…", move |api| {
                Ok(Response::Movies(api.search(&q)?))
            });
        }
    }

    fn play(&mut self, ctx: &egui::Context, entries: Vec<(String, Source)>) {
        let (ahead, start) = (self.settings.ahead, self.settings.start);
        self.run(
            ctx,
            "Сервер готовит видео…",
            move |api| {
                Ok(Response::Playback(Playback::open(
                    api, entries, ahead, start,
                )?))
            },
        );
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width().min(930.0);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = 7.0;
        ui.heading("Настройки");
        ui.add_space(4.0);
        if width >= 760.0 {
            ui.columns(2, |columns| {
                self.connection_settings(&mut columns[0]);
                self.buffer_settings(&mut columns[1]);
            });
        } else {
            self.connection_settings(ui);
            self.buffer_settings(ui);
        }
        ui.add_space(6.0);
        if primary(ui, "Сохранить настройки").clicked() {
            self.reset_status();
            match self.save() {
                Ok(()) => {
                    self.page = Page::Rezka;
                    self.status = "Настройки сохранены".into();
                }
                Err(error) => {
                    self.error = true;
                    self.status = error.to_string();
                }
            }
        }
        if !self.mpv_available {
            ui.label("Для просмотра нужен mpv. Положите mpv.exe рядом с программой или добавьте его в PATH.");
            ui.hyperlink_to("Скачать mpv", "https://mpv.io/installation/");
            if ui.button("Проверить снова").clicked() {
                self.mpv_available = mpv_path().is_some();
            }
        }
    }

    fn connection_settings(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, "Подключение");
            if setting_field(ui, "HTTPS-адрес сервера", &mut self.settings.server, false).changed()
            {
                self.token.clear();
            }
            setting_field(ui, "Ключ доступа", &mut self.token, true);
        });
    }

    fn buffer_settings(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, "Буфер в дороге");
            buffer_slider(
                ui,
                "Перед стартом",
                &mut self.settings.start,
                2..=30,
                1.0,
                |value| format!("{value} с"),
            );
            ui.add_space(2.0);
            buffer_slider(
                ui,
                "Запас вперёд",
                &mut self.settings.ahead,
                30..=1200,
                30.0,
                |value| clock(value.into()),
            );
        });
    }

    fn save(&self) -> Result<()> {
        Api::new(&self.settings.server, &self.token)?;
        let path = settings_file().context("Не найден каталог настроек")?;
        fs::create_dir_all(path.parent().unwrap())?;
        #[cfg(windows)]
        key_entry(self.settings.server.trim())
            .and_then(|entry| entry.set_password(self.token.trim()))
            .context("Не удалось сохранить ключ в Диспетчере учётных данных Windows")?;
        fs::write(path, serde_json::to_vec_pretty(&self.settings)?)?;
        Ok(())
    }

    fn catalog_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let rezka = self.page == Page::Rezka;
        if rezka && self.film.is_some() {
            self.film_ui(ctx, ui);
            return;
        }
        ui.heading(if rezka {
            "Фильмы и сериалы"
        } else {
            "YouTube"
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let value = if rezka {
                &mut self.search_rezka
            } else {
                &mut self.search_youtube
            };
            let entry = ui.add_sized(
                [(ui.available_width() - 116.0).max(180.0), 36.0],
                egui::TextEdit::singleline(value).hint_text("Название или ссылка"),
            );
            let submit = primary(ui, "Найти").clicked()
                || (entry.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
            if submit && !self.busy {
                self.search(ctx);
            }
        });
        ui.add_space(8.0);
        if rezka {
            let mut selected = None;
            for movie in &self.movies {
                let texture = movie.poster.as_ref().and_then(|url| self.posters.get(url));
                if result_row(
                    ui,
                    &movie.title,
                    &movie.details,
                    texture,
                    "Открыть",
                    !self.busy,
                ) {
                    selected = Some(movie.clone());
                }
            }
            if let Some(movie) = selected {
                self.run(ctx, "Загружаем озвучки…", move |api| {
                    let tracks = api.tracks(&movie.url)?;
                    Ok(Response::Tracks(movie, tracks))
                });
            }
        } else {
            let mut entry = None;
            for video in &self.videos {
                let details = [video.channel.clone(), video.duration.map(clock)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");
                if result_row(ui, &video.title, &details, None, "Смотреть", !self.busy) {
                    entry = Some((video.title.clone(), Source::YouTube(video.id.clone())));
                }
            }
            if let Some(entry) = entry {
                self.play(ctx, vec![entry]);
            }
        }
    }

    fn film_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if ui.button("← К поиску").clicked() {
            self.film = None;
            self.reset_status();
            return;
        }
        let film = self.film.as_mut().unwrap();
        ui.heading(&film.movie.title);
        ui.label(RichText::new(&film.movie.details).color(MUTED));
        let Some(mut dub) = film.tracks.get(film.dub) else {
            ui.label("Озвучки не найдены");
            return;
        };
        let mut lookup = None;
        let mut play = None;
        card(ui, |ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                let old = film.dub;
                ui.label("Озвучка");
                egui::ComboBox::from_id_salt("dub")
                    .selected_text(&dub.name)
                    .width(290.0)
                    .show_ui(ui, |ui| {
                        for (index, item) in film.tracks.iter().enumerate() {
                            ui.selectable_value(&mut film.dub, index, &item.name);
                        }
                    });
                if film.dub != old {
                    dub = &film.tracks[film.dub];
                    film.episode = 0;
                    film.qualities.clear();
                    film.selection = None;
                }
                let episodes: Vec<_> = dub
                    .seasons
                    .iter()
                    .flat_map(|(season, episodes)| {
                        episodes.iter().map(move |episode| (*season, *episode))
                    })
                    .collect();
                if let Some(&(season, episode)) = episodes.get(film.episode) {
                    let old = film.episode;
                    ui.label("Серия");
                    egui::ComboBox::from_id_salt("episode")
                        .selected_text(episode_title(season, episode))
                        .width(290.0)
                        .show_ui(ui, |ui| {
                            for (index, &(season, episode)) in episodes.iter().enumerate() {
                                ui.selectable_value(
                                    &mut film.episode,
                                    index,
                                    episode_title(season, episode),
                                );
                            }
                        });
                    if old != film.episode {
                        film.qualities.clear();
                        film.selection = None;
                    }
                }
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Показать качество"))
                    .clicked()
                {
                    let episode = episodes.get(film.episode).copied();
                    lookup = Some(Selection {
                        url: film.movie.url.clone(),
                        dubbing: dub.name.clone(),
                        season: episode.map(|e| e.0),
                        episode: episode.map(|e| e.1),
                        quality: String::new(),
                    });
                }
                if let Some(selection) = &film.selection {
                    if film.qualities.is_empty() {
                        ui.label("Нет доступных вариантов качества");
                    }
                    ui.horizontal_wrapped(|ui| {
                        for quality in &film.qualities {
                            if ui
                                .add_enabled(
                                    !self.busy,
                                    egui::Button::new(format!("Смотреть {quality}")),
                                )
                                .clicked()
                            {
                                let mut source = selection.clone();
                                source.quality.clone_from(quality);
                                let mut entries = Vec::new();
                                for &(season, episode) in episodes.iter().skip(film.episode) {
                                    let mut item = source.clone();
                                    item.season = Some(season);
                                    item.episode = Some(episode);
                                    entries.push((
                                        format!(
                                            "{} · {}",
                                            film.movie.title,
                                            episode_title(season, episode)
                                        ),
                                        Source::Rezka(item),
                                    ));
                                }
                                if entries.is_empty() {
                                    entries.push((film.movie.title.clone(), Source::Rezka(source)));
                                }
                                play = Some(entries);
                            }
                        }
                    });
                }
            });
        });
        if let Some(selection) = lookup {
            self.run(ctx, "Проверяем качество…", move |api| {
                let qualities = api.qualities(&selection)?;
                Ok(Response::Qualities(selection, qualities))
            });
        }
        if let Some(entries) = play {
            self.play(ctx, entries);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_responses(ctx);
        if let Some(player) = &mut self.player {
            if let Ok(Some(exit)) = player.exited() {
                self.player = None;
                if !self.busy {
                    self.status = if exit.success() {
                        String::new()
                    } else {
                        "mpv не смог открыть видео".into()
                    };
                    self.error = !exit.success();
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
        egui::TopBottomPanel::top("nav")
            .frame(Frame::new().fill(SURFACE).inner_margin(16.0))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Резка Плеер")
                            .size(19.0)
                            .strong()
                            .color(PRIMARY),
                    );
                    ui.add_space(12.0);
                    for (page, label) in [
                        (Page::Rezka, "Резка"),
                        (Page::YouTube, "YouTube"),
                        (Page::Settings, "Настройки"),
                    ] {
                        if ui.selectable_label(self.page == page, label).clicked()
                            && self.page != page
                        {
                            self.reset_status();
                            self.page = page;
                        }
                    }
                });
            });
        if self.busy || !self.status.is_empty() || self.player.is_some() {
            egui::TopBottomPanel::bottom("status")
                .frame(Frame::new().fill(SURFACE).inner_margin(14.0))
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if self.busy {
                            ui.spinner();
                        }
                        if !self.status.is_empty() {
                            ui.label(RichText::new(&self.status).color(if self.error {
                                ERROR
                            } else {
                                MUTED
                            }));
                        }
                        if self.player.is_some() && ui.button("Остановить просмотр").clicked()
                        {
                            self.player = None;
                            if !self.busy {
                                self.reset_status();
                            }
                        }
                    });
                });
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BACKGROUND).inner_margin(22.0))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.page == Page::Settings {
                            self.settings_ui(ui);
                        } else {
                            self.catalog_ui(ctx, ui);
                        }
                    });
            });
    }
}

fn primary(ui: &mut egui::Ui, title: &str) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(15.0, 8.0);
        ui.add(
            egui::Button::new(RichText::new(title).color(INK).strong())
                .fill(PRIMARY)
                .corner_radius(19)
                .min_size(Vec2::new(95.0, 38.0)),
        )
    })
    .inner
}

fn section_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(20.0).strong());
}

fn setting_field(
    ui: &mut egui::Ui,
    title: &str,
    value: &mut String,
    password: bool,
) -> egui::Response {
    let label = ui.label(RichText::new(title).color(MUTED));
    ui.add_sized(
        [ui.available_width(), 40.0],
        egui::TextEdit::singleline(value)
            .password(password)
            .hint_text(if password {
                "Вставьте ключ доступа"
            } else {
                "https://"
            })
            .margin(egui::Margin::symmetric(12, 9)),
    )
    .labelled_by(label.id)
}

fn buffer_slider(
    ui: &mut egui::Ui,
    title: &str,
    value: &mut u32,
    range: RangeInclusive<u32>,
    step: f64,
    format: impl Fn(u32) -> String,
) {
    let label = ui
        .horizontal(|ui| {
            let label = ui.label(RichText::new(title).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(35, 66, 54))
                    .corner_radius(12)
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.label(RichText::new(format(*value)).strong().color(PRIMARY))
                    });
            });
            label
        })
        .inner;
    ui.scope(|ui| {
        let width = ui.available_width();
        let style = ui.style_mut();
        style.spacing.slider_width = width;
        style.spacing.slider_rail_height = 8.0;
        style.spacing.interact_size.y = 30.0;
        style.visuals.selection.bg_fill = PRIMARY;
        style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(92, 124, 109);
        for state in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
        ] {
            state.corner_radius = egui::CornerRadius::same(7);
            state.fg_stroke = egui::Stroke::new(3.0_f32, PRIMARY);
        }
        style.visuals.widgets.hovered.bg_fill = PRIMARY;
        style.visuals.widgets.active.bg_fill = PRIMARY;
        let response = ui
            .add(
                egui::Slider::new(value, range.clone())
                    .step_by(step)
                    .show_value(false)
                    .trailing_fill(true)
                    .handle_shape(egui::style::HandleShape::Rect { aspect_ratio: 0.48 }),
            )
            .labelled_by(label.id);
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(2.0),
                10.0,
                egui::Stroke::new(1.0_f32, PRIMARY),
                egui::StrokeKind::Outside,
            );
        }
    });
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format(*range.start()))
                .size(13.0)
                .color(MUTED),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(format(*range.end())).size(13.0).color(MUTED));
        });
    });
}

fn card(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(SURFACE)
        .corner_radius(18)
        .inner_margin(14.0)
        .show(ui, contents);
}

fn result_row(
    ui: &mut egui::Ui,
    title: &str,
    details: &str,
    poster: Option<&egui::TextureHandle>,
    action: &str,
    enabled: bool,
) -> bool {
    let mut clicked = false;
    card(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(poster) = poster {
                ui.image((poster.id(), Vec2::new(40.0, 60.0)));
            }
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - 104.0).max(100.0));
                ui.label(RichText::new(title).size(17.0).strong());
                if !details.is_empty() {
                    ui.label(RichText::new(details).color(MUTED));
                }
            });
            clicked = ui
                .add_enabled(
                    enabled,
                    egui::Button::new(action).min_size(Vec2::new(88.0, 34.0)),
                )
                .clicked();
        });
    });
    clicked
}

fn poster(api: &Api, address: &str) -> Result<egui::ColorImage> {
    let url = reqwest::Url::parse(address)?;
    anyhow::ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
    );
    let response = api
        .http
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response.take(512 * 1024 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 512 * 1024);
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let pixels = reader.decode()?.thumbnail(120, 180).into_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    ))
}

fn clock(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn episode_title(season: u32, episode: u32) -> String {
    format!("Сезон {season} · Серия {episode}")
}
