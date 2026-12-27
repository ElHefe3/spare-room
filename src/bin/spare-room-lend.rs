//! The lender's program: a tray icon, a dashboard, and the machine when it is in use.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use spare_room::{grant::*, host, link::{self, Ask, Boot, Invite, Live, Meter, Tell, kind}, log, machine::Machine, note, scene, ui};
use std::{collections::VecDeque, path::PathBuf, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering::Relaxed}}, time::{Duration, Instant}};
use tokio::sync::Notify;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Saved { name: String, rules: Rules, peer: Option<Peer>, internet: bool, totals: Totals, /** the borrower may read this program's log */ share_log: bool }
#[derive(Serialize, Deserialize, Clone)]
struct Peer { invite: Invite, name: String, confirmed: bool, check: String }
impl Peer { fn same(&self, p: &Self) -> bool { self.invite.to.id == p.invite.to.id && self.invite.secret == p.invite.secret } }
#[derive(Serialize, Deserialize, Default, Clone, Copy)]
#[serde(default)]
struct Totals { hours: f64, core_hours: f64, up_gb: f64, down_gb: f64, credits: f64 }

#[derive(Default)]
struct Run {
    state: State, why: String, machine: Option<Arc<Machine>>, boot: Boot, asked: bool, /** for whom, and over which connection */ peer: Option<Peer>, live: Live, /** it was to end at once */ now_off: bool, since: Option<Instant>, deadline: Option<Instant>, lost: Option<Instant>,
    /// the borrower asked for a pause; and since when the machine is paused for the borrower's sake
    hold: bool, idle: Option<Instant>,
    /// while it shuts down: how many blocks have come home, and when the last one did; and when it began
    home: u64, moved: Option<Instant>, ending: Option<Instant>,
    /// its minute was over: what was written until then may still go home, and after that comes one last minute.
    /// `forced`: a rule of the lender ended it, so that takes minutes at most
    marks: Option<Vec<u64>>, last: Option<Instant>, forced: bool,
    now: Now, all_cpu: f64, history: VecDeque<[f64; 4]>, last_error: String,
}
struct App { saved: Mutex<Saved>, run: Mutex<Run>, file: PathBuf, dir: PathBuf, /** the connection to the borrower. Each pairing gets a new one, so that nothing of an old borrower can reach the next */ live: Mutex<Live>, up: Arc<Meter>, down: Arc<Meter>, me: [u8; 32], relink: Notify, link: Mutex<String>, pc: Pc, /** blocks a start needed, still to be told to the borrower */ needed: Mutex<Option<spare_room::disk::Ranges>>, /** this program is being closed */ leaving: AtomicBool }
type A = Arc<App>;

