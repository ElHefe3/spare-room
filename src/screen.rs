//! Shows a machine's screen in a window and sends it the keyboard and mouse (the RFB protocol that
//! QEMU speaks). Every size that arrives is checked: the other PC is not taken at its word.
use crate::note;
use crate::link::{self, Live, kind};
use anyhow::{Context as _, Result, bail, ensure};
use egui::{Color32, ColorImage, Context, Event, Key, Modifiers, PointerButton, Pos2, Sense, TextureHandle, Ui, vec2};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWriteExt}, sync::mpsc};

#[derive(Default)]
struct Picture { w: usize, h: usize, px: Vec<Color32>, fresh: bool, note: String, count: u64, /** when a key was pressed that no picture has followed yet; and how long the last ones took, in ms */ key: Option<std::time::Instant>, lag: Vec<u32> }
pub struct Screen { pic: Arc<Mutex<Picture>>, keys: mpsc::UnboundedSender<(u64, Vec<u8>)>, /** counts the connections that have shown a picture; and the one that our input is meant for */ turn: Arc<AtomicU64>, mine: u64, closed: Arc<AtomicBool>, tex: Option<TextureHandle>, mods: Modifiers, mask: u8, last: (u16, u16, u8) }

impl Screen {
    pub fn open(rt: &tokio::runtime::Handle, live: Live, ctx: Context) -> Self {
        let (keys, mut rx) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();
        let turn = Arc::new(AtomicU64::new(0));
        let turn2 = turn.clone();
        let (pic, closed) = (Arc::new(Mutex::new(Picture { note: "Connecting".into(), ..Default::default() })), Arc::new(AtomicBool::new(false)));
        let (p, c) = (pic.clone(), closed.clone());
        rt.spawn(async move {
            while !c.load(Relaxed) {
                let e = async { let (s, r) = link::open(&live.get().await, kind::SCREEN, 2).await?; watch(r, s, &mut rx, &turn2, &p, &ctx, &c).await }.await;
                if c.load(Relaxed) { return; }
                if let Err(e) = e { note!("screen: {e:#}"); }
                p.lock().unwrap().note = "No picture: the machine is off or restarting".into();
                ctx.request_repaint();
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                while rx.try_recv().is_ok() {}
            }
        });
        Self { pic, keys, turn, mine: 0, closed, tex: None, mods: Modifiers::NONE, mask: 0, last: (0, 0, 0) }
    }
    fn key(&self, down: bool, sym: u32) { self.send([&[4, down as u8, 0, 0][..], &sym.to_be_bytes()].concat()); }
    fn send(&self, b: Vec<u8>) { if b.first() == Some(&4) && b[1] == 1 { self.pic.lock().unwrap().key.get_or_insert_with(std::time::Instant::now); } let _ = self.keys.send((self.mine, b)); }
    fn tap(&self, held: &[u32], sym: u32) { for k in held { self.key(true, *k); } self.key(true, sym); self.key(false, sym); for k in held.iter().rev() { self.key(false, *k); } }
    pub fn ctrl_alt_del(&self) { self.tap(&[CTRL, ALT], 0xffff); }
    pub fn save(&self, path: &str) { let p = self.pic.lock().unwrap(); if p.w > 0 { crate::ui::save_ppm(path, &ColorImage::new([p.w, p.h], p.px.clone())); } }
    /// Types plain text on the machine's keyboard; `~` is Enter.
    pub fn type_text(&mut self, t: &str) { self.mine = self.turn.load(Relaxed); for c in t.chars() { if c == '~' { self.tap(&[], 0xff0d) } else if (0x21..0x7f).any(|b| shifted(b) == c as u32 && b != c as u32) { self.tap(&[SHIFT], c as u32) } else { self.tap(&[], c as u32) } } }
    /// From a key press to the next picture, in ms, since the last time this was asked: (the middle one, the longest).
    pub fn lag(&self) -> Option<(u32, u32)> { let mut l = std::mem::take(&mut self.pic.lock().unwrap().lag); l.sort(); Some((*l.get(l.len() / 2)?, *l.last()?)) }
    /// how many pictures have arrived
    pub fn count(&self) -> u64 { self.pic.lock().unwrap().count }
    /// (width, height)
    pub fn size(&self) -> (usize, usize) { let p = self.pic.lock().unwrap(); (p.w, p.h) }

