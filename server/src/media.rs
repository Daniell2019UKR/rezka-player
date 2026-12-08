use crate::{
    progress::{Progress, Stage, elapsed},
    rezka::TooLarge,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};

pub async fn run_ffmpeg(command: &mut Command, update: impl Fn(u64)) -> Result<ExitStatus> {
    let mut child = command
        .args(["-nostats", "-progress", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().context("ffmpeg stdout")?).lines();
    while let Some(line) = lines.next_line().await? {
        if let Some(micros) = line
            .strip_prefix("out_time_us=")
            .and_then(|value| value.parse().ok())
        {
            update(micros);
        }
    }
    Ok(child.wait().await?)
}

#[derive(Deserialize)]
struct Stream {
    codec_type: String,
    color_transfer: Option<String>,
    channels: Option<u64>,
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
}

fn video_bitrate(limit: u64, seconds: f64, audio: u64) -> Option<u64> {
    let budget = (limit as f64 * 0.99 * 8.0 / seconds) as u64;
    budget
        .checked_sub(audio)
        .filter(|&bitrate| bitrate >= 700_000)
}

pub async fn compress_video(path: &Path, limit: u64, progress: &Progress) -> Result<u64> {
    progress.set(Stage::Prepare, "Рассчитываю сжатие");
    let (_, seconds) = timing(path).await?.context("missing video duration")?;
    let info = Command::new("ffprobe")
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,color_transfer,channels",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await?;
    ensure!(info.status.success(), "could not inspect media streams");
    let Probe { streams } = serde_json::from_slice(&info.stdout)?;
    ensure!(
        !streams.iter().any(|stream| matches!(
            stream.color_transfer.as_deref(),
            Some("smpte2084" | "arib-std-b67")
        )),
        "keep HDR source"
    );
    let audio: Vec<_> = streams
        .iter()
        .filter(|stream| stream.codec_type == "audio")
        .map(|stream| {
            if stream.channels.unwrap_or(2) > 2 {
                256_000
            } else {
                160_000
            }
        })
        .collect();
    let bitrate =
        video_bitrate(limit, seconds, audio.iter().sum()).context("video bitrate too low")?;
    let duration = Some((seconds * 1_000_000.0) as u64);
    let scratch = tempfile::tempdir_in(path.parent().context("media directory unavailable")?)?;
    let output = scratch.path().join("compressed.mp4");
    let passlog = scratch.path().join("x264");
    let base = |device: Option<&std::ffi::OsStr>| {
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg
            .kill_on_drop(true)
            .args(["-nostdin", "-v", "error", "-xerror", "-y"]);
        if let Some(device) = device {
            ffmpeg.arg("-vaapi_device").arg(device);
        }
        ffmpeg
            .arg("-i")
            .arg(path)
            .args(["-map", "0:V:0", "-b:v", &bitrate.to_string()]);
        ffmpeg
    };
    let finish = |command: &mut Command| {
        command.args([
            "-map",
            "0:a?",
            "-map",
            "0:s?",
            "-c:a",
            "aac",
            "-c:s",
            "copy",
            "-movflags",
            "+faststart",
        ]);
        for (index, bitrate) in audio.iter().enumerate() {
            command
                .arg(format!("-b:a:{index}"))
                .arg(bitrate.to_string());
        }
        command.arg(&output);
    };
    if let Some(device) = std::env::var_os("REZKA_VAAPI_DEVICE") {
        let mut gpu = base(Some(&device));
        gpu.args([
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            "h264_vaapi",
            "-rc_mode",
            "VBR",
            "-maxrate",
            &(bitrate * 3 / 2).to_string(),
            "-bufsize",
            &(bitrate * 3).to_string(),
        ]);
        finish(&mut gpu);
        if encode(&mut gpu, progress, "Сжимаю на встроенной графике", duration)
            .await
            .is_ok()
            && let Ok(size) = checked_size(&output, limit).await
        {
            fs::rename(output, path).await?;
            return Ok(size);
        }
        if output.exists() {
            fs::remove_file(&output).await?;
        }
    }
    for (pass, label) in [
        ("1", "Анализ видео · проход 1 из 2"),
        ("2", "Сжимаю видео · проход 2 из 2"),
    ] {
        let mut cpu = base(None);
        cpu.args([
            "-c:v",
            "libx264",
            "-preset",
            "fast",
            "-pix_fmt",
            "yuv420p",
            "-threads:v",
            "3",
            "-pass",
            pass,
            "-passlogfile",
        ])
        .arg(&passlog);
        if pass == "1" {
            cpu.args(["-an", "-sn", "-f", "null", "-"]);
        } else {
            finish(&mut cpu);
        }
        encode(&mut cpu, progress, label, duration).await?;
    }
    let size = checked_size(&output, limit).await?;
    fs::rename(output, path).await?;
    Ok(size)
}

async fn encode(
    command: &mut Command,
    progress: &Progress,
    label: &str,
    duration: Option<u64>,
) -> Result<()> {
    progress.set(Stage::Prepare, label);
    let status = run_ffmpeg(command, |micros| {
        progress.set(
            Stage::Prepare,
            format!("{label} · {}", elapsed(micros, duration)),
        );
    })
    .await?;
    ensure!(status.success(), "video encode failed");
    Ok(())
}

async fn checked_size(path: &Path, limit: u64) -> Result<u64> {
    let size = fs::metadata(path).await?.len();
    ensure!(
        size > 0 && size <= limit,
        "compressed file exceeds the upload budget or is empty"
    );
    Ok(size)
}

#[cfg(test)]
mod compression_tests {
    use super::*;

    #[test]
    fn budgets_muxing_margin_and_all_audio_tracks() {
        assert_eq!(
            video_bitrate(2_000_000_000, 7_200.0, 320_000),
            Some(1_880_000)
        );
        assert_eq!(video_bitrate(2_000_000_000, 30_000.0, 320_000), None);
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg"]
    async fn full_encode_fits_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "10",
                "-c:a",
                "aac",
            ])
            .arg(&path)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let original = fs::metadata(&path).await.unwrap().len();
        let limit = 900_000;
        assert!(original > limit);
        let (progress, _) = Progress::new();
        let size = compress_video(&path, limit, &progress).await.unwrap();
        assert!(size <= limit);
        let (_, duration) = timing(&path).await.unwrap().unwrap();
        assert!((duration - 6.0).abs() < 0.1);
    }
}

