//! One virtual machine: QEMU inside the sandbox, with its disk and network cable in our hands.
use crate::note;
use crate::{disk::{Cache, Keep, nbd}, gateway::read_frame, grant::Rules, link::{Boot, Live, Meter, kind, unhex}, sandbox::{Boxed, Limits, Usage, forget}};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::{BufRead, BufReader, Read, Write}, path::{Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed}}, time::{Duration, Instant}};
use tokio::sync::{mpsc, watch};
use uds_windows::{UnixListener, UnixStream};

const PROFILE: &str = "SpareRoom.Machine";

/// Memory the engine needs beside the machine's own, in MB. Measured: about 100 without the
/// graphics card and 1100 with it (the card's driver).
pub fn extra_mb(gpu: bool) -> u32 { if gpu { 1200 } else { 200 } }

pub struct Machine {
    boxed: Boxed, /** QEMU's controls: the socket, or what waits for it */ qmp: Arc<Mutex<(Option<UnixStream>, Vec<u8>)>>, _stdin: File, dir: PathBuf, pub disks: Vec<Arc<Cache>>,
    /// The machine asked for a restart (QEMU ends; the caller starts it again).
    pub restart: Arc<AtomicBool>,
    /// what QEMU said about its end; and whether it has said all it had to say
    reason: Arc<Mutex<String>>, heard: Arc<AtomicBool>,
    pub cores: u32, pub ram_mb: u32, pub gpu: bool,
    /// how many pauses QEMU has finished; and whether one of the graphics card's rests is going on
    paused: watch::Receiver<u64>, pub resting: Arc<AtomicBool>,
    /// how many viewers look at the screen
    viewers: Arc<AtomicUsize>,
    /// QEMU throws away keys and clicks while the machine stands still
    running: watch::Sender<bool>,
}

fn listen(p: &Path) -> Result<UnixListener> { UnixListener::bind(p).with_context(|| format!("private socket {}", p.display())) }

