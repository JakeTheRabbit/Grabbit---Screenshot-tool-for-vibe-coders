// The picker: one borderless, top-most window per monitor showing that monitor's frozen frame. The page handles
// dragging, window snapping, the loupe and the action bar, then reports what was picked and which action to run.

use crate::{actions, capture, state};
use serde::{Deserialize, Serialize};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering::SeqCst}, Mutex};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub enum Mode { Pick, Screen, Record }

#[derive(Serialize)]
pub struct PickerInfo {
    /// Which capture this is; the page says it back, so an answer that comes too late isn't taken for the next one's.
    capture: u64,
    frame: usize,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    mode: Mode,
    windows: Vec<capture::WinInfo>,
    last_rect: Option<(i32, i32, u32, u32)>,
    os: &'static str,
}

#[derive(Deserialize, Debug)]
pub struct Picked {
    pub action: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub windows: Vec<u32>,
    /// Social-media preset: the output is resized to exactly this many pixels.
    #[serde(default)]
    pub size: Option<(u32, u32)>,
    /// Earlier areas of a multi-area capture (physical rects), combined with this one using `layout`.
    #[serde(default)]
    pub extra: Vec<(i32, i32, u32, u32)>,
    #[serde(default)]
    pub layout: Option<String>,
}

static MODE: Mutex<Mode> = Mutex::new(Mode::Pick);

fn pickers(app: &AppHandle) -> Vec<tauri::WebviewWindow> {
    app.webview_windows().into_iter().filter(|(l, _)| l.starts_with("picker-")).map(|(_, w)| w).collect()
}

/// Pickers are hidden, not destroyed: the next capture reuses the warm windows and opens at once. Hidden, they tell
/// WebView2 to use little memory, and Grabbit hands back its own idle memory a few seconds later. With Settings →
/// General → "Instant capture" off they're closed for good a minute after the last capture instead. (Shrinking them
/// while hidden saved nothing and made every capture slower, so they keep their size.)
///
/// Ends capture `id` and hands over what it held; None (and nothing happens) when it's over already.
fn close(app: &AppHandle, id: u64) -> Option<Shot> {
    let shot = { let _l = LIFE.lock().unwrap(); retire(app, id)? };
    let gen = id + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        if GEN.load(SeqCst) != gen || OPEN.load(SeqCst) { return; }
        trim_memory();
        std::thread::sleep(std::time::Duration::from_secs(57));
        if state(&app).settings.lock().unwrap().instant_capture { return; }
        if reserve(|| GEN.load(SeqCst) == gen && !OPEN.load(SeqCst)) { drop_pickers(&app); STARTING.store(false, SeqCst); }
    });
    Some(shot)
}

/// What a capture holds. It goes to the action that ends the capture, so the next one can't change or take it.
pub struct Shot {
    pub frames: Vec<capture::Frame>,
    pub windows: Vec<capture::WinInfo>,
    mode: Mode,
}

/// With LIFE held: takes what the picker on top holds.
fn take(app: &AppHandle) -> Shot {
    let st = state(app);
    let frames = std::mem::take(&mut *st.frames.lock().unwrap());
    let windows = st.windows.lock().unwrap().clone();
    Shot { frames, windows, mode: *MODE.lock().unwrap() }
}

/// With LIFE held (so this can't hide what a new capture has just shown): ends capture `id`, and a second picker over
/// it. None of it waits for the main thread.
fn retire(app: &AppHandle, id: u64) -> Option<Shot> {
    GEN.compare_exchange(id, id + 1, SeqCst, SeqCst).ok()?;
    OPEN.store(false, SeqCst);
    #[cfg(windows)]
    crate::shutter::end(id);
    #[cfg(windows)]
    { PAGES.lock().unwrap().pending = None; }
    if OVER.load(SeqCst) { OVER_ID.fetch_add(1, SeqCst); tuck(overs(app)); uncover_first(app); }
    tuck(pickers(app));
    Some(take(app))
}

fn tuck(windows: Vec<tauri::WebviewWindow>) {
    for w in windows { let _ = w.hide(); awake(&w, false); let _ = w.emit_to(w.label(), "reset", ()); }
}

/// Instant capture at start-up: the hidden pickers and the GPU capture are made ready, then idle memory is handed back.
pub fn prepare(app: &AppHandle) {
    warm(app);
    for w in pickers(app) { awake(&w, false); }
    let shutter = state(app).settings.lock().unwrap().fast_picker;
    capture::prepare(shutter);
    std::thread::sleep(std::time::Duration::from_secs(5));
    if !OPEN.load(SeqCst) { trim_memory(); }
}