pub async fn split(
    path: &Path,
    size: u64,
    limit: u64,
    progress: &Progress,
    faststart: bool,
) -> Result<[(PathBuf, u64); 2]> {
    progress.set(Stage::Split, "Ищу место разреза");
    let stem = path
        .file_stem()
        .context("movie filename")?
        .to_string_lossy();
    let pattern = path.with_file_name(format!("{stem} - Часть %d.mp4"));
    let outputs = [1, 2].map(|index| path.with_file_name(format!("{stem} - Часть {index}.mp4")));
    if let Ok(Some((start, duration))) = timing(path).await {
        let radius = (duration * 0.04).clamp(2.0, 45.0);
        let interval = format!(
            "{:.3}%+{:.3}",
            start + (duration / 2.0 - radius).max(0.0),
            radius * 2.0
        );
        if let Ok(Some(cut)) = split_point(path, size, limit, Some(&interval)).await {
            match write_parts(path, &pattern, &outputs, limit, cut, progress, faststart).await {
                Ok(parts) => return Ok(parts),
                Err(error) if error.is::<TooLarge>() => {
                    for output in &outputs {
                        match fs::remove_file(output).await {
                            Ok(()) => (),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                            Err(err) => return Err(err.into()),
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    progress.set(Stage::Split, "Проверяю ключевые кадры по всему файлу");
    let cut = split_point(path, size, limit, None)
        .await?
        .ok_or(TooLarge)?;
    write_parts(path, &pattern, &outputs, limit, cut, progress, faststart).await
}

async fn timing(path: &Path) -> Result<Option<(f64, f64)>> {
    let output = Command::new("ffprobe")
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=start_time,duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .await?;
    ensure!(output.status.success(), "could not read duration");
    let text = std::str::from_utf8(&output.stdout)?;
    let value = |field: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(field)?.parse::<f64>().ok())
    };
    Ok(value("duration=")
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .map(|duration| {
            (
                value("start_time=")
                    .filter(|start| start.is_finite())
                    .unwrap_or(0.0),
                duration,
            )
        }))
}

async fn split_point(
    path: &Path,
    size: u64,
    limit: u64,
    interval: Option<&str>,
) -> Result<Option<(f64, Option<u64>)>> {
    let mut command = Command::new("ffprobe");
    if let Some(interval) = interval {
        command.args(["-read_intervals", interval]);
    }
    let mut probe = command
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,pos,flags:format=start_time,duration",
            "-of",
            "compact",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut lines = BufReader::new(probe.stdout.take().context("ffprobe stdout")?).lines();
    let mut candidate = None;
    let mut start = 0.0;
    let mut duration = None;
    while let Some(line) = lines.next_line().await? {
        let field = |name: &str| line.split('|').find_map(|item| item.strip_prefix(name));
        if let Some(time) = field("start_time=").and_then(|value| value.parse::<f64>().ok()) {
            start = time;
        }
        if let Some(seconds) = field("duration=").and_then(|value| value.parse::<f64>().ok()) {
            duration = Some((seconds * 1_000_000.0) as u64);
        }
        if !field("flags=").is_some_and(|flags| flags.starts_with('K')) {
            continue;
        }
        let Some(pos) = field("pos=").and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        if pos < size.saturating_sub(limit) || pos > limit {
            continue;
        }
        let Some(pts) = field("pts_time=").and_then(|value| value.parse::<f64>().ok()) else {
            continue;
        };
        let distance = pos.abs_diff(size / 2);
        if candidate.is_none_or(|(best, _)| distance < best) {
            candidate = Some((distance, pts));
        }
    }
    ensure!(probe.wait().await?.success(), "could not inspect video");
    Ok(candidate
        .map(|(_, pts)| pts - start)
        .filter(|cut| cut.is_finite() && *cut > 0.0)
        .map(|cut| (cut, duration)))
}

async fn write_parts(
    path: &Path,
    pattern: &Path,
    outputs: &[PathBuf; 2],
    limit: u64,
    (cut, duration): (f64, Option<u64>),
    progress: &Progress,
    faststart: bool,
) -> Result<[(PathBuf, u64); 2]> {
    progress.set(Stage::Split, "Записываю части");
    let mut command = Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a?",
            "-map",
            "0:s?",
            "-c",
            "copy",
            "-f",
            "segment",
            "-segment_time_delta",
            "0.001",
            "-segment_times",
            &cut.to_string(),
            "-segment_start_number",
            "1",
            "-reset_timestamps",
            "1",
        ]);
    if faststart {
        command.args(["-segment_format_options", "movflags=+faststart"]);
    }
    command.arg(pattern);
    let status = run_ffmpeg(&mut command, |micros| {
        progress.set(Stage::Split, elapsed(micros, duration));
    })
    .await?;
    ensure!(status.success(), "could not split movie");
    let mut parts = [(PathBuf::new(), 0), (PathBuf::new(), 0)];
    for (part, output) in parts.iter_mut().zip(outputs) {
        let bytes = match fs::metadata(output).await {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(TooLarge.into());
            }
            Err(error) => return Err(error.into()),
        };
        if bytes == 0 || bytes > limit {
            return Err(TooLarge.into());
        }
        *part = (output.clone(), bytes);
    }
    Ok(parts)
}