impl App {
    fn save(&self) { host::save(&self.file, &*self.saved.lock().unwrap()); }
    /// Why the machine may not run right now, if so. The bool: pause it (true) or shut it down.
    fn refusal(&self) -> Option<(String, bool)> {
        if self.leaving.load(Relaxed) { return Some(("The lender is closing Spare Room".into(), false)); }
        let r = &self.saved.lock().unwrap().rules;
        if !r.open { return Some(("The lender has switched sharing off".into(), false)); }
        if r.credits.on && r.credits.left <= 0.0 { return Some(("The credits are used up".into(), false)); }
        if !r.in_hours(host::minute()) { return Some(("Outside the agreed hours".into(), false)); }
        if r.away_only && host::idle_s() < 180 { return Some(("The lender is using the PC".into(), true)); }
        None
    }
    fn shared(&self) -> Shared {
        let no = self.refusal();
        let r = self.saved.lock().unwrap().rules.clone();
        let run = self.run.lock().unwrap();
        let why = if !run.why.is_empty() { run.why.clone() } else if let Some((w, _)) = &no { w.clone() } else { run.last_error.clone() };
        let per_hour = r.prices.ram_gb_hour * r.ram_mb as f64 / 1024.0 + r.prices.core_hour * run.now.cpu / 100.0 * self.pc.cores as f64;
        Shared { state: run.state, why, can_start: no.is_none() && run.state == State::Off, cores: r.cores, cpu_percent: r.cpu_percent, ram_mb: r.ram_mb, storage_gb: r.storage_gb, keep_copy: r.keep_copy, held: run.hold && run.machine.is_some(), hold_minutes: r.hold_minutes, net_mbps: r.net_mbps, gpu: r.gpu, gpu_percent: r.gpu_percent,
            credits: r.credits.on.then_some(r.credits.left), per_hour, now: run.now }
    }
    /// Changes who this PC is lent to. Nothing of the one before stays: no machine, copy or connection.
    fn pair(&self, peer: Option<Peer>) {
        { let mut s = self.saved.lock().unwrap(); s.peer = peer; s.share_log = false; log::fresh(); *self.live.lock().unwrap() = Live::default(); }
        *self.needed.lock().unwrap() = None;
        self.stop(true, "The lender ended the pairing");
        self.run.lock().unwrap().last_error.clear();
        self.forget_copy();
    }
    fn forget_copy(&self) { let _ = std::fs::remove_dir_all(self.dir.join("copy")); }
    /// `again`: the system inside asked for a restart. That goes on only if nobody stopped the machine meanwhile.
    fn start(&self, boot: Boot, peer: Peer, live: Live, again: bool) -> Result<()> {
        let mut run = self.run.lock().unwrap();
        if let Some((why, _)) = self.refusal() { bail!(why); }
        let r = self.saved.lock().unwrap().rules.clone();
        if again { if !run.asked || run.machine.is_some() || run.state != State::Stopping { bail!("It was stopped"); } }
        else if run.machine.is_some() || run.state != State::Off { bail!("The machine is still on"); }
        if !self.paired(&peer) { bail!("The pairing has ended"); }
        let free = host::free_ram_mb();
        let need = r.ram_mb + spare_room::machine::extra_mb(r.gpu);
        let spare = if cfg!(debug_assertions) { std::env::var("SPARE_ROOM_FREE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1024) } else { 1024 };
        if free < need + spare { bail!("The lender's PC has only {free} MB of memory free right now; the machine needs {need} MB and 1 GB must stay free"); }
        let m = Machine::start(&r, &boot, &host::engine_dir(), self.dir.join("machine"), &self.dir.join("copy"), live.clone(), self.up.clone(), self.down.clone())?;
        *run = Run { state: State::Running, machine: Some(Arc::new(m)), boot, asked: true, peer: Some(peer), live, since: Some(Instant::now()), hold: again && run.hold, history: std::mem::take(&mut run.history), ..Default::default() };
        Ok(())
    }
    /// The borrower wants the machine frozen, or wants to go on. The rules still decide whether it runs.
    /// (`asked` is still true while it restarts by itself: then the wish counts for what comes next.)
    fn hold(&self, on: bool) { let mut run = self.run.lock().unwrap(); if run.asked && run.state != State::Off { run.hold = on; } }
    /// Whether this is still the borrower this PC is paired with.
    fn paired(&self, p: &Peer) -> bool { self.saved.lock().unwrap().peer.as_ref().is_some_and(|q| q.same(p)) }
    fn stop(&self, now: bool, why: &str) {
        let mut run = self.run.lock().unwrap();
        (run.asked, run.hold) = (false, false);
        run.now_off |= now;
        let Some(m) = run.machine.clone() else { return };
        if now { m.kill(); } else if run.state != State::Stopping { if run.state == State::Paused { m.resume(); } m.power_button(); let t = Instant::now(); (run.deadline, run.home, run.moved, run.ending) = (Some(t + Duration::from_secs(60)), 0, Some(t), Some(t)); }
        run.state = State::Stopping;
        run.why = why.into();
    }
}

/// Once a second: measure, charge, and apply the lender's rules.
async fn keeper(app: A) {
    let (mut cpu, mut last, mut t, mut saved) = (host::Cpu::default(), (0u64, 0u64, 0u64), Instant::now(), Instant::now());
    let (mut told, mut before): (Instant, Option<(State, String)>) = (Instant::now(), None);
    let (mut gpu, mut duty, mut last_in_line): (Option<(u32, host::Gpu)>, f64, bool) = (None, 1.0, false);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let dt = t.elapsed().as_secs_f64();
        t = Instant::now();
        let all = cpu.percent();
        { let r = &app.saved.lock().unwrap().rules; let b = r.net_mbps as u64 * 125_000; app.up.set_rate(b); app.down.set_rate(b); }
        let no = app.refusal();
        let (up, down) = (app.up.count(), app.down.count());
        let mut over = None;
        let mut rest = None;
        {
            let mut run = app.run.lock().unwrap();
            run.all_cpu = all;
            let mut now = Now { up_mbps: (up - last.1) as f64 / 125_000.0 / dt, down_mbps: (down - last.2) as f64 / 125_000.0 / dt, ..Default::default() };
            if let Some(m) = run.machine.clone() {
                let u = m.usage();
                let core_s = u.cpu_100ns.saturating_sub(last.0) as f64 / 1e7;
                last.0 = u.cpu_100ns;
                now.cpu = (100.0 * core_s / dt / app.pc.cores as f64).min(100.0);
                now.ram_mb = (u.memory >> 20) as u32;
                now.storage_mb = m.disks.iter().map(|d| (d.used.load(Relaxed) >> 20) as u32).sum();
                now.unsent_mb = m.disks.iter().map(|d| (d.waiting.load(Relaxed) >> 20) as u32).sum();
                if m.gpu {
                    if gpu.as_ref().is_none_or(|g| g.0 != m.pid()) { gpu = host::Gpu::of(m.pid()).map(|g| (m.pid(), g)); (duty, last_in_line) = (1.0, false); }
                    if !last_in_line { last_in_line = m.graphics_last(); if last_in_line { note!("graphics: the owner's programs go first"); } }
                    if let Some((_, g)) = &gpu { (now.gpu, now.gpu_mb) = g.read(); }
                }
                let net = (up - last.1) + (down - last.2);
                {
                    let mut s = app.saved.lock().unwrap();
                    m.set_cpu(s.rules.cpu_percent);
                    let c = s.rules.prices.cost(Spent { core_s, ram_gb_s: m.ram_mb as f64 / 1024.0 * dt, net_bytes: net, gpu_s: now.gpu / 100.0 * dt });
                    // steer towards the limit: the busier the card, the longer the machine rests each second
                    let most = s.rules.gpu_percent as f64;
                    duty = if m.gpu && most < 100.0 && now.gpu > 0.5 { (duty * (most / now.gpu).clamp(0.5, 1.25)).clamp(0.05, 1.0) } else { (duty + 0.1).min(1.0) };
                    if duty < 0.97 && run.state == State::Running && !m.resting.swap(true, Relaxed) { rest = Some((m.clone(), 1.0 - duty)); }
                    if s.rules.credits.on { s.rules.credits.left = (s.rules.credits.left - c).max(0.0); }
                    s.totals.credits += c;
                    s.totals.hours += dt / 3600.0;
                    s.totals.core_hours += core_s / 3600.0;
                    s.totals.up_gb += (up - last.1) as f64 / 1e9;
                    s.totals.down_gb += (down - last.2) as f64 / 1e9;
                }
                let linked = run.live.now().is_some();
                if linked { run.lost = None; } else if run.lost.is_none() { run.lost = Some(Instant::now()); }
                let lost = run.lost.map_or(0, |l| l.elapsed().as_secs());
                if let Some(code) = m.exited() {
                    let reason = m.reason();
                    note!("machine: the engine has ended, code {code}, reason {}, after {} s; its last lines: {}", if reason.is_empty() { "none given" } else { &reason }, run.since.map_or(0, |t| t.elapsed().as_secs()), m.log().lines().filter(|l| !l.contains("warning")).rev().take(3).collect::<Vec<_>>().join(" / "));
                    if m.restart.load(Relaxed) && run.asked && no.is_none() { over = Some((m.clone(), run.peer.clone().map(|p| (run.boot.clone(), p, run.live.clone())))); }
                    else if run.state != State::Stopping && code != 0 { run.last_error = format!("The machine stopped by itself: {}", m.log().lines().filter(|l| !l.contains("warning")).last().unwrap_or("no reason given")); }
                    else if run.state != State::Stopping { run.last_error = if reason == "guest-shutdown" { "The system inside switched the machine off" } else { "The machine ended by itself, without a reason" }.into(); }
                    if over.is_none() { over = Some((m.clone(), None)); }
                    (run.machine, run.state, run.why, run.since, run.deadline) = (None, State::Stopping, "Sending the last changes".into(), None, None);
                    last.0 = 0;
                } else if run.state == State::Stopping {
                    // It gets a minute. But the system inside waits until its last changes are home, and on a slow
                    // line that takes longer: as long as they are moving, it gets more. A system that just goes on does not.
                    let home: u64 = m.disks.iter().map(|d| d.home.load(Relaxed)).sum();
                    if home != run.home { (run.home, run.moved) = (home, Some(Instant::now())); }
                    if run.deadline.is_some_and(|d| Instant::now() > d) {
                        let first = run.marks.is_none();
                        let marks = run.marks.get_or_insert_with(|| m.disks.iter().map(|d| d.mark()).collect());
                        let waits = m.disks.iter().zip(marks.iter()).any(|(d, k)| d.unsafe_before(*k));
                        let most = Duration::from_secs(if run.forced { 300 } else { 1800 });
                        let stuck = run.moved.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) || run.ending.is_none_or(|t| t.elapsed() > most);
                        if !waits && !first { run.last.get_or_insert_with(Instant::now); }
                        if if waits { stuck } else { first || run.last.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) } { m.kill(); }
                    }
                } else if let Some((why, false)) = &no {
                    let why = why.clone(); drop(run); app.stop(false, &why); run = app.run.lock().unwrap(); run.forced = true;
                } else {
                    // paused for the borrower: only so long, for it takes the lender's memory all the while
                    if run.hold || lost > 20 { run.idle.get_or_insert_with(Instant::now); } else { run.idle = None; }
                    let most = app.saved.lock().unwrap().rules.hold_minutes;
                    if run.idle.is_some_and(|t| t.elapsed() > Duration::from_secs(most as u64 * 60)) {
                        let why = format!("It was paused for {}, the longest the lender allows", span(most));
                        // without a connection it cannot shut down in an orderly way: its last writes would wait for ever
                        drop(run); app.stop(lost > 20, &why); run = app.run.lock().unwrap();
                        run.forced = true;
                        run.last_error = why; // still to be read when the borrower comes back
                    }
                    let why = no.as_ref().map(|n| n.0.clone()).or(run.hold.then(|| "Paused by the borrower".into())).or((lost > 20).then(|| "Waiting for the connection".into()));
                    match (why, run.state) {
                        (Some(w), State::Paused) => run.why = w,
                        (Some(w), State::Running) => { m.pause(); (run.state, run.why) = (State::Paused, w); }
                        (None, State::Paused) => { m.resume(); (run.state, run.why) = (State::Running, String::new()); }
                        _ => {}
                    }
                }
            } else { last.0 = 0; }
            host::fine_timers(run.machine.is_some());
            (last.1, last.2) = (up, down);
            run.now = now;
            let is = (run.state, run.why.clone());
            if before.as_ref() != Some(&is) { note!("the machine is {:?}{}{}", is.0, if is.1.is_empty() { "" } else { ": " }, is.1); if !run.last_error.is_empty() && is.0 == State::Off { note!("last message: {}", run.last_error); } before = Some(is); }
            if told.elapsed() > Duration::from_secs(10) && (run.machine.is_some() || told.elapsed() > Duration::from_secs(300)) {
                told = Instant::now();
                let (n, ms) = run.machine.iter().flat_map(|m| &m.disks).fold((0, 0), |a, d| (a.0 + d.waited.0.load(Relaxed), a.1 + d.waited.1.load(Relaxed)));
                note!("{:?}: processor {:.0}%, memory {} MB, up {:.1} down {:.1} Mbps, copy {} MB, unsent {} MB, waited for {n} blocks ({} s) | PC {all:.0}% busy, {} MB free | {}", run.state, now.cpu, now.ram_mb, now.up_mbps, now.down_mbps, now.storage_mb, now.unsent_mb, ms / 1000, host::free_ram_mb(), app.link.lock().unwrap());
            }
            run.history.push_back([all, now.cpu, now.up_mbps, now.down_mbps]);
            if run.history.len() > 120 { run.history.pop_front(); }
        }
        if let Some((m, part)) = rest {
            let app = app.clone();
            tokio::spawn(async move {
                // Several short rests look smoother than one long one. But a pause first sends home what the
                // machine has written, which can take a round trip: that time counts as rest too, and then
                // one rest has to do for the whole second.
                let (mut times, mut turn) = (5, 0);
                while turn < times {
                    turn += 1;
                    let (t, share) = (Instant::now(), 0.95 / times as f64);
                    m.pause_done().await;
                    let took = t.elapsed().as_secs_f64();
                    if turn == 1 && took > 0.04 { times = 1; }
                    tokio::time::sleep(Duration::from_secs_f64((part * 0.95 / times as f64 - took).max(0.0))).await;
                    // in one step with the look at the state, or a pause in between would be undone
                    { let run = app.run.lock().unwrap(); if run.state == State::Paused { break; } m.resume(); }
                    if turn < times { tokio::time::sleep(Duration::from_secs_f64((1.0 - part) * share)).await; }
                }
                m.resting.store(false, Relaxed);
            });
        }
        if let Some((m, again)) = over {
            let app = app.clone();
            tokio::spawn(async move {
                let peer = app.run.lock().unwrap().peer.clone();
                let ours = |a: &App| peer.as_ref().is_some_and(|p| a.paired(p));
                // "Stop now" counts here as well; and for a former borrower nothing is sent any more
                let most = || { let now = app.run.lock().unwrap().now_off; Duration::from_secs(if !ours(&app) { 0 } else if now { 20 } else { 1800 }) };
                let ok = m.finish(Duration::from_secs(20), most).await;
                // development builds only: a restart is over so quickly that a test cannot do anything during it
                if cfg!(debug_assertions) && let Some(ms) = std::env::var("SPARE_ROOM_RESTART").ok().and_then(|v| v.parse().ok()) { tokio::time::sleep(Duration::from_millis(ms)).await; }
                { let mut n = app.needed.lock().unwrap(); if ours(&app) { *n = m.disks[0].needed(true); } }
                let app2 = app.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    drop(m);
                    // the system inside asked for a restart: the same run goes on, so its own copy is the previous one
                    let e = match again.filter(|_| ok) { Some((mut b, p, l)) => { b.previous = Some(b.session.clone()); match app2.start(b, p, l, true) { Ok(()) => return, Err(e) => Some(e) } } None => None };
                    let mut run = app2.run.lock().unwrap();
                    (run.state, run.why) = (State::Off, String::new());
                    if !app2.saved.lock().unwrap().rules.keep_copy { app2.forget_copy(); } // switched off meanwhile
                    if let Some(e) = e && run.asked { run.last_error = format!("{e:#}"); }
                    if !ok && peer.as_ref().is_some_and(|p| app2.paired(p)) { let e = "The last changes did not reach the borrower in time, as after a power cut"; run.last_error = if run.last_error.is_empty() { e.into() } else { format!("{}. {e}", run.last_error) }; }
                }).await;
            });
        }
        let refilled = app.saved.lock().unwrap().rules.credits.refill(host::unix());
        if refilled || saved.elapsed() > Duration::from_secs(30) { app.save(); saved = Instant::now(); }
    }
}

