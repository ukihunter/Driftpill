#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use chrono::Local;
use eframe::egui;
use egui::{pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlayStatus,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, SetMonitorBrightness, PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{HANDLE, POINT};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

// ------------------------------------------------------------ sizes
const W0: f32 = 240.0; // compact
const H0: f32 = 30.0;
const PW: f32 = 320.0; // control panel
const PH: f32 = 264.0;
const NW: f32 = 330.0; // notification banner
const NH: f32 = 70.0;
const FLARE: f32 = 8.0; // concave top-corner curve

static VISIBLE: AtomicBool = AtomicBool::new(true);
static PANEL_OPEN: AtomicBool = AtomicBool::new(false);

type Thumb = (usize, usize, Vec<u8>); // width, height, rgba

// ============================================================ MEDIA

#[derive(Clone, Default)]
struct Media {
    active: bool,
    playing: bool,
    title: String,
    artist: String,
    thumb: Option<Arc<Thumb>>,
}

enum Cmd {
    Toggle,
    Next,
    Prev,
    Refresh,
}

fn read_thumb(
    p: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> Option<Arc<Thumb>> {
    let r = p.Thumbnail().ok()?;
    let stream = r.OpenReadAsync().ok()?.get().ok()?;
    let size = stream.Size().ok()? as u32;
    if size == 0 {
        return None;
    }
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    reader.LoadAsync(size).ok()?.get().ok()?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    let img = image::load_from_memory(&buf).ok()?.thumbnail(96, 96).to_rgba8();
    Some(Arc::new((
        img.width() as usize,
        img.height() as usize,
        img.into_raw(),
    )))
}

fn media_thread(state: Arc<Mutex<Media>>, rx: Receiver<Cmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let manager = match SessionManager::RequestAsync().and_then(|o| o.get()) {
        Ok(m) => m,
        Err(_) => return,
    };
    let mut last_key = String::new();
    let mut last_thumb: Option<Arc<Thumb>> = None;

    loop {
        let wait = if PANEL_OPEN.load(Ordering::Relaxed) { 700 } else { 3000 };
        let cmd = match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };

        let session = manager.GetCurrentSession().ok();

        if let (Some(c), Some(s)) = (cmd, &session) {
            let _ = match c {
                Cmd::Toggle => s.TryTogglePlayPauseAsync().and_then(|o| o.get()),
                Cmd::Next => s.TrySkipNextAsync().and_then(|o| o.get()),
                Cmd::Prev => s.TrySkipPreviousAsync().and_then(|o| o.get()),
                Cmd::Refresh => Ok(true),
            };
            std::thread::sleep(Duration::from_millis(150));
        }

        let mut m = Media::default();
        if let Some(s) = &session {
            m.active = true;
            if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|o| o.get()) {
                m.title = p.Title().map(|h| h.to_string()).unwrap_or_default();
                m.artist = p.Artist().map(|h| h.to_string()).unwrap_or_default();
                // Decode the cover only when the song changes (or if it was missing)
                let key = format!("{}\u{1}{}", m.title, m.artist);
                if key != last_key || last_thumb.is_none() {
                    last_thumb = read_thumb(&p);
                    last_key = key;
                }
                m.thumb = last_thumb.clone();
            }
            if let Ok(info) = s.GetPlaybackInfo() {
                if let Ok(st) = info.PlaybackStatus() {
                    m.playing = st == PlayStatus::Playing;
                }
            }
        } else {
            last_key.clear();
            last_thumb = None;
        }
        *state.lock().unwrap() = m;
    }
}

// ============================================================ SYSTEM (volume, brightness, wifi)

#[derive(Clone, Copy, PartialEq, Default)]
enum BrKind {
    #[default]
    None,
    Ddc, // desktop monitor (DDC/CI)
    Wmi, // laptop panel
}

#[derive(Clone, Default)]
struct Sys {
    wifi: Option<bool>,
    volume: Option<f32>,
    brightness: Option<f32>,
    has_brightness: bool,
}

enum SysCmd {
    Refresh,
    Volume(f32),
    Brightness(f32),
    Wifi(bool),
}

// ---- brightness: desktop monitor via DDC/CI
unsafe fn with_monitor<R>(f: impl FnOnce(HANDLE) -> Option<R>) -> Option<R> {
    let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    let mut n = 0u32;
    let _ = GetNumberOfPhysicalMonitorsFromHMONITOR(mon, &mut n);
    if n == 0 {
        return None;
    }
    let mut arr: Vec<PHYSICAL_MONITOR> = (0..n).map(|_| std::mem::zeroed()).collect();
    let _ = GetPhysicalMonitorsFromHMONITOR(mon, &mut arr);
    let h = arr[0].hPhysicalMonitor;
    let r = f(h);
    let _ = DestroyPhysicalMonitors(&arr);
    r
}

fn ddc_get() -> Option<f32> {
    unsafe {
        with_monitor(|h| {
            let (mut mn, mut cur, mut mx) = (0u32, 0u32, 0u32);
            let _ = GetMonitorBrightness(h, &mut mn, &mut cur, &mut mx);
            if mx > mn {
                Some(cur.saturating_sub(mn) as f32 / (mx - mn) as f32)
            } else {
                None
            }
        })
    }
}

fn ddc_set(v: f32) {
    unsafe {
        let _ = with_monitor(|h| {
            let (mut mn, mut cur, mut mx) = (0u32, 0u32, 0u32);
            let _ = GetMonitorBrightness(h, &mut mn, &mut cur, &mut mx);
            if mx > mn {
                let target = mn + ((mx - mn) as f32 * v.clamp(0.0, 1.0)).round() as u32;
                let _ = SetMonitorBrightness(h, target);
            }
            Some(())
        });
    }
}

