use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::{self, Config};
use crate::log;
use crate::recorder::Recording;

const WM_TRAY: u32 = WM_APP + 1;
const WM_FINISHED: u32 = WM_APP + 2;
const HOTKEY_ID: i32 = 1;
const TIMER_ID: usize = 1;
const ID_TOGGLE: usize = 10;
const ID_FOLDER: usize = 11;
const ID_SETTINGS: usize = 12;
const ID_EXIT: usize = 13;

enum State {
    Idle,
    Recording(Recording),
    Saving,
}

struct App {
    hwnd: HWND,
    state: State,
    icon_idle: HICON,
    icon_rec: HICON,
    icon_saving: HICON,
    hotkey: String,
    finished: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf>>>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn run() -> Result<()> {
    let cfg = config::load()?;
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("SpoutRecorderTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), class, w!("Spout Recorder"), WINDOW_STYLE(0),
            0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance.into()), None,
        )?;

        let app = App {
            hwnd,
            state: State::Idle,
            icon_idle: make_icon([150, 150, 150])?,
            icon_rec: make_icon([230, 40, 40])?,
            icon_saving: make_icon([240, 170, 30])?,
            hotkey: cfg.hotkey.clone(),
            finished: None,
        };
        add_tray_icon(&app)?;
        let hotkey_ok = match parse_hotkey(&cfg.hotkey) {
            Ok((mods, vk)) => RegisterHotKey(Some(hwnd), HOTKEY_ID, mods | MOD_NOREPEAT, vk).is_ok(),
            Err(e) => {
                log!("hotkey: {e:#}");
                false
            }
        };
        APP.with(|a| *a.borrow_mut() = Some(app));
        if !hotkey_ok {
            log!("could not register hotkey {}", cfg.hotkey);
            notify("Hotkey not available", &format!("Could not register {}. Change \"hotkey\" in the settings.", cfg.hotkey));
        }
        SetTimer(Some(hwnd), TIMER_ID, 500, None);
        listen_for_toggle(hwnd)?;
        log!("tray started, hotkey {}", cfg.hotkey);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => toggle(),
        WM_TRAY => match lparam.0 as u32 {
            WM_LBUTTONUP => toggle(),
            WM_RBUTTONUP => show_menu(hwnd),
            _ => {}
        },
        WM_TIMER => check_ended(),
        WM_FINISHED => on_finished(),
        WM_COMMAND => match wparam.0 & 0xffff {
            ID_TOGGLE => toggle(),
            ID_FOLDER => open_folder(),
            ID_SETTINGS => open_settings(),
            ID_EXIT => exit(),
            _ => {}
        },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(a.borrow_mut().as_mut().expect("app")))
}

fn toggle() {
    let recording = with_app(|app| matches!(app.state, State::Recording(_)));
    if recording {
        stop();
    } else {
        start();
    }
}

fn start() {
    if with_app(|app| matches!(app.state, State::Saving)) {
        return;
    }
    let result = config::load().and_then(|cfg| Recording::start(&cfg));
    match result {
        Ok(rec) => {
            play_sound("Speech On.wav");
            let tip = format!("Recording {} (audio: {})", rec.sender, rec.audio_source);
            with_app(|app| {
                app.state = State::Recording(rec);
                set_icon(app, app.icon_rec, &tip);
            });
        }
        Err(e) => {
            log!("start failed: {e:#}");
            play_sound("Windows Foreground.wav");
            notify("Could not start recording", &format!("{e:#}"));
        }
    }
}

fn stop() {
    with_app(|app| {
        let State::Recording(rec) = std::mem::replace(&mut app.state, State::Saving) else { return };
        play_sound("Speech Off.wav");
        set_icon(app, app.icon_saving, "Saving recording…");
        let (tx, rx) = std::sync::mpsc::channel();
        app.finished = Some(rx);
        let hwnd = app.hwnd.0 as isize;
        std::thread::spawn(move || {
            let _ = tx.send(rec.stop());
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_FINISHED, WPARAM(0), LPARAM(0));
            }
        });
    });
}

fn check_ended() {
    let ended = with_app(|app| matches!(&app.state, State::Recording(r) if r.has_ended()));
    if ended {
        log!("recording ended by itself (Spout stream stopped or changed size)");
        stop();
    }
}

fn on_finished() {
    let result = with_app(|app| {
        let r = app.finished.take().and_then(|rx| rx.recv_timeout(Duration::from_secs(1)).ok());
        app.state = State::Idle;
        let tip = format!("Spout Recorder ({} to record)", app.hotkey);
        set_icon(app, app.icon_idle, &tip);
        r
    });
    match result {
        Some(Ok(path)) => notify("Recording saved", &path.display().to_string()),
        Some(Err(e)) => {
            log!("save failed: {e:#}");
            notify("Recording failed", &format!("{e:#}"));
        }
        None => {}
    }
}

fn show_menu(hwnd: HWND) {
    let recording = with_app(|app| matches!(app.state, State::Recording(_)));
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let toggle = if recording { w!("Stop recording") } else { w!("Start recording") };
        let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE, toggle);
        let _ = AppendMenuW(menu, MF_STRING, ID_FOLDER, w!("Open recordings folder"));
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

