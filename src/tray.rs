//! The icon beside the clock. It is there whenever the program runs, and is lit while a machine is on.
use crate::grant::State;
use std::cell::Cell;
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent, menu::{Menu, MenuEvent, MenuItem}};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn icon(c: [u8; 3]) -> Icon { Icon::from_rgba(picture(c), 32, 32).unwrap() }
/// The room: a frame with something in it, 32 by 32.
pub fn picture(c: [u8; 3]) -> Vec<u8> {
    let mut p = vec![0u8; 32 * 32 * 4];
    for y in 0..32usize { for x in 0..32usize {
        let frame = (3..29).contains(&x) && (3..29).contains(&y) && !((6..26).contains(&x) && (6..26).contains(&y));
        let room = (9..23).contains(&x) && (12..23).contains(&y);
        if frame || room { let q = if frame { [235, 235, 240] } else { c }; p[(y * 32 + x) * 4..][..4].copy_from_slice(&[q[0], q[1], q[2], 255]); }
    } }
    p
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmd { Open, Stop, Quit }

pub struct Tray { icon: Option<TrayIcon>, open: MenuItem, stop: MenuItem, quit: MenuItem, shown: Cell<Option<(State, &'static str)>> }
impl Tray {
    pub fn new(can_stop: bool) -> Self {
        let (open, stop, quit) = (MenuItem::new("Open", true, None), MenuItem::new("Stop the machine now", true, None), MenuItem::new("Quit", true, None));
        let menu = Menu::new();
        let _ = menu.append(&open);
        if can_stop { let _ = menu.append(&stop); }
        let _ = menu.append(&quit);
        let icon = TrayIconBuilder::new().with_menu(Box::new(menu)).with_menu_on_left_click(false).with_icon(icon([120, 125, 135])).build().ok();
        Self { icon, open, stop, quit, shown: Cell::new(None) }
    }
    /// What was chosen since the last call. Works with and without a window open.
    pub fn chosen(&self) -> Option<Cmd> {
        while let Ok(e) = TrayIconEvent::receiver().try_recv() { if let TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = e { return Some(Cmd::Open); } }
        let e = MenuEvent::receiver().try_recv().ok()?;
        if e.id == *self.open.id() { Some(Cmd::Open) } else if e.id == *self.stop.id() { Some(Cmd::Stop) } else if e.id == *self.quit.id() { Some(Cmd::Quit) } else { None }
    }
    pub fn show(&self, s: (State, &'static str)) {
        let Some(i) = &self.icon else { return };
        if self.shown.replace(Some(s)) == Some(s) { return; }
        let _ = i.set_icon(Some(icon(match s.0 { State::Off => [120, 125, 135], State::Paused => [240, 180, 60], _ => [80, 220, 140] })));
        let _ = i.set_tooltip(Some(s.1));
    }
    /// Lets Windows deliver clicks on the icon for up to half a second.
    pub fn wait() {
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 500, QS_ALLINPUT);
            let mut m = std::mem::zeroed();
            while PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 { TranslateMessage(&m); DispatchMessageW(&m); }
        }
    }
}
