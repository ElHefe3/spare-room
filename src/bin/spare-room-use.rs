//! The borrower's program: holds the machine's disk, gives it internet, and opens it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use anyhow::{Context, Result, bail, ensure};
use iroh::{Watcher, endpoint::Connection};
use serde::{Deserialize, Serialize};
use spare_room::{disk::{self, Home, Ranges, random}, gateway::{self, Inward, read_frame}, grant::{Shared, State}, host, log, note, screen::Screen, ui, link::{self, Ask, Boot, Invite, Live, Tell, kind}};
use std::{collections::{BTreeMap, HashMap}, path::{Path, PathBuf}, process::Command, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering::Relaxed}}, time::{Duration, Instant}};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved { name: String, internet: bool, /** the borrower's own relay; empty: iroh's public ones */ relay: String, rooms: BTreeMap<String, Room> }
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Room { name: String, ssh_port: u16, disk: Option<String>, iso: Option<String>, user: Option<String>, check: String,
    /// opens the copy that a lender may keep; and the last run that used the disk
    copy_key: String, session: String }

#[derive(Default)]
struct Now { session: String, live: Live, status: Option<Shared>, ask: Option<mpsc::Sender<Ask>>, homes: Option<Arc<Vec<Home>>>, /** the run that was asked for, until the lender has answered */ starting: Option<String>, inward: Option<mpsc::Sender<Inward>>, busy: String }
struct App { saved: Mutex<Saved>, now: Mutex<HashMap<String, Now>>, invites: Mutex<Vec<(String, Instant)>>, ep: Mutex<Option<iroh::Endpoint>>, renet: tokio::sync::Notify, net: Mutex<String>, /** whether the port that a router may pass on is really ours */ port: AtomicBool, dir: PathBuf, me: [u8; 32] }
type A = Arc<App>;

