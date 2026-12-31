// What the shutter (shutter.rs) does with the mouse and keys, without any window: hover a window, drag an area, click,
// cancel, or hand over to the picker page. Everything is in physical pixels, measured from the screen's top-left corner.
// The rules match src/picker/main.ts, so a capture feels the same whichever of the two is up.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::capture::WinInfo;
use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }

#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize)]
pub struct Mods { pub ctrl: bool, pub shift: bool, pub alt: bool }

/// A key press the page gets as if it had been typed there.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct Key { pub key: String, pub code: String, #[serde(flatten)] pub mods: Mods }

/// What the picker page needs to carry on from where the shutter stopped.
#[derive(Clone, PartialEq, Debug, Default, Serialize)]
pub struct Handoff {
    pub mouse: Option<(i32, i32)>,
    pub rect: Option<Rect>,
    /// The window that was clicked, so it's captured whole.
    pub window: Option<u32>,
    pub mods: Mods,
    pub keys: Vec<Key>,
}

#[derive(PartialEq, Debug)]
pub enum Out { Nothing, Redraw, Handoff(Handoff), Key(Key), Cancel }

struct Drag { x0: i32, y0: i32, moved: bool }

pub struct Model {
    pub size: (i32, i32),
    pub origin: (i32, i32),
    pub scale: f32,
    /// None until the windows have been listed.
    pub windows: Option<Vec<WinInfo>>,
    pub mouse: Option<(i32, i32)>,
    pub sel: Option<Rect>,
    drag: Option<Drag>,
    /// A click made before the windows were listed: what it hit is only known then.
    click: Option<(i32, i32, Mods)>,
    /// Handed over: the picture stays as it is until the page's window covers it, and keys go straight to the page.
    pub done: bool,
}

impl Model {
    pub fn new(origin: (i32, i32), size: (i32, i32), scale: f32) -> Self {
        Model { size, origin, scale, windows: None, mouse: None, sel: None, drag: None, click: None, done: false }
    }

    fn win_at(&self, (x, y): (i32, i32)) -> Option<&WinInfo> {
        let (gx, gy) = (self.origin.0 + x, self.origin.1 + y);
        self.windows.iter().flatten().find(|w| gx >= w.x && gy >= w.y && gx < w.x + w.width as i32 && gy < w.y + w.height as i32)
    }

    /// The part of a window that's on this screen.
    fn local(&self, w: &WinInfo) -> Rect {
        let (x0, y0) = ((w.x - self.origin.0).max(0), (w.y - self.origin.1).max(0));
        let x1 = (w.x - self.origin.0 + w.width as i32).min(self.size.0);
        let y1 = (w.y - self.origin.1 + w.height as i32).min(self.size.1);
        Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }

    /// The area to leave bright: what's being dragged, or the window under the mouse.
    pub fn lit(&self) -> Option<Rect> {
        if self.sel.is_some() || self.drag.is_some() { return self.sel; }
        self.win_at(self.mouse?).map(|w| self.local(w))
    }

    pub fn loupe(&self) -> bool { self.mouse.is_some() && !self.done }
    pub fn dragging(&self) -> bool { self.drag.is_some() }

    pub fn list(&mut self, windows: Vec<WinInfo>) -> Out {
        self.windows = Some(windows);
        match self.click.take() { Some((x, y, mods)) if !self.done => self.clicked(x, y, mods), _ => Out::Redraw }
    }

    pub fn moved(&mut self, x: i32, y: i32) -> Out {
        if self.done || self.click.is_some() { return Out::Nothing; }
        self.mouse = Some((x, y));
        if let Some(d) = &mut self.drag {
            let (dx, dy) = (x - d.x0, y - d.y0);
            if (dx.abs() + dy.abs()) as f32 > 3.0 * self.scale { d.moved = true; }
            if d.moved { self.sel = Some(Rect { x: d.x0.min(x), y: d.y0.min(y), w: dx.abs(), h: dy.abs() }); }
        }
        Out::Redraw
    }

    pub fn left(&mut self) -> Out {
        if self.done || self.drag.is_some() { return Out::Nothing; }
        self.mouse = None;
        Out::Redraw
    }

    pub fn down(&mut self, x: i32, y: i32) -> Out {
        if self.done || self.click.is_some() { return Out::Nothing; }
        self.mouse = Some((x, y));
        self.sel = None;
        self.drag = Some(Drag { x0: x, y0: y, moved: false });
        Out::Redraw
    }

