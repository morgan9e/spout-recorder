use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND,
    FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows::core::HSTRING;

use crate::config::Config;
use crate::log;
use crate::spout;

const SAMPLE_RATE: usize = 48_000;
const CHANNELS: usize = 2;
const BYTES_PER_FRAME: usize = CHANNELS * 4;

pub struct Recording {
    stop: Arc<AtomicBool>,
    video: Option<JoinHandle<Result<()>>>,
    audio: Option<JoinHandle<Result<()>>>,
    pipe_name: String,
    ffmpeg: Child,
    mkv: PathBuf,
    mp4: PathBuf,
    ffmpeg_path: PathBuf,
    hevc: bool,
    pub sender: String,
    pub audio_source: String,
}

pub fn pick_sender(cfg: &Config) -> Result<String> {
    let senders = spout::list_senders();
    if let Some(want) = cfg.sender.as_deref().filter(|s| !s.is_empty()) {
        return senders
            .into_iter()
            .find(|s| s.eq_ignore_ascii_case(want))
            .ok_or_else(|| anyhow!("Spout sender '{want}' is not running"));
    }
    let lower = |s: &String| s.to_lowercase();
    if let Some(s) = senders.iter().find(|s| lower(s).starts_with("vrcsender"))
        .or_else(|| senders.iter().find(|s| lower(s).contains("vrchat")))
    {
        return Ok(s.clone());
    }
    senders
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no Spout sender found: turn on the camera's Spout stream in VRChat"))
}

pub fn find_process(exe: &str) -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(exe) {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
        found
    }
}

