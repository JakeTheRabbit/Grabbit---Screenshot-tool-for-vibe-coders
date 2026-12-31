// The shutter (Windows): one native window per screen that shows the frozen picture straight from the graphics card, long
// before a web page could. It lets you point, drag and click; when you let go or press a key, the picker page, which has
// been getting ready behind it, takes over with the wheel and everything else. Any failure here only means the page
// shows by itself, as it does on macOS and Linux.
//
// All windows live on one thread. Other threads talk to it with `send`; it answers through the event channel.

use crate::{capture::WinInfo, shutter_model::*};
use anyhow::{Context, Result};
use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    sync::{atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering::SeqCst}, mpsc, Mutex, Once, OnceLock},
    time::Instant,
};
use windows::{
    core::{w, Interface, HSTRING, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::{
            Direct2D::{Common::*, *}, Direct3D11::*, DirectWrite::*,
            Dwm::DwmFlush,
            Dxgi::{Common::*, *},
            Gdi::{InvalidateRect, ValidateRect},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::WM_MOUSELEAVE, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};
use windows_numerics::{Matrix3x2, Vector2};

/// A screen's picture, still on the graphics card.
pub struct Shot { pub dev: ID3D11Device, pub tex: ID3D11Texture2D, pub rect: RECT, pub rot: i32, pub scale: f32 }

pub enum Event {
    /// The page on the screen at `at` carries on from here.
    Handoff { at: (i32, i32), h: Handoff },
    /// A key pressed after the handover, while this window still had the keyboard.
    Key(Key),
    Cancel,
    /// No shutter for this capture after all: the pages show themselves.
    Failed,
}

enum Cmd {
    Make(ID3D11Device, RECT, f32),
    /// A new capture (its number), to record or not.
    Begin(u64, bool),
    Shot(u64, Shot),
    Windows(u64, Vec<WinInfo>),
    Hold(f64),
    Record(bool),
    GiveUp,
    Hide(u64, (i32, i32)),
    /// The end of a capture; answers once none of its windows is left.
    HideAll(u64, Option<mpsc::Sender<()>>),
    Release,
}
// The D3D11 device is free-threaded and its context multithread-protected; see `gpu` for sharing it with Direct2D.
unsafe impl Send for Cmd {}

static QUEUE: Mutex<VecDeque<Cmd>> = Mutex::new(VecDeque::new());
static HUB: AtomicIsize = AtomicIsize::new(0);
static EVENTS: OnceLock<mpsc::Sender<(u64, Event)>> = OnceLock::new();
/// The capture being shown, as picker.rs numbers them; 0 for none. Whatever belongs to another one is dropped.
static SESSION: AtomicU64 = AtomicU64::new(0);
static CANCELLED: AtomicBool = AtomicBool::new(false);
static STARTED: Mutex<Option<Instant>> = Mutex::new(None);
/// The capture, and the screens its shutter covers (or is about to).
static SCREENS: Mutex<Option<(u64, HashSet<(i32, i32)>)>> = Mutex::new(None);
/// The highlight colour, 0xRRGGBB; the picker page says which one the theme uses.
pub static ACCENT: AtomicU32 = AtomicU32::new(0x2563eb);
/// Off for good after a failure to start, or with GRABBIT_NO_SHUTTER=1 (to compare the two).
static BROKEN: AtomicBool = AtomicBool::new(false);
/// The window thread has been started.
static ON: AtomicBool = AtomicBool::new(false);

fn emit(session: u64, e: Event) { if let Some(s) = EVENTS.get() { let _ = s.send((session, e)); } }

fn send(c: Cmd) {
    // Nobody would ever read it.
    if !ON.load(SeqCst) || BROKEN.load(SeqCst) { return; }
    QUEUE.lock().unwrap().push_back(c);
    let hub = HUB.load(SeqCst);
    if hub != 0 { unsafe { let _ = PostMessageW(Some(HWND(hub as *mut _)), WM_APP, WPARAM(0), LPARAM(0)); } }
}

/// Starts the window thread the first time; false when the shutter can't be used.
pub fn available() -> bool {
    static START: Once = Once::new();
    START.call_once(|| {
        if std::env::var_os("GRABBIT_NO_SHUTTER").is_some() { BROKEN.store(true, SeqCst); return; }
        ON.store(true, SeqCst);
        std::thread::Builder::new().name("shutter".into()).spawn(|| if let Err(e) = run() {
            log::warn!("shutter unavailable: {e:#}");
            BROKEN.store(true, SeqCst);
            QUEUE.lock().unwrap().clear();
            if let Some((s, _)) = SCREENS.lock().unwrap().take() { emit(s, Event::Failed); }
        }).map(|_| ()).unwrap_or_else(|_| BROKEN.store(true, SeqCst));
    });
    !BROKEN.load(SeqCst)
}

/// `f` gets the capture the event belongs to.
pub fn on_event(f: impl Fn(u64, Event) + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    if EVENTS.set(tx).is_ok() { std::thread::spawn(move || for (s, e) in rx { f(s, e); }); }
}

/// A new capture, numbered `session`: what's sent with that number belongs to it.
pub fn begin(session: u64, record: bool, started: Instant) {
    CANCELLED.store(false, SeqCst);
    *STARTED.lock().unwrap() = Some(started);
    *SCREENS.lock().unwrap() = Some((session, HashSet::new()));
    SESSION.store(session, SeqCst);
    send(Cmd::Begin(session, record));
}
pub fn make(dev: &ID3D11Device, rect: RECT, scale: f32) { send(Cmd::Make(dev.clone(), rect, scale)); }
pub fn shot(session: u64, s: Shot) {
    if BROKEN.load(SeqCst) || session != SESSION.load(SeqCst) { return; }
    match SCREENS.lock().unwrap().as_mut() {
        Some((of, all)) if *of == session => { all.insert((s.rect.left, s.rect.top)); }
        _ => return,
    }
    send(Cmd::Shot(session, s));
}
pub fn windows(session: u64, w: Vec<WinInfo>) { send(Cmd::Windows(session, w)); }
pub fn hold(f: f64) { send(Cmd::Hold(f)); }
pub fn record(on: bool) { send(Cmd::Record(on)); }
pub fn covers(at: (i32, i32)) -> bool { SCREENS.lock().unwrap().as_ref().is_some_and(|(_, s)| s.contains(&at)) }
pub fn any() -> bool { SCREENS.lock().unwrap().as_ref().is_some_and(|(_, s)| !s.is_empty()) }
/// Esc or a right-click ended this capture (it may still be reading the screens back).
pub fn cancelled() -> bool { CANCELLED.load(SeqCst) }
pub fn give_up() { send(Cmd::GiveUp); }
/// Uncovers one screen, unless a newer capture has it by now.
pub fn hide(session: u64, at: (i32, i32)) {
    match SCREENS.lock().unwrap().as_mut() { Some((of, all)) if *of == session => { all.remove(&at); } _ => return }
    send(Cmd::Hide(session, at));
}
/// Ends capture `session`, if it's still the one being shown.
pub fn end(session: u64) { off(session, None); }
pub fn hide_all() { off(SESSION.load(SeqCst), None); }
/// The same as `end`, but waits until the windows are off the screen; false when they may not be.
pub fn end_wait(session: u64) -> bool {
    if !ON.load(SeqCst) || BROKEN.load(SeqCst) { return true; }
    let (tx, rx) = mpsc::channel();
    off(session, Some(tx));
    rx.recv_timeout(std::time::Duration::from_millis(500)).is_ok() && unsafe { DwmFlush() }.is_ok()
}
fn off(session: u64, done: Option<mpsc::Sender<()>>) {
    let _ = SESSION.compare_exchange(session, 0, SeqCst, SeqCst); // pictures still on their way are dropped
    { let mut c = SCREENS.lock().unwrap(); if c.as_ref().is_some_and(|(of, _)| *of == session) { *c = None; } }
    send(Cmd::HideAll(session, done));
}
pub fn release() { send(Cmd::Release); }

fn factory() -> Result<&'static ID2D1Factory1> {
    struct F(ID2D1Factory1);
    unsafe impl Send for F {}
    unsafe impl Sync for F {}
    static FACTORY: OnceLock<Option<F>> = OnceLock::new();
    FACTORY.get_or_init(|| unsafe { D2D1CreateFactory::<ID2D1Factory1>(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok().map(F) }).as_ref().map(|f| &f.0).context("no Direct2D")
}

/// Direct3D calls on a device Direct2D also draws with: they take turns.
pub fn gpu<T>(f: impl FnOnce() -> T) -> T {
    if !ON.load(SeqCst) { return f(); }
    struct Leave(Option<ID2D1Multithread>);
    impl Drop for Leave { fn drop(&mut self) { if let Some(m) = &self.0 { unsafe { m.Leave(); } } } }
    let m = factory().ok().and_then(|x| x.cast::<ID2D1Multithread>().ok());
    if let Some(m) = &m { unsafe { m.Enter(); } }
    let _leave = Leave(m);
    f()
}

struct Screen {
    hwnd: HWND,
    at: (i32, i32),
    dev: ID3D11Device,
    swap: IDXGISwapChain1,
    dc: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    frame: Option<ID2D1Bitmap1>,
    model: Model,
    flip: (bool, bool),
    visible: bool,
}
impl Drop for Screen { fn drop(&mut self) { unsafe { let _ = DestroyWindow(self.hwnd); } } }

struct Ui {
    d2d: Vec<(ID3D11Device, ID2D1Device)>,
    text: IDWriteFactory,
    screens: Vec<Screen>,
    windows: Option<Vec<WinInfo>>,
    /// The capture these windows show, and whether it has been handed over (screens that come later wait too).
    session: u64,
    done: bool,
    record: bool,
    hold: Option<f64>,
}
thread_local! { static UI: RefCell<Option<Ui>> = const { RefCell::new(None) }; }

const CLASS: PCWSTR = w!("GrabbitShutter");

fn run() -> Result<()> {
    unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        factory()?;
        let text: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        UI.with(|u| *u.borrow_mut() = Some(Ui { d2d: vec![], text, screens: vec![], windows: None, session: 0, done: false, record: false, hold: None }));
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: CLASS, hCursor: LoadCursorW(None, IDC_CROSS)?, ..Default::default() };
        anyhow::ensure!(RegisterClassW(&class) != 0, "window class");
        let hub = CreateWindowExW(Default::default(), CLASS, w!(""), Default::default(), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(inst), None)?;
        HUB.store(hub.0 as isize, SeqCst);
        PostMessageW(Some(hub), WM_APP, WPARAM(0), LPARAM(0))?;
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() { let _ = TranslateMessage(&m); DispatchMessageW(&m); }
        Ok(())
    }
}