/// Lets Windows take back the memory Grabbit isn't using between captures (mostly the graphics driver's, ~100 MB);
/// it comes back in a few milliseconds when it's needed.
fn trim_memory() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Every start and close bumps this: it numbers the captures, and whatever is left of an earlier one can tell it's
/// over.
static GEN: AtomicU64 = AtomicU64::new(0);
/// Held while a capture starts, publishes what it has, or ends, so each of those happens wholly before or after the
/// others. Never held across anything that waits for the main thread: that may be waiting for this.
static LIFE: Mutex<()> = Mutex::new(());
/// A page didn't answer: the next capture starts with new windows.
#[cfg(windows)]
static REBUILD: AtomicBool = AtomicBool::new(false);
/// Picker windows get fresh labels each time they're made: a destroyed window's label stays taken until the event loop
/// has run, so reusing it would fail.
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Pages that have loaded (they can hear "open"), and the frame each newer window should open with once it has.
static READY: Mutex<(Vec<String>, Vec<(String, usize)>)> = Mutex::new((Vec::new(), Vec::new()));
/// Set when a picker page reports it has drawn its frame (picker_shown).
static SHOWN: AtomicBool = AtomicBool::new(false);
/// How many pages of the first picker have.
static DRAWN: AtomicU64 = AtomicU64::new(0);
/// Rebuilds since a picker last showed: one is tried, then the capture gives up with a message.
static REPAIRS: AtomicU64 = AtomicU64::new(0);
/// When the current capture started, for the "picker shown after …" log line.
static STARTED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn drop_pickers(app: &AppHandle) {
    for w in pickers(app).into_iter().chain(overs(app)) { let _ = w.destroy(); }
    #[cfg(windows)]
    { crate::shutter::hide_all(); crate::shutter::release(); }
    capture::release();
    EPOCH.fetch_add(1, SeqCst);
    *READY.lock().unwrap() = (Vec::new(), Vec::new());
}

/// A new picker page asks once it listens: was a capture waiting for it? (A window built for a capture loads after
/// the capture has started, so it would miss the "open" event.)
#[tauri::command]
pub fn picker_pending(window: tauri::WebviewWindow) -> Option<usize> {
    let mut r = READY.lock().unwrap();
    let label = window.label().to_string();
    if !r.0.contains(&label) { r.0.push(label.clone()); }
    let i = r.1.iter().position(|(l, _)| *l == label)?;
    Some(r.1.remove(i).1)
}

static OPEN: AtomicBool = AtomicBool::new(false);

/// Cover exactly one monitor. Moving a window onto a monitor with a different scale makes Windows resize it after
/// the move, so the size is re-applied until it sticks.
pub fn cover(w: &tauri::WebviewWindow, m: &tauri::Monitor) {
    let (pos, size) = (*m.position(), *m.size());
    let fits = || w.outer_size().map(|s| s == size).unwrap_or(false) && w.outer_position().map(|p| p == pos).unwrap_or(false);
    // Already in place (every capture after the first): nothing to wait for.
    if fits() { return; }
    let _ = w.set_position(PhysicalPosition::new(pos.x, pos.y));
    for _ in 0..5 {
        let _ = w.set_size(PhysicalSize::new(size.width, size.height));
        let _ = w.set_position(PhysicalPosition::new(pos.x, pos.y));
        std::thread::sleep(std::time::Duration::from_millis(15));
        if fits() { return; }
    }
    log::warn!("picker window didn't fit monitor at {pos:?}: {:?}", w.outer_size());
}

/// One hidden picker window per monitor: made when a capture starts (or at startup when kept ready), and again
/// whenever the monitors change.
pub fn warm(app: &AppHandle) { warm_for(app, || true) }

/// The same for a capture; `wanted` says whether that's still open.
fn warm_for(app: &AppHandle, wanted: impl Fn() -> bool) {
    let monitors = app.available_monitors().unwrap_or_default();
    if !wanted() { return; }
    drop_misfits(app, monitors.len());
    let e = EPOCH.load(SeqCst);
    // All screens at once: each window's page loads while the others are being made.
    std::thread::scope(|sc| for (i, m) in monitors.iter().enumerate() {
        sc.spawn(move || {
            let label = format!("picker-{e}-{i}");
            let w = match app.get_webview_window(&label) {
                Some(w) => w,
                None => {
                    let Ok(w) = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("picker.html".into()))
                        .decorations(false).resizable(false).skip_taskbar(true).always_on_top(true).shadow(false)
                        .visible(false).focused(false).build() else { return };
                    #[cfg(target_os = "macos")]
                    let _ = w.set_visible_on_all_workspaces(true);
                    w
                }
            };
            cover(&w, m);
        });
    });
}

/// The monitors changed: windows made for the old ones go.
fn drop_misfits(app: &AppHandle, monitors: usize) {
    let n = pickers(app).len();
    if n != 0 && n != monitors { drop_pickers(app); }
}

static STARTING: AtomicBool = AtomicBool::new(false);

/// Keeps captures from starting, so the windows can be thrown away without taking a new capture's with them; the caller
/// clears STARTING after. False when one is starting already, or `ok` says it's no longer wanted.
fn reserve(ok: impl Fn() -> bool) -> bool {
    let _l = LIFE.lock().unwrap();
    if STARTING.load(SeqCst) || !ok() { return false; }
    STARTING.store(true, SeqCst);
    RUN.fetch_add(1, SeqCst);
    true
}

/// Callable from anywhere: the work runs on its own thread, because building WebView2 windows from the main thread
/// (tray, shortcut and single-instance callbacks) deadlocks on Windows.
pub fn start(app: &AppHandle, mode: Mode) { press(app, mode); }