impl Recording {
    pub fn start(cfg: &Config) -> Result<Self> {
        let sender = pick_sender(cfg)?;
        let rx = spout::Receiver::open(&sender).with_context(|| format!("open Spout sender '{sender}'"))?;
        let (pix_fmt, _) = spout::ffmpeg_pix_fmt(rx.info.format)?;
        let (w, h) = (rx.info.width, rx.info.height);
        if w == 0 || h == 0 {
            bail!("Spout sender '{sender}' has no picture yet");
        }

        std::fs::create_dir_all(&cfg.output_dir)
            .with_context(|| format!("create {}", cfg.output_dir.display()))?;
        let stamp = chrono::Local::now().format("VRChat_%Y-%m-%d_%H-%M-%S").to_string();
        let mkv = cfg.output_dir.join(format!("{stamp}.mkv"));
        let mp4 = cfg.output_dir.join(format!("{stamp}.mp4"));

        let audio_pid = find_process(&cfg.audio_process);
        let audio_source = match audio_pid {
            Some(pid) => format!("{} (pid {pid})", cfg.audio_process),
            None => format!("silence ({} not running)", cfg.audio_process),
        };

        let pipe_name = format!(r"\\.\pipe\spout-recorder-audio-{}", std::process::id());
        let pipe = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(&pipe_name),
                FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_OUTBOUND.0),
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                1 << 20,
                0,
                0,
                None,
            )
        };
        if pipe.is_invalid() {
            bail!("could not create audio pipe: {}", windows::core::Error::from_thread());
        }
        let pipe = unsafe { File::from_raw_handle(pipe.0) };

        let fps = cfg.fps.max(1);
        let bitrate = cfg.bitrate_mbps.unwrap_or_else(|| default_bitrate(w, h, fps));
        let encoder = format!("{}_amf", cfg.codec);
        let (gpu_index, gpu_name) = spout::pick_encoder_adapter(rx.adapter_luid)?;
        let mut cmd = Command::new(&cfg.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "warning", "-nostats", "-y"])
            .args(["-init_hw_device", &format!("d3d11va=enc:{gpu_index}"), "-filter_hw_device", "enc"])
            .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-s", &format!("{w}x{h}")])
            .args(["-framerate", &fps.to_string(), "-thread_queue_size", "64", "-i", "-"])
            .args(["-f", "f32le", "-ar", &SAMPLE_RATE.to_string(), "-ac", &CHANNELS.to_string()])
            .args(["-thread_queue_size", "1024", "-i", &pipe_name])
            .args(["-map", "0:v", "-map", "1:a"])
            .args(["-vf", "scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload"])
            .args(["-c:v", &encoder, "-usage", "transcoding", "-quality", "balanced"])
            .args(["-rc", "vbr_peak", "-b:v", &format!("{bitrate}M"), "-maxrate", &format!("{}M", bitrate * 3 / 2)])
            .args(["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"])
            .args(["-c:a", "aac", "-b:a", "192k"])
            .arg(&mkv)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_window(&mut cmd);
        let mut ffmpeg = cmd.spawn().with_context(|| format!("start {}", cfg.ffmpeg.display()))?;
        let stdin = ffmpeg.stdin.take().unwrap();
        let stderr = ffmpeg.stderr.take().unwrap();
        std::thread::spawn(move || forward_ffmpeg_log(stderr));

        log!(
            "recording {sender} {w}x{h} {pix_fmt} @ {fps} fps, {encoder} on {gpu_name} {bitrate} Mbps, audio: {audio_source} -> {}",
            mkv.display()
        );

        let stop = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let video = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("video".into())
                .spawn(move || {
                    let r = video_loop(rx, stdin, fps, t0, &stop);
                    stop.store(true, Ordering::SeqCst);
                    r
                })?
        };
        let audio = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("audio".into())
                .spawn(move || audio_loop(pipe, audio_pid, t0, stop))?
        };

        Ok(Self {
            stop,
            video: Some(video),
            audio: Some(audio),
            pipe_name,
            ffmpeg,
            mkv,
            mp4,
            ffmpeg_path: cfg.ffmpeg.clone(),
            hevc: cfg.codec == "hevc",
            sender,
            audio_source,
        })
    }

    pub fn has_ended(&self) -> bool {
        self.video.as_ref().is_none_or(|v| v.is_finished())
    }

    pub fn stop(mut self) -> Result<PathBuf> {
        self.stop.store(true, Ordering::SeqCst);
        let video_res = self.video.take().unwrap().join().unwrap_or_else(|_| Err(anyhow!("video thread panicked")));
        if let Err(e) = &video_res {
            log!("video: {e:#}");
        }
        let audio = self.audio.take().unwrap();
        if !audio.is_finished() {
            std::thread::sleep(Duration::from_millis(200));
        }
        if !audio.is_finished() {
            unsafe {
                let _ = CreateFileW(
                    &HSTRING::from(&self.pipe_name),
                    FILE_GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
                .map(|h| windows::Win32::Foundation::CloseHandle(h));
            }
        }
        if let Err(e) = audio.join().unwrap_or_else(|_| Err(anyhow!("audio thread panicked"))) {
            log!("audio: {e:#}");
        }

        let status = wait_timeout(&mut self.ffmpeg, Duration::from_secs(30))?;
        if !status {
            bail!("ffmpeg failed while recording; see the log. Partial file: {}", self.mkv.display());
        }
        match remux(&self.ffmpeg_path, &self.mkv, &self.mp4, self.hevc) {
            Ok(()) => {
                let _ = std::fs::remove_file(&self.mkv);
                log!("saved {}", self.mp4.display());
                Ok(self.mp4.clone())
            }
            Err(e) => {
                log!("remux to MP4 failed ({e:#}); keeping {}", self.mkv.display());
                Ok(self.mkv.clone())
            }
        }
    }
}

fn default_bitrate(w: u32, h: u32, fps: u32) -> u32 {
    let scale = (w as f64 * h as f64 * fps as f64) / (1920.0 * 1080.0 * 60.0);
    ((20.0 * scale).round() as u32).clamp(6, 100)
}