// ---- brightness: laptop panel via WMI (through a hidden PowerShell)
fn ps(script: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn wmi_get() -> Option<f32> {
    let s = ps("(Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness | Select-Object -First 1).CurrentBrightness")?;
    s.parse::<f32>().ok().map(|v| (v / 100.0).clamp(0.0, 1.0))
}

fn wmi_set(v: f32) {
    let p = (v.clamp(0.0, 1.0) * 100.0).round() as u32;
    let _ = ps(&format!(
        "Invoke-CimMethod -InputObject (Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods | Select-Object -First 1) -MethodName WmiSetBrightness -Arguments @{{Timeout=1;Brightness={}}}",
        p
    ));
}

// ---- volume
fn endpoint() -> Option<IAudioEndpointVolume> {
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let d = e.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        d.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

// ---- wifi
fn wifi_radio() -> Option<Radio> {
    let _ = Radio::RequestAccessAsync().ok()?.get();
    let list = Radio::GetRadiosAsync().ok()?.get().ok()?;
    list.into_iter()
        .find(|r| r.Kind().ok() == Some(RadioKind::WiFi))
}

fn wifi_state() -> Option<bool> {
    Some(wifi_radio()?.State().ok()? == RadioState::On)
}

fn wifi_set(on: bool) {
    if let Some(r) = wifi_radio() {
        let _ = r
            .SetStateAsync(if on { RadioState::On } else { RadioState::Off })
            .and_then(|o| o.get());
    }
}

fn sys_thread(state: Arc<Mutex<Sys>>, rx: Receiver<SysCmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut kind = BrKind::None;
    let mut tried: Option<Instant> = None;
    let mut ep: Option<IAudioEndpointVolume> = None;

    loop {
        let first = match rx.recv_timeout(Duration::from_millis(2000)) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut cmds: Vec<SysCmd> = first.into_iter().collect();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        // Idle and panel closed: do nothing (saves CPU and RAM)
        if cmds.is_empty() && !PANEL_OPEN.load(Ordering::Relaxed) {
            continue;
        }

        let (mut refresh, mut vol, mut br, mut wifi) = (false, None, None, None);
        for c in cmds {
            match c {
                SysCmd::Refresh => refresh = true,
                SysCmd::Volume(v) => vol = Some(v),
                SysCmd::Brightness(v) => br = Some(v),
                SysCmd::Wifi(b) => wifi = Some(b),
            }
        }

        // Find out whether this is a desktop monitor or a laptop panel
        if refresh
            && kind == BrKind::None
            && tried.map_or(true, |t| t.elapsed() > Duration::from_secs(30))
        {
            tried = Some(Instant::now());
            kind = if ddc_get().is_some() {
                BrKind::Ddc
            } else if wmi_get().is_some() {
                BrKind::Wmi
            } else {
                BrKind::None
            };
        }

        if let Some(v) = br {
            match kind {
                BrKind::Ddc => ddc_set(v),
                BrKind::Wmi => wmi_set(v),
                BrKind::None => {}
            }
        }
        if let Some(b) = wifi {
            wifi_set(b);
        }
        if ep.is_none() {
            ep = endpoint();
        }
        if let (Some(e), Some(v)) = (&ep, vol) {
            unsafe {
                let _ = e.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
            }
        }

        let volume = ep
            .as_ref()
            .and_then(|e| unsafe { e.GetMasterVolumeLevelScalar().ok() });
        if volume.is_none() {
            ep = None; // device changed, re-create next time
        }
        let wifi_now = wifi_state();
        let bright = if refresh {
            match kind {
                BrKind::Ddc => ddc_get(),
                BrKind::Wmi => wmi_get(),
                BrKind::None => None,
            }
        } else {
            None
        };

        let mut s = state.lock().unwrap();
        s.volume = volume;
        s.wifi = wifi_now;
        s.has_brightness = kind != BrKind::None;
        if refresh {
            s.brightness = bright;
        }
    }
}

// ============================================================ NOTIFICATIONS

struct Notif {
    app: String,
    title: String,
    body: String,
}

enum NMsg {
    Toast(Notif),
    Known(Vec<String>),
}

fn decode_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn extract_texts(xml: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = xml;
    while let Some(i) = rest.find("<text") {
        let after = &rest[i..];
        let Some(s) = after.find('>') else { break };
        let Some(e) = after.find("</text>") else { break };
        if e > s {
            out.push(decode_entities(&after[s + 1..e]));
        }
        rest = &after[(e + 7).min(after.len())..];
    }
    out
}

fn bytes_to_string(b: &[u8]) -> String {
    // Some payloads are UTF-16, most are UTF-8
    if b.len() >= 2 && b[1] == 0 {
        let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(b).to_string()
    }
}

fn stamp(p: &Path) -> (Option<SystemTime>, u64) {
    std::fs::metadata(p)
        .map(|m| (m.modified().ok(), m.len()))
        .unwrap_or((None, 0))
}

fn notif_thread(tx: Sender<NMsg>) {
    use rusqlite::types::ValueRef;

    let dir = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default())
        .join("Microsoft\\Windows\\Notifications");
    let db = dir.join("wpndatabase.db");
    let wal = dir.join("wpndatabase.db-wal");
    let tmp = std::env::temp_dir().join("di_wpn.db");
    let tmp_wal = std::env::temp_dir().join("di_wpn.db-wal");
    let tmp_shm = std::env::temp_dir().join("di_wpn.db-shm");

    let mut last: i64 = -1;
    let mut seen = (stamp(&db), stamp(&wal));
    let mut force = true;

    loop {
        std::thread::sleep(Duration::from_millis(700));
        let cur = (stamp(&db), stamp(&wal));
        if !force && cur == seen {
            continue; // nothing changed, skip the copy
        }
        force = true; // stays true until a full successful pass
        seen = cur;

        // Work on a copy so we never lock Windows' own database
        if std::fs::copy(&db, &tmp).is_err() {
            continue;
        }
        let _ = std::fs::remove_file(&tmp_wal);
        let _ = std::fs::remove_file(&tmp_shm);
        let _ = std::fs::copy(&wal, &tmp_wal);

        let Ok(conn) = rusqlite::Connection::open(&tmp) else { continue };

        if last < 0 {
            last = conn
                .query_row("SELECT IFNULL(MAX(Id),0) FROM Notification", [], |r| r.get(0))
                .unwrap_or(0);
            // Tell the UI which apps have sent notifications before
            if let Ok(mut st) = conn.prepare(
                "SELECT DISTINCT h.PrimaryId FROM Notification n \
                 JOIN NotificationHandler h ON n.HandlerId = h.RecordId",
            ) {
                if let Ok(rows) = st.query_map([], |r| r.get::<_, Option<String>>(0)) {
                    let v: Vec<String> = rows.flatten().flatten().collect();
                    let _ = tx.send(NMsg::Known(v));
                }
            }
            force = false;
            continue;
        }

        if let Ok(mut st) = conn.prepare(
            "SELECT n.Id, h.PrimaryId, n.Payload FROM Notification n \
             JOIN NotificationHandler h ON n.HandlerId = h.RecordId \
             WHERE n.Id > ?1 AND n.Type = 'toast' ORDER BY n.Id",
        ) {
            let rows = st.query_map([last], |r| {
                let id: i64 = r.get(0)?;
                let app: Option<String> = r.get(1)?;
                let payload: Vec<u8> = match r.get_ref(2)? {
                    ValueRef::Blob(b) => b.to_vec(),
                    ValueRef::Text(t) => t.to_vec(),
                    _ => vec![],
                };
                Ok((id, app.unwrap_or_default(), payload))
            });
            if let Ok(rows) = rows {
                for (id, app, payload) in rows.flatten() {
                    last = last.max(id);
                    let t = extract_texts(&bytes_to_string(&payload));
                    let _ = tx.send(NMsg::Toast(Notif {
                        app,
                        title: t.get(0).cloned().unwrap_or_default(),
                        body: t.get(1).cloned().unwrap_or_default(),
                    }));
                }
                               force = false;
            }
        };
    }
}

/// "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App" -> "WhatsAppDesktop"
fn pretty(id: &str) -> String {
    let s = id.split('!').next().unwrap_or(id);
    let s = s.split('_').next().unwrap_or(s);
    let s = s.trim_end_matches(".exe").trim_end_matches(".EXE");
    let s = s.rsplit(|c| c == '\\' || c == '/').next().unwrap_or(s);
    let s = s.rsplit('.').next().unwrap_or(s);
    if s.is_empty() { id.to_string() } else { s.to_string() }
}

fn blocked_path() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("dynamic_island_blocked.txt")
}