/// None when called back while the state is in use (Windows sends some messages in the middle of our own calls).
fn with_ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> { UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f))) }

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pos = || ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
    let held = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) < 0 };
    let mods = || Mods { ctrl: held(VK_CONTROL), shift: held(VK_SHIFT), alt: held(VK_MENU) };
    let act = |f: &dyn Fn(&mut Model) -> Out| { with_ui(|u| u.input(hwnd, f)); LRESULT(0) };
    unsafe {
        match msg {
            WM_APP => {
                loop {
                    let Some(c) = QUEUE.lock().unwrap().pop_front() else { break };
                    with_ui(|u| u.command(c));
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                with_ui(|u| u.paint(hwnd));
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEMOVE => {
                let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut t);
                let (x, y) = pos();
                act(&|m| m.moved(x, y))
            }
            WM_MOUSELEAVE => act(&|m| m.left()),
            WM_LBUTTONDOWN => { SetCapture(hwnd); let (x, y) = pos(); act(&|m| m.down(x, y)) }
            WM_LBUTTONUP => {
                let (x, y) = pos();
                // Ctrl and Shift as they were at the click itself; Alt isn't in the message.
                let k = Mods { ctrl: wp.0 & 0x8 != 0, shift: wp.0 & 0x4 != 0, alt: held(VK_MENU) };
                with_ui(|u| { let _ = ReleaseCapture(); u.input(hwnd, &|m| m.up(x, y, k)); });
                LRESULT(0)
            }
            WM_CAPTURECHANGED => act(&|m| m.lost()),
            WM_RBUTTONDOWN => act(&|m| m.right()),
            WM_KEYDOWN | WM_SYSKEYDOWN => { let k = mods(); act(&|m| m.key(wp.0 as u16, k)) }
            // Alt must not open a window menu, and Alt+F4 must not close one screen's window.
            WM_SYSKEYUP | WM_SYSCHAR | WM_CLOSE | WM_DPICHANGED => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

impl Ui {
    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Make(dev, rect, scale) => if let Err(e) = self.screen(&dev, rect, scale) { log::warn!("shutter window: {e:#}"); },
            Cmd::Begin(session, record) => {
                for s in &mut self.screens { s.hide(); }
                (self.session, self.done, self.windows, self.record, self.hold) = (session, false, None, record, None);
            }
            Cmd::Shot(session, s) => {
                if session != self.session || session != SESSION.load(SeqCst) { return; }
                let at = (s.rect.left, s.rect.top);
                if let Err(e) = self.show(s) {
                    log::warn!("shutter on the screen at {at:?} failed: {e:#}");
                    self.fail(at);
                }
            }
            Cmd::Windows(session, w) => if session == self.session {
                self.windows = Some(w.clone());
                for i in 0..self.screens.len() { let o = self.screens[i].model.list(w.clone()); if self.screens[i].visible { self.act(i, o); } }
            },
            Cmd::Hold(f) => { self.hold = (f >= 0.0).then_some(f); self.redraw(); }
            Cmd::Record(on) => { self.record = on; self.hold = None; self.redraw(); }
            Cmd::GiveUp => {
                if self.screens.iter().any(|s| s.visible && s.model.done) { return; }
                let cur = cursor();
                let i = self.screens.iter().position(|s| s.visible && s.inside(cur)).or(self.screens.iter().position(|s| s.visible));
                if let Some(i) = i { let hwnd = self.screens[i].hwnd; self.input(hwnd, &|m| m.give_up()); }
            }
            Cmd::Hide(session, at) => if session == self.session { for s in self.screens.iter_mut().filter(|s| s.at == at) { s.hide(); } },
            Cmd::HideAll(session, tell) => {
                if session == self.session {
                    for s in &mut self.screens { s.hide(); }
                    (self.session, self.windows, self.hold) = (0, None, None);
                }
                if let Some(t) = tell { let _ = t.send(()); }
            }
            Cmd::Release => { self.screens.retain(|s| s.visible); self.d2d.retain(|(d, _)| self.screens.iter().any(|s| s.dev == *d)); }
        }
    }

    fn fail(&mut self, at: (i32, i32)) {
        // Made afresh next time. The rest goes too: half shutter, half pages would be two pickers at once.
        self.screens.retain(|s| s.at != at);
        for s in &mut self.screens { s.hide(); }
        let session = std::mem::take(&mut self.session);
        { let mut c = SCREENS.lock().unwrap(); if c.as_ref().is_some_and(|(of, _)| *of == session) { *c = None; } }
        emit(session, Event::Failed);
    }

    /// The window for a screen, made if it isn't there yet (or the screen or graphics card has changed).
    fn screen(&mut self, dev: &ID3D11Device, r: RECT, scale: f32) -> Result<usize> {
        let (at, size) = ((r.left, r.top), (r.right - r.left, r.bottom - r.top));
        if let Some(i) = self.screens.iter().position(|s| s.at == at) {
            let s = &self.screens[i];
            if s.model.size == size && s.model.scale == scale && s.dev == *dev { return Ok(i); }
            self.screens.remove(i);
        }
        unsafe {
            let d2d = match self.d2d.iter().find(|(d, _)| d == dev) {
                Some((_, x)) => x.clone(),
                None => {
                    let x = factory()?.CreateDevice(&dev.cast::<IDXGIDevice>()?)?;
                    self.d2d.push((dev.clone(), x.clone()));
                    x
                }
            };
            let inst: HINSTANCE = GetModuleHandleW(None)?.into();
            let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("Grabbit"), WS_POPUP, at.0, at.1, size.0, size.1, None, None, Some(inst), None)?;
            let made = (|| -> Result<_> {
                let f: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.0 as u32, Height: size.1 as u32, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, Scaling: DXGI_SCALING_NONE, AlphaMode: DXGI_ALPHA_MODE_IGNORE, ..Default::default()
                };
                let swap = gpu(|| f.CreateSwapChainForHwnd(dev, hwnd, &desc, None, None))?;
                let _ = f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
                let dc = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
                let target = dc.CreateBitmapFromDxgiSurface(&swap.GetBuffer::<IDXGISurface>(0)?, Some(&bitmap(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)))?;
                dc.SetTarget(&target);
                dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                let brush = dc.CreateSolidColorBrush(&rgb(0, 1.0), None)?;
                Ok((swap, dc, brush))
            })();
            let (swap, dc, brush) = match made { Ok(m) => m, Err(e) => { let _ = DestroyWindow(hwnd); return Err(e); } };
            self.screens.push(Screen { hwnd, at, dev: dev.clone(), swap, dc, brush, frame: None, model: Model::new(at, size, scale), flip: (false, false), visible: false });
        }
        Ok(self.screens.len() - 1)
    }

    fn show(&mut self, shot: Shot) -> Result<()> {
        let i = self.screen(&shot.dev, shot.rect, shot.scale)?;
        let cur = cursor();
        let s = &mut self.screens[i];
        s.model = Model::new(s.at, s.model.size, shot.scale);
        s.model.windows = self.windows.clone();
        s.model.done = self.done;
        s.flip = (false, false);
        let here = s.inside(cur);
        if here { s.model.mouse = Some((cur.0 - s.at.0, cur.1 - s.at.1)); }
        s.frame = Some(s.picture(&shot)?);
        self.draw(i)?;
        let s = &mut self.screens[i];
        unsafe {
            s.visible = true;
            SetWindowPos(s.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
        }
        if let Some(t) = *STARTED.lock().unwrap() { log::info!("shutter shown after {:?} at {:?}{}", t.elapsed(), s.at, if here { ", under the mouse" } else { "" }); }
        if here { unsafe { foreground(s.hwnd); } }
        Ok(())
    }

    fn redraw(&self) { for s in self.screens.iter().filter(|s| s.visible) { unsafe { let _ = InvalidateRect(Some(s.hwnd), None, false); } } }

    fn paint(&mut self, hwnd: HWND) {
        let Some(i) = self.screens.iter().position(|s| s.hwnd == hwnd && s.visible) else { return };
        if let Err(e) = self.draw(i) {
            log::warn!("shutter drawing failed: {e:#}");
            let at = self.screens[i].at;
            self.fail(at);
        }
    }

    fn input(&mut self, hwnd: HWND, f: &dyn Fn(&mut Model) -> Out) {
        let Some(i) = self.screens.iter().position(|s| s.hwnd == hwnd && s.visible) else { return };
        let o = f(&mut self.screens[i].model);
        self.act(i, o);
    }

    fn act(&mut self, i: usize, o: Out) {
        let session = self.session;
        match o {
            Out::Nothing => {}
            Out::Redraw => unsafe { let _ = InvalidateRect(Some(self.screens[i].hwnd), None, false); },
            Out::Handoff(h) => {
                let at = self.screens[i].at;
                self.done = true;
                // The capture has moved on: the other screens only wait for their pages.
                for o in &mut self.screens { o.model.done = true; }
                self.redraw();
                emit(session, Event::Handoff { at, h });
            }
            Out::Key(k) => emit(session, Event::Key(k)),
            Out::Cancel => {
                CANCELLED.store(true, SeqCst);
                for s in &mut self.screens { s.hide(); }
                emit(session, Event::Cancel);
            }
        }
    }

    fn draw(&mut self, i: usize) -> Result<()> {
        let (record, hold) = (self.record, self.hold);
        let any_done = self.done;
        let text = self.text.clone();
        let s = &mut self.screens[i];
        let Some(frame) = s.frame.clone() else { return Ok(()) };
        let (k, (w, h)) = (s.model.scale, (s.model.size.0 as f32, s.model.size.1 as f32));
        let accent = ACCENT.load(SeqCst);
        unsafe {
            let dc = &s.dc;
            dc.BeginDraw();
            dc.SetTransform(&Matrix3x2::identity());
            dc.DrawBitmap(&frame, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
            let p = Pen { dc, brush: &s.brush, text: &text };
            let lit = s.model.lit();
            // Everything but the lit area is dimmed.
            let l = lit.map(|r| D2D_RECT_F { left: (r.x as f32).clamp(0.0, w), top: (r.y as f32).clamp(0.0, h), right: ((r.x + r.w) as f32).clamp(0.0, w), bottom: ((r.y + r.h) as f32).clamp(0.0, h) });
            let dim = |left, top, right, bottom| if right > left && bottom > top { p.fill(&D2D_RECT_F { left, top, right, bottom }, 0, 0.42) };
            match l {
                None => dim(0.0, 0.0, w, h),
                Some(l) => { dim(0.0, 0.0, w, l.top); dim(0.0, l.bottom, w, h); dim(0.0, l.top, l.left, l.bottom); dim(l.right, l.top, w, l.bottom); }
            }
            if let Some(r) = lit {
                let (x, y) = (r.x as f32, r.y as f32);
                p.colour(accent, 1.0);
                dc.DrawRectangle(&D2D_RECT_F { left: x - k, top: y - k, right: x + r.w as f32 + k, bottom: y + r.h as f32 + k }, &s.brush, 2.0 * k, None);
                if r.w > 0 {
                    let t = p.layout(&format!("{} × {}", r.w, r.h), 12.0 * k, true, w)?;
                    let y = if y > 28.0 * k { y - 26.0 * k } else { y + 6.0 * k };
                    p.pill(&t, x, y, 8.0 * k, 3.0 * k, 6.0 * k, 0.72);
                }
            }
            if !s.model.dragging() && !any_done {
                if let Some(f) = hold { p.hold(f as f32, k, w)?; }
                else {
                    let t = p.layout(if record { HINT_RECORD } else { HINT }, 13.0 * k, false, w - 80.0 * k)?;
                    let (tw, _) = size(&t)?;
                    p.pill(&t, (w - tw) / 2.0 - 14.0 * k, 28.0 * k, 14.0 * k, 8.0 * k, 17.0 * k, 0.86);
                }
            }
            if let (Some(m), true) = (s.model.mouse, s.model.loupe()) { p.loupe(&frame, m, k, s.model.size, s.at, &mut s.flip)?; }
            dc.EndDraw(None, None)?;
            gpu(|| s.swap.Present(0, DXGI_PRESENT(0))).ok()?;
        }
        Ok(())
    }
}

const HINT: &str = "Drag an area, click a window, or press F for the whole screen · Ctrl+drag for several areas · A shape and size · M measure";
const HINT_RECORD: &str = "Drag the area to record, click a window, or press F for the whole screen";

impl Screen {
    fn inside(&self, (x, y): (i32, i32)) -> bool { x >= self.at.0 && y >= self.at.1 && x < self.at.0 + self.model.size.0 && y < self.at.1 + self.model.size.1 }

    fn hide(&mut self) {
        self.visible = false;
        self.frame = None;
        self.model.done = false;
        unsafe { let _ = ShowWindow(self.hwnd, SW_HIDE); }
    }

    /// The shot as a Direct2D bitmap, the right way up.
    fn picture(&self, shot: &Shot) -> Result<ID2D1Bitmap1> {
        unsafe {
            let raw = self.dc.CreateBitmapFromDxgiSurface(&shot.tex.cast::<IDXGISurface>()?, Some(&bitmap(D2D1_BITMAP_OPTIONS_NONE)))?;
            if !(2..=4).contains(&shot.rot) { return Ok(raw); }
            let from = raw.GetPixelSize();
            let up = self.dc.CreateBitmap(D2D_SIZE_U { width: self.model.size.0 as u32, height: self.model.size.1 as u32 }, None, 0, &bitmap(D2D1_BITMAP_OPTIONS_TARGET))?;
            let m = upright(shot.rot, from.width as f32, from.height as f32);
            let screen = self.dc.GetTarget()?;
            self.dc.SetTarget(&up);
            self.dc.BeginDraw();
            self.dc.SetTransform(&Matrix3x2 { M11: m[0], M12: m[1], M21: m[2], M22: m[3], M31: m[4], M32: m[5] });
            self.dc.DrawBitmap(&raw, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
            let r = self.dc.EndDraw(None, None);
            self.dc.SetTarget(&screen);
            r?;
            Ok(up)
        }
    }
}

/// Drawing helpers on one screen's context.
struct Pen<'a> { dc: &'a ID2D1DeviceContext, brush: &'a ID2D1SolidColorBrush, text: &'a IDWriteFactory }

impl Pen<'_> {
    fn colour(&self, c: u32, a: f32) { unsafe { self.brush.SetColor(&rgb(c, a)); } }
    fn fill(&self, r: &D2D_RECT_F, c: u32, a: f32) { self.colour(c, a); unsafe { self.dc.FillRectangle(r, self.brush); } }
    fn round(&self, left: f32, top: f32, w: f32, h: f32, r: f32, c: u32, a: f32) {
        self.colour(c, a);
        unsafe { self.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left, top, right: left + w, bottom: top + h }, radiusX: r, radiusY: r }, self.brush); }
    }
    fn layout(&self, t: &str, px: f32, bold: bool, max: f32) -> Result<IDWriteTextLayout> {
        unsafe {
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let f = self.text.CreateTextFormat(w!("Segoe UI"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px, w!("en-us"))?;
            Ok(self.text.CreateTextLayout(&HSTRING::from(t), &f, max.max(1.0), 1000.0)?)
        }
    }
    fn write(&self, t: &IDWriteTextLayout, x: f32, y: f32, c: u32) {
        self.colour(c, 1.0);
        unsafe { self.dc.DrawTextLayout(Vector2 { X: x, Y: y }, t, self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE); }
    }
    /// White text on a dark rounded box whose top-left corner is at x, y.
    fn pill(&self, t: &IDWriteTextLayout, x: f32, y: f32, px: f32, py: f32, r: f32, a: f32) {
        let (w, h) = size(t).unwrap_or_default();
        self.round(x, y, w + 2.0 * px, h + 2.0 * py, r, if a > 0.8 { 0x181818 } else { 0 }, a);
        self.write(t, x + px, y + py, 0xffffff);
    }
    /// "Keep holding to record", with a bar that fills.
    fn hold(&self, f: f32, k: f32, w: f32) -> Result<()> {
        let t = self.layout("Keep holding to record", 13.0 * k, true, w)?;
        let (tw, th) = size(&t)?;
        let (gap, dot, track) = (10.0 * k, 10.0 * k, 150.0 * k);
        let (bw, bh) = (28.0 * k + dot + gap + tw + gap + track, th + 16.0 * k);
        let (x, y) = ((w - bw) / 2.0, 28.0 * k);
        let mid = y + bh / 2.0;
        self.round(x, y, bw, bh, bh / 2.0, 0x181818, 0.86);
        self.round(x + 14.0 * k, mid - dot / 2.0, dot, dot, dot / 2.0, 0xff3b30, 1.0);
        self.write(&t, x + 14.0 * k + dot + gap, y + 8.0 * k, 0xffffff);
        let tx = x + bw - 14.0 * k - track;
        self.round(tx, mid - 2.0 * k, track, 4.0 * k, 2.0 * k, 0xffffff, 0.2);
        self.round(tx, mid - 2.0 * k, track * f.clamp(0.0, 1.0), 4.0 * k, 2.0 * k, 0xff3b30, 1.0);
        Ok(())
    }
    /// 17×17 pixels around the mouse, eight times as big, with where it is and the colour there.
    fn loupe(&self, frame: &ID2D1Bitmap1, m: (i32, i32), k: f32, screen: (i32, i32), at: (i32, i32), flip: &mut (bool, bool)) -> Result<()> {
        const N: i32 = 17;
        let cell = 8.0 * k;
        let s = N as f32 * cell;
        let pad = 8.0 * k;
        let (bw, bh) = (s + 2.0 * pad, s + 60.0 * k);
        let (x, y) = loupe_at(m, (bw, bh), screen, 22.0 * k, flip);
        self.round(x, y, bw, bh, 12.0 * k, 0x181818, 0.94);
        let (ix, iy) = (x + pad, y + pad);
        self.fill(&D2D_RECT_F { left: ix, top: iy, right: ix + s, bottom: iy + s }, 0, 1.0);
        // Only the part of the 17×17 that's on the screen.
        let (l, t) = (m.0 - N / 2, m.1 - N / 2);
        let (l1, t1, r1, b1) = (l.max(0), t.max(0), (l + N).min(screen.0), (t + N).min(screen.1));
        if r1 > l1 && b1 > t1 {
            let dst = D2D_RECT_F { left: ix + (l1 - l) as f32 * cell, top: iy + (t1 - t) as f32 * cell, right: ix + (r1 - l) as f32 * cell, bottom: iy + (b1 - t) as f32 * cell };
            let src = D2D_RECT_F { left: l1 as f32, top: t1 as f32, right: r1 as f32, bottom: b1 as f32 };
            unsafe { self.dc.DrawBitmap(frame, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&src), None); }
        }
        let c = (N / 2) as f32 * cell;
        self.colour(0xffffff, 0.9);
        unsafe { self.dc.DrawRectangle(&D2D_RECT_F { left: ix + c, top: iy + c, right: ix + c + cell, bottom: iy + c + cell }, self.brush, k, None); }
        let where_ = self.layout(&format!("{}, {}", m.0, m.1), 12.0 * k, true, s)?;
        let ty = iy + s + 6.0 * k;
        self.write(&where_, ix, ty, 0xffffff);
        // The pixels are on the graphics card; the colour is known once they've been read back, a moment later.
        if let Some(c) = COLOUR.get().and_then(|f| f(at, m)) {
            let (tw, th) = size(&where_)?;
            self.round(ix + tw + 6.0 * k, ty + (th - 10.0 * k) / 2.0, 10.0 * k, 10.0 * k, 3.0 * k, c, 1.0);
            self.write(&self.layout(&format!("#{c:06X}"), 12.0 * k, false, s)?, ix + tw + 20.0 * k, ty, 0xffffff);
        }
        self.write(&self.layout("C copy colour", 12.0 * k, false, s)?, ix, ty + 18.0 * k, 0xbbbbbb);
        Ok(())
    }
}