impl App {
    fn save(&self) { host::save(&self.dir.join("settings.json"), &*self.saved.lock().unwrap()); }
    /// Opens the machine's disk, and the installer disc if there is one.
    fn homes(&self, id: &str, session: &str) -> Result<Vec<Home>> {
        let (r, session) = (self.room(id)?, link::unhex(session)?);
        let mut h = vec![Home::open(Path::new(&r.disk.context("Give the machine a disk first")?), false, session)?];
        if let Some(i) = &r.iso { h.push(Home::open(Path::new(i), true, session)?); }
        Ok(h)
    }
    /// Before a run's first request is answered, it is noted that the disk now belongs to this run: a
    /// copy kept from an earlier one is out of date from here on, whatever happens next.
    fn touched(&self, id: &str, session: &str) {
        let mut s = self.saved.lock().unwrap();
        if let Some(r) = s.rooms.get_mut(id) && r.session != session { r.session = session.into(); drop(s); self.save(); }
    }
    /// Remembers which blocks a start needed. A short run knows little: it only adds to an older list.
    fn learn(&self, id: &str, new: Ranges) {
        let file = self.ahead_file(id);
        let old: Ranges = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        host::save(&file, &disk::merge(old, new));
    }
    fn ahead_file(&self, id: &str) -> PathBuf { self.dir.join(format!("{}.ahead", &id[..12])) }
    /// A name for a new disk. The disk of an earlier room with the same lender may still be here.
    fn free_file(&self, id: &str) -> PathBuf { (1..).map(|n| self.dir.join(if n == 1 { format!("{}.img", &id[..12]) } else { format!("{}-{n}.img", &id[..12]) })).find(|p| !p.exists()).unwrap() }
    /// A new disk: nothing about an older one may be used with it.
    fn new_disk(&self, id: &str, path: PathBuf, iso: Option<String>, user: Option<String>) {
        let _ = std::fs::remove_file(self.ahead_file(id));
        if let Some(r) = self.saved.lock().unwrap().rooms.get_mut(id) { (r.disk, r.iso, r.user, r.copy_key, r.session) = (Some(path.to_string_lossy().into()), iso, user, link::hex(&random::<32>()), String::new()); }
        self.save();
    }
    fn room(&self, id: &str) -> Result<Room> { self.saved.lock().unwrap().rooms.get(id).cloned().context("no such room") }
    fn ssh_key(&self) -> Result<String> {
        let k = self.dir.join("ssh_key");
        if !k.exists() {
            let o = quiet("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "spare-room", "-f"]).arg(&k).output().context("ssh-keygen")?;
            ensure!(o.status.success(), "ssh-keygen: {}", String::from_utf8_lossy(&o.stderr));
        }
        Ok(std::fs::read_to_string(k.with_extension("pub"))?.trim().into())
    }
}
fn quiet(p: &str) -> Command { use std::os::windows::process::CommandExt; let mut c = Command::new(p); c.creation_flags(0x0800_0000); c }

async fn guest(app: A, c: Connection) -> Result<()> {
    let id = c.remote_id();
    let (mut s, mut r) = tokio::time::timeout(Duration::from_secs(10), c.accept_bi()).await??;
    let mut k = [0];
    r.read_exact(&mut k).await?;
    ensure!(k[0] == kind::CONTROL, "unexpected stream");
    let Tell::Hello { secret, name } = link::recv(&mut r).await? else { bail!("unexpected message") };
    let key = id.to_string();
    let known = app.saved.lock().unwrap().rooms.contains_key(&key);
    if !known {
        let ok = { let mut i = app.invites.lock().unwrap(); i.retain(|(_, t)| t.elapsed() < Duration::from_secs(900)); secret.as_ref().and_then(|s| i.iter().position(|(x, _)| x == s)).map(|n| i.remove(n)).is_some() };
        if !ok { link::send(&mut s, &Ask::No { why: "this invite was used already or is older than 15 minutes".into() }).await?; let _ = s.finish(); tokio::time::sleep(Duration::from_secs(1)).await; bail!("unknown PC refused"); }
        let mut sv = app.saved.lock().unwrap();
        let port = (2201..).find(|p| sv.rooms.values().all(|r| r.ssh_port != *p)).unwrap();
        sv.rooms.insert(key.clone(), Room { name: name.chars().take(60).collect(), ssh_port: port, check: link::check_number(&app.me, id.as_bytes(), &secret.as_deref().unwrap_or_default()), ..Default::default() });
        drop(sv);
        app.save();
        tokio::spawn(ssh_door(app.clone(), key.clone()));
    }
    let _ = s.set_priority(3);
    if known && let Some(secret) = &secret {
        // paired anew: this invite is used up as well, and both sides show the number that belongs to it
        app.invites.lock().unwrap().retain(|(x, _)| x != secret);
        if let Some(r) = app.saved.lock().unwrap().rooms.get_mut(&key) { r.check = link::check_number(&app.me, id.as_bytes(), secret); }
        app.save();
    }
    let me = app.saved.lock().unwrap().name.clone();
    let to = app.ep.lock().unwrap().as_ref().map(|e| e.addr()).context("the network is being changed")?;
    link::send(&mut s, &Ask::Welcome { name: me, to }).await?;
    let (tx, mut rx) = mpsc::channel(8);
    { let mut n = app.now.lock().unwrap(); let n = n.entry(key.clone()).or_default(); n.live.set(Some(c.clone())); (n.ask, n.status, n.starting) = (Some(tx), None, None); }
    let a = app.clone(); let k2 = key.clone(); let c2 = c.clone();
    let streams = tokio::spawn(async move {
        while let Ok((s, mut r)) = c2.accept_bi().await {
            let (app, key, c) = (a.clone(), k2.clone(), c2.clone());
            tokio::spawn(async move {
              // (a task that outlives its connection would keep the network port taken)
              tokio::select! { _ = c.closed() => Ok(()), r = async {
                let mut k = [0];
                r.read_exact(&mut k).await?;
                match k[0] {
                    kind::DISK => { let (h, session) = app.now.lock().unwrap().get(&key).and_then(|n| Some((n.homes.clone()?, n.session.clone()))).context("no disk is in use")?; app.touched(&key, &session); disk::serve(h, s, r).await }
                    kind::NET => cable(app, key, s, r).await,
                    _ => Ok(()),
                }.inspect_err(|e| note!("{e:#}"))
              } => r }
            });
        }
    });
    let a = app.clone(); let k2 = key.clone();
    let mut reader = tokio::spawn(async move { while let Ok(t) = link::recv::<Tell>(&mut r).await {
        let st = match t { Tell::Status(st) => st, Tell::Needed { blocks } => { a.learn(&k2, blocks); continue }
            Tell::Log { lines } => { log::other(&lines); continue }
            Tell::Started { session, why } => {
                if let Some(w) = why { note!("not started: {w}"); }
                if let Some(n) = a.now.lock().unwrap().get_mut(&k2) && n.starting.as_ref() == Some(&session) { n.starting = None; }
                continue
            }
            _ => continue }; 
        // this program was restarted while the machine kept running: give it its disk back
        let lost = st.state != State::Off && a.now.lock().unwrap().get(&k2).is_some_and(|n| n.homes.is_none());
        let session = a.room(&k2).map(|r| r.session).unwrap_or_default();
        let homes = if lost { a.homes(&k2, &session).inspect_err(|e| note!("{e:#}")).ok() } else { None };
        let mut n = a.now.lock().unwrap(); let n = n.entry(k2.clone()).or_default(); n.status = Some(st);
        if let Some(h) = homes { (n.homes, n.session) = (Some(Arc::new(h)), session); }
    } });
    loop { tokio::select! {
        _ = &mut reader => break,
        a = rx.recv() => { let Some(a) = a else { break }; if link::send(&mut s, &a).await.is_err() { break; } }
    } }
    streams.abort();
    let mut n = app.now.lock().unwrap();
    // a newer connection from the same PC may have taken over already
    if let Some(n) = n.get_mut(&key) && n.live.now().is_some_and(|x| x.stable_id() == c.stable_id()) { n.live.set(None); (n.status, n.ask, n.starting) = (None, None, None); }
    Ok(())
}

/// The machine's network cable ends here.
async fn cable(app: A, key: String, mut s: iroh::endpoint::SendStream, mut r: iroh::endpoint::RecvStream) -> Result<()> {
    let _ = s.set_priority(1);
    let (itx, irx) = mpsc::channel(16);
    let (ftx, frx) = mpsc::channel(256);
    let (btx, mut brx) = mpsc::channel::<Vec<u8>>(256);
    let room = app.room(&key)?;
    let mut pages = HashMap::new();
    if let Some(u) = &room.user {
        let host: String = room.name.chars().filter_map(|c| if c.is_ascii_alphanumeric() { Some(c.to_ascii_lowercase()) } else if c == ' ' || c == '-' { Some('-') } else { None }).take(30).collect();
        pages.insert("/user-data".into(), format!("#cloud-config\nusers:\n  - name: {u}\n    groups: [wheel]\n    shell: /bin/bash\n    sudo: ['ALL=(ALL) NOPASSWD:ALL']\n    lock_passwd: true\n    ssh_authorized_keys: ['{}']\nssh_pwauth: false\nbootcmd:\n  - [systemctl, mask, --now, systemd-time-wait-sync.service]\n", app.ssh_key()?));
        pages.insert("/meta-data".into(), format!("instance-id: spare-room-{}\nlocal-hostname: {}\n", &key[..8], if host.is_empty() { "spare-room" } else { &host }));
        pages.insert("/vendor-data".into(), String::new());
        // empty, but it must be there: without it the system asks eleven times, a second apart, before it goes on
        pages.insert("/network-config".into(), String::new());
    }
    app.now.lock().unwrap().entry(key.clone()).or_default().inward = Some(itx);
    let mut gate = tokio::spawn(gateway::run(frx, btx, irx, Arc::new(pages)));
    let up = async { while let Ok(f) = read_frame(&mut r).await { if ftx.send(f).await.is_err() { break; } } };
    let down = async { while let Some(f) = brx.recv().await { if s.write_all(&[&(f.len() as u32).to_be_bytes()[..], &f].concat()).await.is_err() { break; } } };
    tokio::select! { _ = up => {}, _ = down => {}, _ = &mut gate => {} }
    gate.abort();
    Ok(())
}

/// Notes what changes, and every ten seconds how things are.
async fn watcher(app: A) {
    let (mut before, mut net, mut told): (HashMap<String, (String, String)>, String, _) = (HashMap::new(), String::new(), Instant::now());
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let v = view(&app);
        if v.net != net { note!("network: {}", v.net); net = v.net; }
        let now = told.elapsed() > Duration::from_secs(10);
        if now { told = Instant::now(); }
        for r in v.rooms {
            let way = if !r.online { "not connected".to_string() } else { r.path.rsplit_once(", ").map_or(String::new(), |p| p.0.into()) };
            let state = r.status.as_ref().map_or(String::new(), |s| format!("{:?}{}{}", s.state, if s.why.is_empty() { "" } else { ": " }, s.why));
            let b = before.entry(r.id).or_default();
            if b.0 != way && !(way.is_empty() && r.online) { note!("room: {way}{}", r.path.rsplit_once(',').map_or("", |p| p.1)); b.0 = way; }
            if b.1 != state && !state.is_empty() { note!("room: the machine is {state}"); b.1 = state; }
            if now && let Some(s) = r.status.filter(|s| s.state != State::Off) { note!("room: {:?}, {}, processor {:.0}%, to us {:.1} from us {:.1} Mbps, unsent {} MB", s.state, r.path, s.now.cpu, s.now.up_mbps, s.now.down_mbps, s.now.unsent_mb); }
        }
    }
}
/// Notes how long it takes until the machine can be reached: the first sign of its SSH.
async fn measure(app: A, id: String, what: &'static str) {
    use tokio::io::AsyncReadExt;
    let Ok(room) = app.room(&id) else { return };
    if room.user.is_none() { return; }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(1200) {
        let hello = async { let mut s = tokio::net::TcpStream::connect(("127.0.0.1", room.ssh_port)).await?; let mut b = [0; 4]; s.read_exact(&mut b).await?; anyhow::Ok(&b == b"SSH-") };
        if let Ok(Ok(true)) = tokio::time::timeout(Duration::from_secs(8), hello).await { note!("MEASURED: the machine answers {:.0} s after {what}", t.elapsed().as_secs_f64()); return; }
        let off = app.now.lock().unwrap().get(&id).and_then(|n| n.status.as_ref().map(|s| s.state == State::Off && n.starting.is_none())).unwrap_or(false);
        if off && t.elapsed() > Duration::from_secs(10) { note!("MEASURED: after {what}, the machine went off before it answered ({:.0} s)", t.elapsed().as_secs_f64()); return; }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    note!("MEASURED: the machine did not answer within 20 minutes after {what}");
}

/// 127.0.0.1:port on this PC leads to the machine's SSH.
async fn ssh_door(app: A, key: String) {
    let Ok(room) = app.room(&key) else { return };
    // the door of a removed room closes within two seconds
    let ours = || app.room(&key).is_ok_and(|r| r.ssh_port == room.ssh_port);
    let l = loop {
        match tokio::net::TcpListener::bind(("127.0.0.1", room.ssh_port)).await { Ok(l) => break l, Err(e) => note!("ssh port {}: {e}", room.ssh_port) }
        tokio::time::sleep(Duration::from_secs(3)).await;
        if !ours() { return; }
    };
    while ours() {
        let Ok(Ok((stream, _))) = tokio::time::timeout(Duration::from_secs(2), l.accept()).await else { continue };
        let i = app.now.lock().unwrap().get(&key).and_then(|n| n.inward.clone());
        if let Some(i) = i { let _ = i.send(Inward { port: 22, stream }).await; }
    }
}

#[derive(Serialize)]
struct RoomView { id: String, room: Room, online: bool, status: Option<Shared>, starting: bool, busy: String, disk_gb: f64, used_gb: f64, path: String, relayed: bool }
#[derive(Serialize, Default)]
struct View { name: String, internet: bool, relay: String, id: String, net: String, port: bool, rooms: Vec<RoomView> }
fn view(app: &A) -> View {
    let s = app.saved.lock().unwrap();
    let n = app.now.lock().unwrap();
    View { name: s.name.clone(), internet: s.internet, relay: s.relay.clone(), id: iroh::PublicKey::from_bytes(&app.me).map(|k| k.to_string()).unwrap_or_default(), net: app.net.lock().unwrap().clone(), port: app.port.load(Relaxed), rooms: s.rooms.iter().map(|(id, r)| {
        let x = n.get(id);
        let (disk_gb, used_gb) = r.disk.as_ref().map_or((0.0, 0.0), |d| (std::fs::metadata(d).map_or(0, |m| m.len()) as f64 / (1u64 << 30) as f64, on_disk(Path::new(d)) as f64 / (1u64 << 30) as f64));
        let conn = x.and_then(|x| x.live.now());
        let path = conn.and_then(|c| link::path(&c));
        let own = link::relay(&s.relay).ok().flatten().and_then(|u| u.host_str().map(String::from));
        let relayed = path.as_ref().is_some_and(|p| !p.0 && Some(&p.2) != own.as_ref()); // through a public one
        let path = path.map_or(String::new(), |(direct, ms, relay)| if direct { format!("direct, {ms} ms") } else { format!("through the relay {relay}, {ms} ms") });
        RoomView { id: id.clone(), room: r.clone(), online: x.is_some_and(|x| x.live.now().is_some()), status: x.and_then(|x| x.status.clone()), starting: x.is_some_and(|x| x.starting.is_some()), busy: x.map(|x| x.busy.clone()).unwrap_or_default(), disk_gb, used_gb, path, relayed }
    }).collect() }
}
/// Space a sparse file really takes.
fn on_disk(p: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut hi = 0;
    let lo = unsafe { windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW(w.as_ptr(), &mut hi) };
    if lo == u32::MAX && hi == 0 { 0 } else { (hi as u64) << 32 | lo as u64 }
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
enum Do {
    Invite, Settings { name: String, internet: bool }, Relay { url: String }, Forget { id: String },
    Arch { id: String, gb: u64 }, Empty { id: String, gb: u64, iso: String }, Iso { id: String, iso: String },
    Start { id: String }, Stop { id: String, now: bool }, Hold { id: String, on: bool }, Terminal { id: String },
}
fn act(app: &A, d: Do) -> Result<String> {
    let ask = |id: &str, a: Ask| -> Result<()> { app.now.lock().unwrap().get(id).and_then(|n| n.ask.clone()).context("That PC is not connected right now")?.try_send(a).context("busy") };
    let running = |id: &str| app.now.lock().unwrap().get(id).and_then(|n| n.status.clone()).is_some_and(|s| s.state != State::Off);
    let iso = |s: String| -> Result<Option<String>> { let s = s.trim().trim_matches('"').to_string(); if s.is_empty() { return Ok(None); } ensure!(Path::new(&s).is_file(), "There is no file at {s}"); Ok(Some(s)) };
    match d {
        Do::Invite => {
            let mut b = [0; 16];
            getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("{e}"))?;
            let secret = data_encoding::HEXLOWER.encode(&b);
            app.invites.lock().unwrap().push((secret.clone(), Instant::now()));
            let ep = app.ep.lock().unwrap().clone().context("The network is still starting. Try again in a moment")?;
            let to = ep.addr();
            ensure!(!app.saved.lock().unwrap().internet || on_relay(&ep), "No relay server has answered yet, so an invite would not work over the internet. Try again in a moment");
            let from = app.saved.lock().unwrap().name.clone();
            return Ok(Invite { to, secret, from }.code());
        }
        Do::Settings { name, internet } => { let changed; { let mut s = app.saved.lock().unwrap(); s.name = name.chars().take(60).collect(); changed = s.internet != internet; s.internet = internet; } app.save(); if changed { app.renet.notify_one(); } }
        Do::Relay { url } => {
            let url = link::relay(&url)?.map(|u| u.to_string()).unwrap_or_default();
            let changed; { let mut s = app.saved.lock().unwrap(); changed = s.relay != url; s.relay = url; }
            app.save();
            if changed { app.renet.notify_one(); }
        }
        Do::Forget { id } => { ensure!(!running(&id), "Switch the machine off first"); app.saved.lock().unwrap().rooms.remove(&id); if let Some(n) = app.now.lock().unwrap().remove(&id) { for h in n.homes.iter().flat_map(|h| h.iter()) { h.close(); } if let Some(c) = n.live.now() { c.close(1u32.into(), b"forgotten"); } } app.save(); }
        Do::Arch { id, gb } => { ensure!((4..=2000).contains(&gb), "Choose between 4 and 2000 GB"); ensure!(app.room(&id)?.disk.is_none(), "This room already has a disk"); tokio::spawn(arch(app.clone(), id, gb)); }
        Do::Empty { id, gb, iso: i } => {
            ensure!((1..=2000).contains(&gb), "Choose between 1 and 2000 GB");
            ensure!(app.room(&id)?.disk.is_none(), "This room already has a disk");
            let i = iso(i)?.context("Choose the installer's .iso file")?;
            let p = app.free_file(&id);
            Home::create(&p, gb << 30)?;
            app.new_disk(&id, p, Some(i), None);
        }
        Do::Iso { id, iso: i } => { let i = iso(i)?; if let Some(r) = app.saved.lock().unwrap().rooms.get_mut(&id) { r.iso = i; } app.save(); }
        Do::Start { id } => {
            ensure!(!running(&id), "It is already on");
            {
                // The disk now goes to a new run. So it must be certain that no other one has it: the lender has
                // said that the machine is off, and is not busy with an earlier request to start it.
                let mut now = app.now.lock().unwrap();
                let n = now.get_mut(&id).filter(|n| n.status.is_some()).context("That PC is not connected right now")?;
                ensure!(n.starting.is_none(), "It is being started");
                // changes of the last run that are still arriving must not land in the new one's disk
                for h in n.homes.take().iter().flat_map(|h| h.iter()) { h.close(); }
            }
            // a room from an older version has no key yet
            if let Some(r) = app.saved.lock().unwrap().rooms.get_mut(&id).filter(|r| r.copy_key.is_empty()) { r.copy_key = link::hex(&random::<32>()); }
            app.save();
            let r = app.room(&id)?;
            let session = link::hex(&random::<16>());
            let h = app.homes(&id, &session)?;
            let disks = h.iter().map(|h| h.info.clone()).collect();
            let ahead: Ranges = std::fs::read(app.ahead_file(&id)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            let known: u64 = ahead.iter().map(|a| a.1 as u64).sum();
            if let Some(n) = app.now.lock().unwrap().get_mut(&id) { (n.homes, n.session, n.starting) = (Some(Arc::new(h)), session.clone(), Some(session.clone())); }
            let r = ask(&id, Ask::Start(Boot { disks, session, previous: (!r.session.is_empty()).then_some(r.session), key: r.copy_key, ahead }));
            if r.is_err() && let Some(n) = app.now.lock().unwrap().get_mut(&id) { n.starting = None; }
            r?;
            note!("asked for a start, with {} blocks known from before", known);
            tokio::spawn(measure(app.clone(), id, "the start"));
        }
        Do::Stop { id, now } => { ask(&id, Ask::Stop { now })?; note!("asked to {}", if now { "switch it off" } else { "shut it down" }); }
        Do::Hold { id, on } => { ask(&id, Ask::Hold { on })?; note!("asked to {}", if on { "pause" } else { "continue" }); if !on { tokio::spawn(measure(app.clone(), id, "Continue")); } }
        Do::Terminal { id } => {
            let r = app.room(&id)?;
            // (the copy's key is new for each disk; only a trace of it is shown)
            let user = r.user.context("This machine was installed from an .iso: use its screen, or connect with your own user name")?;
            let known = app.dir.join("known_hosts");
            Command::new("cmd").args(["/c", "start", "Spare Room", "ssh"]).args(ssh_args(&app.dir, &known, r.ssh_port, &blake3::hash(r.copy_key.as_bytes()).to_hex()[..16])).arg(format!("{user}@127.0.0.1")).spawn()?;
        }
    }
    Ok(String::new())
}
/// `machine`: one name per disk, for each has a host key of its own.
fn ssh_args(dir: &Path, known: &Path, port: u16, machine: &str) -> Vec<String> {
    vec!["-p".into(), port.to_string(), "-i".into(), dir.join("ssh_key").to_string_lossy().into(), "-o".into(), "IdentitiesOnly=yes".into(), "-o".into(), "StrictHostKeyChecking=accept-new".into(),
        "-o".into(), format!("HostKeyAlias=spare-room-{machine}"), "-o".into(), format!("UserKnownHostsFile=\"{}\"", known.display())]
}

/// Prepares a ready-to-use Arch Linux disk from the official cloud image.
async fn arch(app: A, id: String, gb: u64) {
    let say = |s: &str| app.now.lock().unwrap().entry(id.clone()).or_default().busy = s.into();
    let work = || -> Result<PathBuf> {
        const URL: &str = "https://geo.mirror.pkgbuild.com/images/latest/Arch-Linux-x86_64-cloudimg.qcow2";
        let q = app.dir.join("arch.qcow2");
        let sum = |p: &Path| -> Result<String> { use sha2::{Digest, Sha256}; use std::io::Read; let (mut h, mut f, mut b) = (Sha256::new(), std::fs::File::open(p)?, vec![0; 1 << 20]); loop { let n = f.read(&mut b)?; if n == 0 { break; } h.update(&b[..n]); } Ok(data_encoding::HEXLOWER.encode(&h.finalize())) };
        if !q.exists() {
            say("Downloading Arch Linux (about 550 MB)");
            let part = q.with_extension("part");
            let o = quiet("curl").args(["-sSfL", "-o"]).arg(&part).arg(URL).output()?;
            ensure!(o.status.success(), "download: {}", String::from_utf8_lossy(&o.stderr));
            say("Checking the download");
            let o = quiet("curl").args(["-sSfL", &format!("{URL}.SHA256")]).output()?;
            ensure!(String::from_utf8_lossy(&o.stdout).split_whitespace().next() == Some(sum(&part)?.as_str()), "the download does not match its checksum");
            std::fs::rename(&part, &q)?;
        }
        say("Making the disk");
        let img = host::engine_dir().join("tools").join("qemu-img.exe");
        let p = app.free_file(&id);
        let o = quiet(&img.to_string_lossy()).args(["convert", "-O", "raw", "-S", "64k"]).arg(&q).arg(&p).output().context("qemu-img")?;
        let done = || -> Result<()> {
            ensure!(o.status.success(), "making the disk: {}", String::from_utf8_lossy(&o.stderr));
            let f = std::fs::File::options().write(true).open(&p)?;
            disk::sparse(&f);
            f.set_len(gb << 30)?;
            Ok(())
        };
        if let Err(e) = done() { let _ = std::fs::remove_file(&p); return Err(e); }
        Ok(p)
    };
    match tokio::task::block_in_place(work) {
        Ok(p) => { app.new_disk(&id, p, None, Some("arch".into())); say(""); }
        Err(e) => say(&format!("Did not work: {e:#}")),
    }
}

/// Whether a relay is passing on to this PC right now.
fn on_relay(ep: &iroh::Endpoint) -> bool { ep.home_relay_status().get().iter().any(|r| r.is_connected()) }

/// Keeps this PC on a relay: the borrower's own if it answers, or else the public ones, until it does.
async fn relays(app: &A, ep: &iroh::Endpoint, key: &iroh::SecretKey, own: Option<&iroh::RelayUrl>) {
    let say = |s: String| *app.net.lock().unwrap() = s;
    let public = iroh::RelayMode::Default.relay_map();
    let name = own.and_then(|u| u.host_str()).unwrap_or("?");
    let (mut fallen, mut gone, mut look, mut wait) = (false, Instant::now(), Instant::now(), 60);
    loop {
        let on = on_relay(ep);
        if on { gone = Instant::now(); }
        match own {
            None => say(if on { "Ready for the internet" } else { "Looking for a relay server" }.into()),
            Some(own) if !fallen => {
                if on { say("Ready for the internet, with your own relay".into()); wait = 60; }
                else if gone.elapsed() > Duration::from_secs(10) {
                    let why = ep.home_relay_status().get().iter().find_map(|r| r.auth_denied_reason().map(|_| "does not let this PC in")).unwrap_or("does not answer");
                    say(format!("Your own relay ({name}) {why}. Using iroh's public ones, which are slow"));
                    for u in public.urls::<Vec<_>>() { if let Some(c) = public.get(&u) { ep.insert_relay(u, c).await; } }
                    // or it would stay the preferred one: that is chosen by distance only
                    ep.remove_relay(own).await;
                    (fallen, look) = (true, Instant::now());
                }
            }
            Some(own) => if look.elapsed() > Duration::from_secs(wait) {
                if link::relay_answers(key.clone(), own.clone()).await {
                    // the lenders hear first where to find this PC from now on
                    let mut to = ep.addr();
                    to.addrs.retain(|a| !matches!(a, iroh::TransportAddr::Relay(_)));
                    let to = to.with_relay_url(own.clone());
                    let me = app.saved.lock().unwrap().name.clone();
                    let asks: Vec<_> = app.now.lock().unwrap().values().filter_map(|n| n.ask.clone()).collect();
                    for a in asks { let _ = a.try_send(Ask::Welcome { name: me.clone(), to: to.clone() }); }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    // A connection does not move to another relay by itself, and made again it would find the old
                    // one still open. So then everything starts afresh, with the own relay only.
                    let by_public = app.now.lock().unwrap().values().filter_map(|n| n.live.now()).any(|c| link::path(&c).is_some_and(|(direct, _, by)| !direct && by != name));
                    if by_public { app.renet.notify_one(); std::future::pending::<()>().await; }
                    if let Some(iroh::RelayMode::Custom(m)) = Some(iroh::RelayMode::custom([own.clone()])) && let Some(c) = m.get(own) { ep.insert_relay(own.clone(), c).await; }
                    for u in public.urls::<Vec<_>>() { ep.remove_relay(&u).await; }
                    (fallen, gone) = (false, Instant::now());
                }
                (look, wait) = (Instant::now(), (wait * 2).min(900));
            },
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// If the router passes our port on to this PC, a lender can reach it directly at the public address.
/// Whether it does cannot be seen from here, so the address is simply offered as well.
async fn outside(app: &A, ep: &iroh::Endpoint, port: u16) {
    if !app.port.load(Relaxed) { return; }
    let mut offered: Vec<std::net::Ipv4Addr> = vec![];
    for turn in 1u32.. {
        // The address may change. What we offered ourselves is no proof, so every five minutes it is taken back
        // first, and looked at again once it is really gone.
        if turn.is_multiple_of(100) {
            for ip in &offered { ep.remove_external_addr(&(*ip, port).into()).await; }
            for _ in 0..20 { tokio::time::sleep(Duration::from_millis(500)).await; if !ep.addr().ip_addrs().any(|a| offered.iter().any(|ip| *a == (*ip, port).into())) { break; } }
            offered.clear();
        }
        let seen: Vec<_> = ep.addr().ip_addrs().filter_map(|a| match a { std::net::SocketAddr::V4(a) if !gateway::private(*a.ip()) => Some(*a.ip()), _ => None }).collect();
        for ip in seen { if !offered.contains(&ip) { if offered.len() == 4 { let old = offered.remove(0); ep.remove_external_addr(&(old, port).into()).await; } ep.add_external_addr((ip, port).into()).await; offered.push(ip); } }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Listens for lenders, and starts again whenever the internet setting changes.
async fn network(app: A, key: iroh::SecretKey) {
    loop {
        let (internet, own) = { let s = app.saved.lock().unwrap(); (s.internet, link::relay(&s.relay).ok().flatten()) };
        let say = |s: &str| *app.net.lock().unwrap() = s.into();
        say(if internet { "Looking for a relay server" } else { "" });
        let port = if cfg!(debug_assertions) { std::env::var("SPARE_ROOM_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PORT) } else { PORT };
        // the port may be ours still, from a moment ago
        let mut first = link::endpoint(key.clone(), internet, port, own.clone()).await;
        for _ in 0..8 { if first.is_ok() { break; } tokio::time::sleep(Duration::from_millis(500)).await; first = link::endpoint(key.clone(), internet, port, own.clone()).await; }
        let ep = match first {
            Ok(e) => e,
            // the fixed port is only needed to be found again without the internet setting
            Err(e) => match link::endpoint(key.clone(), internet, 0, own.clone()).await {
                Ok(e2) => { note!("port {port}: {e:#}; using another"); e2 }
                Err(e) => { say(&format!("The network did not start: {e:#}")); tokio::time::sleep(Duration::from_secs(5)).await; continue }
            },
        };
        *app.ep.lock().unwrap() = Some(ep.clone());
        app.port.store(ep.bound_sockets().iter().any(|a| a.port() == port), Relaxed);
        let online = async {
            if !internet { return std::future::pending::<()>().await; }
            tokio::join!(relays(&app, &ep, &key, own.as_ref()), outside(&app, &ep, port));
        };
        let accept = async { while let Some(i) = ep.accept().await {
            let a = app.clone();
            tokio::spawn(async move { match i.await { Ok(c) => if let Err(e) = guest(a, c).await { note!("{e:#}"); }, Err(e) => note!("connection: {e}") } });
        } };
        tokio::select! { _ = online => {}, _ = accept => {}, _ = app.renet.notified() => {} }
        *app.ep.lock().unwrap() = None;
        ep.close().await;
    }
}
const PORT: u16 = 47800;

fn main() { if let Err(e) = start() { host::complain(&e); std::process::exit(1); } }
fn start() -> Result<()> {
    let dir = host::data_dir("use")?;
    let Some(only) = host::Only::one(&dir) else { return Ok(()) };
    log::open(&dir);
    note!("started, version {}", env!("CARGO_PKG_VERSION"));
    let saved: Saved = match std::fs::read(dir.join("settings.json")) { Ok(b) => serde_json::from_slice(&b).context("settings.json is damaged")?, Err(_) => Saved { name: "Me".into(), ..Default::default() } };
    let key = link::key(&dir.join("key"))?;
    let me = *key.public().as_bytes();
    let app = Arc::new(App { saved: Mutex::new(saved), now: Default::default(), invites: Default::default(), ep: Default::default(), renet: Default::default(), net: Default::default(), port: true.into(), dir, me });
    let rt = tokio::runtime::Runtime::new()?;
    {
        let _rt = rt.enter();
        let ids: Vec<String> = app.saved.lock().unwrap().rooms.keys().cloned().collect();
        for id in ids { tokio::spawn(ssh_door(app.clone(), id)); }
        tokio::spawn(network(app.clone(), key));
        tokio::spawn(watcher(app.clone()));
    }
    let (a, c, h) = (app.clone(), app.clone(), rt.handle().clone());
    ui::live("My rooms", [820.0, 680.0], std::rc::Rc::new(only), false,
        move || if a.now.lock().unwrap().values().any(|n| n.status.as_ref().is_some_and(|s| s.state != State::Off)) { (State::Running, "Spare Room: a machine of yours is on") } else { (State::Off, "Spare Room: your rooms") },
        || {},
        move |_| { let (name, relay) = { let s = c.saved.lock().unwrap(); (s.name.clone(), s.relay.clone()) }; Rooms { name, relay, app: c.clone(), rt: h.clone(), view: View::default(), seen: None, invite: String::new(), copied: false, error: String::new(), gb: 40, iso: String::new(), sure: None, screens: BTreeMap::new(), wanted: None, shown: (Instant::now(), 0) } })
}

struct Rooms { app: A, rt: tokio::runtime::Handle, view: View, seen: Option<Instant>, name: String, relay: String, invite: String, copied: bool, error: String, gb: u64, iso: String, sure: Option<(String, bool)>, screens: BTreeMap<String, Screen>, wanted: Option<String>, /** when the screen was last noted, and its pictures by then */ shown: (Instant, u64) }
impl Rooms {
    fn act(&mut self, d: Do) -> Option<String> { let r = act(&self.app, d); self.seen = None; match r { Ok(s) => { self.error.clear(); Some(s) } Err(e) => { self.error = format!("{e:#}"); None } } }
    fn screen(&mut self, id: &str, ctx: &egui::Context) {
        let live = self.app.now.lock().unwrap().get(id).map(|n| n.live.clone());
        if let Some(l) = live { self.screens.entry(id.into()).or_insert_with(|| Screen::open(&self.rt, l, ctx.clone())); }
    }
}
impl ui::Page for Rooms {
    fn tick(&mut self, _: &egui::Context) {
        if self.shown.0.elapsed() > Duration::from_secs(10) {
            let n = self.screens.values().map(|s| s.count()).sum::<u64>();
            if let Some(s) = self.screens.values().next() && n > self.shown.1 { note!("screen: {:.1} pictures a second{}", (n - self.shown.1) as f64 / self.shown.0.elapsed().as_secs_f64(), s.lag().map_or(String::new(), |(a, b)| format!(", from a key to the next picture {a} ms, at most {b} ms"))); }
            self.shown = (Instant::now(), n);
        }
        if self.seen.is_none_or(|t| t.elapsed() > Duration::from_millis(900)) { self.view = view(&self.app); self.seen = Some(Instant::now()); host::fine_timers(self.view.rooms.iter().any(|r| r.status.as_ref().is_some_and(|s| s.state != State::Off))); } }
    fn command(&mut self, line: &str) -> String {
        let _rt = self.rt.clone(); let _rt = _rt.enter();
        if line == "state" { return serde_json::to_string(&view(&self.app)).unwrap(); }
        if let Some(id) = line.strip_prefix("screen ") { self.wanted = Some(id.into()); return "ok".into(); }
        if let Some(p) = line.strip_prefix("picture ") { return self.screens.values().next().map_or("none".into(), |s| { s.save(p); format!("{:?}", s.size()) }); }
        if line == "pictures" { return self.screens.values().next().map_or(0, |s| s.count()).to_string(); }
        if let Some(t) = line.strip_prefix("type ") { if let Some(s) = self.screens.values_mut().next() { s.type_text(t); } return "ok".into(); }
        match serde_json::from_str(line).map_err(anyhow::Error::from).and_then(|d| act(&self.app, d)) { Ok(s) => format!("ok {s}"), Err(e) => format!("error {e:#}") }
    }
    fn ui(&mut self, ui: &mut egui::Ui) {
        let _rt = self.rt.clone(); let _rt = _rt.enter();
        if let Some(id) = self.wanted.take() { self.screen(&id, ui.ctx()); }
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let mut net = self.view.internet;
                ui.add(ui::Switch(&mut net, "Over the internet"));
                ui.label("Over the internet");
                let l = ui.label("Your name").id;
                let e = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(120.0)).labelled_by(l);
                if net != self.view.internet || e.lost_focus() { self.view.internet = net; let name = self.name.clone(); self.act(Do::Settings { name, internet: net }); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if ui::main_button(ui, "Invite a lender").clicked() && let Some(c) = self.act(Do::Invite) { (self.invite, self.copied) = (c, false); });
            });
            if !self.view.net.is_empty() { ui::dim(ui, self.view.net.clone()); }
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show(ui, |ui| { egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if !self.error.is_empty() { ui.colored_label(ui.visuals().error_fg_color, &self.error); }
            if !self.invite.is_empty() {
                ui::card(ui, "Send this to the person lending their PC", |ui| {
                    ui.label("They paste it into Spare Room on their PC. It works once, for 15 minutes. Send it only to them.");
                    ui.add(egui::TextEdit::multiline(&mut self.invite.as_str()).desired_rows(3).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                    ui.horizontal(|ui| { if ui.button(if self.copied { "Copied" } else { "Copy" }).clicked() { ui.ctx().copy_text(self.invite.clone()); self.copied = true; } if ui.button("Done").clicked() { self.invite.clear(); } });
                });
            }
            if self.view.internet { self.faster(ui); }
            if self.view.rooms.is_empty() { ui::card(ui, "No rooms yet", |ui| { ui.label("Invite someone who wants to lend you part of their PC."); }); }
            let rooms = std::mem::take(&mut self.view.rooms);
            for r in &rooms { self.room(ui, r); }
            if ui.small_button("Show the log file").clicked() { host::show_file(&self.app.dir.join("log.txt")); }
            self.view.rooms = rooms;
        }); });
        let mut shut = vec![];
        for (id, s) in &mut self.screens {
            let title = self.view.rooms.iter().find(|r| r.id == *id).map_or("Machine".into(), |r| format!("{} - the machine's screen", r.room.name));
            ui.ctx().show_viewport_immediate(egui::ViewportId::from_hash_of(("screen", id)), egui::ViewportBuilder::default().with_title(title).with_inner_size([1040.0, 830.0]), |ui, _| {
                egui::Panel::top("bar").show(ui, |ui| ui.horizontal(|ui| { ui::dim(ui, "This is the machine itself. Click it to type."); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if ui.button("Ctrl+Alt+Del").clicked() { s.ctrl_alt_del(); }); }));
                egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| s.ui(ui));
                if ui.input(|i| i.viewport().close_requested()) { shut.push(id.clone()); }
            });
        }
        for id in shut { self.screens.remove(&id); }
    }
}
impl Rooms {
    /// What makes the connection faster, and can only be done outside this program.
    fn faster(&mut self, ui: &mut egui::Ui) {
        let slow = self.view.rooms.iter().any(|r| r.relayed);
        if slow { ui::warn(ui, "A room is connected through a public relay. Those are very slow, about 50 KB a second. See below how to avoid it."); }
        egui::CollapsingHeader::new("Make the connection faster").default_open(slow).show(ui, |ui| {
            ui.label(egui::RichText::new("1. Open a port, so that lenders reach this PC directly").family(ui::bold()));
            if !self.view.port { ui::warn(ui, &format!("Another program on this PC uses port {PORT} now, so this will not work. Close that program, and start this one again.")); }
            ui.label(format!("In your router, forward UDP port {PORT} to {}, port {PORT}. Nothing needs to be set here. It works if your line has a public address of its own, and the lender's line can send IPv4.", host::lan_address().map_or("this PC".into(), |a| a.to_string())));
            ui.add_space(4.0);
            ui.label(egui::RichText::new("2. Or use a relay of your own, on a small rented server").family(ui::bold()));
            ui.label("Run iroh-relay there; the guide says how. The lender does not have to set anything.");
            ui.horizontal(|ui| {
                let e = ui.add(egui::TextEdit::singleline(&mut self.relay).hint_text("relay.example.org").desired_width(260.0));
                let go = ui.button("Use this relay").clicked() || (e.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if go { let url = self.relay.clone(); self.act(Do::Relay { url }); }
                if !self.view.relay.is_empty() && ui.button("Use the public ones").clicked() { self.relay.clear(); self.act(Do::Relay { url: String::new() }); }
            });
            ui.horizontal(|ui| { ui::dim(ui, "To let only your PCs use it, the relay needs their IDs. A new lender finds theirs above the box for the invite."); if ui.small_button("Copy this PC's").clicked() { ui.ctx().copy_text(self.view.id.clone()); } for r in &self.view.rooms { if ui.small_button(format!("Copy {}'s", r.room.name)).clicked() { ui.ctx().copy_text(r.id.clone()); } } });
        });
    }
    fn room(&mut self, ui: &mut egui::Ui, r: &RoomView) {
        let id = r.id.clone();
        let st = r.status.as_ref();
        let on = st.is_some_and(|s| s.state != State::Off);
        ui::card(ui, "", |ui| {
            ui.horizontal(|ui| {
                ui::dot(ui, st.map_or(State::Off, |s| s.state));
                ui.heading(&r.room.name);
                let word = if !r.online { "Not connected".into() } else { let s = match st.map(|s| s.state) { Some(State::Running) => "Running", Some(State::Paused) => "Paused", Some(State::Stopping) => "Shutting down", Some(State::Starting) => "Starting", _ => "Off" }; if r.path.is_empty() { s.into() } else { format!("{s}, {}", r.path) } };
                ui.weak(word);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui::dim(ui, format!("Check number {}", r.room.check)));
            });
            if let Some(s) = st {
                let n = &s.now;
                let part = |v: String| if on { v } else { String::new() };
                egui::Grid::new(("facts", &id)).num_columns(4).spacing([24.0, 6.0]).show(ui, |ui| {
                    let mut f = |i: usize, a: &str, b: String| { ui.weak(a); ui.label(b); if i % 2 == 1 { ui.end_row(); } };
                    f(0, "Processor", format!("{}{}%, {} cores", part(format!("{:.0}% of ", n.cpu)), s.cpu_percent, s.cores));
                    f(1, "Memory", format!("{:.1} GB", s.ram_mb as f64 / 1024.0));
                    f(2, "Their storage", format!("{}{} GB", part(format!("{:.1} of ", n.storage_mb as f64 / 1024.0)), s.storage_gb));
                    f(3, "Network", if on { format!("{:.1} Mbps", n.up_mbps + n.down_mbps) } else if s.net_mbps > 0 { format!("up to {} Mbps", s.net_mbps) } else { "no limit".into() });
                    f(4, "Graphics card", if s.gpu { format!("{}about {}%", part(format!("{:.0}% of ", n.gpu)), s.gpu_percent) } else { "not lent".into() });
                    f(5, "Credits", s.credits.map_or("not counted".into(), |c| format!("{c:.1}{}", part(format!(", {:.1} an hour", s.per_hour)))));
                    f(6, "Your disk", if r.disk_gb > 0.0 { format!("{:.1} of {:.0} GB", r.used_gb, r.disk_gb) } else { "none yet".into() });
                    f(7, "SSH", format!("127.0.0.1, port {}", r.room.ssh_port));
                });
                if on && s.held { ui::dim(ui, format!("A paused machine may stay for {} with this lender, and you can close this program meanwhile. When that time is over, or the lender's hours or credits are, it is shut down. If you are not connected then, it is like pulling the plug, so save your work first.", spare_room::grant::span(s.hold_minutes))); }
                if on && n.unsent_mb > 0 { ui::dim(ui, format!("{} MB is still on its way to your disk.", n.unsent_mb)); }
                if !s.why.is_empty() { ui::warn(ui, &s.why); }
            }
            if !r.busy.is_empty() { ui::warn(ui, &r.busy); }
            if r.room.disk.is_some() {
                ui.horizontal_wrapped(|ui| {
                    if on {
                        if ui::main_button(ui, "Open the screen").clicked() { self.screen(&id, ui.ctx()); }
                        if r.room.user.is_some() && ui.button("Open a terminal").clicked() { self.act(Do::Terminal { id: id.clone() }); }
                        let held = st.is_some_and(|s| s.held);
                        if st.is_some_and(|s| s.state != State::Stopping) && ui.button(if held { "Continue" } else { "Pause" }).on_hover_text("A paused machine is back in seconds, just as you left it").clicked() { self.act(Do::Hold { id: id.clone(), on: !held }); }
                        if ui.button("Shut down").clicked() { self.act(Do::Stop { id: id.clone(), now: false }); }
                        if ui::danger(ui, true, "Switch off now").clicked() { self.sure = Some((id.clone(), false)); }
                    } else {
                        ui.add_enabled_ui(st.is_some_and(|s| s.can_start) && !r.starting, |ui| if ui::main_button(ui, if r.starting { "Starting" } else { "Start the machine" }).clicked() { self.act(Do::Start { id: id.clone() }); });
                    }
                });
                if let Some(i) = &r.room.iso { ui.horizontal(|ui| { ui::dim(ui, format!("Installer disc: {i}")); if !on && ui.small_button("Remove").clicked() { self.act(Do::Iso { id: id.clone(), iso: String::new() }); } }); }
            } else if r.busy.is_empty() || r.busy.starts_with("Did") {
                ui.label("What should it run? The disk is a file on this PC.");
                ui.horizontal(|ui| {
                    if ui::main_button(ui, "Arch Linux, ready to use").clicked() { let gb = self.gb; self.act(Do::Arch { id: id.clone(), gb }); }
                    ui.label("Disk size");
                    ui.add(egui::DragValue::new(&mut self.gb).range(4..=2000).suffix(" GB"));
                });
                ui.horizontal(|ui| {
                    if ui.button("Choose an .iso").clicked() && let Some(p) = rfd::FileDialog::new().add_filter("Installer disc", &["iso"]).pick_file() { self.iso = p.to_string_lossy().into(); }
                    if !self.iso.is_empty() { if ui.button("Install from it").clicked() { let (gb, iso) = (self.gb, self.iso.clone()); self.act(Do::Empty { id: id.clone(), gb, iso }); } ui.add(egui::Label::new(egui::RichText::new(&self.iso).small().weak()).truncate()); }
                });
            }
            match self.sure.clone() {
                Some((i, gone)) if i == id => {
                    ui.label(if gone { format!("Remove this room? {}", r.room.disk.as_ref().map_or(String::new(), |d| format!("Its disk file stays on this PC: {d}"))) } else { "Switch it off, like pulling the plug?".into() });
                    ui.horizontal(|ui| { if ui::danger(ui, true, if gone { "Remove" } else { "Switch off" }).clicked() { self.sure = None; self.act(if gone { Do::Forget { id: id.clone() } } else { Do::Stop { id: id.clone(), now: true } }); } if ui.button("Cancel").clicked() { self.sure = None; } });
                }
                _ => { ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| if ui.small_button("Remove this room").clicked() { self.sure = Some((id.clone(), true)); }); }
            }
        });
    }
}