fn load_blocked() -> Vec<(String, bool)> {
    std::fs::read_to_string(blocked_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| (l.trim().to_string(), false))
        .collect()
}

fn save_blocked(apps: &[(String, bool)]) {
    let text: String = apps
        .iter()
        .filter(|(_, on)| !*on)
        .map(|(a, _)| format!("{}\n", a))
        .collect();
    let _ = std::fs::write(blocked_path(), text);
}

// ============================================================ HELPERS

fn cursor_pos() -> Option<(f32, f32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok()?;
    Some((p.x as f32, p.y as f32))
}

fn ctrl_down() -> bool {
    unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 }
}

fn trim_memory() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

fn open(uri: &str) {
    let _ = std::process::Command::new("explorer").arg(uri).spawn();
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    }
}

/// Left edge x of the island silhouette at height y.
fn edge(y: f32, h: f32, round: f32) -> f32 {
    if y < FLARE {
        let d = y - FLARE;
        (FLARE * FLARE - d * d).max(0.0).sqrt()
    } else if y > h - round {
        let d = y - (h - round);
        FLARE + round - (round * round - d * d).max(0.0).sqrt()
    } else {
        FLARE
    }
}

fn tri(p: &egui::Painter, c: Pos2, s: f32, dir: f32, col: Color32) {
    let pts = vec![
        pos2(c.x - dir * s * 0.6, c.y - s),
        pos2(c.x - dir * s * 0.6, c.y + s),
        pos2(c.x + dir * s * 0.8, c.y),
    ];
    p.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn bar(p: &egui::Painter, c: Pos2, w: f32, h: f32, col: Color32) {
    p.rect_filled(Rect::from_center_size(c, vec2(w, h)), 1.0, col);
}

fn pill(p: &egui::Painter, r: Rect, label: &str, on: bool, hov: bool, f: f32) {
    let bg = if on {
        Color32::from_rgb(52, 211, 153).gamma_multiply((if hov { 0.55 } else { 0.42 }) * f)
    } else {
        Color32::WHITE.gamma_multiply((if hov { 0.22 } else { 0.12 }) * f)
    };
    p.rect_filled(r, r.height() / 2.0, bg);
    let tc = if on {
        Color32::from_rgb(190, 255, 230)
    } else {
        Color32::WHITE.gamma_multiply(0.85)
    }
    .gamma_multiply(f);
    p.text(r.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.0), tc);
}

struct Sl {
    changed: bool,
    dragging: bool,
    stopped: bool,
}

fn slider_interact(ui: &egui::Ui, id: &str, rect: Rect, v: &mut f32, ready: bool, active: bool) -> Sl {
    let sense = if ready && active { Sense::click_and_drag() } else { Sense::hover() };
    let r = ui.interact(rect, egui::Id::new(id), sense);
    let mut changed = false;
    if r.dragged() || r.drag_started() || r.clicked() {
        if let Some(p) = r.interact_pointer_pos() {
            let nv = ((p.x - (rect.left() + 6.0)) / (rect.width() - 12.0)).clamp(0.0, 1.0);
            if (nv - *v).abs() > 0.002 {
                *v = nv;
                changed = true;
            }
        }
    }
    Sl {
        changed,
        dragging: r.dragged(),
        stopped: r.drag_stopped() || r.clicked(),
    }
}