/// The same, and numbers the start, for `held` and `set_mode`.
pub fn press(app: &AppHandle, mode: Mode) -> u64 {
    let run = {
        let _l = LIFE.lock().unwrap();
        if STARTING.swap(true, SeqCst) { return RUN.load(SeqCst); }
        RUN.fetch_add(1, SeqCst) + 1
    };
    let a = app.clone();
    std::thread::spawn(move || {
        start_now(&a, mode, run);
        // (After the 8 s below this may be a newer capture's.)
        let _l = LIFE.lock().unwrap();
        if RUN.load(SeqCst) == run { STARTING.store(false, SeqCst); }
    });
    // A capture that never comes back used to leave every later press doing nothing, with nothing in the log.
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(8));
        let layer = {
            let _l = LIFE.lock().unwrap();
            if !STARTING.load(SeqCst) || RUN.load(SeqCst) != run { return; }
            STARTING.store(false, SeqCst);
            // Should it come back after all, it finds it's over.
            RUN.fetch_add(1, SeqCst);
            if OVER.load(SeqCst) { tuck(overs(&app)); Some(OVER_ID.fetch_add(1, SeqCst) + 1) } else { retire(&app, GEN.load(SeqCst)); None }
        };
        let at = *capture::STAGE.lock().unwrap();
        log::error!("capture stuck for 8 s while {at}");
        // The second picker didn't open: back to the first.
        if let Some(id) = layer { restore(&app, id); }
        actions::notify(&app, &format!("Couldn't capture the screen: stuck while {at}."));
    });
    run
}

static RUN: AtomicU64 = AtomicU64::new(0);

fn start_now(app: &AppHandle, mode: Mode, run: u64) {
    if crate::record::is_recording(app) { crate::record::stop(app, true); return; }
    if OPEN.load(SeqCst) { return start_over(app, mode, run); }
    let me = {
        let _l = LIFE.lock().unwrap();
        if RUN.load(SeqCst) != run { return; }
        // Set first: holding the key can switch it to Record while the screens are still being grabbed.
        *MODE.lock().unwrap() = mode;
        *NEXT.lock().unwrap() = None;
        GEN.fetch_add(1, SeqCst) + 1
    };
    let over = || GEN.load(SeqCst) != me;
    let started = std::time::Instant::now();
    *STARTED.lock().unwrap() = Some(started);
    // The picker windows are made (when they aren't there yet) while the screens are being captured.
    let monitors = app.available_monitors().map(|m| m.len()).unwrap_or(0);
    // (That can take long; the windows may be a newer capture's by now.)
    if over() { return; }
    // Not left to `warm`: it takes the shutter's windows down too, which by then belong to this capture.
    if mode != Mode::Screen {
        #[cfg(windows)]
        if REBUILD.swap(false, SeqCst) { drop_pickers(app); }
        drop_misfits(app, monitors);
    }
    let builder = (mode != Mode::Screen && pickers(app).len() != monitors)
        .then(|| { let a = app.clone(); std::thread::spawn(move || warm_for(&a, || GEN.load(SeqCst) == me)) });
    let t0 = std::time::Instant::now();
    // The shutter shows each screen the moment it's captured; the pages get ready behind it.
    #[cfg(windows)]
    let shutter = (mode != Mode::Screen && std::env::var_os("GRABBIT_DEMO_FRAME").is_none() && state(app).settings.lock().unwrap().fast_picker && crate::shutter::available())
        .then_some(me);
    #[cfg(windows)]
    if shutter.is_some() {
        let _l = LIFE.lock().unwrap();
        if over() { return; }
        *PAGES.lock().unwrap() = Pages { capture: me, ..Default::default() };
        // (The key may have been held long enough by now to make it a recording.)
        let record = *MODE.lock().unwrap() == Mode::Record;
        crate::shutter::begin(me, record, started);
    }
    #[cfg(not(windows))]
    let shutter: Option<u64> = None;
    // The window list (for snapping) is read while the screens are grabbed.
    let windows = (mode != Mode::Screen).then(|| std::thread::spawn(move || {
        let w = capture::windows();
        #[cfg(windows)]
        if let Some(s) = shutter { crate::shutter::windows(s, w.clone()); }
        w
    }));
    let frames = match capture::freeze_shown(shutter) {
        Ok(f) => f,
        Err(e) => {
            #[cfg(windows)]
            crate::shutter::end(me);
            if over() { return; }
            return actions::notify(app, &format!("Couldn't capture the screen: {e:#}"));
        }
    };
    #[cfg(windows)]
    if shutter.is_some() && crate::shutter::cancelled() { return; }
    let t1 = t0.elapsed();
    capture::stage("listing windows");
    if let Some(w) = windows {
        let w = w.join().unwrap_or_else(|_| {
            // A click in the shutter waits for the list.
            #[cfg(windows)]
            if let Some(s) = shutter { crate::shutter::windows(s, vec![]); }
            vec![]
        });
        let _l = LIFE.lock().unwrap();
        if over() { return; }
        *state(app).windows.lock().unwrap() = w;
    }
    log::info!("picker: frames {t1:?}, windows {:?}", t0.elapsed() - t1);
    if mode == Mode::Screen {
        if !over() { let windows = state(app).windows.lock().unwrap().clone(); whole_screen(app, Shot { frames, windows, mode }); }
        return;
    }
    {
        let _l = LIFE.lock().unwrap();
        if over() { return; }
        *state(app).frames.lock().unwrap() = frames;
    }

    capture::stage("making the capture windows");
    if let Some(b) = builder { let _ = b.join(); }
    let monitors = app.available_monitors().unwrap_or_default();
    if pickers(app).len() != monitors.len() { warm_for(app, || !over()); }
    let origins: Vec<(i32, i32)> = state(app).frames.lock().unwrap().iter().map(|f| (f.x, f.y)).collect();
    {
        let _l = LIFE.lock().unwrap();
        if over() { return; }
        OPEN.store(true, SeqCst);
        SHOWN.store(false, SeqCst);
        DRAWN.store(0, SeqCst);
    }
    let e = EPOCH.load(SeqCst);
    for (i, m) in monitors.iter().enumerate() {
        let pos = m.position();
        let frame = origins.iter().position(|&(x, y)| x == pos.x && y == pos.y).unwrap_or(i.min(origins.len().saturating_sub(1)));
        if let Some(w) = app.get_webview_window(&format!("picker-{e}-{i}")) {
            cover(&w, m);
            let _l = LIFE.lock().unwrap();
            if over() { return; }
            #[cfg(windows)]
            PAGES.lock().unwrap().at.insert(w.label().to_string(), (pos.x, pos.y));
            let mut r = READY.lock().unwrap();
            if r.0.iter().any(|l| l == w.label()) { send_frame(app, &w, frame); }
            else { r.1.retain(|(l, _)| l != w.label()); r.1.push((w.label().to_string(), frame)); }
        }
    }
    // Esc in the shutter while the pages were being opened.
    #[cfg(windows)]
    if shutter.is_some() && crate::shutter::cancelled() { close(app, me); return; }
    if over() { return; }
    // macOS suspends pages in hidden windows, so the page may never get to say it's drawn: show the windows anyway.
    #[cfg(target_os = "macos")]
    {
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _l = LIFE.lock().unwrap();
            if GEN.load(SeqCst) == me && OPEN.load(SeqCst) && !SHOWN.load(SeqCst) {
                log::info!("picker page hasn't drawn yet; showing its windows");
                activate(&app);
                for w in pickers(&app) { let _ = w.show(); }
            }
        });
    }
    // Self-repair: a picker page that crashed or hung never shows. Throw the windows away and start once more.
    // (Only for this capture: a later one may be opening by then.)
    let (app, mode, gen) = (app.clone(), mode, me);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(6));
        let unshown = || GEN.load(SeqCst) == gen && OPEN.load(SeqCst) && !SHOWN.load(SeqCst);
        while unshown() {
            // (The key pressed again meanwhile: that comes to nothing without a first picker, so wait for it.)
            if !reserve(unshown) { std::thread::sleep(std::time::Duration::from_millis(100)); continue; }
            log::warn!("picker didn't show in 6 s; rebuilding the picker windows");
            close(&app, gen);
            drop_pickers(&app);
            STARTING.store(false, SeqCst);
            if REPAIRS.fetch_add(1, SeqCst) == 0 { start(&app, mode); }
            else { REPAIRS.store(0, SeqCst); actions::notify(&app, "The capture screen didn't open. Try again; if it keeps happening, restart Grabbit."); }
        }
    });
}