impl Machine {
    /// `copy`: the folder of a kept copy. The sandbox never gets access to it.
    #[allow(clippy::too_many_arguments)]
    pub fn start(rules: &Rules, boot: &Boot, engine: &Path, dir: PathBuf, copy: &Path, live: Live, up: Arc<Meter>, down: Arc<Meter>) -> Result<Self> {
        let disks = &boot.disks;
        ensure!((1..=2).contains(&disks.len()) && disks[0].size >= 1 << 20 && !disks[0].read_only, "the borrower sent no usable disk");
        let exe = engine.join("bin").join("qemu-system-x86_64.exe");
        ensure!(exe.exists(), "the engine is missing: {}", exe.display());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let rt = tokio::runtime::Handle::current();

        if rules.keep_copy { std::fs::create_dir_all(copy)?; } else { let _ = std::fs::remove_dir_all(copy); }
        let share = (rules.storage_gb as u64) << 30;
        let mut caches = vec![];
        for (i, d) in disks.iter().enumerate() {
            let limit = match (disks.len(), i) { (1, _) => share, (_, 0) => share / 4 * 3, _ => share / 4 };
            let keep = (i == 0 && rules.keep_copy).then(|| -> Result<Keep> { Ok(Keep { key: unhex(&boot.key)?, index: copy.join("index"), previous: boot.previous.as_deref().map(unhex).transpose()? }) }).transpose()?;
            let file = if keep.is_some() { copy.join("blocks") } else { dir.join(format!("copy{i}")) };
            caches.push(Cache::new(i as u8, d.clone(), &file, limit, live.clone(), up.clone(), down.clone(), unhex(&boot.session)?, keep)?);
        }
        let l = listen(&dir.join("disk.sock"))?;
        let (c, h) = (caches.clone(), rt.clone());
        let n = disks.len();
        std::thread::spawn(move || {
            for s in l.incoming().take(n).flatten() {
                let (c, h) = (c.clone(), h.clone());
                std::thread::spawn(move || { if let Err(e) = nbd(s, c, h) { note!("disk connection ended: {e:#}"); } });
            }
        });
        let l = listen(&dir.join("net.sock"))?;
        std::thread::spawn(move || { if let Ok((s, _)) = l.accept() { cable(s, live, up, down, rt); } });

        let controls = listen(&dir.join("qmp.sock"))?;
        let s = |s: &str| s.to_string();
        let mut a: Vec<String> = ["-L"].map(s).to_vec();
        a.push(engine.join("share").to_string_lossy().into());
        for x in ["-nodefaults", "-no-user-config", "-no-reboot", "-accel", "whpx", "-machine", "q35,usb=off,vmport=off", "-cpu", "host",
            "-vnc", "unix:screen.sock", 
            // Not over stdin: on Windows, QEMU throws away what comes in there while it is busy with the command before
            "-chardev", "socket,id=q,path=qmp.sock,server=off", "-mon", "chardev=q,mode=control",
            "-device", "qemu-xhci", "-device", "usb-tablet", "-device", "virtio-rng-pci",
            // where a prepared image finds its first-start settings; other systems ignore it
            "-smbios", "type=1,serial=ds=nocloud;s=http://10.0.2.2/",
            "-netdev", "stream,id=n,server=off,addr.type=unix,addr.path=net.sock", "-device", "virtio-net-pci,netdev=n,romfile=,mac=52:54:00:12:34:56",
            "-blockdev", "driver=nbd,node-name=d0,server.type=unix,server.path=disk.sock,export=0", "-device", "virtio-blk-pci,drive=d0,bootindex=1"] { a.push(s(x)); }
        a.extend([s("-m"), rules.ram_mb.to_string(), s("-smp"), rules.cores.to_string()]);
        // A plain card always drives the screen. The lender's graphics card is a second one that only
        // renders: this QEMU cannot show its picture remotely without a window on the lender's PC.
        a.extend(["-device", "VGA,vgamem_mb=16"].map(s));
        a.extend(if rules.gpu { ["-display", "egl-headless", "-device", "virtio-gpu-gl-pci"].map(s).to_vec() } else { ["-display", "none"].map(s).to_vec() });
        if disks.len() > 1 { a.extend(["-blockdev", "driver=nbd,node-name=d1,read-only=on,server.type=unix,server.path=disk.sock,export=1", "-device", "ide-cd,drive=d1,bus=ide.1,bootindex=2"].map(s)); }

        let log = dir.with_extension("log");
        let (boxed, pipes) = Boxed::spawn(PROFILE, &exe, &a, &dir, &[engine], &[&dir], &log, &Limits { cpu_percent: rules.cpu_percent, memory_mb: rules.ram_mb as u64 + if rules.gpu { 1600 } else { 600 } })?;
        let restart = Arc::new(AtomicBool::new(false));
        let r2 = restart.clone();
        let (reason, heard) = (Arc::new(Mutex::new(String::new())), Arc::new(AtomicBool::new(false)));
        let (reason2, heard2) = (reason.clone(), heard.clone());
        std::thread::spawn(move || { let mut out = pipes.stdout; let _ = std::io::copy(&mut out, &mut std::io::sink()); });
        let qmp = Arc::new(Mutex::new((None::<UnixStream>, vec![])));
        let qmp2 = qmp.clone();
        let (ptx, paused) = watch::channel(0u64);
        let running = watch::Sender::new(true);
        let going = running.clone();
        std::thread::spawn(move || {
            let Ok((s, _)) = controls.accept() else { return };
            let Ok(mut w) = s.try_clone() else { return };
            { let mut q = qmp2.lock().unwrap(); if w.write_all(&q.1).is_err() { return; } q.0 = Some(w); }
            for l in BufReader::new(s).lines().map_while(Result::ok) {
                if l.contains("\"SHUTDOWN\"") {
                    let why = l.split("\"reason\": \"").nth(1).and_then(|r| r.split('"').next()).unwrap_or("unknown");
                    note!("machine: it ends, reason {why}");
                    *reason2.lock().unwrap() = why.into();
                    if why == "guest-reset" { r2.store(true, Relaxed); }
                }
                else if l.contains("\"id\": \"pause\"") { ptx.send_modify(|n| *n += 1); }
                else if l.contains("\"RESUME\"") { going.send_replace(true); }
                else if l.contains("\"error\"") || ["GUEST_PANICKED", "BLOCK_IO_ERROR", "WATCHDOG", "INTERNAL_ERROR"].iter().any(|e| l.contains(e)) { note!("machine: {l}"); }
            }
            heard2.store(true, Relaxed);
        });
        let m = Self { boxed, qmp, _stdin: pipes.stdin, dir, disks: caches, restart, reason, heard, cores: rules.cores, ram_mb: rules.ram_mb, gpu: rules.gpu, paused, resting: Arc::new(false.into()), viewers: Default::default(), running };
        m.tell("{\"execute\":\"qmp_capabilities\"}");
        m.disks[0].ahead(boot.ahead.clone());
        Ok(m)
    }
    /// After the machine is off: sends the last changes and closes the copy. False: some did not arrive.
    pub async fn finish(&self, quiet: Duration, most: impl Fn() -> Duration) -> bool { let mut ok = true; for d in &self.disks { ok &= d.finish(quiet, &most).await; } ok }
    fn tell(&self, s: &str) { let mut q = self.qmp.lock().unwrap(); let b = format!("{s}\n"); match &mut q.0 { Some(w) => { let _ = w.write_all(b.as_bytes()); } None => q.1.extend(b.as_bytes()) } }
    pub fn pause(&self) { self.running.send_replace(false); self.tell("{\"execute\":\"stop\",\"id\":\"pause\"}"); }
    /// Pauses and waits until that is done: QEMU first sends home what the machine has written.
    pub async fn pause_done(&self) {
        let mut p = self.paused.clone();
        let n = *p.borrow_and_update();
        self.pause();
        let _ = tokio::time::timeout(Duration::from_secs(5), p.wait_for(|x| *x > n)).await;
    }
    pub fn resume(&self) { self.tell("{\"execute\":\"cont\"}"); }
    /// Presses the power button; the system inside shuts itself down.
    pub fn power_button(&self) { self.tell("{\"execute\":\"system_powerdown\"}"); }
    /// Ends it now, whatever it is doing.
    pub fn kill(&self) { self.boxed.kill(); }
    pub fn exited(&self) -> Option<u32> {
        let code = self.boxed.exited()?;
        // its last words may still be on their way, and they tell a restart from an end
        for _ in 0..25 { if self.heard.load(Relaxed) { break; } std::thread::sleep(Duration::from_millis(20)); }
        Some(code)
    }
    pub fn reason(&self) -> String { self.reason.lock().unwrap().clone() }
    pub fn usage(&self) -> Usage { self.boxed.usage() }
    pub fn set_cpu(&self, p: u32) { if let Err(e) = self.boxed.set_cpu(p) { note!("{e:#}"); } }
    pub fn graphics_last(&self) -> bool { self.boxed.graphics_last() }
    pub fn pid(&self) -> u32 { self.boxed.pid }
    pub fn log(&self) -> String { std::fs::read_to_string(self.dir.with_extension("log")).unwrap_or_default() }