/// Sends a message, or gives the connection up: a borrower that no longer reads must not hold up the rest.
async fn say(s: &mut iroh::endpoint::SendStream, t: &Tell) -> Result<()> { tokio::time::timeout(Duration::from_secs(10), link::send(s, t)).await.context("the other side does not listen")? }

/// The borrower introduces itself, or has moved. False: this PC is paired with someone else by now.
fn welcome(app: &A, peer: &Peer, name: String, to: iroh::EndpointAddr) -> bool {
    let to = link::tidy(to);
    let mut s = app.saved.lock().unwrap();
    let Some(p) = s.peer.as_mut().filter(|p| p.same(peer)) else { return false };
    (p.name, p.confirmed) = (name.chars().take(60).collect(), true);
    // its address may have changed since the invite; its key may not
    // (without a relay it may just not have found one yet: then the old address is the better one)
    let better = to.relay_urls().next().is_some() || p.invite.to.relay_urls().next().is_none();
    if to.id == p.invite.to.id && !to.is_empty() && better { p.invite.to = to; }
    drop(s);
    app.save();
    true
}

/// Keeps one connection to the borrower open, for as long as there is one to connect to.
async fn linker(app: A, key: iroh::SecretKey) {
    let mut ep: Option<(bool, iroh::Endpoint)> = None;
    let mut misses = 0;
    loop {
        let begun = Instant::now();
        let (peer, internet, name, live) = { let s = app.saved.lock().unwrap(); (s.peer.clone(), s.internet, s.name.clone(), app.live.lock().unwrap().clone()) };
        let Some(peer) = peer else { *app.link.lock().unwrap() = "Not paired".into(); app.relink.notified().await; continue };
        let one = async {
            if ep.as_ref().is_none_or(|e| e.0 != internet) { if let Some((_, e)) = ep.take() { e.close().await; } ep = Some((internet, link::endpoint(key.clone(), internet, 0, None).await?)); }
            let ep = &ep.as_ref().unwrap().1;
            *app.link.lock().unwrap() = "Connecting".into();
            let c = tokio::time::timeout(Duration::from_secs(20), ep.connect(peer.invite.to.clone(), link::ALPN)).await.context("no answer")?.map_err(|e| anyhow::anyhow!("{e}"))?;
            c.set_max_concurrent_bi_streams(8u32.into()); // the borrower only opens screens
            let (mut s, mut r) = tokio::time::timeout(Duration::from_secs(10), link::open(&c, kind::CONTROL, 3)).await.context("no answer")??;
            say(&mut s, &Tell::Hello { secret: (!peer.confirmed).then(|| peer.invite.secret.clone()), name }).await?;
            match tokio::time::timeout(Duration::from_secs(10), link::recv::<Ask>(&mut r)).await.context("no answer")?? {
                Ask::Welcome { name, to } => if !welcome(&app, &peer, name, to) { c.close(0u32.into(), b"bye"); bail!("the pairing was changed"); },
                Ask::No { why } => {
                    // a borrower who removed this room will not come back for the machine
                    if peer.confirmed && app.paired(&peer) { app.stop(true, "The borrower has ended the pairing"); }
                    bail!("The other side said no: {why}")
                }
                _ => bail!("unexpected answer"),
            }
            *app.link.lock().unwrap() = "Connected".into();
            misses = 0;
            live.set(Some(c.clone()));
            let (mut way, mut tick) = (None, tokio::time::interval(Duration::from_secs(1)));
            let (atx, mut arx) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move { while let Ok(a) = link::recv::<Ask>(&mut r).await { if atx.send(a).await.is_err() { break; } } });
            loop { tokio::select! {
                _ = tick.tick() => {
                    say(&mut s, &Tell::Status(app.shared())).await?;
                    if let Some((direct, ms, relay)) = link::path(&c) { let w = Some((direct, relay.clone())); if way != w { note!("connected {}, {ms} ms", if direct { "directly".into() } else { format!("through the relay {relay}") }); way = w; } *app.link.lock().unwrap() = if direct { format!("Connected directly, {ms} ms") } else { format!("Connected through the relay {relay}, {ms} ms") }; }
                    if app.saved.lock().unwrap().share_log { let lines = log::take(); if !lines.is_empty() { say(&mut s, &Tell::Log { lines }).await?; } }
                    let m = app.run.lock().unwrap().machine.clone();
                    let late = app.needed.lock().unwrap().take();
                    if let Some(blocks) = late.or_else(|| m.and_then(|m| m.disks[0].needed(false))) { say(&mut s, &Tell::Needed { blocks }).await?; }
                }
                a = arx.recv() => match a.context("disconnected")? {
                    _ if !app.paired(&peer) => { c.close(0u32.into(), b"bye"); return Ok(()); }
                    Ask::Welcome { name, to } => { welcome(&app, &peer, name, to); }
                    Ask::Start(boot) => {
                        let (a, session, p, l) = (app.clone(), boot.session.clone(), peer.clone(), live.clone());
                        let why = tokio::task::spawn_blocking(move || a.start(boot, p, l, false)).await?.err().map(|e| format!("{e:#}"));
                        note!("the borrower asked for a start: {}", why.as_deref().unwrap_or("started"));
                        if let Some(w) = &why { app.run.lock().unwrap().last_error = w.clone(); }
                        say(&mut s, &Tell::Status(app.shared())).await?;
                        say(&mut s, &Tell::Started { session, why }).await?;
                    }
                    Ask::Stop { now } => { note!("the borrower asked to {}", if now { "switch it off" } else { "shut it down" }); app.stop(now, "Stopped by the borrower"); }
                    Ask::Hold { on } => { note!("the borrower asked to {}", if on { "pause" } else { "continue" }); app.hold(on); }
                    _ => {}
                },
                s = c.accept_bi() => {
                    let (send, mut recv) = s?;
                    let app = app.clone();
                    tokio::spawn(async move {
                        let mut k = [0]; tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut k)).await??;
                        // the only thing the borrower may open on this PC is the machine's own screen
                        if k[0] == kind::SCREEN { let m = app.run.lock().unwrap().machine.clone(); if let Some(m) = m { m.screen(send, recv, app.up.clone(), app.down.clone())?; } }
                        anyhow::Ok(())
                    });
                }
            } }
        };
        // a change of the pairing or the settings ends the connection, whatever it is waiting for
        let (r, new): (Result<()>, bool) = tokio::select! { r = one => (r, false), _ = app.relink.notified() => (Ok(()), true) };
        if let Some(c) = live.now() { c.close(0u32.into(), b"bye"); }
        live.set(None);
        if new { misses = 0; continue; }
        let hint = if !internet && peer.invite.to.relay_urls().next().is_some() { ". This invite was made for the internet: switch on \"Connect over the internet\" below" } else { "" };
        if let Err(e) = &r { note!("not connected: {e:#}"); }
        if let Err(e) = r { *app.link.lock().unwrap() = format!("Not connected: {e:#}{hint}"); }
        // try again at once after a good connection, and then ever less often
        let wait = if begun.elapsed() > Duration::from_secs(30) && misses == 0 { 0 } else { [1, 2, 5][misses.min(2)] };
        misses += 1;
        let _ = tokio::time::timeout(Duration::from_secs(wait), app.relink.notified()).await;
    }
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
enum Do { Rules { rules: Rules }, Pair { code: String }, Forget, Stop { now: bool }, Settings { name: String, internet: bool }, Credits { left: f64 }, ShareLog { on: bool } }
fn act(app: &A, d: Do) -> Result<()> {
    match d {
        Do::Rules { mut rules } => {
            rules.fit(app.pc);
            let mut s = app.saved.lock().unwrap();
            // the balance moves every second; only the Credits action may set it
            (rules.credits.left, rules.credits.next) = (s.rules.credits.left, if rules.credits.every == s.rules.credits.every { s.rules.credits.next } else { 0 });
            s.rules = rules;
            let keep = s.rules.keep_copy;
            drop(s);
            if !keep && app.run.lock().unwrap().state == State::Off { app.forget_copy(); }
        }
        Do::Credits { left } => { let mut s = app.saved.lock().unwrap(); s.rules.credits.left = left; s.rules.fit(app.pc); }
        Do::Pair { code } => {
            let invite = Invite::read(&code)?;
            let check = link::check_number(&app.me, invite.to.id.as_bytes(), &invite.secret);
            // first the pairing and then the machine: a start that comes in between must find one or the other
            let peer = Some(Peer { name: invite.from.chars().take(60).collect(), invite, confirmed: false, check });
            app.pair(peer);
            app.relink.notify_one();
        }
        Do::Forget => { app.pair(None); app.relink.notify_one(); }
        // only from now on: what was noted before was not meant for anyone else
        Do::ShareLog { on } => { app.saved.lock().unwrap().share_log = on; log::fresh(); note!("the log is {} to the borrower", if on { "shown" } else { "no longer shown" }); }
        Do::Stop { now } => app.stop(now, "Stopped by the lender"),
        Do::Settings { name, internet } => { { let mut s = app.saved.lock().unwrap(); s.name = name.chars().take(60).collect(); s.internet = internet; } app.relink.notify_one(); }
    }
    app.save();
    Ok(())
}

