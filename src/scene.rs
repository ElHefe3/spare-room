//! The PC as an open case, drawn with egui's own painter. The view never moves. Lent parts are
//! amber and glow with use; the owner's are blue-grey and see-through. A click lends or takes back.
use crate::{grant::{Now, Pc, Rules}, ui::{Look, bold}};
use egui::{Color32, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, vec2};

type V = [f32; 3];
const EYE: V = [0.0, 8.4, 8.0];
const AT: V = [0.0, 0.1, -0.2];
fn sub(a: V, b: V) -> V { [a[0] - b[0], a[1] - b[1], a[2] - b[2]] }
fn dot(a: V, b: V) -> f32 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] }
fn unit(a: V) -> V { let l = dot(a, a).sqrt(); [a[0] / l, a[1] / l, a[2] / l] }
fn cross(a: V, b: V) -> V { [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]] }

struct View { rect: Rect, scale: f32, f: V, r: V, u: V }
impl View {
    fn new(rect: Rect) -> Self {
        let f = unit(sub(AT, EYE));
        let r = unit(cross(f, [0.0, 1.0, 0.0]));
        // the case is about 10 wide and 6.4 high as seen from here
        Self { rect, scale: (rect.width() / 1.04).min(rect.height() / 0.62), f, r, u: cross(r, f) }
    }
    fn at(&self, p: V) -> Pos2 {
        let d = sub(p, EYE);
        let z = dot(d, self.f);
        self.rect.center() + vec2(dot(d, self.r), -dot(d, self.u)) / z * self.scale
    }
}
fn shade(c: Color32, k: f32) -> Color32 { let f = |v: u8| (v as f32 * k).min(255.0) as u8; Color32::from_rgba_premultiplied(f(c.r()), f(c.g()), f(c.b()), c.a()) }

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Part { Core(u32), Ram(u32), Disc(u32), Gpu }

struct Scene<'a> { v: View, ui: &'a Ui, hot: Option<Part>, pointer: Option<Pos2>, under: Option<Part> }
impl Scene<'_> {
    fn face(&mut self, pts: Vec<Pos2>, c: Color32, part: Option<Part>) {
        // seen almost edge-on a face is thinner than a pixel, and its outline would shoot off as a long spike
        let (a, b) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.x), b.max(p.x)));
        if b - a < 1.5 { return; }
        if let (Some(p), Some(part)) = (self.pointer, part) && inside(&pts, p) { self.under = Some(part); }
        if b - a > 14.0 { self.ui.painter().add(Shape::convex_polygon(pts, c, Stroke::new(0.6, shade(c, 0.7)))); return; }
        let mut m = egui::Mesh::default(); // plain triangles: smoothing makes those spikes
        for p in &pts { m.colored_vertex(*p, c); }
        for i in 2..pts.len() as u32 { m.add_triangle(0, i - 1, i); }
        self.ui.painter().add(m);
    }
    fn cuboid(&mut self, [x, y, z]: V, [w, h, d]: V, c: Color32, part: Option<Part>) {
        let up = if part.is_some() && self.hot == part { 0.1 } else { 0.0 };
        let (x0, x1, y0, y1, z0, z1) = (x - w / 2.0, x + w / 2.0, y - h / 2.0 + up, y + h / 2.0 + up, z - d / 2.0, z + d / 2.0);
        let q = |s: &Self, p: [V; 4]| p.map(|p| s.v.at(p)).to_vec();
        if x0 > EYE[0] { let f = q(self, [[x0, y0, z0], [x0, y1, z0], [x0, y1, z1], [x0, y0, z1]]); self.face(f, shade(c, 0.6), part); }
        if x1 < EYE[0] { let f = q(self, [[x1, y0, z0], [x1, y1, z0], [x1, y1, z1], [x1, y0, z1]]); self.face(f, shade(c, 0.6), part); }
        let f = q(self, [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]]); self.face(f, shade(c, 0.78), part);
        let f = q(self, [[x0, y1, z0], [x1, y1, z0], [x1, y1, z1], [x0, y1, z1]]); self.face(f, c, part);
    }
    fn disc(&mut self, [x, y, z]: V, r: f32, h: f32, c: Color32, part: Part) {
        let y = if self.hot == Some(part) { y + 0.06 } else { y };
        let ring = |s: &Self, y: f32, r: f32| (0..40).map(|i| { let a = i as f32 / 40.0 * std::f32::consts::TAU; s.v.at([x + a.cos() * r, y, z + a.sin() * r]) }).collect::<Vec<_>>();
        let (low, top) = (ring(self, y, r), ring(self, y + h, r));
        let side = hull(low.iter().chain(&top).copied().collect());
        self.face(side, shade(c, 0.7), Some(part));
        self.face(top, c, Some(part));
        let hole = ring(self, y + h, r * 0.16);
        self.face(hole, shade(c, 0.55), Some(part));
    }
    fn text(&self, t: &str, p: V, c: Color32) { self.ui.painter().text(self.v.at(p), egui::Align2::CENTER_CENTER, t, FontId::new((self.v.scale * 0.0165).clamp(10.0, 15.0), bold()), c); }
}
fn inside(p: &[Pos2], q: Pos2) -> bool {
    let mut sign = 0.0f32;
    for i in 0..p.len() {
        let (a, b) = (p[i], p[(i + 1) % p.len()]);
        let c = (b.x - a.x) * (q.y - a.y) - (b.y - a.y) * (q.x - a.x);
        if c != 0.0 { if sign * c < 0.0 { return false; } sign = c; }
    }
    true
}
fn hull(mut p: Vec<Pos2>) -> Vec<Pos2> {
    p.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    let half = |it: &mut dyn Iterator<Item = Pos2>| { let mut h: Vec<Pos2> = vec![]; for q in it { while h.len() > 1 && { let (a, b) = (h[h.len() - 2], h[h.len() - 1]); (b.x - a.x) * (q.y - a.y) - (b.y - a.y) * (q.x - a.x) <= 0.0 } { h.pop(); } h.push(q); } h.pop(); h };
    let mut a = half(&mut p.iter().copied());
    a.extend(half(&mut p.iter().rev().copied()));
    a
}