    pub fn up(&mut self, x: i32, y: i32, mods: Mods) -> Out {
        if self.done || self.drag.is_none() { return Out::Nothing; }
        self.moved(x, y);
        if !self.drag.take().is_some_and(|d| d.moved) {
            if self.windows.is_none() { self.click = Some((x, y, mods)); return Out::Redraw; }
            return self.clicked(x, y, mods);
        }
        self.chosen(None, mods)
    }

    /// A click takes the window there, or the whole screen when there's none.
    fn clicked(&mut self, x: i32, y: i32, mods: Mods) -> Out {
        let hit = self.win_at((x, y)).map(|w| (w.id, self.local(w)));
        self.sel = Some(hit.map(|h| h.1).unwrap_or(Rect { x: 0, y: 0, w: self.size.0, h: self.size.1 }));
        self.chosen(hit.map(|h| h.0), mods)
    }

    fn chosen(&mut self, window: Option<u32>, mods: Mods) -> Out {
        // Too small to mean anything: back to choosing.
        let least = 3.0 * self.scale;
        if self.sel.is_none_or(|r| (r.w as f32) < least || (r.h as f32) < least) { self.sel = None; return Out::Redraw; }
        self.finish(Handoff { mouse: self.mouse, rect: self.sel, window, mods, keys: vec![] })
    }

    /// The mouse was taken away mid-drag (another program came to the front).
    pub fn lost(&mut self) -> Out {
        if self.done || self.drag.take().is_none() { return Out::Nothing; }
        self.sel = None;
        Out::Redraw
    }

    pub fn right(&mut self) -> Out {
        if self.done { return Out::Nothing; }
        if self.drag.take().is_some() { self.sel = None; return Out::Redraw; }
        Out::Cancel
    }

    /// `vk`: a Windows virtual-key code.
    pub fn key(&mut self, vk: u16, mods: Mods) -> Out {
        if vk == 0x1B {
            if self.done { return Out::Key(Key { key: "Escape".into(), code: "Escape".into(), mods }); }
            if self.drag.take().is_some() { self.sel = None; return Out::Redraw; }
            return Out::Cancel;
        }
        let Some(k) = dom_key(vk, mods) else { return Out::Nothing };
        if self.done { return Out::Key(k); }
        // Digits and arrows only mean something once there's a selection, and then the page has the keyboard.
        if self.drag.is_some() || self.click.is_some() || !(k.code.starts_with("Key") || k.code == "Enter") { return Out::Nothing; }
        self.finish(Handoff { mouse: self.mouse, mods, keys: vec![k], ..Default::default() })
    }

    /// Hand over as things stand (the shutter can't carry on, or the capture key was pressed again).
    pub fn give_up(&mut self) -> Out {
        if self.done { return Out::Nothing; }
        self.drag = None; self.sel = None; self.click = None;
        self.finish(Handoff { mouse: self.mouse, ..Default::default() })
    }

    fn finish(&mut self, h: Handoff) -> Out { self.done = true; Out::Handoff(h) }
}

fn dom_key(vk: u16, mods: Mods) -> Option<Key> {
    let (key, code) = match vk {
        0x0D => ("Enter".to_string(), "Enter".to_string()),
        0x25 => ("ArrowLeft".into(), "ArrowLeft".into()),
        0x26 => ("ArrowUp".into(), "ArrowUp".into()),
        0x27 => ("ArrowRight".into(), "ArrowRight".into()),
        0x28 => ("ArrowDown".into(), "ArrowDown".into()),
        0x30..=0x39 => { let c = (vk as u8 as char).to_string(); (c.clone(), format!("Digit{c}")) }
        0x41..=0x5A => {
            let c = vk as u8 as char;
            (if mods.shift { c.to_string() } else { c.to_ascii_lowercase().to_string() }, format!("Key{c}"))
        }
        _ => return None,
    };
    Some(Key { key, code, mods })
}

/// A turned screen's picture comes the way the panel sees it (`w`×`h`); this maps it to the way the desktop shows it.
/// `rot` is DXGI_MODE_ROTATION (2 = 90°, 3 = 180°, 4 = 270°). Row-major [m11, m12, m21, m22, dx, dy].
pub fn upright(rot: i32, w: f32, h: f32) -> [f32; 6] {
    match rot {
        2 => [0.0, 1.0, -1.0, 0.0, h, 0.0],
        3 => [-1.0, 0.0, 0.0, -1.0, w, h],
        4 => [0.0, -1.0, 1.0, 0.0, 0.0, w],
        _ => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    }
}