fn slider_paint(p: &egui::Painter, rect: Rect, v: f32, fade: f32, active: bool) {
    let a = if active { 1.0 } else { 0.35 } * fade;
    let mid = rect.center();
    let track = Rect::from_min_max(
        pos2(rect.left() + 6.0, mid.y - 2.0),
        pos2(rect.right() - 6.0, mid.y + 2.0),
    );
    p.rect_filled(track, 2.0, Color32::WHITE.gamma_multiply(0.18 * a));
    let fx = track.left() + track.width() * v.clamp(0.0, 1.0);
    p.rect_filled(
        Rect::from_min_max(track.min, pos2(fx, track.bottom())),
        2.0,
        Color32::WHITE.gamma_multiply(0.9 * a),
    );
    p.circle_filled(pos2(fx, mid.y), 6.0, Color32::WHITE.gamma_multiply(a));
}

fn make_icon() -> Icon {
    let (w, h) = (32u32, 32u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (hw, hh) = (13.0_f32, 5.5_f32);
            let dx = ((fx - 16.0).abs() - (hw - hh)).max(0.0);
            let dy = (fy - 16.0).abs();
            let d = (dx * dx + dy * dy).sqrt() - hh;
            let a = (0.5 - d).clamp(0.0, 1.0);
            let i = ((y * w + x) * 4) as usize;
            rgba[i..i + 4].copy_from_slice(&[52, 211, 153, (a * 255.0) as u8]);
        }
    }
    Icon::from_rgba(rgba, w, h).unwrap()
}

// ============================================================ APP

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Compact,
    Panel,
    Notif,
}

struct DynamicIsland {
    positioned: bool,
    monitor_w: f32,

    mode: Mode,
    page: u8, // 0 = controls, 1 = notification apps
    cw: f32,
    ch: f32,
    size: (f32, f32),
    interactive: bool,
    left_at: Option<Instant>,
    last_trim: Instant,

    media: Arc<Mutex<Media>>,
    sys: Arc<Mutex<Sys>>,
    mtx: Sender<Cmd>,
    stx: Sender<SysCmd>,
    nrx: Receiver<NMsg>,

    tex: Option<egui::TextureHandle>,
    thumb_arc: Option<Arc<Thumb>>,

    vol: f32,
    br: f32,
    drag_vol: bool,
    drag_br: bool,
    vol_hold: Instant,
    br_hold: Instant,
    vol_sent: Instant,
    br_sent: Instant,

    apps: Vec<(String, bool)>, // (app id, allowed)
    queue: VecDeque<Notif>,
    cur: Option<Notif>,
    until: Instant,
    gap_until: Instant,

    _tray: TrayIcon,
}

impl DynamicIsland {
    fn set_mode(&mut self, m: Mode) {
        self.mode = m;
        self.left_at = None;
        self.page = 0;
        PANEL_OPEN.store(m == Mode::Panel, Ordering::Relaxed);
        if m == Mode::Panel {
            let _ = self.mtx.send(Cmd::Refresh);
            let _ = self.stx.send(SysCmd::Refresh);
        }
    }

    fn app_index(&mut self, id: &str) -> usize {
        if let Some(i) = self.apps.iter().position(|(a, _)| a == id) {
            i
        } else {
            self.apps.push((id.to_string(), true));
            self.apps.len() - 1
        }
    }
}

impl eframe::App for DynamicIsland {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now_i = Instant::now();

        if self.last_trim.elapsed() > Duration::from_secs(10) {
            trim_memory();
            self.last_trim = now_i;
        }