fn main() { if let Err(e) = start() { host::complain(&e); std::process::exit(1); } }
fn start() -> Result<()> {
    if std::env::args().any(|a| a == "--uninstall") { spare_room::machine::uninstall(); let _ = std::fs::remove_dir_all(host::data_dir("lend")?); return Ok(()); }
    let dir = host::data_dir("lend")?;
    // held until the very end: a second program must not start on the same files while this one still sends changes
    let Some(only) = host::Only::one(&dir).map(std::rc::Rc::new) else { return Ok(()) };
    let file = dir.join("settings.json");
    log::open(&dir);
    note!("started, version {}", env!("CARGO_PKG_VERSION"));
    let mut saved: Saved = match std::fs::read(&file) { Ok(b) => serde_json::from_slice(&b).context("settings.json is damaged")?, Err(_) => Saved { name: "A spare room".into(), ..Default::default() } };
    saved.rules.fit(host::pc());
    let key = link::key(&dir.join("key"))?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let app = Arc::new(App { saved: Mutex::new(saved), run: Default::default(), file, dir, live: Default::default(), up: Default::default(), down: Default::default(), me: *key.public().as_bytes(), relink: Notify::new(), link: Default::default(), pc: host::pc(), needed: Default::default(), leaving: false.into() });
    if !app.saved.lock().unwrap().rules.keep_copy { app.forget_copy(); }
    rt.spawn(keeper(app.clone()));
    rt.spawn(linker(app.clone(), key));
    let (a, b, c, h) = (app.clone(), app.clone(), app.clone(), rt.handle().clone());
    ui::live("Spare Room", [1180.0, 860.0], only.clone(), true,
        move || match a.run.lock().unwrap().state { State::Off => (State::Off, "Spare Room: not in use"), State::Paused => (State::Paused, "Spare Room: paused"), s => (s, "Spare Room: IN USE by the borrower") },
        move || b.stop(true, "Stopped by the lender"),
        move |_| Dashboard { app: c.clone(), rt: h.clone(), code: String::new(), error: String::new(), edited: None, forget: false, free: host::free_ram_mb() })?;
    app.leaving.store(true, Relaxed);
    app.stop(true, "");
    // the last changes get a moment to reach the borrower
    let t = Instant::now();
    while app.run.lock().unwrap().state != State::Off && t.elapsed() < Duration::from_secs(25) { std::thread::sleep(Duration::from_millis(100)); }
    app.save();
    // opened again while the last changes were being sent? Then this is what they were waiting for
    let again = only.asked();
    drop(only);
    if again { std::process::Command::new(std::env::current_exe()?).args(std::env::args().skip(1)).spawn()?; }
    Ok(())
}