/// Hands a loaded picker page its frame. On Windows the pixels go into memory shared with the page, together with
/// the picker details: no copying through the page's network stack, which took 0.2–0.5 s for a 4K screen.
fn send_frame(app: &AppHandle, w: &tauri::WebviewWindow, frame: usize) {
    #[cfg(windows)]
    {
        let (app2, label) = (app.clone(), w.label().to_string());
        let Some(info) = info(app, w, frame).and_then(|i| serde_json::to_string(&i).ok()) else { return };
        let sent = w.with_webview(move |pv| unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::*;
            use windows_core::Interface;
            let res = (|| -> windows_core::Result<()> {
                set_awake(&pv, true);
                let wv = pv.controller().CoreWebView2()?;
                let frames = state(&app2).frames.lock().unwrap();
                let Some(f) = frames.get(frame) else { return Ok(()) };
                let raw = f.image.as_raw();
                let buf = pv.environment().cast::<ICoreWebView2Environment12>()?.CreateSharedBuffer(raw.len() as u64)?;
                let mut p = std::ptr::null_mut();
                buf.Buffer(&mut p)?;
                std::ptr::copy_nonoverlapping(raw.as_ptr(), p, raw.len());
                drop(frames);
                wv.cast::<ICoreWebView2_17>()?.PostSharedBufferToScript(&buf, COREWEBVIEW2_SHARED_BUFFER_ACCESS_READ_WRITE, &windows_core::HSTRING::from(info))
            })();
            if let Err(e) = res { log::warn!("shared frame failed ({e}); sending it the slow way"); let _ = app2.emit_to(&label, "open", frame); }
        });
        if sent.is_ok() { return; }
    }
    awake(w, true);
    let _ = w.emit_to(w.label(), "open", frame);
}

/// A hidden picker tells WebView2 it's not on screen and may use little memory, so its processes give most of their
/// memory back while the page stays loaded; it's woken when the next frame arrives. (Hiding the window alone doesn't
/// do this: four hidden pickers held ~500 MB.)
fn awake(w: &tauri::WebviewWindow, on: bool) {
    #[cfg(windows)]
    let _ = w.with_webview(move |pv| set_awake(&pv, on));
    #[cfg(not(windows))]
    let _ = (w, on);
}