        // Center on the real monitor
        if !self.positioned {
            if let Some(m) = ctx.input(|i| i.viewport().monitor_size) {
                self.monitor_w = m.x;
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2(
                    (m.x - W0) / 2.0,
                    0.0,
                )));
                self.positioned = true;
            }
        }

        // ---------- Incoming notifications ----------
        while let Ok(m) = self.nrx.try_recv() {
            match m {
                NMsg::Known(v) => {
                    for a in v {
                        self.app_index(&a);
                    }
                }
                NMsg::Toast(n) => {
                    let i = self.app_index(&n.app);
                    if i != 0 {
                        let e = self.apps.remove(i);
                        self.apps.insert(0, e);
                    }
                    if self.apps[0].1 {
                        self.queue.push_back(n);
                        while self.queue.len() > 6 {
                            self.queue.pop_front();
                        }
                    }
                }
            }
        }
        if self.mode == Mode::Notif && now_i > self.until {
            self.mode = Mode::Compact;
            self.gap_until = now_i + Duration::from_millis(450);
        }
        if self.mode == Mode::Compact && now_i > self.gap_until {
            if let Some(n) = self.queue.pop_front() {
                self.cur = Some(n);
                self.mode = Mode::Notif;
                self.until = now_i + Duration::from_millis(4500);
            }
        }

        // ---------- Size animation ----------
        let (tw, th) = match self.mode {
            Mode::Compact => (W0, H0),
            Mode::Panel => (PW, PH),
            Mode::Notif => (NW, NH),
        };
        let dt = ctx.input(|i| i.unstable_dt).clamp(0.0, 0.05);
        let k = 1.0 - (-dt * 16.0).exp();
        self.cw += (tw - self.cw) * k;
        self.ch += (th - self.ch) * k;
        if (tw - self.cw).abs() < 0.6 {
            self.cw = tw;
        }
        if (th - self.ch).abs() < 0.6 {
            self.ch = th;
        }
        let animating = self.cw != tw || self.ch != th;
        let (w, h) = (self.cw.round(), self.ch.round());

        if self.positioned && (w, h) != self.size {
            self.size = (w, h);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w, h)));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2(
                (self.monitor_w - w) / 2.0,
                0.0,
            )));
        }

        // ---------- Click-through logic ----------
        let ppp = ctx.pixels_per_point();
        let over = cursor_pos()
            .map(|(x, y)| pos2(x / ppp, y / ppp))
            .map_or(false, |p| {
                Rect::from_min_size(pos2((self.monitor_w - w) / 2.0, 0.0), vec2(w, h)).contains(p)
            });

        if self.mode == Mode::Panel {
            if over {
                self.left_at = None;
            } else {
                let at = *self.left_at.get_or_insert(now_i);
                if at.elapsed() > Duration::from_millis(1200) {
                    self.set_mode(Mode::Compact);
                }
            }
        }

        let interactive = self.mode == Mode::Panel || (over && ctrl_down());
        if self.positioned && interactive != self.interactive {
            self.interactive = interactive;
            ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(!interactive));
        }

        // ---------- Shared data ----------
        let media = self.media.lock().unwrap().clone();
        let sys = self.sys.lock().unwrap().clone();

        if !self.drag_vol && now_i > self.vol_hold {
            if let Some(v) = sys.volume {
                self.vol = v;
            }
        }
        if !self.drag_br && now_i > self.br_hold {
            if let Some(b) = sys.brightness {
                self.br = b;
            }
        }

        // Cover art texture (rebuilt only when the song changes)
        let same = match (&media.thumb, &self.thumb_arc) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.thumb_arc = media.thumb.clone();
            self.tex = media.thumb.as_ref().map(|t| {
                ctx.load_texture(
                    "thumb",
                    egui::ColorImage::from_rgba_unmultiplied([t.0, t.1], &t.2),
                    egui::TextureOptions::LINEAR,
                )
            });
        }

        let now = Local::now();
        let hm = now.format("%I:%M").to_string();
        let sec = now.format(":%S").to_string();
        let period = now.format("%p").to_string();
        let date = now.format("%a, %d %b").to_string();
        let time = ctx.input(|i| i.time) as f32;

        // Fades
        let panel_a = ctx.animate_bool_with_time(egui::Id::new("pa"), self.mode == Mode::Panel, 0.2);
        let notif_a = ctx.animate_bool_with_time(egui::Id::new("na"), self.mode == Mode::Notif, 0.2);
        let pf = ((panel_a - 0.45) * 1.9).clamp(0.0, 1.0);
        let nf = ((notif_a - 0.45) * 1.9).clamp(0.0, 1.0);
        let hf = (1.0 - notif_a * 1.5).clamp(0.0, 1.0);
        let ready = self.mode == Mode::Panel && panel_a > 0.9;
        let page = self.page;
        let round = (12.0 + 8.0 * panel_a.max(notif_a)).min(h - FLARE - 1.0);

        // Events collected during drawing
        let mut ev_header = false;
        let mut ev_media: Option<Cmd> = None;
        let mut ev_wifi: Option<bool> = None;
        let mut ev_open: Option<&'static str> = None;
        let mut ev_page: Option<u8> = None;
        let mut ev_app: Option<usize> = None;
        let mut vol = self.vol;
        let mut br = self.br;
        let mut s_vol: Option<Sl> = None;
        let mut s_br: Option<Sl> = None;

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let origin = ui.max_rect().min;
                let (cx, y0) = (origin.x + w / 2.0, origin.y);
                let pl = cx - PW / 2.0;
                let nl = cx - NW / 2.0;

                // ================= interaction (before painting) =================
                let click = if ready { Sense::click() } else { Sense::hover() };

                let header = ui.interact(
                    Rect::from_min_size(origin, vec2(w, H0)),
                    egui::Id::new("header"),
                    Sense::click(),
                );
                if header.clicked() {
                    ev_header = true;
                }

                let c_prev = pos2(cx - 58.0, y0 + 118.0);
                let c_play = pos2(cx, y0 + 118.0);
                let c_next = pos2(cx + 58.0, y0 + 118.0);
                let rect_vol = Rect::from_min_max(pos2(pl + 84.0, y0 + 141.0), pos2(pl + PW - 46.0, y0 + 163.0));
                let rect_br = Rect::from_min_max(pos2(pl + 84.0, y0 + 167.0), pos2(pl + PW - 46.0, y0 + 189.0));
                let pill_y = (y0 + 197.0, y0 + 223.0);
                let rect_wifi = Rect::from_min_max(pos2(pl + 18.0, pill_y.0), pos2(pl + 108.0, pill_y.1));
                let rect_night = Rect::from_min_max(pos2(pl + 115.0, pill_y.0), pos2(pl + 205.0, pill_y.1));
                let rect_focus = Rect::from_min_max(pos2(pl + 212.0, pill_y.0), pos2(pl + 302.0, pill_y.1));
                let rect_apps = Rect::from_min_max(pos2(pl + 18.0, y0 + 232.0), pos2(pl + 302.0, y0 + 254.0));
                let rect_back = Rect::from_center_size(pos2(cx, y0 + 236.0), vec2(120.0, 24.0));

                let mut r_prev = None;
                let mut r_play = None;
                let mut r_next = None;
                let mut r_wifi = None;
                let mut r_night = None;
                let mut r_focus = None;
                let mut r_apps = None;
                let mut r_back = None;
                let mut r_rows: Vec<egui::Response> = vec![];

                if page == 0 {
                    r_prev = Some(ui.interact(Rect::from_center_size(c_prev, vec2(36.0, 36.0)), egui::Id::new("prev"), click));
                    r_play = Some(ui.interact(Rect::from_center_size(c_play, vec2(40.0, 40.0)), egui::Id::new("play"), click));
                    r_next = Some(ui.interact(Rect::from_center_size(c_next, vec2(36.0, 36.0)), egui::Id::new("next"), click));
                    r_wifi = Some(ui.interact(rect_wifi, egui::Id::new("wifi"), click));
                    r_night = Some(ui.interact(rect_night, egui::Id::new("night"), click));
                    r_focus = Some(ui.interact(rect_focus, egui::Id::new("focus"), click));
                    r_apps = Some(ui.interact(rect_apps, egui::Id::new("apps"), click));
                    s_vol = Some(slider_interact(ui, "vol", rect_vol, &mut vol, ready, true));
                    s_br = Some(slider_interact(ui, "br", rect_br, &mut br, ready, sys.has_brightness));
                } else {
                    r_back = Some(ui.interact(rect_back, egui::Id::new("back"), click));
                    for i in 0..self.apps.len().min(6) {
                        let cy = y0 + 72.0 + i as f32 * 24.0;
                        let rr = Rect::from_min_max(pos2(pl + 14.0, cy - 11.0), pos2(pl + PW - 14.0, cy + 11.0));
                        r_rows.push(ui.interact(rr, egui::Id::new(("row", i)), click));
                    }
                }

                if ready {
                    if r_prev.as_ref().map_or(false, |r| r.clicked()) { ev_media = Some(Cmd::Prev); }
                    if r_play.as_ref().map_or(false, |r| r.clicked()) { ev_media = Some(Cmd::Toggle); }
                    if r_next.as_ref().map_or(false, |r| r.clicked()) { ev_media = Some(Cmd::Next); }
                    if r_wifi.as_ref().map_or(false, |r| r.clicked()) { ev_wifi = Some(!sys.wifi.unwrap_or(false)); }
                    if r_night.as_ref().map_or(false, |r| r.clicked()) { ev_open = Some("ms-settings:nightlight"); }
                    if r_focus.as_ref().map_or(false, |r| r.clicked()) { ev_open = Some("ms-settings:quiethours"); }
                    if r_apps.as_ref().map_or(false, |r| r.clicked()) { ev_page = Some(1); }
                    if r_back.as_ref().map_or(false, |r| r.clicked()) { ev_page = Some(0); }
                    for (i, r) in r_rows.iter().enumerate() {
                        if r.clicked() { ev_app = Some(i); }
                    }
                }

                // ================= painting =================
                let painter = ui.painter().clone();

                // ---------- Body ----------
                let top_c = (36u8, 36u8, 42u8, 225u8);
                let bot_c = (6u8, 6u8, 8u8, 242u8);
                let n = 80;
                let mut mesh = egui::Mesh::default();
                for i in 0..=n {
                    let f = i as f32 / n as f32;
                    let y = h * f;
                    let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f) as u8;
                    let c = Color32::from_rgba_unmultiplied(
                        lerp(top_c.0, bot_c.0),
                        lerp(top_c.1, bot_c.1),
                        lerp(top_c.2, bot_c.2),
                        lerp(top_c.3, bot_c.3),
                    );
                    let xl = edge(y, h, round);
                    mesh.colored_vertex(origin + vec2(xl, y), c);
                    mesh.colored_vertex(origin + vec2(w - xl, y), c);
                }
                for i in 0..n as u32 {
                    let a = i * 2;
                    mesh.add_triangle(a, a + 1, a + 2);
                    mesh.add_triangle(a + 1, a + 3, a + 2);
                }
                painter.add(egui::Shape::mesh(mesh));

                // ---------- Header: dot, date, time ----------
                if hf > 0.0 {
                    let cy = y0 + H0 / 2.0 - 1.0;
                    let pad = FLARE + 14.0;
                    let pulse = 0.5 + 0.5 * (time * 2.5).sin();
                    let dot = pos2(origin.x + pad, cy);
                    painter.circle_filled(
                        dot,
                        5.0,
                        Color32::from_rgb(52, 211, 153).gamma_multiply(0.24 * pulse * hf),
                    );
                    painter.circle_filled(dot, 2.5, Color32::from_rgb(70, 230, 170).gamma_multiply(hf));

                    painter.text(
                        pos2(dot.x + 11.0, cy),
                        Align2::LEFT_CENTER,
                        date,
                        FontId::proportional(11.0),
                        Color32::WHITE.gamma_multiply(0.63 * hf),
                    );

                    let mut x = origin.x + w - pad;
                    let r1 = painter.text(
                        pos2(x, cy + 1.0),
                        Align2::RIGHT_CENTER,
                        &period,
                        FontId::proportional(8.0),
                        Color32::WHITE.gamma_multiply(0.43 * hf),
                    );
                    x = r1.left() - 3.0;
                    let r2 = painter.text(
                        pos2(x, cy + 0.5),
                        Align2::RIGHT_CENTER,
                        &sec,
                        FontId::monospace(10.0),
                        Color32::WHITE.gamma_multiply(0.5 * hf),
                    );
                    x = r2.left();
                    painter.text(
                        pos2(x, cy),
                        Align2::RIGHT_CENTER,
                        &hm,
                        FontId::monospace(13.0),
                        Color32::WHITE.gamma_multiply(hf),
                    );
                }

                // ---------- Control panel ----------
                if pf > 0.0 {
                    let white = |a: f32| Color32::WHITE.gamma_multiply(a * pf);
                    painter.line_segment(
                        [pos2(pl + 24.0, y0 + 34.0), pos2(pl + PW - 24.0, y0 + 34.0)],
                        Stroke::new(1.0_f32, white(0.10)),
                    );

                    if page == 0 {
                        // Cover art
                        let art = Rect::from_min_size(pos2(pl + 18.0, y0 + 44.0), vec2(52.0, 52.0));
                        if let Some(tex) = &self.tex {
                            egui::Image::new(egui::load::SizedTexture::new(tex.id(), vec2(52.0, 52.0)))
                                .rounding(9.0)
                                .tint(Color32::WHITE.gamma_multiply(pf))
                                .paint_at(ui, art);
                        } else {
                            painter.rect_filled(art, 9.0, white(0.10));
                            painter.text(art.center(), Align2::CENTER_CENTER, "♪", FontId::proportional(20.0), white(0.4));
                        }

                        // Title + artist
                        let (title, artist) = if media.active && !media.title.is_empty() {
                            (trunc(&media.title, 27), trunc(&media.artist, 32))
                        } else {
                            ("Nothing playing".to_string(), String::new())
                        };
                        painter.text(pos2(pl + 82.0, y0 + 60.0), Align2::LEFT_CENTER, title, FontId::proportional(13.0), white(1.0));
                        painter.text(pos2(pl + 82.0, y0 + 79.0), Align2::LEFT_CENTER, artist, FontId::proportional(11.0), white(0.55));

                        // Prev / Next
                        for (c, r, left) in [(c_prev, &r_prev, true), (c_next, &r_next, false)] {
                            if r.as_ref().map_or(false, |r| r.hovered()) && ready {
                                painter.circle_filled(c, 15.0, white(0.12));
                            }
                            let col = white(0.9);
                            if left {
                                tri(&painter, c + vec2(2.0, 0.0), 6.0, -1.0, col);
                                bar(&painter, c + vec2(-7.0, 0.0), 2.0, 12.0, col);
                            } else {
                                tri(&painter, c - vec2(2.0, 0.0), 6.0, 1.0, col);
                                bar(&painter, c + vec2(7.0, 0.0), 2.0, 12.0, col);
                            }
                        }

                        // Play / Pause
                        let disc = if r_play.as_ref().map_or(false, |r| r.hovered()) && ready { 1.0 } else { 0.92 };
                        painter.circle_filled(c_play, 16.0, white(disc));
                        let dark = Color32::from_rgb(10, 10, 14).gamma_multiply(pf);
                        if media.playing {
                            bar(&painter, c_play + vec2(-3.5, 0.0), 3.5, 13.0, dark);
                            bar(&painter, c_play + vec2(3.5, 0.0), 3.5, 13.0, dark);
                        } else {
                            tri(&painter, c_play + vec2(1.0, 0.0), 7.5, 1.0, dark);
                        }

                        // Sliders
                        painter.text(pos2(pl + 18.0, rect_vol.center().y), Align2::LEFT_CENTER, "Volume", FontId::proportional(11.0), white(0.7));
                        slider_paint(&painter, rect_vol, vol, pf, true);
                        painter.text(pos2(pl + PW - 18.0, rect_vol.center().y), Align2::RIGHT_CENTER, format!("{}", (vol * 100.0).round() as i32), FontId::proportional(10.0), white(0.5));

                        painter.text(pos2(pl + 18.0, rect_br.center().y), Align2::LEFT_CENTER, "Brightness", FontId::proportional(11.0), white(0.7));
                        slider_paint(&painter, rect_br, br, pf, sys.has_brightness);
                        let btxt = if sys.has_brightness { format!("{}", (br * 100.0).round() as i32) } else { "n/a".to_string() };
                        painter.text(pos2(pl + PW - 18.0, rect_br.center().y), Align2::RIGHT_CENTER, btxt, FontId::proportional(10.0), white(0.5));

                        // Toggles
                        let wl = match sys.wifi {
                            Some(true) => "Wi-Fi On",
                            Some(false) => "Wi-Fi Off",
                            None => "Wi-Fi n/a",
                        };
                        pill(&painter, rect_wifi, wl, sys.wifi == Some(true), r_wifi.as_ref().map_or(false, |r| r.hovered()) && ready, pf);
                        pill(&painter, rect_night, "Night light", false, r_night.as_ref().map_or(false, |r| r.hovered()) && ready, pf);
                        pill(&painter, rect_focus, "Focus", false, r_focus.as_ref().map_or(false, |r| r.hovered()) && ready, pf);
                        pill(&painter, rect_apps, "Notification apps", false, r_apps.as_ref().map_or(false, |r| r.hovered()) && ready, pf);
                    } else {
                        // ---------- Notification apps page ----------
                        painter.text(pos2(cx, y0 + 48.0), Align2::CENTER_CENTER, "Notification apps", FontId::proportional(12.0), white(0.75));
                        if self.apps.is_empty() {
                            painter.text(pos2(cx, y0 + 120.0), Align2::CENTER_CENTER, "No notifications seen yet", FontId::proportional(11.0), white(0.45));
                        }
                        for (i, (id, on)) in self.apps.iter().take(6).enumerate() {
                            let cy = y0 + 72.0 + i as f32 * 24.0;
                            if r_rows.get(i).map_or(false, |r| r.hovered()) && ready {
                                painter.rect_filled(
                                    Rect::from_min_max(pos2(pl + 14.0, cy - 11.0), pos2(pl + PW - 14.0, cy + 11.0)),
                                    8.0,
                                    white(0.07),
                                );
                            }
                            painter.text(pos2(pl + 22.0, cy), Align2::LEFT_CENTER, trunc(&pretty(id), 30), FontId::proportional(12.0), white(if *on { 0.9 } else { 0.4 }));
                            let tr = Rect::from_center_size(pos2(pl + PW - 38.0, cy), vec2(34.0, 18.0));
                            let bg = if *on { Color32::from_rgb(52, 211, 153).gamma_multiply(0.8 * pf) } else { white(0.18) };
                            painter.rect_filled(tr, 9.0, bg);
                            let kx = if *on { tr.right() - 9.0 } else { tr.left() + 9.0 };
                            painter.circle_filled(pos2(kx, cy), 7.0, white(1.0));
                        }
                        pill(&painter, rect_back, "Back", false, r_back.as_ref().map_or(false, |r| r.hovered()) && ready, pf);
                    }
                }

                // ---------- Notification banner ----------
                if nf > 0.0 {
                    if let Some(nt) = &self.cur {
                        let white = |a: f32| Color32::WHITE.gamma_multiply(a * nf);
                        let name = pretty(&nt.app);
                        let palette = [
                            Color32::from_rgb(37, 211, 102),
                            Color32::from_rgb(10, 132, 255),
                            Color32::from_rgb(255, 159, 10),
                            Color32::from_rgb(191, 90, 242),
                            Color32::from_rgb(255, 69, 58),
                            Color32::from_rgb(50, 173, 230),
                        ];
                        let hsum: usize = name.bytes().map(|b| b as usize).sum();
                        let col = palette[hsum % palette.len()];
                        let icon = Rect::from_min_size(pos2(nl + 16.0, y0 + 17.0), vec2(36.0, 36.0));
                        painter.rect_filled(icon, 9.0, col.gamma_multiply(nf));
                        let initial: String = name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
                        painter.text(icon.center(), Align2::CENTER_CENTER, initial, FontId::proportional(17.0), white(1.0));

                        painter.text(pos2(nl + 64.0, y0 + 15.0), Align2::LEFT_CENTER, name.to_uppercase(), FontId::proportional(9.0), white(0.5));
                        painter.text(pos2(nl + 64.0, y0 + 33.0), Align2::LEFT_CENTER, trunc(&nt.title, 34), FontId::proportional(13.0), white(1.0));
                        painter.text(pos2(nl + 64.0, y0 + 51.0), Align2::LEFT_CENTER, trunc(&nt.body, 44), FontId::proportional(11.0), white(0.65));
                    }
                }
            });

        // ---------- Apply events ----------
        if ev_header {
            match self.mode {
                Mode::Compact => self.set_mode(Mode::Panel),
                Mode::Panel => self.set_mode(Mode::Compact),
                Mode::Notif => self.until = now_i, // dismiss
            }
        }
        if let Some(c) = ev_media {
            let _ = self.mtx.send(c);
        }
        if let Some(b) = ev_wifi {
            self.sys.lock().unwrap().wifi = Some(b);
            let _ = self.stx.send(SysCmd::Wifi(b));
        }
        if let Some(u) = ev_open {
            open(u);
        }
        if let Some(p) = ev_page {
            self.page = p;
        }
        if let Some(i) = ev_app {
            if let Some(e) = self.apps.get_mut(i) {
                e.1 = !e.1;
                save_blocked(&self.apps);
            }
        }
        if let Some(s) = s_vol {
            self.drag_vol = s.dragging;
            if s.changed || s.stopped {
                self.vol = vol;
                self.vol_hold = now_i + Duration::from_millis(1500);
                if s.stopped || self.vol_sent.elapsed() > Duration::from_millis(90) {
                    self.vol_sent = now_i;
                    let _ = self.stx.send(SysCmd::Volume(vol));
                }
            }
        }
        if let Some(s) = s_br {
            self.drag_br = s.dragging;
            if s.changed || s.stopped {
                self.br = br;
                self.br_hold = now_i + Duration::from_millis(2500);
                if s.stopped || self.br_sent.elapsed() > Duration::from_millis(300) {
                    self.br_sent = now_i;
                    let _ = self.stx.send(SysCmd::Brightness(br));
                }
            }
        }

        // Repaint rate: smooth while animating or open, slow when idle
        let next = if animating {
            16
        } else if self.mode != Mode::Compact {
            33
        } else {
            100
        };
        ctx.request_repaint_after(Duration::from_millis(next));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

