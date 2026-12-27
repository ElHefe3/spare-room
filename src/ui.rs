//! What both windows share: InfraWerf's colours and type, a few controls, and the life of a window.
//! Closing the window leaves the program running beside the clock.
use crate::{grant::State, host, tray::{Cmd, Tray}};
use anyhow::Result;
use egui::{Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Response, RichText, Sense, Stroke, TextStyle, Ui, Widget, vec2};
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};

#[derive(Clone, Copy)]
pub struct Look { pub dark: bool, pub text: Color32, pub muted: Color32, pub bg: Color32, pub panel: Color32, pub inset: Color32, pub border: Color32, pub button: Color32, pub button_border: Color32, pub green: Color32, pub on_green: Color32, pub error: Color32, pub lent: Color32, pub own: Color32, pub board: Color32 }
const fn rgb(h: u32) -> Color32 { Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8) }
pub fn look(ui: &Ui) -> Look { of(ui.visuals().dark_mode) }
fn of(dark: bool) -> Look {
    if dark { Look { dark, text: rgb(0xe6efe9), muted: rgb(0x9fb5a8), bg: rgb(0x121815), panel: rgb(0x1a231f), inset: rgb(0x151d19), border: rgb(0x2a3731), button: rgb(0x1f2a25), button_border: rgb(0x33423a), green: rgb(0x5fd19a), on_green: rgb(0x0d1a13), error: rgb(0xf0a08f), lent: rgb(0xf0ae52), own: rgb(0x71879a), board: rgb(0x22463b) } }
    else { Look { dark, text: rgb(0x2d3e35), muted: rgb(0x5f6f66), bg: rgb(0xf7f9f7), panel: rgb(0xffffff), inset: rgb(0xf0f4ef), border: rgb(0xe3eae2), button: rgb(0xffffff), button_border: rgb(0xd5dfd4), green: rgb(0x367c5b), on_green: Color32::WHITE, error: rgb(0x8f443a), lent: rgb(0xe39a2d), own: rgb(0x93a7b5), board: rgb(0xcfe2d6) } }
}
pub fn bold() -> FontFamily { FontFamily::Name("bold".into()) }

fn dress(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    let folder = std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into())).join("Fonts");
    let mut first = |family: FontFamily, name: &str, file: &str| {
        let mut list = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
        if let Ok(b) = std::fs::read(folder.join(file)) { fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(b))); list.insert(0, name.into()); }
        fonts.families.insert(family, list);
    };
    first(bold(), "ui-bold", "seguisb.ttf");
    first(FontFamily::Proportional, "ui", "segoeui.ttf");
    ctx.set_fonts(fonts);
    ctx.options_mut(|o| o.theme_preference = egui::ThemePreference::System);
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        let l = of(theme == egui::Theme::Dark);
        ctx.style_mut_of(theme, |s| {
            s.text_styles = [(TextStyle::Small, FontId::proportional(12.0)), (TextStyle::Body, FontId::proportional(14.0)), (TextStyle::Button, FontId::proportional(13.5)), (TextStyle::Heading, FontId::new(16.0, bold())), (TextStyle::Monospace, FontId::monospace(12.5))].into();
            s.spacing.item_spacing = vec2(8.0, 7.0);
            s.spacing.button_padding = vec2(11.0, 5.5);
            s.spacing.interact_size.y = 26.0;
            let v = &mut s.visuals;
            (v.weak_text_color, v.panel_fill, v.window_fill, v.extreme_bg_color, v.faint_bg_color) = (Some(l.muted), l.bg, l.panel, l.inset, l.inset);
            (v.error_fg_color, v.selection.bg_fill, v.selection.stroke) = (l.error, l.lent.gamma_multiply(if l.dark { 0.55 } else { 0.7 }), Stroke::new(1.0, l.lent));
            v.slider_trailing_fill = true;
            for (w, fill, line) in [(&mut v.widgets.noninteractive, l.panel, l.border), (&mut v.widgets.inactive, l.button, l.button_border), (&mut v.widgets.hovered, l.inset, l.green), (&mut v.widgets.active, l.border, l.green), (&mut v.widgets.open, l.inset, l.green)] {
                (w.bg_fill, w.weak_bg_fill, w.bg_stroke, w.fg_stroke, w.corner_radius, w.expansion) = (fill, fill, Stroke::new(1.0, line), Stroke::new(1.0, l.text), CornerRadius::same(7), 0.0);
            }
            v.widgets.inactive.bg_fill = if l.dark { l.button_border } else { l.border };
        });
    }
}