    /// Connects one viewer to the machine's screen. QEMU sends a picture only when asked. Asking from the
    /// borrower's PC would cost a round trip for each one, so this side asks, 30 times a second, as long as
    /// the viewer keeps up: it reports how much it has read, and `Pace` says how much may be on its way.
    ///
    /// From the viewer come messages with their length in front, passed on whole so that ours fit between
    /// them; length 0 is a report, followed by the total it has read (wrapping at 32 bits).
    pub fn screen(&self, mut send: iroh::endpoint::SendStream, mut recv: iroh::endpoint::RecvStream, up: Arc<Meter>, down: Arc<Meter>) -> Result<()> {
        let one = Viewer::new(&self.viewers).context("too many screens are open")?;
        let s = UnixStream::connect(self.dir.join("screen.sock"))?;
        let (mut r, mut w) = (s.try_clone()?, s.try_clone()?);
        // counted as soon as QEMU has handed it over: what waits here is on its way as well
        let sent = Arc::new(AtomicU64::new(0));
        let sent2 = sent.clone();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        std::thread::spawn(move || { let mut b = vec![0; 64 << 10]; while let Ok(n) = r.read(&mut b) { sent2.fetch_add(n as u64, Relaxed); if n == 0 || tx.blocking_send(b[..n].to_vec()).is_err() { break; } } });
        // before the changes to the disk, which can be a long queue; but the loop below leaves room for them
        let _ = send.set_priority(1);
        tokio::spawn(async move { while let Some(b) = rx.recv().await { up.pass(b.len(), true).await; if send.write_all(&b).await.is_err() { break; } } let _ = send.finish(); });
        // QEMU may stop listening for a while, so writing to it may not hold up the rest of this program
        let (wtx, wrx) = std::sync::mpsc::channel::<Vec<u8>>();
        let unread = Arc::new(AtomicUsize::new(0));
        let unread2 = unread.clone();
        std::thread::spawn(move || { for mut b in &wrx { while let Ok(x) = wrx.try_recv() { b.extend(x); } if w.write_all(&b).is_err() { break; } unread2.fetch_sub(b.len(), Relaxed); } });
        let tell = move |b: Vec<u8>| { let n = b.len(); unread.fetch_add(n, Relaxed) + n < 256 << 10 && wtx.send(b).is_ok() };
        let (mut going, resting) = (self.running.subscribe(), self.resting.clone());
        let disks: Vec<_> = self.disks.iter().map(Arc::downgrade).collect();
        tokio::spawn(async move {
            let _one = one;
            // reads whole messages, apart from the loop below: a read must not be cut off halfway
            let (mtx, mut mrx) = mpsc::channel::<Result<Vec<u8>, u32>>(64);
            tokio::spawn(async move {
                let mut h = [0; 2];
                while recv.read_exact(&mut h).await.is_ok() {
                    let n = u16::from_be_bytes(h) as usize;
                    let mut b = vec![0; if n == 0 { 4 } else { n }];
                    if recv.read_exact(&mut b).await.is_err() { break; }
                    if b.len() <= 32 { down.small(2 + b.len()); } else { down.pass(2 + b.len(), true).await; }
                    if mtx.send(if n == 0 { Err(u32::from_be_bytes(b.try_into().unwrap())) } else { Ok(b) }).await.is_err() { break; }
                }
            });
            let mut mouse = vec![];
            let mut held: Vec<Vec<u8>> = vec![]; // keys and clicks for when the machine goes on
            let mut pace: Option<Pace> = None; // nothing is asked before the first report: until then the two are still greeting
            let mut tick = tokio::time::interval(Duration::from_millis(33));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop { tokio::select! {
                m = mrx.recv() => match m {
                    None => break,
                    // QEMU has not listened for some 30,000 keys? The viewer connects again by itself
                    Some(Ok(mut b)) => {
                        let input = matches!((b.first(), b.len()), (Some(4), 8) | (Some(5), 6));
                        if input && (!*going.borrow() || !held.is_empty()) {
                            // One of the graphics card's rests is over in a moment. But what is typed at a machine
                            // that was paused must not run when it goes on: only the letting go counts.
                            if !resting.load(Relaxed) { if b[0] == 5 { b[1] = 0; } else if b[1] != 0 { continue; } }
                            if held.last().is_some_and(|l| b[0] == 5 && l[0] == 5 && l[1] == b[1]) { held.pop(); }
                            if held.len() < 5000 { held.push(b); }
                            continue;
                        }
                        if input && b[0] == 5 { mouse = b.clone(); }
                        if !tell(b) { break; }
                    }
                    Some(Err(n)) => { let s = sent.load(Relaxed); pace.get_or_insert_with(Pace::new).read(s, s.saturating_sub((s as u32).wrapping_sub(n) as u64), Instant::now()); }
                },
                r = going.changed(), if !held.is_empty() => {
                    if r.is_err() { break; }
                    if *going.borrow_and_update() { for b in held.drain(..) { if b[0] == 5 { mouse = b.clone(); } tell(b); } }
                }
                _ = tick.tick() => if let Some(p) = &mut pace {
                    let busy = disks.iter().filter_map(|d| d.upgrade()).any(|d| d.waiting.load(Relaxed) > 0);
                    if p.may_ask(sent.load(Relaxed), busy, Instant::now()) && !tell(vec![3, 1, 0, 0, 0, 0, 255, 255, 255, 255]) { break; }
                },
            } }
            // QEMU lets go of the keys when a viewer leaves, but not of the mouse buttons
            if mouse.get(1).is_some_and(|b| *b != 0) {
                let _ = tokio::time::timeout(Duration::from_secs(3), going.wait_for(|g| *g)).await;
                mouse[1] = 0; tell(mouse); tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let _ = s.shutdown(std::net::Shutdown::Both);
        });
        Ok(())
    }
}
/// One place among the viewers of a machine's screen, given back at the end.
struct Viewer(Arc<AtomicUsize>);
impl Viewer {
    fn new(n: &Arc<AtomicUsize>) -> Option<Self> { let v = Self(n.clone()); (n.fetch_add(1, Relaxed) < 3).then_some(v) }
}
impl Drop for Viewer { fn drop(&mut self) { self.0.fetch_sub(1, Relaxed); } }

/// How far the pictures may run ahead of the viewer. Nothing that was sent can be taken back, so all of it
/// comes before the answer to the next key press. So no more is on its way than the line carries in one
/// round trip and 150 ms: the best speed of the last seconds is measured, as is the shortest delay.
struct Pace { read: u64, /** when the picture on its way began to come, if nothing was before it; and where it ends, once known */ since: Option<(Instant, u64)>, /** the last question: when, and what had been sent by then */ asked: Option<(Instant, u64)>, /** the line was empty then */ empty: bool, delay: f64, marks: std::collections::VecDeque<(Instant, u64)>, best: std::collections::VecDeque<(Instant, f64)>, rest: Instant }
impl Pace {
    fn new() -> Self { let t = Instant::now(); Self { read: 0, since: None, asked: None, empty: false, delay: 1.0, marks: Default::default(), best: Default::default(), rest: t } }
    /// The viewer has read `read` of the `sent` bytes.
    fn read(&mut self, sent: u64, read: u64, now: Instant) {
        self.read = read;
        self.marks.push_back((now, read));
        while self.marks.len() > 2 && now - self.marks[1].0 > Duration::from_millis(500) { self.marks.pop_front(); }
        let (t, r) = self.marks[0];
        self.best.push_back((now, (read - r) as f64 / (now - t).as_secs_f64().max(0.5)));
        while self.best.front().is_some_and(|b| now - b.0 > Duration::from_secs(4)) { self.best.pop_front(); }
        if let Some((t, end)) = self.since && (sent <= read || read >= end) {
            self.since = None;
            // all has arrived: how long it took from the asking; the shortest time there was is the line's own
            let took = (now - t).as_secs_f64();
            self.delay = self.delay.min(took);
            self.rest = now + Duration::from_secs_f64((took - self.delay).min(2.0));
        } else if sent <= read && self.empty && let Some((t, before)) = self.asked && read > before {
            // it came and went between two looks at the clock
            self.delay = self.delay.min((now - t).as_secs_f64());
            self.empty = false;
        }
    }
    fn window(&self) -> f64 { (self.best.iter().fold(0.0, |a: f64, b| a.max(b.1)) * (self.delay + 0.15)).clamp(48e3, 2e6) }
    /// `busy`: changes to the disk are waiting for the same line. Then there is one picture at a time, and
    /// between two of them the line is left alone for as long as the last one took.
    fn may_ask(&mut self, sent: u64, busy: bool, now: Instant) -> bool {
        // QEMU remembers a question until it has something to show. Asked twice, it would send two pictures.
        if let Some((t, before)) = self.asked {
            if sent == before && now - t < Duration::from_secs(2) { return false; }
            if sent > before && self.empty { (self.since, self.empty) = (Some((now, u64::MAX)), false); }
        }
        let ahead = sent.saturating_sub(self.read);
        let ok = if busy { ahead == 0 && now >= self.rest } else { (ahead as f64) < self.window() };
        // the next picture is asked for: the one that is measured ends here
        if ok && let Some((_, end)) = &mut self.since && *end == u64::MAX { *end = sent; }
        if ok { (self.asked, self.empty) = (Some((now, sent)), ahead == 0); }
        ok
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        self.boxed.kill();
        // the working copy is unreadable without its key, but the space belongs to the owner
        for _ in 0..50 { if std::fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() { break; } std::thread::sleep(Duration::from_millis(50)); }
    }
}

/// Carries the machine's network frames to the borrower and back. Nothing here can reach the
/// lender's network: frames only ever go into the encrypted connection.
fn cable(s: UnixStream, live: Live, up: Arc<Meter>, down: Arc<Meter>, rt: tokio::runtime::Handle) {
    let (Ok(mut r), Ok(mut w)) = (s.try_clone(), s.try_clone()) else { return };
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
    std::thread::spawn(move || {
        let mut h = [0; 4];
        while r.read_exact(&mut h).is_ok() {
            let n = u32::from_be_bytes(h) as usize;
            if n > 65600 { break; }
            let mut b = vec![0; n];
            if r.read_exact(&mut b).is_err() || tx.blocking_send(b).is_err() { break; }
        }
    });
    let (btx, brx) = std::sync::mpsc::sync_channel::<Vec<u8>>(256);
    std::thread::spawn(move || { for f in brx { if w.write_all(&(f.len() as u32).to_be_bytes()).is_err() || w.write_all(&f).is_err() { break; } } });
    rt.spawn(async move {
        loop {
            let c = live.get().await;
            let Ok((mut send, mut recv)) = crate::link::open(&c, kind::NET, 1).await else { tokio::time::sleep(Duration::from_millis(300)).await; continue };
            let (btx, down) = (btx.clone(), down.clone());
            let mut back = tokio::spawn(async move {
                while let Ok(f) = read_frame(&mut recv).await { down.pass(f.len(), true).await; let _ = btx.try_send(f); } // full? drop, as any network does
            });
            loop { tokio::select! {
                _ = &mut back => break,
                f = rx.recv() => {
                    let Some(f) = f else { back.abort(); return };
                    // all that is ready goes together
                    let mut b = [&(f.len() as u32).to_be_bytes()[..], &f].concat();
                    while b.len() < 32 << 10 && let Ok(f) = rx.try_recv() { b.extend((f.len() as u32).to_be_bytes()); b.extend(f); }
                    up.pass(b.len(), true).await;
                    if send.write_all(&b).await.is_err() { back.abort(); break; }
                }
            } }
        }
    });
}

/// Removes what Windows remembers about the sandbox.
pub fn uninstall() { forget(PROFILE); }

#[cfg(test)]
mod tests {
    use super::*;
    /// Plays a line of `rate` bytes a second and `trip` seconds: pictures of `size` bytes, always a new one.
    /// Returns (bytes a second, the longest time a byte was under way).
    fn play(rate: f64, trip: f64, size: u64, busy: bool) -> (f64, f64) {
        let (t0, mut p) = (Instant::now(), Pace::new());
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        p.read(0, 0, t0);
        let (mut sent, mut free, mut worst, mut got) = (0u64, 0.0f64, 0.0f64, 0u64);
        let mut way: std::collections::VecDeque<(f64, u64)> = Default::default(); // when the report arrives
        for i in 0..(20.0 / 0.033) as u32 {
            let now = i as f64 * 0.033;
            while way.front().is_some_and(|w| w.0 <= now) { let w = way.pop_front().unwrap(); p.read(sent, w.1, at(w.0)); got = w.1; }
            if p.may_ask(sent, busy, at(now)) { sent += size; free = free.max(now) + size as f64 / rate; way.push_back((free + trip, sent)); if now > 5.0 { worst = worst.max(free - now); } }
        }
        (got as f64 / 20.0, worst)
    }
    #[test]
    fn pictures_fill_a_fast_line_and_do_not_pile_up_on_a_slow_one() {
        let (fast, wait) = play(2.5e6, 0.18, 60_000, false);
        assert!(fast > 1.2e6 && wait < 0.5, "{fast} {wait}");
        let (slow, wait) = play(50e3, 0.3, 20_000, false);
        assert!(slow > 35e3 && wait < 2.0, "{slow} {wait}");
        // from steady motion to a busy disk: one picture may be late, but not by the two seconds of a long rest
        let (t0, mut p) = (Instant::now(), Pace::new());
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        p.read(0, 0, t0);
        let (mut sent, mut way, mut last, mut gap) = (0u64, std::collections::VecDeque::new(), 0, 0);
        for i in 0..300u64 {
            let now = i * 33;
            while way.front().is_some_and(|w: &(u64, u64)| w.0 <= now) { let w = way.pop_front().unwrap(); p.read(sent, w.1, at(w.0)); }
            if p.may_ask(sent, now > 6000, at(now)) { sent += 30_000; way.push_back((now + 200, sent)); if now > 6000 { gap = gap.max(now - last); } last = now; }
        }
        assert!(gap < 900 && last > 9000, "the picture stood still for {gap} ms");
        // the disk waits for the same line: it gets about half
        let (shared, _) = play(1e6, 0.18, 200_000, true);
        assert!(shared < 0.6e6 && shared > 0.2e6, "{shared}");
    }
}