fn main() -> eframe::Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_title("Dynamic Island")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_resizable(false)
        .with_taskbar(false)
        .with_min_inner_size([W0, H0])
        .with_inner_size([W0, H0])
        .with_position([800.0, 0.0]);

    eframe::run_native(
        "Dynamic Island",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|cc| {
            // Two small system fonts only
            let mut fonts = egui::FontDefinitions::empty();
            for (name, path, fam) in [
                ("ui", "C:\\Windows\\Fonts\\segoeui.ttf", egui::FontFamily::Proportional),
                ("mono", "C:\\Windows\\Fonts\\consola.ttf", egui::FontFamily::Monospace),
            ] {
                if let Ok(data) = std::fs::read(path) {
                    fonts.font_data.insert(name.into(), egui::FontData::from_owned(data));
                    fonts.families.entry(fam).or_default().push(name.into());
                }
            }
            cc.egui_ctx.set_fonts(fonts);

            // Background threads
            let media = Arc::new(Mutex::new(Media::default()));
            let (mtx, mrx) = channel::<Cmd>();
            {
                let m = media.clone();
                std::thread::spawn(move || media_thread(m, mrx));
            }

            let sys = Arc::new(Mutex::new(Sys::default()));
            let (stx, srx) = channel::<SysCmd>();
            {
                let s = sys.clone();
                std::thread::spawn(move || sys_thread(s, srx));
            }

            let (ntx, nrx) = channel::<NMsg>();
            std::thread::spawn(move || notif_thread(ntx));

            // Tray
            let toggle = MenuItem::new("Show / Hide", true, None);
            let quit = MenuItem::new("Quit", true, None);
            let menu = Menu::new();
            menu.append_items(&[&toggle, &quit]).unwrap();
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("Dynamic Island")
                .with_icon(make_icon())
                .build()
                .unwrap();

            let ctx = cc.egui_ctx.clone();
            let toggle_id = toggle.id().clone();
            let quit_id = quit.id().clone();
            MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                if ev.id == quit_id {
                    std::process::exit(0);
                } else if ev.id == toggle_id {
                    let v = !VISIBLE.load(Ordering::Relaxed);
                    VISIBLE.store(v, Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
                    ctx.request_repaint();
                }
            }));

            let now = Instant::now();
            Ok(Box::new(DynamicIsland {
                positioned: false,
                monitor_w: 0.0,
                mode: Mode::Compact,
                page: 0,
                cw: W0,
                ch: H0,
                size: (W0, H0),
                interactive: true, // forces the first passthrough update
                left_at: None,
                last_trim: now,
                media,
                sys,
                mtx,
                stx,
                nrx,
                tex: None,
                thumb_arc: None,
                vol: 0.5,
                br: 0.5,
                drag_vol: false,
                drag_br: false,
                vol_hold: now,
                br_hold: now,
                vol_sent: now,
                br_sent: now,
                apps: load_blocked(),
                queue: VecDeque::new(),
                cur: None,
                until: now,
                gap_until: now,
                _tray: tray,
            }))
        }),
    )
}