#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod recorder;
mod spout;
mod tray;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn write_log(msg: &str) {
    let line = format!("{} {msg}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    eprint!("{line}");
    let mut log = LOG.lock().unwrap();
    if log.is_none() {
        *log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(exe_dir().join("spout-recorder.log"))
            .ok();
    }
    if let Some(f) = log.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::write_log(&format!($($t)*)) };
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("toggle") => tray::send_toggle(),
        Some("list") => attach_console().and_then(|_| list()),
        Some("record") => attach_console().and_then(|_| record_console(args.get(1).and_then(|s| s.parse().ok()))),
        _ => run_tray(),
    };
    if let Err(e) = result {
        log!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run_tray() -> Result<()> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    let _guard = unsafe { windows::Win32::System::Threading::CreateMutexW(None, false, windows::core::w!("spout-recorder-single-instance"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    tray::run()
}

fn attach_console() -> Result<()> {
    #[cfg(not(debug_assertions))]
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
    Ok(())
}

fn list() -> Result<()> {
    let senders = spout::list_senders();
    if senders.is_empty() {
        println!("No Spout senders running.");
    }
    for name in senders {
        match spout::sender_info(&name) {
            Some(i) => println!("{name}: {}x{} format {}", i.width, i.height, i.format),
            None => println!("{name}: (no info)"),
        }
    }
    Ok(())
}

fn record_console(seconds: Option<u64>) -> Result<()> {
    let cfg = config::load()?;
    let rec = recorder::Recording::start(&cfg)?;
    println!("Recording {} with audio from {}. Press Enter to stop.", rec.sender, rec.audio_source);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        match seconds {
            Some(s) => std::thread::sleep(std::time::Duration::from_secs(s)),
            None => {
                let mut s = String::new();
                let _ = std::io::stdin().read_line(&mut s);
            }
        }
        let _ = tx.send(());
    });
    while rx.recv_timeout(std::time::Duration::from_millis(200)).is_err() {
        if rec.has_ended() {
            println!("Recording ended by itself (see log).");
            break;
        }
    }
    let file = rec.stop()?;
    println!("Saved {}", file.display());
    Ok(())
}