struct Dashboard { app: A, rt: tokio::runtime::Handle, code: String, error: String, edited: Option<Instant>, forget: bool, free: u32 }
fn gb(mb: u32) -> String { if mb.is_multiple_of(1024) { format!("{} GB", mb / 1024) } else { format!("{:.1} GB", mb as f64 / 1024.0) } }
impl ui::Page for Dashboard {
    fn tick(&mut self, _: &egui::Context) {
        let _rt = self.rt.enter();
        if self.edited.is_some_and(|t| t.elapsed() > Duration::from_millis(700)) { self.edited = None; self.app.save(); }
        self.free = host::free_ram_mb();
    }
    fn command(&mut self, line: &str) -> String {
        let _rt = self.rt.enter();
        if line == "state" { let s = self.app.saved.lock().unwrap().clone(); return serde_json::json!({ "rules": s.rules, "link": *self.app.link.lock().unwrap(), "peer": s.peer.map(|p| (p.name, p.confirmed, p.check)), "shared": self.app.shared(), "totals": s.totals }).to_string(); }
        match serde_json::from_str(line).map_err(anyhow::Error::from).and_then(|d| act(&self.app, d)) { Ok(()) => "ok".into(), Err(e) => format!("error {e:#}") }
    }
    fn ui(&mut self, ui: &mut egui::Ui) {
        let _rt = self.rt.enter();
        let before = self.app.saved.lock().unwrap().rules.clone();
        let mut r = before.clone();
        let shared = self.app.shared();
        let on = shared.state != State::Off;
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui::dot(ui, shared.state);
                ui.heading(match shared.state { State::Off => "Not in use", State::Starting => "Starting", State::Running => "In use by the borrower", State::Paused => "Paused", State::Stopping => "Shutting down" });
                if shared.state != State::Running && r.open && !shared.why.is_empty() { ui.add(egui::Label::new(egui::RichText::new(&shared.why).weak()).truncate()); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui::danger(ui, on, "Stop now").clicked() { self.app.stop(true, "Stopped by the lender"); }
                    ui.label(if r.open { "Sharing is on" } else { "Sharing is off" });
                    ui.add(ui::Switch(&mut r.open, "Sharing"));
                });
            });
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let wide = ui.available_width() > 860.0;
                if wide {
                    ui.columns(2, |c| { self.left(&mut c[0], &mut r, &shared, on); self.right(&mut c[1], &mut r, &shared, on); });
                } else { self.left(ui, &mut r, &shared, on); self.right(ui, &mut r, &shared, on); }
            });
        });
        if r != before { if let Err(e) = act(&self.app, Do::Rules { rules: r }) { self.error = format!("{e:#}"); } self.edited = Some(Instant::now()); }
    }
}
impl Dashboard {
    fn left(&mut self, ui: &mut egui::Ui, r: &mut Rules, s: &Shared, on: bool) {
        let pc = self.app.pc;
        ui::card(ui, "", |ui| {
            let h = (ui.available_width() * 0.66).clamp(220.0, 430.0);
            let l = ui::look(ui);
            if let Some(p) = scene::show(ui, h, r, pc, &s.now, on, l) && let Some(n) = scene::click(p, r, pc) { *r = n; }
            ui::dim(ui, "Click a part to lend it or take it back. Amber parts are lent, and brighten with use.");
        });
        ui::card(ui, "The last two minutes", |ui| {
            let (hist, all) = { let run = self.app.run.lock().unwrap(); (run.history.iter().copied().collect::<Vec<_>>(), run.all_cpu) };
            trace(ui, &hist, r.cpu_percent);
            let l = ui::look(ui);
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(l.lent, format!("Borrower {:.0}%", s.now.cpu));
                ui.colored_label(l.own, format!("Whole PC {all:.0}%"));
                ui.label(format!("Network {:.1} Mbps out, {:.1} in", s.now.up_mbps, s.now.down_mbps));
            });
        });
        ui::card(ui, "Who can use it", |ui| {
            let peer = self.app.saved.lock().unwrap().peer.clone();
            if let Some(p) = peer {
                ui::row(ui, &p.name, p.check.clone());
                ui.label(self.app.link.lock().unwrap().clone());
                ui::dim(ui, "The number on the right is the check number. Both of you should see the same one.");
                if self.forget {
                    ui.label("End the pairing? The machine stops at once, and they need a new invite.");
                    ui.horizontal(|ui| { if ui::danger(ui, true, "End it").clicked() { let _ = act(&self.app, Do::Forget); self.forget = false; } if ui.button("Keep it").clicked() { self.forget = false; } });
                } else if ui.button("End this pairing").clicked() { self.forget = true; }
            } else {
                ui.label("Paste the invite you were sent. Nobody can use this PC until you do.");
                ui.horizontal(|ui| { ui::dim(ui, "If they use a relay of their own, they may ask for this PC's ID first."); if ui.small_button("Copy it").clicked() { ui.ctx().copy_text(iroh::PublicKey::from_bytes(&self.app.me).map(|k| k.to_string()).unwrap_or_default()); } });
                ui.add(egui::TextEdit::multiline(&mut self.code).desired_rows(3).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace).hint_text("SPAREROOM-..."));
                if ui::main_button(ui, "Pair").clicked() { match act(&self.app, Do::Pair { code: self.code.clone() }) { Ok(()) => { self.code.clear(); self.error.clear(); } Err(e) => self.error = format!("{e:#}") } }
            }
            if !self.error.is_empty() { ui.colored_label(ui.visuals().error_fg_color, &self.error); }
            ui.separator();
            let (name, was, paired) = { let s = self.app.saved.lock().unwrap(); (s.name.clone(), s.internet, s.peer.is_some()) };
            let mut net = was;
            ui.horizontal(|ui| { ui.add(ui::Switch(&mut net, "Connect over the internet")); ui.label("Connect over the internet"); });
            ui::dim(ui, "Uses iroh's public relay servers to find each other. They cannot read the traffic. Off: only the same network or a VPN.");
            if net != was { let _ = act(&self.app, Do::Settings { name, internet: net }); }
            if paired {
                let was = self.app.saved.lock().unwrap().share_log;
                let mut on = was;
                ui.horizontal(|ui| { ui.add(ui::Switch(&mut on, "Show my log to the borrower")); ui.label("Show my log to the borrower"); });
                ui::dim(ui, "To find problems together. From now on they can read what this program notes: the connection, the machine, errors, and how busy this PC is and how much memory is free.");
                if on != was { let _ = act(&self.app, Do::ShareLog { on }); }
            }
            if ui.small_button("Show the log file").clicked() { spare_room::host::show_file(&self.app.dir.join("log.txt")); }
        });
    }
    fn right(&mut self, ui: &mut egui::Ui, r: &mut Rules, s: &Shared, on: bool) {
        let pc = self.app.pc;
        let running = self.app.run.lock().unwrap().machine.as_ref().map(|m| (m.cores, m.ram_mb, m.gpu));
        ui::card(ui, "What the borrower may use", |ui| {
            ui.spacing_mut().slider_width = ui.available_width() - 8.0;
            if running.is_some_and(|m| m != (r.cores, r.ram_mb, r.gpu)) { ui::warn(ui, "Memory, cores, storage and the graphics card change the next time the machine starts."); }
            let n = &s.now;
            ui::row(ui, "Processor", if on { format!("{:.0}% of at most {}%", n.cpu, r.cpu_percent) } else { format!("at most {}%", r.cpu_percent) });
            ui.add(egui::Slider::new(&mut r.cpu_percent, 5..=90).step_by(5.0).show_value(false));
            ui::meter(ui, if on { n.cpu / r.cpu_percent as f64 } else { 0.0 });
            ui.add_space(6.0);
            ui::row(ui, "Cores", format!("{} of {}", r.cores, pc.cores));
            ui.add(egui::Slider::new(&mut r.cores, 1..=pc.cores.saturating_sub(1).max(1)).show_value(false));
            ui.add_space(6.0);
            ui::row(ui, "Memory", format!("{} of {}", gb(r.ram_mb), gb((pc.ram_mb + 512) / 1024 * 1024)));
            ui.add(egui::Slider::new(&mut r.ram_mb, 512..=(pc.ram_mb / 4 * 3 / 512 * 512).max(512)).step_by(512.0).show_value(false));
            if on { ui::meter(ui, n.ram_mb as f64 / r.ram_mb as f64); }
            else if self.free < r.ram_mb + spare_room::machine::extra_mb(r.gpu) + 1024 { ui.colored_label(ui.visuals().error_fg_color, format!("Only {} is free on this PC right now, so the machine would not start.", gb(self.free / 100 * 100))); }
            ui.add_space(6.0);
            ui::row(ui, "Storage", if on { format!("{:.1} of {} GB", n.storage_mb as f64 / 1024.0, r.storage_gb) } else { format!("{} GB", r.storage_gb) });
            ui.add(egui::Slider::new(&mut r.storage_gb, 1..=200).logarithmic(true).show_value(false));
            if on { ui::meter(ui, n.storage_mb as f64 / 1024.0 / r.storage_gb as f64); }
            ui.checkbox(&mut r.keep_copy, "Keep the encrypted copy between starts");
            ui::dim(ui, if r.keep_copy { "Starts are much faster, and it goes on taking this space. Only the borrower has the key, so it cannot be read while the machine is off. Switch this off to delete it." } else { "An encrypted working copy. It is deleted when the machine stops." });
            ui.add_space(6.0);
            ui::row(ui, "A paused machine may stay for", span(r.hold_minutes));
            const STEPS: [u32; 9] = [30, 60, 120, 240, 480, 720, 1440, 2880, 4320];
            let mut i = STEPS.iter().rposition(|m| *m <= r.hold_minutes).unwrap_or(0);
            if ui.add(egui::Slider::new(&mut i, 0..=STEPS.len() - 1).show_value(false)).changed() { r.hold_minutes = STEPS[i]; }
            ui::dim(ui, format!("The borrower can pause instead of shutting down, and come back in seconds. It then keeps its {} of memory on this PC, but uses no processor. You can always stop it.", gb(r.ram_mb)));
            ui.add_space(6.0);
            ui::row(ui, "Network speed", if r.net_mbps == 0 { "No limit".into() } else { format!("{} Mbps", r.net_mbps) });
            ui.add(egui::Slider::new(&mut r.net_mbps, 0..=200).step_by(5.0).show_value(false));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.checkbox(&mut r.gpu, egui::RichText::new("Graphics card").family(ui::bold()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let most = if r.gpu_percent < 100 { format!("about {}%", r.gpu_percent) } else { "no limit".into() };
                    ui.label(if !r.gpu { "Not shared".into() } else if on && s.now.gpu_mb > 0 { format!("{:.0}% and {:.1} GB, {most}", n.gpu, n.gpu_mb as f64 / 1024.0) } else { most });
                });
            });
            ui.add_enabled(r.gpu, egui::Slider::new(&mut r.gpu_percent, 10..=100).step_by(5.0).show_value(false));
            if r.gpu && on { ui::meter(ui, n.gpu / r.gpu_percent as f64); }
            ui::dim(ui, "Your own games and programs always go first. The limit is approximate, and memory on the card cannot be limited. It also takes about 1 GB of this PC's memory. Lending it gives the borrower a little more to attack: leave it off if you do not know them well.");
        });
        ui::card(ui, "Credits", |ui| {
            let left = r.credits.left;
            let mut set = None;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("{left:.1}")).font(egui::FontId::new(26.0, ui::bold())));
                ui.weak("left");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.button("Empty").clicked() { set = Some(0.0); } if ui.button("+100").clicked() { set = Some(left + 100.0); } if ui.button("+10").clicked() { set = Some(left + 10.0); } });
            });
            if let Some(left) = set { let _ = act(&self.app, Do::Credits { left }); }
            if on && s.per_hour > 0.01 { ui::dim(ui, format!("Using about {:.1} an hour. {}", s.per_hour, if r.credits.on { format!("Lasts {:.1} hours.", left / s.per_hour) } else { String::new() })); }
            ui.checkbox(&mut r.credits.on, "Stop the machine when credits run out");
            ui.horizontal(|ui| {
                ui.label("Top up to");
                ui.add(egui::DragValue::new(&mut r.credits.refill).range(0.0..=1e6).max_decimals(1));
                let word = |e: Every| match e { Every::Never => "never", Every::Day => "every day", Every::Week => "every week", Every::Month => "every month" };
                egui::ComboBox::from_id_salt("every").selected_text(word(r.credits.every)).show_ui(ui, |ui| { for e in [Every::Never, Every::Day, Every::Week, Every::Month] { ui.selectable_value(&mut r.credits.every, e, word(e)); } });
            });
            ui.collapsing("What things cost", |ui| {
                let p = &mut r.prices;
                egui::Grid::new("prices").num_columns(2).show(ui, |ui| for (n, v) in [("1 core for 1 hour", &mut p.core_hour), ("1 GB of memory for 1 hour", &mut p.ram_gb_hour), ("1 GB of network", &mut p.net_gb), ("Graphics card, 1 full hour", &mut p.gpu_hour)] {
                    ui.label(n); ui.add(egui::DragValue::new(v).range(0.0..=1e4).speed(0.05).max_decimals(2)); ui.end_row();
                });
            });
        });
        ui::card(ui, "When", |ui| {
            let mut limited = r.hours.is_some();
            ui.checkbox(&mut limited, "Only between these times");
            let (mut a, mut b) = r.hours.unwrap_or((22 * 60, 6 * 60));
            ui.add_enabled_ui(limited, |ui| ui.horizontal(|ui| {
                for (n, v) in [("from", &mut a), ("to", &mut b)] {
                    ui.label(n);
                    let mut h = *v / 60; let mut m = *v % 60;
                    ui.add(egui::DragValue::new(&mut h).range(0..=23).custom_formatter(|v, _| format!("{v:02}"))); ui.label(":");
                    ui.add(egui::DragValue::new(&mut m).range(0..=59).custom_formatter(|v, _| format!("{v:02}")));
                    *v = h * 60 + m;
                }
            }));
            r.hours = limited.then_some((a, b));
            ui.checkbox(&mut r.away_only, "Only while I am away");
            ui::dim(ui, "Pauses when you touch the mouse or keyboard. Continues after 3 quiet minutes.");
        });
        ui::card(ui, "Used so far", |ui| {
            let t = self.app.saved.lock().unwrap().totals;
            for (n, v) in [("Hours on", format!("{:.1}", t.hours)), ("Core hours", format!("{:.1}", t.core_hours)), ("Sent", format!("{:.2} GB", t.up_gb)), ("Received", format!("{:.2} GB", t.down_gb)), ("Credits", format!("{:.1}", t.credits))] { ui::row(ui, n, v); }
        });
    }
}
fn trace(ui: &mut egui::Ui, h: &[[f64; 4]], cap: u32) {
    use egui::{Shape, Stroke, pos2};
    let l = ui::look(ui);
    let (r, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 100.0), egui::Sense::hover());
    let p = ui.painter_at(r);
    p.rect_filled(r, 6.0, l.inset);
    let at = |i: usize, v: f64| pos2(r.right() - (h.len() - 1 - i) as f32 / 119.0 * r.width(), r.bottom() - 1.0 - (v / 100.0) as f32 * (r.height() - 2.0));
    for i in 1..h.len() { p.add(Shape::convex_polygon(vec![pos2(at(i - 1, 0.0).x, r.bottom()), at(i - 1, h[i - 1][1]), at(i, h[i][1]), pos2(at(i, 0.0).x, r.bottom())], l.lent.gamma_multiply(0.25), Stroke::NONE)); }
    for (k, c) in [(0, l.own), (1, l.lent)] { p.add(Shape::line((0..h.len()).map(|i| at(i, h[i][k])).collect(), Stroke::new(1.8, c))); }
    let y = r.bottom() - 1.0 - cap as f32 / 100.0 * (r.height() - 2.0);
    p.extend(Shape::dashed_line(&[pos2(r.left(), y), pos2(r.right(), y)], Stroke::new(1.0, l.lent.gamma_multiply(0.7)), 6.0, 5.0));
    p.text(pos2(r.left() + 6.0, y - 3.0), egui::Align2::LEFT_BOTTOM, format!("limit {cap}%"), egui::FontId::proportional(11.0), l.muted);
}