type ColourAt = Box<dyn Fn((i32, i32), (i32, i32)) -> Option<u32> + Send + Sync>;
/// The colour (0xRRGGBB) of a pixel on the screen at a corner, once the frames are in memory.
pub static COLOUR: OnceLock<ColourAt> = OnceLock::new();

fn size(t: &IDWriteTextLayout) -> Result<(f32, f32)> {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe { t.GetMetrics(&mut m)?; }
    Ok((m.width, m.height))
}

fn rgb(c: u32, a: f32) -> D2D1_COLOR_F { D2D1_COLOR_F { r: (c >> 16 & 255) as f32 / 255.0, g: (c >> 8 & 255) as f32 / 255.0, b: (c & 255) as f32 / 255.0, a } }

fn bitmap(o: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        dpiX: 96.0, dpiY: 96.0, bitmapOptions: o, ..Default::default()
    }
}

pub fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe { let _ = GetCursorPos(&mut p); }
    (p.x, p.y)
}

/// Gives a window the keyboard. Windows only lets the program that got the last key press do that, so when the capture
/// came from somewhere else (a script, the tray) a tap of Alt stands in for one, as Tauri's own set_focus does.
unsafe fn foreground(hwnd: HWND) {
    if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd { return; }
    let alt = |up: bool| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_MENU, dwFlags: if up { KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP } else { KEYEVENTF_EXTENDEDKEY }, ..Default::default() } } };
    SendInput(&[alt(false), alt(true)], size_of::<INPUT>() as i32);
    let _ = SetForegroundWindow(hwnd);
}