pub fn card<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let l = look(ui);
    egui::Frame::new().fill(l.panel).stroke(Stroke::new(1.0, l.border)).corner_radius(11).inner_margin(14).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if !title.is_empty() { ui.heading(title); ui.add_space(2.0); }
        add(ui)
    }).inner
}
pub fn dim(ui: &mut Ui, t: impl Into<String>) -> Response { ui.label(RichText::new(t).small().weak()) }
pub fn warn(ui: &mut Ui, t: &str) {
    let l = look(ui);
    egui::Frame::new().fill(l.lent.gamma_multiply(0.14)).stroke(Stroke::new(1.0, l.lent.gamma_multiply(0.5))).corner_radius(8).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| { ui.set_width(ui.available_width()); ui.label(t); });
}
pub fn main_button(ui: &mut Ui, t: &str) -> Response { let l = look(ui); ui.add(egui::Button::new(RichText::new(t).color(l.on_green).family(bold())).fill(l.green).stroke(Stroke::NONE)) }
pub fn danger(ui: &mut Ui, on: bool, t: &str) -> Response { let l = look(ui); ui.add_enabled(on, egui::Button::new(RichText::new(t).color(l.error)).stroke(Stroke::new(1.0, l.error.gamma_multiply(0.6)))) }
/// A line with a name on the left and a value on the right.
pub fn row(ui: &mut Ui, name: &str, value: impl Into<String>) {
    ui.horizontal(|ui| { ui.label(RichText::new(name).family(bold())); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(value.into())); });
}
pub fn meter(ui: &mut Ui, part: f64) {
    let l = look(ui);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.0), Sense::hover());
    ui.painter().rect_filled(r, 2.5, l.inset);
    let mut f = r;
    f.set_width(r.width() * part.clamp(0.0, 1.0) as f32);
    ui.painter().rect_filled(f, 2.5, l.lent);
}
pub fn dot(ui: &mut Ui, s: State) {
    let l = look(ui);
    let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    ui.painter().circle_filled(r.center(), 5.0, match s { State::Off => l.muted, State::Running => l.green, _ => l.lent });
}
pub struct Switch<'a>(pub &'a mut bool, pub &'a str);
impl Widget for Switch<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        let l = look(ui);
        let (r, mut a) = ui.allocate_exact_size(vec2(42.0, 23.0), Sense::click());
        if a.clicked() { *self.0 = !*self.0; a.mark_changed(); }
        a.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *self.0, self.1));
        let t = ui.ctx().animate_bool(a.id, *self.0);
        ui.painter().rect(r, 11.5, if *self.0 { l.green } else { l.button_border }, if a.has_focus() { Stroke::new(2.0, l.lent) } else { Stroke::NONE }, egui::StrokeKind::Outside);
        ui.painter().circle_filled(egui::pos2(egui::lerp(r.left() + 11.5..=r.right() - 11.5, t), r.center().y), 8.5, Color32::WHITE);
        a
    }
}