/// Where the loupe goes: beside the mouse, changing sides only when it would run off the screen.
pub fn loupe_at(mouse: (i32, i32), box_size: (f32, f32), screen: (i32, i32), off: f32, flip: &mut (bool, bool)) -> (f32, f32) {
    let side = |m: i32, b: f32, s: i32, f: &mut bool| {
        let m = m as f32;
        if !*f && m + off + b > s as f32 { *f = true; } else if *f && m - off - b < 0.0 { *f = false; }
        if *f { m - off - b } else { m + off }
    };
    (side(mouse.0, box_size.0, screen.0, &mut flip.0).round(), side(mouse.1, box_size.1, screen.1, &mut flip.1).round())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods { ctrl: false, shift: false, alt: false };

    fn win(id: u32, x: i32, y: i32, width: u32, height: u32) -> WinInfo { WinInfo { id, title: String::new(), app: String::new(), x, y, width, height } }
    /// A 1000×800 screen left of the main one, with a small window over a bigger one.
    fn model() -> Model {
        let mut m = Model::new((-1000, 0), (1000, 800), 1.0);
        m.list(vec![win(1, -900, 100, 200, 200), win(2, -950, 50, 1200, 500)]);
        m
    }
    fn handed(o: Out) -> Handoff { match o { Out::Handoff(h) => h, o => panic!("not handed over: {o:?}") } }

    #[test]
    fn dragging_up_and_left_gives_a_normal_rect() {
        let mut m = model();
        m.down(500, 400);
        m.moved(300, 350);
        assert_eq!(m.lit(), Some(Rect { x: 300, y: 350, w: 200, h: 50 }));
        let h = handed(m.up(300, 350, Mods { shift: true, ..NONE }));
        assert_eq!((h.rect, h.window, h.mods.shift, h.mouse), (Some(Rect { x: 300, y: 350, w: 200, h: 50 }), None, true, Some((300, 350))));
    }

    #[test]
    fn a_click_before_the_windows_are_listed_waits_for_them() {
        let windows = model().windows.unwrap();
        let mut m = Model::new((-1000, 0), (1000, 800), 1.0);
        m.down(150, 150);
        assert_eq!(m.up(150, 150, Mods { shift: true, ..NONE }), Out::Redraw);
        // Nothing else counts meanwhile, except giving up.
        m.moved(700, 700);
        m.down(700, 700);
        let h = handed(m.list(windows));
        assert_eq!((h.window, h.rect, h.mods.shift), (Some(1), Some(Rect { x: 100, y: 100, w: 200, h: 200 }), true));
        let mut m = Model::new((0, 0), (1000, 800), 1.0);
        m.down(5, 5);
        m.up(5, 5, NONE);
        assert_eq!(m.key(0x1B, NONE), Out::Cancel);
    }

    #[test]
    fn a_drag_does_not_wait_for_the_windows() {
        let mut m = Model::new((0, 0), (1000, 800), 1.0);
        m.down(10, 10);
        assert_eq!(handed(m.up(110, 60, NONE)).rect, Some(Rect { x: 10, y: 10, w: 100, h: 50 }));
    }

    #[test]
    fn release_uses_its_own_position() {
        let mut m = model();
        m.down(10, 10);
        assert_eq!(handed(m.up(110, 60, NONE)).rect, Some(Rect { x: 10, y: 10, w: 100, h: 50 }));
    }

    #[test]
    fn a_click_takes_the_front_window_and_cuts_it_to_the_screen() {
        let mut m = model();
        m.moved(150, 150);
        assert_eq!(m.lit(), Some(Rect { x: 100, y: 100, w: 200, h: 200 }));
        m.down(60, 60);
        let h = handed(m.up(61, 60, NONE));
        assert_eq!((h.window, h.rect), (Some(2), Some(Rect { x: 50, y: 50, w: 950, h: 500 })));
    }

    #[test]
    fn a_click_on_nothing_takes_the_whole_screen() {
        let mut m = model();
        m.down(500, 700);
        let h = handed(m.up(500, 700, NONE));
        assert_eq!((h.window, h.rect), (None, Some(Rect { x: 0, y: 0, w: 1000, h: 800 })));
    }

    #[test]
    fn a_sliver_is_dropped_and_you_can_drag_again() {
        let mut m = model();
        m.down(100, 100);
        assert_eq!(m.up(300, 101, NONE), Out::Redraw);
        assert_eq!(m.sel, None);
        m.down(100, 100);
        assert!(matches!(m.up(300, 300, NONE), Out::Handoff(_)));
    }

    #[test]
    fn small_moves_count_as_a_click_at_any_scale() {
        let mut m = Model::new((0, 0), (3840, 2160), 2.0);
        m.list(vec![]);
        m.down(100, 100);
        assert_eq!(handed(m.up(103, 103, NONE)).rect, Some(Rect { x: 0, y: 0, w: 3840, h: 2160 }));
    }

    #[test]
    fn escape_and_right_click_stop_a_drag_first_then_cancel() {
        let mut m = model();
        m.down(100, 100); m.moved(200, 200);
        assert_eq!(m.key(0x1B, NONE), Out::Redraw);
        assert_eq!(m.sel, None);
        assert_eq!(m.up(200, 200, NONE), Out::Nothing);
        assert_eq!(m.key(0x1B, NONE), Out::Cancel);
        m.down(100, 100);
        assert_eq!(m.right(), Out::Redraw);
        assert_eq!(m.right(), Out::Cancel);
    }

    #[test]
    fn keys_hand_over_and_later_ones_are_passed_on() {
        let mut m = model();
        m.moved(150, 150);
        assert_eq!(m.key(0x10, NONE), Out::Nothing); // Shift on its own
        assert_eq!(m.key(0x31, NONE), Out::Nothing); // a digit with nothing selected
        let h = handed(m.key(0x46, NONE));
        assert_eq!((h.keys[0].key.as_str(), h.keys[0].code.as_str(), h.rect), ("f", "KeyF", None));
        assert!(matches!(m.key(0x0D, NONE), Out::Key(k) if k.key == "Enter"));
        assert!(matches!(m.key(0x1B, NONE), Out::Key(k) if k.key == "Escape"));
        assert_eq!(m.moved(5, 5), Out::Nothing);
        assert_eq!(m.up(5, 5, NONE), Out::Nothing);
    }

    #[test]
    fn enter_pressed_right_after_a_drag_is_kept() {
        let mut m = model();
        m.down(10, 10);
        m.up(210, 210, NONE);
        assert!(matches!(m.key(0x0D, Mods { shift: true, ..NONE }), Out::Key(k) if k.key == "Enter" && k.mods.shift));
    }

    #[test]
    fn losing_the_mouse_ends_the_drag() {
        let mut m = model();
        m.down(10, 10); m.moved(100, 100);
        assert_eq!(m.lost(), Out::Redraw);
        assert_eq!((m.sel, m.up(100, 100, NONE)), (None, Out::Nothing));
    }

    #[test]
    fn upright_matches_the_cpu_rotation() {
        // Each panel pixel's centre must land on the pixel from_bgra puts it in.
        let (w, h) = (3usize, 2usize);
        let mut src = vec![0u8; w * h * 4];
        for i in 0..w * h { src[i * 4] = i as u8; }
        for rot in 1..=4 {
            let (out, dw, _) = crate::capture::from_bgra(&src, w * 4, w, h, rot);
            let m = upright(rot, w as f32, h as f32);
            for i in 0..w * h {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                let (dx, dy) = (x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5]);
                assert_eq!(out[(dy as usize * dw + dx as usize) * 4 + 2], i as u8, "rotation {rot}, pixel {i}");
            }
        }
    }

    #[test]
    fn loupe_stays_on_screen() {
        let mut flip = (false, false);
        assert_eq!(loupe_at((10, 10), (150.0, 190.0), (1000, 800), 22.0, &mut flip), (32.0, 32.0));
        assert_eq!(loupe_at((990, 790), (150.0, 190.0), (1000, 800), 22.0, &mut flip), (818.0, 578.0));
        // It doesn't jump back until it has to.
        assert_eq!(loupe_at((500, 500), (150.0, 190.0), (1000, 800), 22.0, &mut flip), (328.0, 288.0));
        assert_eq!(loupe_at((100, 100), (150.0, 190.0), (1000, 800), 22.0, &mut flip), (122.0, 122.0));
    }

    #[test]
    fn handoff_json_is_what_the_page_reads() {
        let h = Handoff { mouse: Some((5, 6)), rect: Some(Rect { x: 1, y: 2, w: 3, h: 4 }), window: Some(9), mods: Mods { ctrl: true, ..NONE }, keys: vec![Key { key: "f".into(), code: "KeyF".into(), mods: NONE }] };
        assert_eq!(serde_json::to_value(h).unwrap(), serde_json::json!({
            "mouse": [5, 6], "rect": { "x": 1, "y": 2, "w": 3, "h": 4 }, "window": 9, "mods": { "ctrl": true, "shift": false, "alt": false },
            "keys": [{ "key": "f", "code": "KeyF", "ctrl": false, "shift": false, "alt": false }],
        }));
    }
}
