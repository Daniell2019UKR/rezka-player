use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Source,
    Download,
    Prepare,
    Split,
    Send,
    Cleanup,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Source => "Поиск источника",
            Self::Download => "Скачивание",
            Self::Prepare => "Подготовка видео",
            Self::Split => "Разделение на две части",
            Self::Send => "Отправка в Telegram",
            Self::Cleanup => "Удаление временных файлов",
        }
    }
}

#[derive(Clone, Default)]
pub struct Status {
    heading: String,
    completed: Vec<Stage>,
    active: Option<(Stage, String)>,
    pub cancel_requested: bool,
    pub finished: Option<String>,
}

impl Status {
    pub fn text(&self) -> String {
        if let Some(text) = &self.finished {
            return text.clone();
        }
        let mut text = self.heading.clone();
        for stage in &self.completed {
            text.push_str(&format!("\n✓ {}", stage.label()));
        }
        if let Some((stage, detail)) = &self.active {
            text.push_str(&format!("\n⏳ {}", stage.label()));
            if !detail.is_empty() {
                text.push_str(" · ");
                text.push_str(detail);
            }
        }
        if self.cancel_requested {
            text.push_str("\nОтмена запрошена.");
        }
        text
    }
}

#[derive(Clone)]
pub struct Progress(watch::Sender<Status>);

impl Progress {
    pub fn new() -> (Self, watch::Receiver<Status>) {
        let (tx, rx) = watch::channel(Status::default());
        (Self(tx), rx)
    }

    pub fn start(&self, heading: String) {
        self.0.send_modify(|status| {
            status.heading = heading;
            status.completed.clear();
            status.active = Some((Stage::Source, String::new()));
        });
    }

    pub fn set(&self, stage: Stage, detail: impl Into<String>) {
        let detail = detail.into();
        self.0.send_if_modified(|status| {
            if let Some((previous, old)) = &status.active {
                if *previous == stage && *old == detail {
                    return false;
                }
                if *previous < stage {
                    status.completed.push(*previous);
                } else if *previous > stage {
                    status.completed.retain(|step| *step < stage);
                }
            }
            status.active = Some((stage, detail));
            true
        });
    }

    pub fn finish(&self, summary: String) {
        self.0.send_modify(|status| status.finished = Some(summary));
    }

    pub fn request_cancel(&self) {
        self.0.send_modify(|status| status.cancel_requested = true);
    }

    pub fn show(&self, next: &Status) {
        self.0.send_modify(|status| {
            let cancelled = status.cancel_requested;
            *status = next.clone();
            status.cancel_requested = cancelled;
        });
    }
}

pub fn amount(done: u64, total: Option<u64>, unit: &str) -> String {
    let Some(total) = total.filter(|&total| total != 0) else {
        return format!("{done} {unit}");
    };
    format!("{done} / {total} {unit} ({}%)", percent(done, total))
}

pub fn bytes(done: u64, total: Option<u64>) -> String {
    let scale = 1024.0 * 1024.0;
    let done_mib = done as f64 / scale;
    match total.filter(|&total| total != 0) {
        Some(total) => format!(
            "{done_mib:.1} / {:.1} МБ ({}%)",
            total as f64 / scale,
            percent(done, total)
        ),
        None => format!("{done_mib:.1} МБ"),
    }
}

fn percent(done: u64, total: u64) -> u64 {
    (done.saturating_mul(100) / total).min(100)
}

pub fn elapsed(micros: u64, total: Option<u64>) -> String {
    let seconds = micros / 1_000_000;
    let time = format!("{:02}:{:02}", seconds / 60, seconds % 60);
    match total.filter(|&total| total != 0) {
        Some(total) => format!("{time} ({}%)", percent(micros, total)),
        None => time,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_completed_stages_and_resets_them_on_retry_and_next_episode() {
        let (progress, status) = Progress::new();
        progress.start("Серия 1".into());
        progress.set(Stage::Download, amount(3, Some(6), "фрагм."));
        assert!(status.borrow().text().contains("3 / 6 фрагм. (50%)"));
        progress.set(Stage::Prepare, "Сборка");
        assert!(status.borrow().text().contains("✓ Скачивание"));
        progress.set(Stage::Download, "Повтор");
        assert!(!status.borrow().text().contains("✓ Скачивание"));
        progress.start("Серия 2".into());
        assert_eq!(status.borrow().text(), "Серия 2\n⏳ Поиск источника");
        progress.finish("Готово".into());
        assert_eq!(status.borrow().text(), "Готово");
    }
}