#[cfg(windows)]
fn set_awake(pv: &tauri::webview::PlatformWebview, on: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use windows_core::Interface;
    unsafe {
        let c = pv.controller();
        let _ = c.SetIsVisible(on);
        if let Ok(wv) = c.CoreWebView2().and_then(|w| w.cast::<ICoreWebView2_19>()) {
            let _ = wv.SetMemoryUsageTargetLevel(if on { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW });
        }
    }
}

/// Whether start `run` is still the last one.
pub fn held(run: u64) -> bool { RUN.load(SeqCst) == run }

/// The capture key held long enough: the picker that opened on the press becomes the recording picker. (It may still
/// be getting ready; it then opens in this mode.) Not when another capture was started since.
pub fn set_mode(app: &AppHandle, mode: Mode, run: u64) {
    let _l = LIFE.lock().unwrap();
    if !held(run) { return; }
    if let Some(m) = NEXT.lock().unwrap().as_mut() { *m = mode; return; }
    *MODE.lock().unwrap() = mode;
    #[cfg(windows)]
    crate::shutter::record(mode == Mode::Record);
    let _ = app.emit(&event("picker-mode"), mode);
}

/// How far the capture key's hold has come (0–1), or -1 when it was let go in time.
pub fn hold(app: &AppHandle, f: f64) {
    // (Not in the first picker, when the key is about a second one that isn't there yet.)
    if NEXT.lock().unwrap().is_some() { return; }
    #[cfg(windows)]
    if !OVER.load(SeqCst) { crate::shutter::hold(f); }
    let _ = app.emit(&event("hold"), f);
}

// ---- the shutter hands over to the pages (Windows) ----

/// Which pages have drawn the current capture, and what the shutter left for one of them to carry on with.
#[cfg(windows)]
#[derive(Default)]
struct Pages {
    capture: u64,
    at: std::collections::HashMap<String, (i32, i32)>,
    drawn: std::collections::HashSet<String>,
    pending: Option<((i32, i32), crate::shutter_model::Handoff)>,
    /// The page the handover went to; keys typed since then follow it.
    given: Option<String>,
    taken: bool,
}
#[cfg(windows)]
static PAGES: std::sync::LazyLock<Mutex<Pages>> = std::sync::LazyLock::new(Default::default);

#[cfg(windows)]
impl Pages {
    fn page_at(&self, at: (i32, i32)) -> Option<&String> { self.at.iter().find(|(_, p)| **p == at).map(|(l, _)| l) }

    /// Gives the waiting handover to its page once that has drawn.
    fn pass(&mut self, app: &AppHandle) {
        let Some((at, _)) = &self.pending else { return };
        let Some(label) = self.page_at(*at).filter(|l| self.drawn.contains(*l)).cloned() else { return };
        let (_, h) = self.pending.take().unwrap();
        #[derive(Clone, Serialize)]
        struct Numbered { capture: u64, #[serde(flatten)] h: crate::shutter_model::Handoff }
        let _ = app.emit_to(&label, "handoff", Numbered { capture: self.capture, h });
        self.given = Some(label);
    }
}

#[cfg(windows)]
pub fn listen_to_shutter(app: &AppHandle) {
    use crate::shutter::{Event, COLOUR};
    let a = app.clone();
    let _ = COLOUR.set(Box::new(move |at, (x, y)| {
        let frames = state(&a).frames.try_lock().ok()?;
        let p = frames.iter().find(|f| (f.x, f.y) == at)?.image.get_pixel_checked(x as u32, y as u32)?.0;
        Some((p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32)
    }));
    let app = app.clone();
    crate::shutter::on_event(move |capture, e| { if GEN.load(SeqCst) != capture { return; } match e {
        Event::Handoff { at, h } => {
            {
                let _l = LIFE.lock().unwrap();
                if GEN.load(SeqCst) != capture { return; }
                let mut p = PAGES.lock().unwrap(); p.pending = Some((at, h)); p.pass(&app);
            }
            // A page that hangs or crashed must not leave the shutter over its screen, whichever page took over.
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(4));
                if GEN.load(SeqCst) != capture || !crate::shutter::any() { return; }
                log::warn!("a picker page didn't take over from the shutter in 4 s");
                REBUILD.store(true, SeqCst);
                crate::shutter::end(capture);
                if !PAGES.lock().unwrap().taken { show_drawn(&app, capture); }
            });
        }
        Event::Key(k) => {
            let l = LIFE.lock().unwrap();
            if GEN.load(SeqCst) != capture { return; }
            let mut p = PAGES.lock().unwrap();
            if let Some((_, h)) = &mut p.pending {
                // Esc twice with no page to give it to: out of here.
                if k.key == "Escape" && h.keys.iter().any(|x| x.key == "Escape") { drop(p); drop(l); close(&app, capture); return; }
                h.keys.push(k);
            }
            else if let Some(l) = &p.given { let _ = app.emit_to(l, "handoff-key", k); }
        }
        Event::Cancel => { close(&app, capture); }
        // Pages still to come show themselves. (What was picked already still goes to its page.)
        Event::Failed => show_drawn(&app, capture),
    } });
}

#[cfg(windows)]
fn show_drawn(app: &AppHandle, capture: u64) {
    let drawn = PAGES.lock().unwrap().drawn.clone();
    for l in drawn { if let Some(w) = app.get_webview_window(&l) { present(app, &w, capture); } }
}