pub const DISC_GB: u32 = 10;
fn most_ram(pc: Pc) -> u32 { pc.ram_mb / 4 * 3 / 512 * 512 }
fn stick(pc: Pc) -> u32 { ((pc.ram_mb as f32 / 8.0 / 512.0).round() as u32 * 512).max(512) }

/// What a click on a part changes. None: the part always stays the owner's.
pub fn click(part: Part, r: &Rules, pc: Pc) -> Option<Rules> {
    let mut n = r.clone();
    match part {
        Part::Core(i) => { if i + 1 >= pc.cores { return None; } n.cores = if r.cores == i + 1 { i.max(1) } else { i + 1 }; }
        Part::Ram(i) => {
            let s = stick(pc);
            if i * s >= most_ram(pc) { return None; }
            let v = ((i + 1) * s).min(most_ram(pc));
            n.ram_mb = if r.ram_mb > i * s && r.ram_mb <= v { (i * s).max(512) } else { v };
        }
        Part::Disc(i) => { let v = (i + 1) * DISC_GB; n.storage_gb = if r.storage_gb == v { (i * DISC_GB).max(1) } else { v }; }
        Part::Gpu => n.gpu = !r.gpu,
    }
    Some(n)
}
fn say(part: Part, r: &Rules, pc: Pc) -> String {
    let lent = |b: bool| if b { "lent" } else { "yours" };
    if click(part, r, pc).is_none() { return "This part always stays yours".into(); }
    match part {
        Part::Core(i) => format!("Core {}: {}", i + 1, lent(r.cores > i)),
        Part::Ram(i) => format!("Memory stick {}: {}. A click makes it {:.1} GB in total", i + 1, lent(r.ram_mb > i * stick(pc)), click(part, r, pc).unwrap().ram_mb as f32 / 1024.0),
        Part::Disc(i) => format!("Storage disc {}: {}. A click makes it {} GB in total", i + 1, lent(r.storage_gb > i * DISC_GB), click(part, r, pc).unwrap().storage_gb),
        Part::Gpu => format!("Graphics card: {}", lent(r.gpu)),
    }
}