fn video_loop(
    mut rx: spout::Receiver,
    mut stdin: ChildStdin,
    fps: u32,
    t0: Instant,
    stop: &AtomicBool,
) -> Result<()> {
    let frame_len = Duration::from_secs_f64(1.0 / fps as f64);
    let mut buf = Vec::new();
    let mut have_frame = false;
    let mut written: u64 = 0;
    let mut behind_warned = false;
    while !stop.load(Ordering::SeqCst) {
        let due = t0 + frame_len * written as u32;
        let now = Instant::now();
        if now < due {
            std::thread::sleep(due - now);
        }
        if written % 15 == 0 {
            rx.refresh()?;
        }
        if rx.capture(&mut buf)? {
            have_frame = true;
        } else if !have_frame {
            buf.resize(frame_bytes(&rx), 0);
        }
        let target = ((Instant::now() - t0).as_secs_f64() * fps as f64) as u64 + 1;
        let count = target.saturating_sub(written).max(1);
        if count > fps as u64 && !behind_warned {
            log!("video fell {count} frames behind (encoder too slow?)");
            behind_warned = true;
        }
        for _ in 0..count {
            stdin.write_all(&buf).context("ffmpeg stopped accepting video")?;
        }
        written += count;
    }
    Ok(())
}

fn frame_bytes(rx: &spout::Receiver) -> usize {
    let bpp = spout::ffmpeg_pix_fmt(rx.info.format).map(|(_, b)| b).unwrap_or(4);
    (rx.info.width * rx.info.height * bpp) as usize
}

fn audio_loop(mut pipe: File, pid: Option<u32>, t0: Instant, stop: Arc<AtomicBool>) -> Result<()> {
    unsafe {
        let _ = ConnectNamedPipe(HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(&pipe)), None);
    }
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }

    let capture = match pid {
        Some(pid) => match AppCapture::new(pid) {
            Ok(c) => Some(c),
            Err(e) => {
                log!("VRChat audio capture failed, recording silence: {e:#}");
                None
            }
        },
        None => None,
    };

    let mut written: u64 = 0;
    let mut chunk = Vec::new();
    let max_lead = (SAMPLE_RATE / 5) as u64;
    let max_lag = (SAMPLE_RATE / 10) as u64;
    while !stop.load(Ordering::SeqCst) {
        chunk.clear();
        if let Some(c) = &capture {
            c.read(&mut chunk)?;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
        let expected = ((Instant::now() - t0).as_secs_f64() * SAMPLE_RATE as f64) as u64;
        let frames = (chunk.len() / BYTES_PER_FRAME) as u64;
        if written + frames > expected + max_lead {
            continue;
        }
        if written + frames + max_lag < expected {
            let gap = expected - written - frames;
            pipe.write_all(&vec![0u8; gap as usize * BYTES_PER_FRAME])?;
            written += gap;
        }
        if !chunk.is_empty() {
            pipe.write_all(&chunk)?;
            written += frames;
        }
    }
    Ok(())
}

struct AppCapture {
    client: wasapi::AudioClient,
    capture: wasapi::AudioCaptureClient,
    event: wasapi::Handle,
}

impl AppCapture {
    fn new(pid: u32) -> Result<Self> {
        let _ = wasapi::initialize_mta();
        let format = wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, SAMPLE_RATE, CHANNELS, None);
        let mut client = wasapi::AudioClient::new_application_loopback_client(pid, true)?;
        let mode = wasapi::StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
        client.initialize_client(&format, wasapi::Direction::Capture, mode, None)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Self { client, capture, event })
    }

    fn read(&self, out: &mut Vec<u8>) -> Result<()> {
        let _ = self.event.wait_for_event(20);
        let mut deque = std::collections::VecDeque::new();
        while self.capture.get_next_packet_size()?.unwrap_or(0) > 0 {
            self.capture.read_from_device_to_deque(&mut deque)?;
        }
        out.extend(deque);
        Ok(())
    }
}

impl Drop for AppCapture {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

fn remux(ffmpeg: &Path, mkv: &Path, mp4: &Path, hevc: bool) -> Result<()> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(mkv)
        .args(["-c", "copy", "-movflags", "+faststart"]);
    if hevc {
        cmd.args(["-tag:v", "hvc1"]);
    }
    cmd.arg(mp4).stdout(Stdio::null()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let out = cmd.output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Result<bool> {
    let end = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() > end {
            let _ = child.kill();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn forward_ffmpeg_log(stderr: std::process::ChildStderr) {
    use std::io::BufRead;
    for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
        log!("ffmpeg: {line}");
    }
}

fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}