/// The page has taken over from the shutter: its window goes on top, and the shutter goes away behind it.
///
/// (Commands that take LIFE run off the main thread: showing or hiding a window there can let another program's
/// "capture" message in, which would wait for LIFE on the thread that holds it.)
#[tauri::command(async)]
pub fn picker_takeover(app: AppHandle, window: tauri::WebviewWindow, capture: u64) {
    #[cfg(windows)]
    {
        let _l = LIFE.lock().unwrap();
        if !OPEN.load(SeqCst) || GEN.load(SeqCst) != capture { return; }
        let ready: Vec<(tauri::WebviewWindow, (i32, i32))> = {
            let mut p = PAGES.lock().unwrap();
            p.taken = true;
            p.drawn.iter().filter_map(|l| Some((app.get_webview_window(l)?, *p.at.get(l)?))).collect()
        };
        for (w, _) in &ready { let _ = w.show(); }
        let _ = window.set_focus();
        uncover(&app, capture, ready.into_iter().map(|(_, at)| at).collect());
    }
    #[cfg(not(windows))]
    let _ = (app, window, capture);
}

/// The page's window needs a frame or two to reach the screen; until then the shutter keeps showing the same picture.
#[cfg(windows)]
fn uncover(app: &AppHandle, capture: u64, at: Vec<(i32, i32)>) {
    // (Counted from when the main thread has shown it, which may be busy.)
    let _ = app.run_on_main_thread(move || { std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        for a in at { crate::shutter::hide(capture, a); }
    }); });
}

/// The highlight colour the pages use, so the shutter matches ("#rrggbb").
#[tauri::command]
pub fn picker_accent(colour: String) {
    #[cfg(windows)]
    if let Some(c) = colour.trim().strip_prefix('#').filter(|c| c.len() == 6).and_then(|c| u32::from_str_radix(c, 16).ok()) { crate::shutter::ACCENT.store(c, SeqCst); }
    #[cfg(not(windows))]
    let _ = colour;
}

// ---- a capture over the capture ----
// The capture key pressed while the picker is up opens a second picker over it, on a frame that shows the first one
// (its menu and all). What's picked there is done with that frame; then the first picker gets its frame back and
// carries on, so a recording started from the second one films what you do next in the first.

static OVER: AtomicBool = AtomicBool::new(false);
/// The mode of a second picker that's on its way: holding the key changes that, not the first picker's.
static NEXT: Mutex<Option<Mode>> = Mutex::new(None);
/// Numbers the second pickers, well away from the captures' own numbers.
static OVER_ID: AtomicU64 = AtomicU64::new(1 << 40);
/// The first picker's frames, windows and mode while the second one is up.
static STASH: Mutex<Option<(Vec<capture::Frame>, Vec<capture::WinInfo>, Mode)>> = Mutex::new(None);

fn overs(app: &AppHandle) -> Vec<tauri::WebviewWindow> {
    app.webview_windows().into_iter().filter(|(l, _)| l.starts_with("over-")).map(|(_, w)| w).collect()
}
fn is_over(w: &tauri::WebviewWindow) -> bool { w.label().starts_with("over-") }
/// Whether a page's answer is about what's open now. (Without a number it's taken at its word.)
fn current(w: &tauri::WebviewWindow, id: Option<u64>) -> bool {
    if is_over(w) { OVER.load(SeqCst) && id.is_none_or(|i| i == OVER_ID.load(SeqCst)) } else { id.is_none_or(|i| i == GEN.load(SeqCst)) }
}
/// Events for the picker pages go to the top layer only: the second picker's carry an "over-" prefix.
pub fn event(name: &str) -> String { if OVER.load(SeqCst) { format!("over-{name}") } else { name.to_string() } }