    pub fn ui(&mut self, ui: &mut Ui) {
        let (w, h, note) = {
            let mut p = self.pic.lock().unwrap();
            if p.fresh {
                p.fresh = false;
                let img = ColorImage::new([p.w, p.h], p.px.clone());
                match &mut self.tex { Some(t) => t.set(img, egui::TextureOptions::LINEAR), None => self.tex = Some(ui.ctx().load_texture("screen", img, egui::TextureOptions::LINEAR)) }
            }
            (p.w, p.h, p.note.clone())
        };
        // A new connection: what is held down now was pressed at the old picture, and the machine knows nothing of it.
        let turn = self.turn.load(Relaxed);
        if turn != self.mine { (self.mine, self.mods, self.mask, self.last) = (turn, Modifiers::NONE, 0, (u16::MAX, u16::MAX, 0)); }
        let (area, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        ui.painter().rect_filled(area, 0.0, Color32::BLACK);
        let (Some(t), true) = (&self.tex, w > 0 && h > 0) else { ui.painter().text(area.center(), egui::Align2::CENTER_CENTER, note, egui::FontId::proportional(16.0), Color32::GRAY); return };
        let k = (area.width() / w as f32).min(area.height() / h as f32);
        let r = egui::Rect::from_center_size(area.center(), vec2(w as f32 * k, h as f32 * k));
        ui.painter().image(t.id(), r, egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        if !note.is_empty() { ui.painter().text(area.center_top() + vec2(0.0, 14.0), egui::Align2::CENTER_CENTER, note, egui::FontId::proportional(14.0), Color32::YELLOW); }

        if resp.clicked() || resp.drag_started() || ui.memory(|m| m.focused().is_none()) { resp.request_focus(); }
        ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        let point = |p: Pos2| (((p.x - r.left()) / k).clamp(0.0, w as f32 - 1.0) as u16, ((p.y - r.top()) / k).clamp(0.0, h as f32 - 1.0) as u16);
        let focused = resp.has_focus() && ui.input(|i| i.focused);
        let (events, mods, hover) = ui.input(|i| (i.events.clone(), i.modifiers, i.pointer.latest_pos()));
        let mods = if focused { mods } else { Modifiers::NONE };
        for (was, is, sym) in [(self.mods.shift, mods.shift, SHIFT), (self.mods.ctrl, mods.ctrl, CTRL), (self.mods.alt, mods.alt, ALT)] { if was != is { self.key(is, sym); } }
        self.mods = mods;
        for e in events {
            match e {
                Event::Key { key, physical_key, pressed, .. } if focused => if let Some(s) = sym(physical_key.unwrap_or(key)) { self.key(pressed, if mods.shift { shifted(s) } else { s }); },
                // egui turns these three into clipboard actions; the machine should get the keys (Ctrl is already down)
                Event::Copy if focused => self.tap(&[], 'c' as u32),
                Event::Cut if focused => self.tap(&[], 'x' as u32),
                Event::Paste(_) if focused => self.tap(&[], 'v' as u32),
                Event::PointerButton { pos, button, pressed, .. } if r.contains(pos) || !pressed => {
                    let b = match button { PointerButton::Primary => 1, PointerButton::Middle => 2, PointerButton::Secondary => 4, _ => 0 };
                    if pressed { self.mask |= b } else { self.mask &= !b }
                    self.point(point(pos));
                }
                Event::MouseWheel { delta, .. } if resp.hovered() && delta.y != 0.0 => if let Some(p) = hover {
                    let (b, (x, y)) = (if delta.y > 0.0 { 8 } else { 16 }, point(p));
                    for m in [self.mask | b, self.mask] { self.send(pointer(m, x, y)); }
                },
                _ => {}
            }
        }
        if let Some(p) = hover && (r.contains(p) || self.mask != 0) { self.point(point(p)); }
    }
    fn point(&mut self, (x, y): (u16, u16)) { if self.last != (x, y, self.mask) { self.last = (x, y, self.mask); self.send(pointer(self.mask, x, y)); } }
}
impl Drop for Screen { fn drop(&mut self) { self.closed.store(true, Relaxed); self.send(vec![]); } }
fn pointer(mask: u8, x: u16, y: u16) -> Vec<u8> { [&[5, mask][..], &x.to_be_bytes(), &y.to_be_bytes()].concat() }

const SHIFT: u32 = 0xffe1;
const CTRL: u32 = 0xffe3;
const ALT: u32 = 0xffe9;
/// The machine has a US keyboard: keys go by their place, and the system inside applies its own layout.
fn sym(k: Key) -> Option<u32> {
    use Key::*;
    Some(match k {
        Enter => 0xff0d, Escape => 0xff1b, Backspace => 0xff08, Tab => 0xff09, Space => 0x20, Delete => 0xffff, Insert => 0xff63,
        Home => 0xff50, End => 0xff57, PageUp => 0xff55, PageDown => 0xff56, ArrowLeft => 0xff51, ArrowUp => 0xff52, ArrowRight => 0xff53, ArrowDown => 0xff54,
        Minus => '-' as u32, Plus | Equals => '=' as u32, OpenBracket => '[' as u32, CloseBracket => ']' as u32, Backslash | Pipe => '\\' as u32, Semicolon | Colon => ';' as u32,
        Quote => '\'' as u32, Backtick => '`' as u32, Comma => ',' as u32, Period => '.' as u32, Slash | Questionmark => '/' as u32, Exclamationmark => '1' as u32,
        _ => {
            let n = k.name();
            if n.len() == 1 && n.as_bytes()[0].is_ascii_alphanumeric() { n.as_bytes()[0].to_ascii_lowercase() as u32 }
            else { let f: u32 = n.strip_prefix('F')?.parse().ok()?; if !(1..=12).contains(&f) { return None; } 0xffbd + f }
        }
    })
}

/// What Shift makes of a key on a US keyboard. QEMU needs to hear the result: told "Shift" and then
/// a small letter, it concludes that Caps Lock is on, and gives the small letter.
fn shifted(s: u32) -> u32 {
    let Some(c) = char::from_u32(s).filter(char::is_ascii) else { return s };
    let (from, to) = ("`1234567890-=[]\\;',./", "~!@#$%^&*()_+{}|:\"<>?");
    match from.find(c) { Some(i) => to.as_bytes()[i] as u32, None => c.to_ascii_uppercase() as u32 }
}

async fn watch(r: impl AsyncRead + Unpin, mut s: iroh::endpoint::SendStream, keys: &mut mpsc::UnboundedReceiver<(u64, Vec<u8>)>, turn: &AtomicU64, pic: &Mutex<Picture>, ctx: &Context, closed: &AtomicBool) -> Result<()> {
    let mut r = Counted { r, n: 0 };
    let mut hello = [0; 12];
    r.read_exact(&mut hello).await?;
    ensure!(&hello[..4] == b"RFB ", "not a screen");
    say(&mut s, b"RFB 003.008\n").await?;
    let n = r.read_u8().await? as usize;
    let mut kinds = vec![0; n];
    r.read_exact(&mut kinds).await?;
    ensure!(kinds.contains(&1), "the screen refused");
    say(&mut s, &[1]).await?;
    ensure!(r.read_u32().await? == 0, "the screen refused");
    say(&mut s, &[1]).await?;
    let (w, h) = (r.read_u16().await? as usize, r.read_u16().await? as usize);
    let mut rest = [0; 16];
    r.read_exact(&mut rest).await?;
    let n = r.read_u32().await?;
    skip(&mut r, n as usize).await?;
    resize(pic, w, h)?;
    let mut hi = vec![0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0, 2, 0, 0, 3];
    for e in [16i32, 0, -223] { hi.extend(e.to_be_bytes()); } // compressed tiles, plain, change of size
    hi.extend(ask(false, w, h)); // the only picture asked for from here: the lender's program asks for the changes
    say(&mut s, &hi).await?;
    // What is typed at an old picture must not reach whatever is in front now: only what was meant for this
    // connection counts, and that begins with its first picture.
    let mine = AtomicU64::new(0);
    let (tx, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
    let write = async {
        loop {
            let b = tokio::select! { b = out.recv() => b.map(|b| (0, b)), b = keys.recv() => b };
            let Some((to, b)) = b else { return Ok(()) };
            if closed.load(Relaxed) { return Ok(()); }
            if b.first() != Some(&REPORT) && (to == 0 || to != mine.load(Relaxed)) { continue; }
            if b.first() == Some(&REPORT) { AsyncWriteExt::write_all(&mut s, &[&[0, 0][..], &b[1..]].concat()).await?; } else if !b.is_empty() { say(&mut s, &b).await?; }
        }
    };
    let read = async {
        let mut z = flate2::Decompress::new(true);
        loop {
            match r.read_u8().await? {
                0 => {
                    r.read_u8().await?;
                    let mut drawn = false;
                    for _ in 0..r.read_u16().await? {
                        let (x, y, w, h) = (r.read_u16().await? as usize, r.read_u16().await? as usize, r.read_u16().await? as usize, r.read_u16().await? as usize);
                        let kind = r.read_i32().await?;
                        drawn |= kind != -223 && w * h > 0;
                        match kind {
                            -223 => resize(pic, w, h)?,
                            0 => { check(pic, x, y, w, h)?; let mut b = vec![0; w * h * 4]; r.read_exact(&mut b).await?; put(pic, x, y, w, h, &b.chunks_exact(4).map(|c| Color32::from_rgb(c[0], c[1], c[2])).collect::<Vec<_>>())?; }
                            16 => {
                                check(pic, x, y, w, h)?;
                                let n = r.read_u32().await? as usize;
                                ensure!(n <= 64 << 20, "picture too large");
                                let mut b = vec![0; n];
                                r.read_exact(&mut b).await?;
                                let plain = inflate(&mut z, &b, w * h * 4 + (w / 64 + 1) * (h / 64 + 1) * 512)?;
                                put(pic, x, y, w, h, &tiles(&plain, w, h)?)?;
                            }
                            e => bail!("unknown picture format {e}"),
                        }
                    }
                    ctx.request_repaint();
                    { let mut p = pic.lock().unwrap(); p.count += 1; if drawn && let Some(t) = p.key.take() { let ms = t.elapsed().as_millis() as u32; if ms < 20_000 && p.lag.len() < 1000 { p.lag.push(ms); } } if drawn && mine.load(Relaxed) == 0 { mine.store(turn.fetch_add(1, Relaxed) + 1, Relaxed); p.note.clear(); } }
                    let _ = tx.send([&[REPORT][..], &r.n.to_be_bytes()].concat());
                }
                1 => { skip(&mut r, 3).await?; let n = r.read_u16().await? as usize; skip(&mut r, n * 6).await?; }
                2 => {}
                3 => { skip(&mut r, 3).await?; let n = r.read_u32().await? as usize; skip(&mut r, n).await?; }
                m => bail!("unknown message {m}"),
            }
        }
    };
    tokio::select! { e = write => e, e = read => e }
}
/// Marks a message to the lender's program itself, about how much has been read; no RFB message starts so.
const REPORT: u8 = 0xff;
/// One message with its length in front, so that the lender's program can put its own between ours.
async fn say(s: &mut iroh::endpoint::SendStream, b: &[u8]) -> Result<()> { AsyncWriteExt::write_all(s, &[&(b.len() as u16).to_be_bytes()[..], b].concat()).await?; Ok(()) }
/// Counts what is read.
struct Counted<R> { r: R, n: u32 }
impl<R: AsyncRead + Unpin> AsyncRead for Counted<R> {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, b: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let before = b.filled().len();
        let p = std::pin::Pin::new(&mut self.r).poll_read(cx, b);
        self.n = self.n.wrapping_add((b.filled().len() - before) as u32);
        p
    }
}
fn ask(changes: bool, w: usize, h: usize) -> Vec<u8> { [&[3, changes as u8, 0, 0, 0, 0][..], &(w as u16).to_be_bytes(), &(h as u16).to_be_bytes()].concat() }
async fn skip(r: &mut (impl AsyncRead + Unpin), n: usize) -> Result<()> { ensure!(n <= 1 << 20, "message too large"); let mut b = vec![0; n]; r.read_exact(&mut b).await?; Ok(()) }
fn resize(p: &Mutex<Picture>, w: usize, h: usize) -> Result<()> { ensure!((1..=8192).contains(&w) && (1..=8192).contains(&h), "impossible screen size"); let mut p = p.lock().unwrap(); if (p.w, p.h) != (w, h) { (p.w, p.h, p.px, p.fresh) = (w, h, vec![Color32::BLACK; w * h], true); } Ok(()) }
fn check(p: &Mutex<Picture>, x: usize, y: usize, w: usize, h: usize) -> Result<()> { let p = p.lock().unwrap(); ensure!(x + w <= p.w && y + h <= p.h, "picture outside the screen"); Ok(()) }
fn put(p: &Mutex<Picture>, x: usize, y: usize, w: usize, h: usize, px: &[Color32]) -> Result<()> {
    let mut p = p.lock().unwrap();
    ensure!(px.len() == w * h && x + w <= p.w && y + h <= p.h, "picture outside the screen");
    let full = p.w;
    for (i, line) in px.chunks_exact(w.max(1)).enumerate() { let a = (y + i) * full + x; p.px[a..a + w].copy_from_slice(line); }
    p.fresh = true;
    Ok(())
}
fn inflate(z: &mut flate2::Decompress, mut b: &[u8], most: usize) -> Result<Vec<u8>> {
    let mut o = Vec::with_capacity(64 << 10);
    loop {
        let (i, n) = (z.total_in(), o.len());
        o.reserve(64 << 10);
        z.decompress_vec(b, &mut o, flate2::FlushDecompress::Sync).context("damaged picture")?;
        b = &b[(z.total_in() - i) as usize..];
        ensure!(o.len() <= most, "picture too large");
        if b.is_empty() && o.len() < o.capacity() { return Ok(o); }
        ensure!(!b.is_empty() || o.len() > n, "damaged picture");
        if z.total_in() == i && o.len() == n { bail!("damaged picture"); }
    }
}
/// ZRLE: 64 by 64 tiles, each plain, one colour, a small palette, or runs.
fn tiles(b: &[u8], w: usize, h: usize) -> Result<Vec<Color32>> {
    struct R<'a>(&'a [u8]);
    impl R<'_> {
        fn u8(&mut self) -> Result<u8> { let (a, r) = self.0.split_first().context("picture cut short")?; self.0 = r; Ok(*a) }
        fn px(&mut self) -> Result<Color32> { Ok(Color32::from_rgb(self.u8()?, self.u8()?, self.u8()?)) }
        fn run(&mut self) -> Result<usize> { let mut n = 1; loop { let v = self.u8()?; n += v as usize; ensure!(n <= 4096, "run too long"); if v != 255 { return Ok(n); } } }
    }
    let (mut r, mut o) = (R(b), vec![Color32::BLACK; w * h]);
    for ty in (0..h).step_by(64) { for tx in (0..w).step_by(64) {
        let (tw, th) = (64.min(w - tx), 64.min(h - ty));
        let kind = r.u8()?;
        let mut t = Vec::with_capacity(tw * th);
        match kind {
            0 => for _ in 0..tw * th { t.push(r.px()?); },
            1 => { let c = r.px()?; t.resize(tw * th, c); }
            2..=16 => {
                let pal = (0..kind).map(|_| r.px()).collect::<Result<Vec<_>>>()?;
                let bits = match kind { 2 => 1, 3 | 4 => 2, _ => 4 };
                for _ in 0..th { let (mut v, mut left) = (0u8, 0); for _ in 0..tw { if left == 0 { v = r.u8()?; left = 8; } left -= bits; t.push(*pal.get((v >> left & ((1 << bits) - 1)) as usize).context("bad colour")?); } }
            }
            128 => while t.len() < tw * th { let c = r.px()?; let n = r.run()?; t.resize(t.len() + n, c); },
            130..=255 => {
                let pal = (0..kind - 128).map(|_| r.px()).collect::<Result<Vec<_>>>()?;
                while t.len() < tw * th { let i = r.u8()?; let n = if i & 128 != 0 { r.run()? } else { 1 }; let c = *pal.get((i & 127) as usize).context("bad colour")?; t.resize(t.len() + n, c); }
            }
            _ => bail!("unknown tile"),
        }
        ensure!(t.len() == tw * th, "tile of the wrong size");
        for (i, l) in t.chunks_exact(tw).enumerate() { let a = (ty + i) * w + tx; o[a..a + tw].copy_from_slice(l); }
    } }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tiles_of_each_kind() {
        let (a, b) = (Color32::from_rgb(1, 2, 3), Color32::from_rgb(9, 8, 7));
        assert_eq!(tiles(&[1, 1, 2, 3], 2, 2).unwrap(), [a; 4]);
        assert_eq!(tiles(&[2, 1, 2, 3, 9, 8, 7, 0b0100_0000, 0b1000_0000], 2, 2).unwrap(), [a, b, b, a]);
        assert_eq!(tiles(&[128, 1, 2, 3, 2, 9, 8, 7, 0], 2, 2).unwrap(), [a, a, a, b]);
        assert_eq!(tiles(&[130, 1, 2, 3, 9, 8, 7, 128, 2, 1], 2, 2).unwrap(), [a, a, a, b]);
        for bad in [&[][..], &[1, 1], &[128, 1, 2, 3, 9], &[17], &[130, 1, 2, 3, 9, 8, 7, 5]] { assert!(tiles(bad, 2, 2).is_err()); }
    }
    #[test]
    fn keys_go_by_their_place() { assert_eq!(sym(Key::A), Some(0x61)); assert_eq!(sym(Key::Num1), Some(0x31)); assert_eq!(sym(Key::F12), Some(0xffc9)); assert_eq!(sym(Key::Questionmark), Some(0x2f)); }
    #[test]
    fn shift_gives_capitals_and_symbols() { for (a, b) in [('a', 'A'), ('1', '!'), ('/', '?'), ('\\', '|'), ('\'', '"'), (' ', ' ')] { assert_eq!(shifted(a as u32), b as u32); } assert_eq!(shifted(0xff0d), 0xff0d); }
}