fn open_folder() {
    let dir = config::load().map(|c| c.output_dir).unwrap_or_else(|_| Config::default().output_dir);
    let _ = std::fs::create_dir_all(&dir);
    shell_open(&dir, None);
}

fn open_settings() {
    let _ = config::load();
    shell_open(Path::new("notepad.exe"), Some(&config::path().display().to_string()));
}

fn exit() {
    let recording = with_app(|app| matches!(app.state, State::Recording(_) | State::Saving));
    if recording {
        let answer = unsafe {
            MessageBoxW(None, w!("A recording is still running. Stop it and exit?"), w!("Spout Recorder"), MB_YESNO | MB_ICONQUESTION)
        };
        if answer != IDYES {
            return;
        }
    }
    with_app(|app| {
        if let State::Recording(rec) = std::mem::replace(&mut app.state, State::Idle) {
            if let Err(e) = rec.stop() {
                log!("save on exit failed: {e:#}");
            }
        }
        if let Some(rx) = app.finished.take() {
            let _ = rx.recv_timeout(Duration::from_secs(120));
        }
        unsafe {
            let nid = base_nid(app);
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
        }
    });
}

fn shell_open(file: &Path, params: Option<&str>) {
    unsafe {
        let params = params.map(HSTRING::from);
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(file),
            params.as_ref().map(|p| PCWSTR(p.as_ptr())).unwrap_or(PCWSTR::null()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn play_sound(file: &str) {
    let path = Path::new(&std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into()))
        .join("Media")
        .join(file);
    unsafe {
        let _ = PlaySoundW(&HSTRING::from(path.as_os_str()), None, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
    }
}

fn base_nid(app: &App) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: app.hwnd,
        uID: 1,
        ..Default::default()
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let wide: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..wide.len()].copy_from_slice(&wide);
    dst[wide.len()] = 0;
}

fn add_tray_icon(app: &App) -> Result<()> {
    let mut nid = base_nid(app);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app.icon_idle;
    copy_wide(&mut nid.szTip, &format!("Spout Recorder ({} to record)", app.hotkey));
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
        bail!("could not add the tray icon");
    }
    Ok(())
}

fn set_icon(app: &App, icon: HICON, tip: &str) {
    let mut nid = base_nid(app);
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = icon;
    copy_wide(&mut nid.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn notify(title: &str, text: &str) {
    APP.with(|a| {
        let a = a.borrow();
        let Some(app) = a.as_ref() else { return };
        let mut nid = base_nid(app);
        nid.uFlags = NIF_INFO;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    });
}

pub const TOGGLE_EVENT: PCWSTR = w!("spout-recorder-toggle");

fn listen_for_toggle(hwnd: HWND) -> Result<()> {
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    let event = unsafe { CreateEventW(None, false, false, TOGGLE_EVENT)? };
    let (event, hwnd) = (event.0 as isize, hwnd.0 as isize);
    std::thread::spawn(move || unsafe {
        let event = windows::Win32::Foundation::HANDLE(event as *mut _);
        loop {
            WaitForSingleObject(event, INFINITE);
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_HOTKEY, WPARAM(HOTKEY_ID as usize), LPARAM(0));
        }
    });
    Ok(())
}

pub fn send_toggle() -> Result<()> {
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, false, TOGGLE_EVENT)
            .map_err(|_| anyhow!("Spout Recorder is not running"))?;
        SetEvent(event)?;
        let _ = windows::Win32::Foundation::CloseHandle(event);
    }
    Ok(())
}

fn make_icon(rgb: [u8; 3]) -> Result<HICON> {
    const S: i32 = 32;
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: S,
                biHeight: -S,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let px = std::slice::from_raw_parts_mut(bits as *mut u8, (S * S * 4) as usize);
        let c = (S as f32 - 1.0) / 2.0;
        for y in 0..S {
            for x in 0..S {
                let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
                let a = (13.5 - d).clamp(0.0, 1.0);
                let i = ((y * S + x) * 4) as usize;
                px[i] = (rgb[2] as f32 * a) as u8;
                px[i + 1] = (rgb[1] as f32 * a) as u8;
                px[i + 2] = (rgb[0] as f32 * a) as u8;
                px[i + 3] = (255.0 * a) as u8;
            }
        }
        let mask = CreateBitmap(S, S, 1, 1, None);
        let info = ICONINFO { fIcon: true.into(), hbmMask: mask, hbmColor: color, ..Default::default() };
        let icon = CreateIconIndirect(&info);
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        Ok(icon?)
    }
}

fn parse_hotkey(s: &str) -> Result<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut key = None;
    for part in s.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" => mods |= MOD_WIN,
            k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => {
                key = Some(k.to_ascii_uppercase().as_bytes()[0] as u32)
            }
            k if k.starts_with('f') && k[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) => {
                key = Some(VK_F1.0 as u32 + k[1..].parse::<u32>().unwrap() - 1)
            }
            other => bail!("unknown key '{other}' in hotkey '{s}'"),
        }
    }
    key.map(|k| (mods, k)).ok_or_else(|| anyhow!("hotkey '{s}' has no key"))
}