fn start_over(app: &AppHandle, mode: Mode, run: u64) {
    {
        let _l = LIFE.lock().unwrap();
        // (With a second one up there's no third; holding the key is about that second one then.)
        if RUN.load(SeqCst) != run || OVER.load(SeqCst) { return; }
        *NEXT.lock().unwrap() = Some(mode);
    }
    // The first picker has to be there, as pages, before a second one can go over it: a page still loading would open
    // with the second one's picture.
    #[cfg(windows)]
    if crate::shutter::any() { crate::shutter::give_up(); }
    let covered = || { #[cfg(windows)] { crate::shutter::any() } #[cfg(not(windows))] { false } };
    let t = std::time::Instant::now();
    while covered() || (DRAWN.load(SeqCst) as usize) < pickers(app).len() {
        if !OPEN.load(SeqCst) || RUN.load(SeqCst) != run { return; }
        // (A page that crashed never comes; the others will do.)
        if t.elapsed().as_secs() >= 3 { if covered() || !SHOWN.load(SeqCst) { return; } break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let me = {
        let _l = LIFE.lock().unwrap();
        if RUN.load(SeqCst) != run || !OPEN.load(SeqCst) || OVER.swap(true, SeqCst) { return; }
        OVER_ID.fetch_add(1, SeqCst) + 1
    };
    let gone = || !OVER.load(SeqCst) || OVER_ID.load(SeqCst) != me;
    let frames = match capture::freeze_all() {
        Ok(f) => f,
        Err(e) => {
            restore(app, me);
            return actions::notify(app, &format!("Couldn't capture the screen: {e}"));
        }
    };
    let st = state(app);
    let windows = capture::windows();
    if mode == Mode::Screen {
        if !gone() { restore(app, me); whole_screen(app, Shot { frames, windows, mode }); }
        return;
    }
    {
        let _l = LIFE.lock().unwrap();
        if gone() { return; }
        let old = (std::mem::replace(&mut *st.frames.lock().unwrap(), frames), std::mem::replace(&mut *st.windows.lock().unwrap(), windows), *MODE.lock().unwrap());
        *STASH.lock().unwrap() = Some(old);
        *MODE.lock().unwrap() = NEXT.lock().unwrap().take().unwrap_or(mode);
    }
    let origins: Vec<(i32, i32)> = st.frames.lock().unwrap().iter().map(|f| (f.x, f.y)).collect();
    for (i, m) in app.available_monitors().unwrap_or_default().iter().enumerate() {
        let label = format!("over-{i}");
        let w = match app.get_webview_window(&label) {
            Some(w) => w,
            None => match WebviewWindowBuilder::new(app, &label, WebviewUrl::App("picker.html".into()))
                .decorations(false).resizable(false).skip_taskbar(true).always_on_top(true).shadow(false).visible(false).focused(false).build() {
                Ok(w) => w,
                Err(e) => { log::warn!("second picker window: {e}"); continue }
            },
        };
        cover(&w, m);
        let pos = m.position();
        let frame = origins.iter().position(|&(x, y)| x == pos.x && y == pos.y).unwrap_or(i.min(origins.len().saturating_sub(1)));
        let _l = LIFE.lock().unwrap();
        if gone() { return; }
        let mut r = READY.lock().unwrap();
        if r.0.iter().any(|l| l == w.label()) { send_frame(app, &w, frame); }
        else { r.1.retain(|(l, _)| l != w.label()); r.1.push((w.label().to_string(), frame)); }
    }
}

/// Ends the picker page `w` belongs to, the second one or the whole capture, and hands over what it held; None when
/// that's over already. After a second picker the number is what `restore` wants, to go back to the first.
fn finish(app: &AppHandle, w: &tauri::WebviewWindow, id: Option<u64>) -> Option<(Shot, Option<u64>)> {
    if !is_over(w) { return Some((close(app, id.unwrap_or_else(|| GEN.load(SeqCst)))?, None)); }
    let _l = LIFE.lock().unwrap();
    if !current(w, id) { return None; }
    tuck(overs(app));
    Some((take(app), Some(OVER_ID.fetch_add(1, SeqCst) + 1)))
}

/// With LIFE held: the first picker's frames, windows and mode come back.
fn uncover_first(app: &AppHandle) {
    if let Some((frames, windows, mode)) = STASH.lock().unwrap().take() {
        let st = state(app);
        *st.frames.lock().unwrap() = frames;
        *st.windows.lock().unwrap() = windows;
        *MODE.lock().unwrap() = mode;
    }
    OVER.store(false, SeqCst);
}

/// Back to the first picker, which has the keyboard again. Nothing happens when that was closed meanwhile.
fn restore(app: &AppHandle, id: u64) {
    {
        let _l = LIFE.lock().unwrap();
        if !OVER.load(SeqCst) || OVER_ID.load(SeqCst) != id { return; }
        uncover_first(app);
    }
    let cur = app.cursor_position().unwrap_or_default();
    for w in pickers(app) {
        if let (Ok(p), Ok(s)) = (w.outer_position(), w.outer_size()) {
            if cur.x as i32 >= p.x && (cur.x as i32) < p.x + s.width as i32 && cur.y as i32 >= p.y && (cur.y as i32) < p.y + s.height as i32 { let _ = w.set_focus(); }
        }
    }
}

/// Shift+capture key: the same rectangle as last time, straight to the default action.
pub fn repeat_last(app: &AppHandle) {
    // It would take a picture of the picker, and the picker's own frames with it.
    if OPEN.load(SeqCst) || STARTING.load(SeqCst) { return; }
    let Some((x, y, width, height)) = *state(app).last_rect.lock().unwrap() else { return start(app, Mode::Pick) };
    let frames = match capture::freeze_all() {
        Ok(f) => f,
        Err(e) => return actions::notify(app, &format!("Couldn't capture the screen: {e}")),
    };
    let windows = state(app).windows.lock().unwrap().clone();
    straight(app, (x, y, width, height), Shot { frames, windows, mode: Mode::Pick });
}

/// The default action with this rectangle, without a picker.
fn straight(app: &AppHandle, (x, y, width, height): (i32, i32, u32, u32), shot: Shot) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { actions::run(&app, Picked { action: "default".into(), x, y, width, height, windows: vec![], size: None, extra: vec![], layout: None }, shot).await });
}

/// The same with all of the screen the mouse is on.
fn whole_screen(app: &AppHandle, shot: Shot) {
    let cur = app.cursor_position().unwrap_or_default();
    let on = |f: &&capture::Frame| (cur.x as i32) >= f.x && (cur.y as i32) >= f.y && (cur.x as i32) < f.x + f.image.width() as i32 && (cur.y as i32) < f.y + f.image.height() as i32;
    let Some(r) = shot.frames.iter().find(on).or(shot.frames.first()).map(|f| (f.x, f.y, f.image.width(), f.image.height())) else { return };
    straight(app, r, shot);
}

/// Grabbit lives in the menu bar, so on macOS it's never the active app: until it is, its picker gets neither the
/// mouse drag nor the keys. Elsewhere this does nothing.
fn activate(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.run_on_main_thread(|| unsafe {
        use objc2::{class, msg_send, runtime::AnyObject};
        let ns: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![ns, activateIgnoringOtherApps: true];
    });
    #[cfg(not(target_os = "macos"))]
    let _ = app;
}

/// The page has drawn its new frame: show it, and give the window under the mouse the keyboard.
#[tauri::command(async)]
pub fn picker_shown(app: AppHandle, window: tauri::WebviewWindow, capture: Option<u64>) {
    let l = LIFE.lock().unwrap();
    // (A page that couldn't even read its number still shows its message.)
    let capture = capture.unwrap_or_else(|| if is_over(&window) { OVER_ID.load(SeqCst) } else { GEN.load(SeqCst) });
    if !OPEN.load(SeqCst) || !current(&window, Some(capture)) { return; }
    // (Only the first picker's own pages count: a second one that shows says nothing about it.)
    if !is_over(&window) {
        DRAWN.fetch_add(1, SeqCst);
        if !SHOWN.swap(true, SeqCst) { if let Some(t) = STARTED.lock().unwrap().take() { log::info!("picker shown after {:?}", t.elapsed()); } }
        REPAIRS.store(0, SeqCst);
    }
    #[cfg(windows)]
    if !is_over(&window) {
        let mut p = PAGES.lock().unwrap();
        p.drawn.insert(window.label().to_string());
        let at = p.at.get(window.label()).copied();
        // (What was picked on this screen goes to its page, even if the shutter had to go meanwhile.)
        if !p.taken && at.is_some() && p.pending.as_ref().map(|(a, _)| *a) == at { p.pass(&app); return; }
        if let Some(at) = at.filter(|a| crate::shutter::covers(*a)) {
            if !p.taken { return; }
            // The handover happened on another screen while this page was still getting ready.
            let _ = window.show();
            // (Showing it took the keyboard from the page that carries on.)
            if let Some(w) = p.given.as_ref().and_then(|l| app.get_webview_window(l)) { let _ = w.set_focus(); }
            uncover(&app, p.capture, vec![at]);
            return;
        }
    }
    drop(l);
    present(&app, &window, capture);
}

/// Shows a picker window, and gives it the keyboard when the mouse is on its screen, as long as `capture` is open.
fn present(app: &AppHandle, window: &tauri::WebviewWindow, capture: u64) {
    let open = || OPEN.load(SeqCst) && current(window, Some(capture));
    {
        let _l = LIFE.lock().unwrap();
        if !open() { return; }
        activate(app);
        let _ = window.show();
    }
    let cur = app.cursor_position().unwrap_or_default();
    // With one screen there's no choice to make. (On macOS the cursor and window positions don't always line up, and
    // a picker without the keyboard ignores every key.)
    let one_screen = app.available_monitors().map(|m| m.len() <= 1).unwrap_or(true);
    if let (Ok(p), Ok(s)) = (window.outer_position(), window.outer_size()) {
        if one_screen || (cur.x as i32 >= p.x && (cur.x as i32) < p.x + s.width as i32 && cur.y as i32 >= p.y && (cur.y as i32) < p.y + s.height as i32) {
            let _l = LIFE.lock().unwrap();
            if open() { let _ = window.set_focus(); }
        }
    }
}

#[tauri::command]
pub fn picker_info(app: AppHandle, window: tauri::WebviewWindow, frame: usize) -> Option<PickerInfo> { info(&app, &window, frame) }

fn info(app: &AppHandle, w: &tauri::WebviewWindow, frame: usize) -> Option<PickerInfo> {
    let frames = state(app).frames.lock().unwrap();
    let f = frames.get(frame)?;
    Some(PickerInfo {
        capture: if is_over(w) { OVER_ID.load(SeqCst) } else { GEN.load(SeqCst) },
        frame, x: f.x, y: f.y, width: f.image.width(), height: f.image.height(),
        mode: *MODE.lock().unwrap(),
        windows: state(app).windows.lock().unwrap().clone(),
        last_rect: *state(app).last_rect.lock().unwrap(),
        os: std::env::consts::OS,
    })
}

#[tauri::command]
pub async fn picked(app: AppHandle, window: tauri::WebviewWindow, pick: Picked, capture: u64) -> Result<(), String> {
    // (Too late when that capture is over already.)
    let Some((shot, over)) = finish(&app, &window, Some(capture)) else { return Ok(()) };
    let mut pick = pick;
    if shot.mode == Mode::Record && pick.action == "default" { pick.action = "record".into(); }
    actions::run(&app, pick, shot).await;
    if let Some(id) = over { restore(&app, id); }
    Ok(())
}

#[tauri::command(async)]
pub fn picker_cancel(app: AppHandle, window: tauri::WebviewWindow, capture: Option<u64>) { cancel(&app, &window, capture); }

/// Closes the picker page `w` belongs to; false when it was over already.
pub fn cancel(app: &AppHandle, w: &tauri::WebviewWindow, id: Option<u64>) -> bool {
    let Some((_, over)) = finish(app, w, id) else { return false };
    if let Some(id) = over { restore(app, id); }
    true
}