/// What a program's window does.
pub trait Page {
    fn ui(&mut self, ui: &mut Ui);
    /// Called at least twice a second while the window is open.
    fn tick(&mut self, ctx: &Context);
    /// Only in development builds: a line typed into the console.
    fn command(&mut self, _line: &str) -> String { String::new() }
}
struct Shell<P> { page: P, tray: Rc<Tray>, only: Rc<host::Only>, quit: Rc<Cell<bool>>, state: Rc<dyn Fn() -> (State, &'static str)>, stop: Rc<dyn Fn()>, typed: Rc<Typed> }
type Typed = std::sync::mpsc::Receiver<String>;
impl<P: Page> eframe::App for Shell<P> {
    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.tray.show((self.state)());
        let front = |ctx: &Context| { ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false)); ctx.send_viewport_cmd(egui::ViewportCommand::Focus); };
        if self.only.asked() { front(ctx); }
        match self.tray.chosen() { Some(Cmd::Open) => front(ctx), Some(Cmd::Stop) => (self.stop)(), Some(Cmd::Quit) => { self.quit.set(true); ctx.send_viewport_cmd(egui::ViewportCommand::Close); } None => {} }
        while let Ok(l) = self.typed.try_recv() {
            if let Some(p) = l.strip_prefix("shot ") {
                let p = p.trim().to_string();
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |i: Arc<egui::ColorImage>| { save_ppm(&p, &i); println!("shot {p}"); })));
            } else if l == "close" { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
            else { println!("{}", self.page.command(&l)); }
        }
        self.page.tick(ctx);
        ctx.request_repaint_after(Duration::from_millis(if cfg!(debug_assertions) { 150 } else { 500 }));
    }
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) { self.page.ui(ui); }
}
pub fn save_ppm(path: &str, i: &egui::ColorImage) {
    let mut b = format!("P6 {} {} 255\n", i.resolution()[0], i.resolution()[1]).into_bytes();
    b.extend(i.pixels().iter().flat_map(|c| [c.r(), c.g(), c.b()]));
    let _ = std::fs::write(path, b);
}

/// Runs until Quit: shows the window, and waits beside the clock while it is closed.
pub fn live<P: Page + 'static>(title: &'static str, size: [f32; 2], only: host::Only, can_stop: bool, state: impl Fn() -> (State, &'static str) + 'static, stop: impl Fn() + 'static, page: impl Fn(&Context) -> P + 'static) -> Result<()> {
    let (tray, only, quit) = (Rc::new(Tray::new(can_stop)), Rc::new(only), Rc::new(Cell::new(false)));
    let (state, stop, page): (Rc<dyn Fn() -> (State, &'static str)>, Rc<dyn Fn()>, _) = (Rc::new(state), Rc::new(stop), Rc::new(page));
    let (tx, typed) = std::sync::mpsc::channel();
    if cfg!(debug_assertions) { std::thread::spawn(move || { for l in std::io::stdin().lines().map_while(Result::ok) { let _ = tx.send(l); } }); }
    let typed = Rc::new(typed);
    let mut show = !std::env::args().any(|a| a == "--quiet");
    while !quit.get() {
        if show {
            show = false;
            let o = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default().with_title(title).with_inner_size(size).with_min_inner_size([420.0, 420.0]).with_icon(egui::IconData { rgba: crate::tray::picture([80, 220, 140]), width: 32, height: 32 }),
                persist_window: false, ..Default::default()
            };
            let (tray, only, quit, state, stop, typed, page) = (tray.clone(), only.clone(), quit.clone(), state.clone(), stop.clone(), typed.clone(), page.clone());
            eframe::run_native(title, o, Box::new(move |cc| { dress(&cc.egui_ctx); Ok(Box::new(Shell { page: page(&cc.egui_ctx), tray, only, quit, state, stop, typed })) })).map_err(|e| anyhow::anyhow!("The window did not open: {e}"))?;
            // the graphics driver stays loaded, but what it no longer touches can go back to Windows
            unsafe { windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet(windows_sys::Win32::System::Threading::GetCurrentProcess()); }
            continue;
        }
        Tray::wait();
        tray.show(state());
        if only.asked() { show = true; }
        match tray.chosen() { Some(Cmd::Open) => show = true, Some(Cmd::Stop) => stop(), Some(Cmd::Quit) => quit.set(true), None => {} }
        if let Ok(l) = typed.try_recv() && l == "open" { show = true; }
    }
    Ok(())
}