/// Draws the case and returns the part that was clicked.
pub fn show(ui: &mut Ui, height: f32, r: &Rules, pc: Pc, now: &Now, on: bool, l: Look) -> Option<Part> {
    let (rect, resp): (Rect, Response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let id = resp.id.with("hot");
    let hot: Option<Part> = ui.data(|d| d.get_temp(id)).flatten();
    let mut s = Scene { v: View::new(rect), ui, hot, pointer: resp.hover_pos(), under: None };
    let use_of = |a: f64, b: f64| if on { (a / b.max(1.0)).clamp(0.0, 1.0) as f32 } else { 0.0 };
    // lent parts brighten with use; the owner's let the board show through
    let paint = |lent: bool, used: f32| if lent { let k = used * 0.55; let m = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * k) as u8; Color32::from_rgb(m(l.lent.r(), 255), m(l.lent.g(), 236), m(l.lent.b(), 170)) } else { l.own.gamma_multiply(0.62) };
    let edge = if l.dark { Color32::from_rgb(52, 66, 60) } else { Color32::from_rgb(190, 204, 194) };

    s.cuboid([0.0, -0.13, 0.0], [9.6, 0.16, 6.2], edge, None);
    s.cuboid([0.0, 0.15, -3.05], [9.6, 0.42, 0.12], edge, None);
    s.cuboid([0.0, -0.03, 0.0], [8.9, 0.04, 5.6], l.board, None);

    s.cuboid([-2.1, 0.35, -1.8], [3.7, 0.55, 1.05], paint(r.gpu, use_of(now.gpu, r.gpu_percent as f64)), Some(Part::Gpu));
    let fan = if r.gpu { shade(l.lent, 0.45) } else { shade(l.own, 0.5) };
    let lift = if hot == Some(Part::Gpu) { 0.1 } else { 0.0 };
    for x in [-3.05, -1.15] { for b in 0..7 {
        let a = b as f32 / 7.0 * std::f32::consts::TAU;
        let p = |r: f32, a: f32| s.v.at([x + a.cos() * r, 0.63 + lift, -1.8 + a.sin() * r]);
        let blade = vec![p(0.07, a), p(0.38, a + 0.12), p(0.38, a + 0.5)];
        s.ui.painter().add(Shape::convex_polygon(blade, fan, Stroke::NONE));
    } }

    let (cols, rows) = { let c = (pc.cores as f32).sqrt().ceil() as u32; (c, pc.cores.div_ceil(c)) };
    let z = 2.6 / cols.max(rows) as f32;
    s.cuboid([-2.6, 0.06, 0.55], [3.0, 0.14, 2.95], shade(edge, 0.85), None);
    for i in 0..pc.cores {
        let (x, y) = (-2.6 + ((i % cols) as f32 - (cols - 1) as f32 / 2.0) * z, 0.55 + ((i / cols) as f32 - (rows - 1) as f32 / 2.0) * z);
        s.cuboid([x, 0.28, y], [z * 0.8, 0.28, z * 0.8], paint(i < r.cores, use_of(now.cpu, r.cpu_percent as f64)), Some(Part::Core(i)));
    }
    // the farthest from the middle first, so that nearer sticks cover them
    let mut order: Vec<u32> = (0..8).collect();
    let x_of = |i: u32| -0.25 + i as f32 * 0.31;
    order.sort_by(|a, b| x_of(*b).abs().total_cmp(&x_of(*a).abs()));
    for i in order {
        s.cuboid([x_of(i), 0.5, 0.55], [0.16, 0.85, 2.7], paint(i * stick(pc) < r.ram_mb, use_of(now.ram_mb as f64, r.ram_mb as f64)), Some(Part::Ram(i)));
    }
    for i in 0..5 { s.disc([3.35, 0.05 + i as f32 * 0.24, 0.55], 1.0, 0.15, paint(i * DISC_GB < r.storage_gb, use_of(now.storage_mb as f64 / 1024.0, r.storage_gb as f64)), Part::Disc(i)); }

    s.cuboid([2.35, 0.25, -1.8], [0.7, 0.5, 0.7], l.own, None);
    let cable: Vec<Pos2> = (0..=24).map(|i| { let t = i as f32 / 24.0; s.v.at([2.7 + t * 2.4, 0.3 + (t * std::f32::consts::PI).sin() * 0.45, -1.8 + t * 0.5]) }).collect();
    s.ui.painter().add(Shape::line(cable.clone(), Stroke::new(s.v.scale * 0.009, shade(l.own, 0.8))));
    let busy = if on { ((now.up_mbps + now.down_mbps) / 5.0).clamp(0.0, 1.0) } else { 0.0 };
    let n = (busy * 6.0).ceil() as usize;
    for i in 0..n { s.ui.painter().circle_filled(cable[3 + i * 4 % 22], s.v.scale * 0.009, l.lent); }

    s.text("GRAPHICS CARD", [-2.1, 0.9, -2.75], l.text);
    s.text("NETWORK", [2.75, 0.9, -2.75], l.text);
    s.text("PROCESSOR", [-2.6, 0.0, 2.42], l.text);
    s.text("MEMORY", [0.85, 0.0, 2.42], l.text);
    s.text("STORAGE", [3.35, 0.0, 2.42], l.text);

    let under = s.under;
    if under != hot { ui.data_mut(|d| d.insert_temp(id, under)); ui.ctx().request_repaint(); }
    let resp = match under { Some(p) => { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); resp.on_hover_text_at_pointer(say(p, r, pc)) } None => resp };
    if resp.clicked() { under } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PC: Pc = Pc { cores: 8, ram_mb: 16221 };
    #[test]
    fn a_click_lends_and_a_second_click_takes_back() {
        let r = Rules::default();
        let a = click(Part::Core(3), &r, PC).unwrap();
        assert_eq!(a.cores, 4);
        assert_eq!(click(Part::Core(3), &a, PC).unwrap().cores, 3);
        assert!(click(Part::Core(7), &r, PC).is_none(), "the owner keeps the last core");
        let a = click(Part::Ram(3), &r, PC).unwrap();
        assert_eq!(a.ram_mb, 8192);
        assert_eq!(click(Part::Ram(3), &a, PC).unwrap().ram_mb, 6144);
        assert!(click(Part::Ram(7), &r, PC).is_none());
        assert_eq!(click(Part::Disc(0), &Rules { storage_gb: 10, ..r.clone() }, PC).unwrap().storage_gb, 1);
    }
    #[test]
    fn a_click_never_exceeds_what_the_rules_allow() {
        for i in 0..8 { for p in [Part::Core(i), Part::Ram(i)] { if let Some(n) = click(p, &Rules::default(), PC) { let mut f = n.clone(); f.fit(PC); assert_eq!(f, n); } } }
    }
}
