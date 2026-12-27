//! The machine's disk. The real one is a file on the borrower's PC (`Home`). The lender's PC keeps
//! a working copy of limited size (`Cache`), encrypted with a key that exists only in memory: once
//! the machine stops, or the PC loses power, what is left on the lender's disk cannot be read.
//!
//! The lender may allow the copy to be kept between starts (`Keep`). Then the key belongs to the
//! borrower, who sends it with each start. A kept block that differs from the real disk would damage
//! the machine's files, so a copy is used again only if the session that wrote it ended cleanly, no
//! other session has used the disk since, its index opens with the borrower's key, and each block
//! still has the checksum it was written with. In any other case the copy starts empty.
//!
//! Writes go to the working copy first and are sent home in the background. When the machine asks
//! for its data to be safe (a flush, as every file system does), the answer waits until everything
//! has reached the borrower. So a cut connection is like a power cut: never a corrupted disk.
//!
//! A flush costs one round trip: it travels together with the last changes and names them, and the
//! borrower answers once all of them have arrived and are safely on its disk. A block that arrived but
//! was not yet made safe is `loose`: the lender holds on to it. Each time the borrower opens the disk
//! it picks a new number (`epoch`); when that number changes, by a restart or a power cut there, loose
//! blocks are sent again.
use crate::link::{Disk, Live, Meter, kind};
use anyhow::{Context, Result, bail, ensure};
use chacha20::{XChaCha20, cipher::{KeyIvInit, StreamCipher}};
use chacha20poly1305::{XChaCha20Poly1305, aead::{Aead, KeyInit}};
use iroh::endpoint::{RecvStream, SendStream};
use std::{collections::{BTreeMap, HashMap, HashSet, VecDeque}, fs::File, os::windows::fs::FileExt, path::{Path, PathBuf}, sync::{Arc, Mutex, RwLock, atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}}, time::{Duration, Instant}};
use tokio::sync::{Notify, Semaphore};

pub const CHUNK: u64 = 64 << 10;
const READ: u8 = 1;
const WRITE: u8 = 2;
const FLUSH: u8 = 3;
/// A read nobody waits for yet: it goes after everything else on the line.
const AHEAD: u8 = 4;
/// The most changes one flush can name; it waits for others to arrive first.
const NAMED: usize = 4000;
/// One run of the machine. A request from an earlier run is refused.
pub type Session = [u8; 16];
pub fn random<const N: usize>() -> [u8; N] { let mut b = [0; N]; getrandom::fill(&mut b).expect("random numbers"); b }

fn pack(d: &[u8]) -> Vec<u8> {
    if d.iter().all(|b| *b == 0) { return vec![0]; }
    let z = lz4_flex::block::compress(d);
    if z.len() < d.len() * 9 / 10 { [&[1][..], &z].concat() } else { [&[2][..], d].concat() }
}
fn unpack(p: &[u8], len: usize) -> Result<Vec<u8>> {
    ensure!(len <= CHUNK as usize, "block too large");
    let d = match p.split_first() {
        Some((0, _)) => vec![0; len],
        Some((1, z)) => lz4_flex::block::decompress(z, len).context("damaged block")?,
        Some((2, d)) => d.to_vec(),
        _ => bail!("empty block"),
    };
    ensure!(d.len() == len, "wrong block length");
    Ok(d)
}

// ---------------------------------------------------------------- borrower's side

pub struct Home { file: File, pub info: Disk, session: Session, epoch: u64,
    /// newest version written per block, noted after the write succeeded; only ever locked for a moment
    newest: Mutex<HashMap<u64, u64>>, arrived: Notify,
    /// writes to one block go one after the other
    turn: Vec<Mutex<()>>,
    /// false once another run has taken over the disk; held for reading during each write
    open: RwLock<bool> }
impl Home {
    pub fn open(path: &Path, read_only: bool, session: Session) -> Result<Self> {
        let file = File::options().read(true).write(!read_only).open(path).with_context(|| format!("opening {}", path.display()))?;
        let size = file.metadata()?.len();
        Ok(Self { file, info: Disk { size: size.div_ceil(512) * 512, read_only }, session, epoch: u64::from_be_bytes(random()), newest: Default::default(), arrived: Notify::new(), turn: (0..256).map(|_| Default::default()).collect(), open: RwLock::new(true) })
    }
    /// Makes an empty disk that only takes the space really used.
    pub fn create(path: &Path, size: u64) -> Result<()> {
        let f = File::options().read(true).write(true).create_new(true).open(path).with_context(|| format!("creating {}", path.display()))?;
        sparse(&f);
        f.set_len(size)?;
        Ok(())
    }
    fn read(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        ensure!(off.checked_add(len as u64).is_some_and(|e| e <= self.info.size.div_ceil(CHUNK) * CHUNK), "read outside the disk");
        let mut b = vec![0; len];
        let mut n = 0;
        while n < len { match self.file.seek_read(&mut b[n..], off + n as u64)? { 0 => break, k => n += k } }
        Ok(b)
    }
    /// Writes a block, unless a newer version of it is already here: after a reconnect, a request
    /// from the old connection can still be under way.
    fn write(&self, off: u64, version: u64, d: &[u8]) -> Result<()> {
        ensure!(!self.info.read_only, "this disk is read-only");
        ensure!(off < self.info.size, "write outside the disk");
        let d = &d[..d.len().min((self.info.size - off) as usize)];
        let open = self.open.read().unwrap();
        ensure!(*open, "another run uses this disk now");
        let _turn = self.turn[(off / CHUNK % 256) as usize].lock().unwrap();
        if self.newest.lock().unwrap().get(&off).is_some_and(|v| version < *v) { return Ok(()); }
        let mut n = 0;
        while n < d.len() { match self.file.seek_write(&d[n..], off + n as u64)? { 0 => bail!("the disk file takes no more data"), k => n += k } }
        // only now: a flush counts on this
        self.newest.lock().unwrap().insert(off, version);
        self.arrived.notify_waiters();
        Ok(())
    }
    /// Ends this use of the disk. A change that is still arriving from an old run must not be written
    /// once the next run has begun: when this returns, none is under way, and none will be accepted.
    pub fn close(&self) { *self.open.write().unwrap() = false; }
    /// Waits until all these changes are written. False: they did not come in time.
    async fn all_here(&self, named: &[(u64, u64)]) -> bool {
        let end = tokio::time::Instant::now() + Duration::from_secs(40);
        let mut left = named.to_vec();
        loop {
            let wait = self.arrived.notified();
            tokio::pin!(wait);
            wait.as_mut().enable(); // from here on, no arrival is missed
            { let m = self.newest.lock().unwrap(); left.retain(|(off, v)| m.get(off).is_none_or(|x| x < v)); }
            if left.is_empty() { return true; }
            if tokio::time::timeout_at(end, wait).await.is_err() { return false; }
        }
    }
}
#[cfg(windows)]
pub fn sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    let mut n = 0;
    unsafe { windows_sys::Win32::System::IO::DeviceIoControl(f.as_raw_handle() as _, 0x900c4 /* FSCTL_SET_SPARSE */, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut n, std::ptr::null_mut()); }
}

// answers to a write or a flush, each followed by the epoch
const DONE: u8 = 0;
/// this flush was meant for the disk as it was opened before
const OTHER: u8 = 1;
/// not everything has arrived yet: ask again
const LATER: u8 = 2;

/// Answers one request from the lender's PC.
pub async fn serve(disks: Arc<Vec<Home>>, mut s: SendStream, mut r: RecvStream) -> Result<()> {
    let mut h = [0; 38];
    r.read_exact(&mut h).await?;
    let (op, disk, off, len) = (h[0], h[1] as usize, u64::from_be_bytes(h[2..10].try_into()?), u32::from_be_bytes(h[10..14].try_into()?) as usize);
    let (version, session) = (u64::from_be_bytes(h[14..22].try_into()?), h[22..].to_vec());
    s.set_priority(if op == AHEAD { -1 } else { 1 })?; // in line with the network
    let body = r.read_to_end(CHUNK as usize + 1024).await?;
    #[cfg(debug_assertions)]
    slow_line(0, body.len()).await;
    ensure!(len as u64 <= CHUNK, "request too large");
    // what a flush needs before the disk can be made safe; its `off` is the number the lender knows us by
    let mut early = None;
    if op == FLUSH {
        let d = disks.get(disk).context("no such disk")?;
        ensure!(d.session[..] == session[..], "a request from an earlier run");
        ensure!(body.len().is_multiple_of(16), "damaged flush");
        let named: Vec<(u64, u64)> = body.as_chunks::<16>().0.iter().map(|b| (u64::from_be_bytes(b[..8].try_into().unwrap()), u64::from_be_bytes(b[8..].try_into().unwrap()))).collect();
        if off != d.epoch { early = Some(OTHER) } else if !d.all_here(&named).await { early = Some(LATER) }
    }
    let out = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let d = disks.get(disk).context("no such disk")?;
        ensure!(d.session[..] == session[..], "a request from an earlier run");
        Ok(match op {
            READ | AHEAD => pack(&d.read(off, len)?),
            WRITE => { d.write(off, version, &unpack(&body, len)?)?; [&[DONE][..], &d.epoch.to_be_bytes()].concat() }
            // this sync begins after the last named change was written
            FLUSH => { if early.is_none() && !d.info.read_only { d.file.sync_data()?; } [&[early.unwrap_or(DONE)][..], &d.epoch.to_be_bytes()].concat() }
            _ => bail!("unknown request"),
        })
    }).await??;
    #[cfg(debug_assertions)]
    slow_line(1, out.len()).await;
    s.write_all(&out).await?;
    s.finish()?;
    Ok(())
}
/// Development builds only: SPARE_ROOM_LINE="50,20" acts like a line with 50 ms delay and 20 Mbps.
#[cfg(debug_assertions)]
async fn slow_line(way: usize, n: usize) {
    static LINE: std::sync::OnceLock<Option<(u64, [Meter; 2])>> = std::sync::OnceLock::new();
    let l = LINE.get_or_init(|| { let v = std::env::var("SPARE_ROOM_LINE").ok()?; let (ms, mbps) = v.split_once(',')?; let m: [Meter; 2] = Default::default(); for m in &m { m.set_rate(mbps.parse::<u64>().ok()? * 125_000); } Some((ms.parse().ok()?, m)) });
    if let Some((ms, m)) = l { if way == 1 { tokio::time::sleep(Duration::from_millis(*ms)).await; } m[way].pass(n, true).await; }
}

// ---------------------------------------------------------------- lender's side

#[derive(Clone, Copy)]
struct Slot { at: u64, version: u64, /** which of `Cache::salts` */ salt: u32, /** checksum of the encrypted block */ sum: u64, /** newest version the borrower has */ sent: u64, /** newest version that is safe there, even after a power cut */ safe: u64, used: u64, dirty: bool }
#[derive(Default)]
struct Map {
    chunks: HashMap<u64, Slot>, order: BTreeMap<u64, u64>, 
    /// blocks that wait to be sent, the longest waiting first; and those on their way, one version at a time
    queue: VecDeque<u64>, queued: HashSet<u64>, moving: HashSet<u64>, /** and how many of those there may be */ flow: Flow,
    free: Vec<u64>, next: u64, tick: u64,
    /// how often the machine wrote; and the count up to which all is safe with the borrower
    wrote: u64, covered: u64,
    /// the borrower's number, once known
    epoch: Option<u64>,
    /// the count of `wrote` when a block was last written in this run, so that a late read-ahead cannot bring back old data
    changed: HashMap<u64, u64>,
}

impl Map {
    fn enqueue(&mut self, n: u64) { if self.queued.insert(n) { self.queue.push_back(n); } }
}

/// The next version number. It only ever grows, for as long as this program runs: the clock gives the
/// start, but may be set back later, and then a new change would be taken for an old one.
fn version(least: u64) -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let clock = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    let next = |last: u64| if last == 0 { clock().max(least) } else { (last + 1).max(least) };
    let mut last = LAST.load(Relaxed);
    // (looked up once per try: the clock moves on between two looks)
    loop { let new = next(last); match LAST.compare_exchange_weak(last, new, Relaxed, Relaxed) { Ok(_) => return new, Err(x) => last = x } }
}

/// What the borrower sends so that the copy can be used again, and where its index is.
#[derive(Clone)]
pub struct Keep { pub key: [u8; 32], pub index: PathBuf, /** the run before this one, according to the borrower */ pub previous: Option<Session> }

/// Blocks as (first, how many).
pub type Ranges = Vec<(u64, u32)>;
/// Which blocks a start needs, in order, so that the next start can have them sent at once.
struct Seen { all: HashSet<u64>, list: Vec<u64>, until: Instant, told: bool }

pub struct Cache {
    index: u8, pub info: Disk, file: File, slots: u64, key: [u8; 32], session: Session, salts: Vec<[u8; 16]>, keep: Option<Keep>,
    closed: AtomicBool, /** held for reading during each write to the working copy: at the end, none may be left */ gate: RwLock<()>, early: Mutex<Early>, room: Notify, /** blocks the machine had to wait for, and for how many ms in all */ waited: (AtomicU64, AtomicU64), runs: Mutex<Vec<Run>>, seen: Mutex<Seen>, pub kept: AtomicU64,
    map: Mutex<Map>, locks: Vec<tokio::sync::Mutex<()>>, settling: tokio::sync::Mutex<()>,
    /// every new version is higher than this, the highest one in a kept copy
    least: u64, /** the working copy cannot be read any more */ broken: AtomicBool,
    live: Live, up: Arc<Meter>, down: Arc<Meter>,
    work: Notify, clean: Notify, lanes: Semaphore, /** until when the line counts as crowded, and for how many seconds */ crowd: Mutex<(Option<Instant>, u64)>,
    pub used: AtomicU64, pub waiting: AtomicU64, /** how many blocks have come home in this run */ pub home: AtomicU64,
}
/// How many blocks may be on their way at once. Too few leave the line idle; too many form a queue on it, and
/// then each question of the machine stands in that queue as well. So as long as blocks come about as quickly
/// as they ever do, there may be more of them, and when they take much longer, fewer.
struct Flow { most: f64, quick: VecDeque<(Instant, f64)> }
impl Default for Flow { fn default() -> Self { Self { most: 12.0, quick: VecDeque::new() } } }
impl Flow {
    /// One has arrived after `took` seconds, while `going` were on their way.
    fn done(&mut self, took: f64, going: usize, now: Instant) {
        // the shortest time of the last 20 seconds: older ones may be from another way
        while self.quick.front().is_some_and(|q| now - q.0 > Duration::from_secs(20)) { self.quick.pop_front(); }
        while self.quick.back().is_some_and(|q| q.1 >= took) { self.quick.pop_back(); }
        self.quick.push_back((now, took));
        let extra = took - self.quick[0].1;
        if extra < 0.15 { if going as f64 + 2.0 > self.most { self.most += 2.0 / self.most; } } else if extra > 0.3 { self.most -= 1.0 / self.most.sqrt(); }
        self.most = self.most.clamp(3.0, 64.0);
    }
    /// A quick line that has not been seen to be full.
    fn easy(&self) -> bool { self.most >= 6.0 && self.quick.front().is_none_or(|q| q.1 < 0.5) }
}
/// What is being sent early.
#[derive(Default)]
struct Early { flow: Flow, going: usize, /** the blocks on their way */ coming: HashSet<u64> }
/// One place where the system is reading in order.
struct Run { next: u64, ahead: u64, upto: u64, tick: Instant }
/// One of the blocks that are sent early: since when, and whether it came.
struct Turn(Arc<Cache>, Instant, bool, u64);
impl Drop for Turn {
    fn drop(&mut self) {
        { let mut e = self.0.early.lock().unwrap(); e.coming.remove(&self.3); e.going -= 1; if self.2 { let going = e.going; e.flow.done(self.1.elapsed().as_secs_f64(), going, Instant::now()); } }
        self.0.room.notify_one();
    }
}

impl Cache {
    #[allow(clippy::too_many_arguments)]
    pub fn new(index: u8, info: Disk, path: &Path, limit: u64, live: Live, up: Arc<Meter>, down: Arc<Meter>, session: Session, keep: Option<Keep>) -> Result<Arc<Self>> {
        let file = File::options().read(true).write(true).create(true).truncate(false).open(path)?;
        let slots = (limit / CHUNK).max(64);
        let key = keep.as_ref().map_or_else(random, |k| k.key);
        let (map, mut salts) = keep.as_ref().and_then(|k| restore(k, &info, slots).inspect_err(|e| eprintln!("the kept copy is not used: {e:#}")).ok()).unwrap_or_default();
        file.set_len(map.next * CHUNK)?;
        salts.push(random()); // the last one is this run's
        let kept = map.chunks.len() as u64 * CHUNK;
        let least = map.chunks.values().map(|s| s.version).max().unwrap_or(0) + 1;
        let used = map.next * CHUNK;
        let c = Arc::new(Self { index, info, file, slots, key, session, salts, keep, closed: false.into(), gate: Default::default(), early: Default::default(), room: Notify::new(), waited: Default::default(), runs: Default::default(), kept: kept.into(),
            seen: Mutex::new(Seen { all: HashSet::new(), list: vec![], until: Instant::now() + Duration::from_secs(300), told: false }), map: Mutex::new(map), locks: (0..STRIPES).map(|_| Default::default()).collect(), settling: Default::default(),
            least, broken: false.into(), live, up, down, work: Notify::new(), clean: Notify::new(), lanes: Semaphore::new(2), crowd: Default::default(), used: used.into(), waiting: 0.into(), home: 0.into() });
        let weak = Arc::downgrade(&c);
        tokio::spawn(async move {
            while let Some(c) = weak.upgrade() {
                if c.closed.load(Relaxed) { return; }
                let next = {
                    let mut m = c.map.lock().unwrap();
                    let n = if (m.moving.len() as f64) < m.flow.most { m.queue.pop_front() } else { None };
                    if let Some(n) = n { m.queued.remove(&n); }
                    // on its way already? then it is queued again when it has arrived, if there is a newer version
                    n.map(|n| (n, m.moving.insert(n)))
                };
                match next {
                    Some((_, false)) => {}
                    Some((n, true)) => {
                        let p = c.clone();
                        tokio::spawn(async move {
                            p.send_home(n).await;
                            { let mut m = p.map.lock().unwrap(); m.moving.remove(&n); if m.chunks.get(&n).is_some_and(|s| s.dirty) { m.enqueue(n); } }
                            p.work.notify_one();
                        });
                    }
                    None => { let _ = tokio::time::timeout(Duration::from_secs(1), c.work.notified()).await; }
                }
            }
        });
        Ok(c)
    }

    fn cipher(&self, version: u64, salt: u32) -> XChaCha20 {
        let mut nonce = [0; 24]; // never repeats under this key: random for each run, counted within it
        nonce[..16].copy_from_slice(&self.salts[salt as usize]);
        nonce[16..].copy_from_slice(&version.to_le_bytes());
        XChaCha20::new(&self.key.into(), &nonce.into())
    }
    fn load(&self, s: Slot) -> Result<Vec<u8>> {
        let mut b = vec![0; CHUNK as usize];
        let mut n = 0;
        while n < b.len() { match self.file.seek_read(&mut b[n..], s.at * CHUNK + n as u64)? { 0 => bail!("working copy is damaged"), k => n += k } }
        ensure!(sum(&b) == s.sum, "a block of the working copy is damaged");
        self.cipher(s.version, s.salt).apply_keystream(&mut b);
        Ok(b)
    }

    /// Asks the borrower's PC, as often as needed: a lost connection only makes this wait. None: this run is over.
    async fn ask(&self, op: u8, off: u64, len: u32, version: u64, body: &[u8]) -> Option<Vec<u8>> {
        for turn in 0u32.. {
            if self.closed.load(Relaxed) { return None; }
            let Ok(c) = tokio::time::timeout(Duration::from_secs(1), self.live.get()).await else { continue };
            // Priorities: questions and flushes, which are small and waited for; then the network and the screen;
            // then changes to the disk, which can be a long queue. But two of those go in line with the
            // network, or a long upload would hold up the disk altogether.
            let n = 38 + body.len();
            let (mut lane, mut early) = (None, false);
            if op == WRITE {
                // First its turn, and only then the time limit: that is about the line. (Permits go to who waits longest.)
                let turn = async {
                    lane = self.lanes.try_acquire().ok();
                    early = lane.is_some();
                    if lane.is_none() {
                        let crowded = self.crowd.lock().unwrap().0.is_some_and(|t| Instant::now() < t);
                        tokio::select! { biased; l = self.lanes.acquire() => lane = l.ok(), _ = self.up.pass(n, false), if !crowded => {} }
                    }
                    if lane.is_some() { self.up.pass(n, true).await; }
                };
                tokio::select! { _ = turn => {}, _ = self.over() => return None }
            } else { self.up.pass(n, true).await; }
            let first = if op != WRITE { 2 } else if lane.is_some() { 1 } else { 0 };
            let (mut out, t) = (None, Instant::now());
            let one = async {
                let (s, mut r) = crate::link::open(&c, kind::DISK, first).await?;
                let s = out.insert(s);
                let mut h = vec![op, self.index];
                h.extend(off.to_be_bytes());
                h.extend(len.to_be_bytes());
                h.extend(version.to_be_bytes());
                h.extend(self.session);
                h.extend(body);
                s.write_all(&h).await?;
                s.finish()?;
                let b = r.read_to_end(CHUNK as usize + 1024).await?;
                ensure!(!b.is_empty(), "refused");
                self.down.pass(b.len(), op != AHEAD).await;
                anyhow::Ok(b)
            };
            let limit = Duration::from_secs(if op != WRITE { 60 } else if lane.is_some() { 40 } else { 8 });
            let r = tokio::time::timeout(limit, one).await;
            if op == WRITE {
                let took = t.elapsed();
                // (the first two of a queue are always quick, and say little about the rest)
                if r.is_err() || (!early && matches!(r, Ok(Ok(_)))) { let mut m = self.map.lock().unwrap(); let going = m.moving.len(); m.flow.done(took.as_secs_f64(), going, Instant::now()); }
                if lane.is_none() {
                    // Nothing went through beside the network: from now on only the two lanes are used, in turn,
                    // for a while that gets longer each time.
                    let mut c = self.crowd.lock().unwrap();
                    if r.is_err() { if c.0.is_none_or(|t| Instant::now() > t) { c.1 = (c.1 * 2).clamp(10, 60); c.0 = Some(Instant::now() + Duration::from_secs(c.1)); } }
                    else if took < Duration::from_secs(3) { c.1 = 0; }
                }
            }
            let crowded = lane.is_none() && op == WRITE && r.is_err();
            match r {
                Ok(Ok(b)) => return Some(b),
                Ok(Err(e)) => if turn == 3 { eprintln!("disk: {e:#}; still trying") },
                Err(_) => if !crowded { eprintln!("disk: no answer; trying again") },
            }
            // what of it still waits to be sent must not travel beside the next try
            if let Some(mut s) = out { let _ = s.reset(0u32.into()); }
            drop(lane);
            if crowded { continue; }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        unreachable!()
    }

    async fn over(&self) { while !self.closed.load(Relaxed) { tokio::time::sleep(Duration::from_millis(300)).await; } }
    async fn fetch(&self, n: u64, op: u8) -> Result<Vec<u8>> { unpack(&self.ask(op, n * CHUNK, CHUNK as u32, 0, &[]).await.context("this run is over")?, CHUNK as usize) }

    /// Finds an empty place, dropping the block unused for longest if the limit is reached. It is never
    /// the place a block is in now: that one stays whole until its replacement is written, and no other
    /// block can be given it meanwhile.
    async fn place(&self) -> Result<u64> {
        loop {
            ensure!(!self.closed.load(Relaxed), "this run is over");
            {
                let mut m = self.map.lock().unwrap();
                if let Some(s) = m.free.pop() { return Ok(s); }
                if m.next < self.slots { m.next += 1; self.used.store(m.next * CHUNK, Relaxed); return Ok(m.next - 1); }
                let old = m.order.iter().map(|(t, c)| (*t, *c)).find(|(_, c)| { let s = &m.chunks[c]; !s.dirty && s.safe >= s.version });
                if let Some((t, c)) = old { m.order.remove(&t); return Ok(m.chunks.remove(&c).unwrap().at); }
            }
            // everything held here is on its way to the borrower, or arrived but not yet safe there
            self.settle().await;
            let _ = tokio::time::timeout(Duration::from_millis(200), self.clean.notified()).await;
        }
    }
    async fn store(&self, n: u64, d: &[u8], dirty: bool) -> Result<()> {
        let at = self.place().await?;
        self.put(n, d, dirty, at)
    }
    fn put(&self, n: u64, d: &[u8], dirty: bool, at: u64) -> Result<()> {
        // The next run may use this same file. A block that comes in late must not be written into it.
        let _g = self.gate.read().unwrap();
        ensure!(!self.closed.load(Relaxed), "this run is over");
        let version = version(self.least);
        let mut b = d.to_vec();
        let salt = self.salts.len() as u32 - 1;
        self.cipher(version, salt).apply_keystream(&mut b);
        let sum = sum(&b);
        let mut k = 0;
        while k < b.len() {
            match self.file.seek_write(&b[k..], at * CHUNK + k as u64) { Ok(w) => k += w, Err(e) => { self.map.lock().unwrap().free.push(at); return Err(e).context("writing the working copy"); } }
        }
        let mut m = self.map.lock().unwrap();
        m.tick += 1;
        let used = m.tick;
        let (sent, safe) = if dirty { m.chunks.get(&n).map_or((0, 0), |o| (o.sent, o.safe)) } else { (version, version) };
        if dirty { m.wrote += 1; let w = m.wrote; m.changed.insert(n, w); }
        if let Some(o) = m.chunks.insert(n, Slot { at, version, salt, sum, sent, safe, used, dirty }) { m.order.remove(&o.used); m.free.push(o.at); if !o.dirty && dirty { self.waiting.fetch_add(CHUNK, Relaxed); } }
        else if dirty { self.waiting.fetch_add(CHUNK, Relaxed); }
        m.order.insert(used, n);
        if dirty { m.enqueue(n); drop(m); self.work.notify_one(); }
        Ok(())
    }
    fn held(&self, n: u64) -> Option<Slot> {
        let mut m = self.map.lock().unwrap();
        let mut s = *m.chunks.get(&n)?;
        m.order.remove(&s.used);
        m.tick += 1;
        s.used = m.tick;
        m.order.insert(s.used, n);
        m.chunks.insert(n, s);
        Some(s)
    }
    async fn block(&self, n: u64, op: u8) -> Result<Vec<u8>> {
        while let Some(s) = self.held(n) {
            let d = self.load(s);
            // the place may have been given to another block during the read: then these bytes are not ours
            let x = {
                let mut m = self.map.lock().unwrap();
                let Some(x) = m.chunks.get(&n).copied().filter(|x| x.version == s.version) else { continue };
                if d.is_ok() || x.dirty { return d; }
                if x.safe >= x.version {
                    // damaged on the lender's disk, but safe at the borrower: drop it and fetch it again
                    eprintln!("disk: a block of the working copy was damaged; fetching it again");
                    m.chunks.remove(&n); m.order.remove(&x.used); m.free.push(x.at);
                    continue;
                }
                x
            };
            // The borrower has it, but would lose it in a power cut, and then only we could send it again.
            // So it must be safe there before our damaged copy may go.
            self.settle().await;
            if self.map.lock().unwrap().chunks.get(&n).is_some_and(|y| y.version == x.version && y.safe < y.version) { return d; }
        }
        let t = Instant::now();
        let d = self.fetch(n, op).await?;
        self.waited.0.fetch_add(1, Relaxed);
        self.waited.1.fetch_add(t.elapsed().as_millis() as u64, Relaxed);
        self.store(n, &d, false).await?;
        Ok(d)
    }
    async fn send_home(&self, n: u64) {
        // One version of a block at a time (see `moving`), or an older one could arrive after a newer one.
        // Without the block's lock, which a write may hold while it waits for room that only sending can make.
        let mut tries = 0;
        let (slot, d) = loop {
            let Some(s) = self.map.lock().unwrap().chunks.get(&n).copied().filter(|s| s.dirty) else { return };
            let d = self.load(s);
            // replaced during the read? then these bytes may belong to another block
            if self.map.lock().unwrap().chunks.get(&n).is_none_or(|x| x.version != s.version) { continue; }
            match d {
                Ok(d) => break (s, d),
                Err(e) => {
                    // perhaps a passing fault; but if it stays, the machine has to hear of it, not wait for ever
                    tries += 1;
                    eprintln!("disk: {e:#} (try {tries})");
                    if tries == 5 { self.broken.store(true, Relaxed); self.clean.notify_waiters(); }
                    if tries >= 5 || self.closed.load(Relaxed) { tokio::time::sleep(Duration::from_secs(1)).await; return; }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        };
        let Some(a) = self.ask(WRITE, n * CHUNK, CHUNK as u32, slot.version, &pack(&d)).await else { return };
        let Some((_, epoch)) = answer(&a) else { eprintln!("disk: a damaged answer"); return };
        let mut m = self.map.lock().unwrap();
        self.meet(&mut m, epoch);
        self.arrived(&mut m, n, slot.version);
        drop(m);
        self.clean.notify_waiters();
    }
    /// This version of the block is with the borrower. If the machine wrote it again meanwhile, it stays dirty.
    fn arrived(&self, m: &mut Map, n: u64, version: u64) {
        let Some(s) = m.chunks.get_mut(&n) else { return };
        if version > s.sent { self.home.fetch_add(1, Relaxed); }
        s.sent = s.sent.max(version);
        if s.version == version && s.dirty { s.dirty = false; self.waiting.fetch_sub(CHUNK, Relaxed); }
    }
    /// Notes the borrower's number. A new one means that its disk was opened again: what had arrived
    /// but was not yet safe may be gone, so it goes out once more.
    fn meet(&self, m: &mut Map, epoch: u64) {
        if m.epoch == Some(epoch) { return; }
        let first = m.epoch.replace(epoch).is_none();
        if first { return; }
        let mut again = vec![];
        for (n, s) in m.chunks.iter_mut().filter(|(_, s)| s.safe < s.version) {
            s.sent = s.safe;
            if !s.dirty { s.dirty = true; self.waiting.fetch_add(CHUNK, Relaxed); }
            again.push(*n);
        }
        for n in again { m.enqueue(n); }
        self.work.notify_one();
    }
    /// Makes safe what has arrived, without waiting for anything else to arrive.
    async fn settle(&self) {
        let _one = self.settling.lock().await; // those who waited here mostly find it done
        let (epoch, loose) = {
            let m = self.map.lock().unwrap();
            let Some(e) = m.epoch else { return };
            (e, m.chunks.iter().filter(|(_, s)| s.sent > s.safe).map(|(n, s)| (*n, s.sent)).collect::<Vec<_>>())
        };
        if loose.is_empty() { return; }
        let Some((what, now)) = self.ask(FLUSH, epoch, 0, 0, &[]).await.as_deref().and_then(answer) else { return };
        let mut m = self.map.lock().unwrap();
        if what == DONE && now == epoch { for (n, v) in loose { if let Some(s) = m.chunks.get_mut(&n) { s.safe = s.safe.max(v); } } }
        self.meet(&mut m, now);
        drop(m);
        self.clean.notify_waiters();
    }

    pub async fn read(self: &Arc<Self>, off: u64, len: usize) -> Result<Vec<u8>> {
        ensure!(off + len as u64 <= self.info.size, "read outside the disk");
        let (first, last) = (off / CHUNK, (off + len as u64).div_ceil(CHUNK));
        self.expect(first, last);
        let get = |n: u64| async move { let _l = self.locks[(n % STRIPES) as usize].lock().await; self.block(n, READ).await };
        let parts = futures_util::future::try_join_all((first..last).map(get)).await?;
        let mut out = Vec::with_capacity(len);
        for (n, b) in (first..last).zip(parts) {
            let s = off.max(n * CHUNK) - n * CHUNK;
            let e = (off + len as u64).min((n + 1) * CHUNK) - n * CHUNK;
            out.extend_from_slice(&b[s as usize..e as usize]);
        }
        Ok(out)
    }
    pub async fn write(&self, off: u64, d: &[u8]) -> Result<()> {
        ensure!(!self.info.read_only, "read-only");
        ensure!(off + d.len() as u64 <= self.info.size, "write outside the disk");
        let mut k = 0;
        while k < d.len() {
            let at = off + k as u64;
            let (n, s) = (at / CHUNK, (at % CHUNK) as usize);
            let l = (CHUNK as usize - s).min(d.len() - k);
            let _l = self.locks[(n % STRIPES) as usize].lock().await;
            if l == CHUNK as usize { self.store(n, &d[k..k + l], true).await?; }
            else {
                { let mut s = self.seen.lock().unwrap(); if Instant::now() < s.until && !self.map.lock().unwrap().chunks.contains_key(&n) && s.all.insert(n) { s.list.push(n); } }
                let mut b = self.block(n, READ).await?; b[s..s + l].copy_from_slice(&d[k..k + l]); self.store(n, &b, true).await?; }
            k += l;
        }
        Ok(())
    }
    /// Returns once everything written before this call is on the borrower's disk.
    pub async fn flush(&self) -> Result<()> {
        if self.info.read_only { return Ok(()); }
        // What has to be safe is settled now, in one step with the count: what is written from here on is not
        // our concern, or a flush would never end while another program keeps writing.
        let (mut left, covers) = {
            let m = self.map.lock().unwrap();
            if m.covered >= m.wrote { return Ok(()); } // nothing new since the last flush: no need to ask
            (m.chunks.iter().filter(|(_, s)| s.safe < s.version).map(|(n, s)| (*n, s.version)).collect::<Vec<_>>(), m.wrote)
        };
        loop {
            ensure!(!self.closed.load(Relaxed), "this run is over");
            ensure!(!self.broken.load(Relaxed), "the working copy cannot be read");
            let ready = {
                let mut m = self.map.lock().unwrap();
                // (a block that is gone from the copy was safe, or it could not have gone)
                left.retain(|(n, v)| m.chunks.get(n).is_some_and(|s| s.safe < *v));
                if left.is_empty() { m.covered = m.covered.max(covers); return Ok(()); }
                m.epoch.map(|e| {
                    // named: still on their way. The others arrived in this epoch, so the borrower has them.
                    let named: Vec<(u64, u64)> = left.iter().filter(|(n, v)| m.chunks[n].sent < *v).take(NAMED).copied().collect();
                    let loose: Vec<(u64, u64)> = m.chunks.iter().filter(|(_, s)| s.sent > s.safe).map(|(n, s)| (*n, s.sent)).collect();
                    (e, named, loose)
                })
            };
            // the answer to the first write tells us the borrower's number
            let Some((epoch, named, loose)) = ready else { let _ = tokio::time::timeout(Duration::from_millis(100), self.clean.notified()).await; continue };
            let list: Vec<u8> = named.iter().flat_map(|(n, v)| [(n * CHUNK).to_be_bytes(), v.to_be_bytes()].concat()).collect();
            let a = self.ask(FLUSH, epoch, 0, 0, &list).await.context("this run is over")?;
            let (what, now) = answer(&a).context("a damaged answer")?;
            let mut m = self.map.lock().unwrap();
            if what == DONE && now == epoch && m.epoch == Some(epoch) {
                for (n, v) in &named { self.arrived(&mut m, *n, *v); }
                for (n, v) in named.into_iter().chain(loose) { if let Some(s) = m.chunks.get_mut(&n) { s.safe = s.safe.max(v); } }
            }
            self.meet(&mut m, now);
            drop(m);
            self.clean.notify_waiters();
        }
    }

    /// Notes what is being read, and has the next blocks sent early when the reads are in order.
    fn expect(self: &Arc<Self>, first: u64, last: u64) {
        {
            let mut s = self.seen.lock().unwrap();
            if Instant::now() < s.until { for n in first..last { if s.all.insert(n) { s.list.push(n); } } }
        }
        let go = {
            let mut r = self.runs.lock().unwrap();
            match r.iter_mut().find(|r| (r.next.saturating_sub(1)..=r.next + 1).contains(&first)) {
                Some(r) if last > r.next => {
                    r.ahead = (r.ahead * 2).min(12).min(self.slots / 8);
                    let from = r.upto.max(last);
                    (r.next, r.upto, r.tick) = (last, (last + r.ahead).max(from), Instant::now());
                    from..r.upto
                }
                Some(r) => { r.tick = Instant::now(); 0..0 }
                None => {
                    if r.len() >= 8 && let Some(i) = (0..r.len()).min_by_key(|i| r[*i].tick) { r.swap_remove(i); }
                    r.push(Run { next: last, ahead: 1, upto: last, tick: Instant::now() });
                    // Somewhere new. Files that are used together often lie together, so while the line has
                    // nothing better to do, the megabyte around it comes along. Not on a slow line: there it
                    // would be in the way of the next question. And not into a small copy, which it would push the rest out of.
                    let e = self.early.lock().unwrap();
                    let spare = self.slots >= 2048 && e.flow.easy() && e.going < 4;
                    if spare && !self.map.lock().unwrap().chunks.contains_key(&first) { first / 16 * 16..first / 16 * 16 + 16 } else { 0..0 }
                }
            }
        };
        if !go.is_empty() { self.ahead(vec![(go.start, (go.end - go.start) as u32)]); }
    }
    /// Fetches these blocks in the background, unless they are here already. At most half the copy.
    pub fn ahead(self: &Arc<Self>, ranges: Ranges) {
        let me = Arc::downgrade(self);
        let (end, most) = (self.info.size.div_ceil(CHUNK), self.slots as usize / 2);
        tokio::spawn(async move {
            'next: for n in ranges.into_iter().flat_map(|(a, n)| a..a.saturating_add(n as u64)).take_while(|n| *n < end).take(most) {
                let c = loop {
                    let Some(c) = me.upgrade().filter(|c| !c.closed.load(Relaxed)) else { return };
                    { let mut e = c.early.lock().unwrap(); if e.coming.contains(&n) { continue 'next; } if (e.going as f64) < e.flow.most { e.going += 1; e.coming.insert(n); drop(e); break c; } }
                    let _ = tokio::time::timeout(Duration::from_millis(500), c.room.notified()).await;
                };
                let turn = Turn(c.clone(), Instant::now(), false, n);
                let before = { let m = c.map.lock().unwrap(); if m.chunks.contains_key(&n) { continue; } m.wrote };
                tokio::spawn(async move {
                    let mut turn = turn;
                    // not under the block's lock: a read that waits for this block asks for it itself, first in line
                    let Ok(d) = c.fetch(n, AHEAD).await else { return };
                    turn.2 = true;
                    drop(turn);
                    let _l = c.locks[(n % STRIPES) as usize].lock().await;
                    // here already, or written since we asked (and perhaps sent home and dropped again): ours is old
                    let late = { let m = c.map.lock().unwrap(); m.chunks.contains_key(&n) || m.changed.get(&n).is_some_and(|w| *w > before) };
                    if !late { let _ = c.store(n, &d, false).await; }
                });
            }
        });
    }
    /// Once, three minutes after the start or when the machine is `off`: the blocks the start needed.
    pub fn needed(&self, off: bool) -> Option<Ranges> {
        let mut s = self.seen.lock().unwrap();
        if s.told || (!off && Instant::now() < s.until) { return None; }
        s.told = true;
        s.all = HashSet::new();
        s.list.truncate(6000); // 375 MB: more is not a start any more
        let mut r: Ranges = vec![];
        for n in std::mem::take(&mut s.list) { match r.last_mut() { Some((a, k)) if *a + *k as u64 == n => *k += 1, _ => r.push((n, 1)) } }
        r.truncate(20_000);
        Some(r)
    }

    /// A mark between what was written until now and what will be written later.
    pub fn mark(&self) -> u64 { version(self.least) }
    /// Whether anything written before the mark is not yet safe at the borrower.
    pub fn unsafe_before(&self, mark: u64) -> bool { self.map.lock().unwrap().chunks.values().any(|s| s.safe < s.version && s.version < mark) }
    /// Blocks whose newest content is not yet safe at the borrower.
    pub fn loose(&self) -> Vec<u64> { self.map.lock().unwrap().chunks.iter().filter(|(_, s)| s.safe < s.version).map(|(n, _)| *n).collect() }
    /// Ends this run: waits a while for the last changes to reach the borrower, then writes the index
    /// of the kept copy. True: everything arrived.
    /// `quiet`: how long to wait while nothing moves; `most`: how long altogether, which may change meanwhile.
    pub async fn finish(&self, quiet: Duration, most: impl Fn() -> Duration) -> bool {
        let stuck = async {
            let (begun, mut last, mut t) = (Instant::now(), 0, Instant::now());
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let home = self.home.load(Relaxed);
                if home > last { (last, t) = (home, Instant::now()); }
                if t.elapsed() > quiet || begun.elapsed() > most() { return; }
            }
        };
        let ok = self.info.read_only || tokio::select! { r = self.flush() => r.is_ok(), _ = stuck => false };
        { let _g = self.gate.write().unwrap(); self.closed.store(true, Relaxed); }
        if cfg!(debug_assertions) { eprintln!("disk: the machine waited for {} blocks, {} s in all; at most {:.0} were sent early at once", self.waited.0.load(Relaxed), self.waited.1.load(Relaxed) / 1000, self.early.lock().unwrap().flow.most); }
        self.clean.notify_waiters();
        self.work.notify_one();
        // only after the borrower confirmed that all is safely on disk; otherwise the next start begins afresh
        if ok && let Some(k) = &self.keep && let Err(e) = self.write_index(k) { eprintln!("the copy will not be kept: {e:#}"); }
        ok
    }
    fn write_index(&self, k: &Keep) -> Result<()> {
        self.file.sync_data()?;
        let m = self.map.lock().unwrap();
        ensure!(m.chunks.values().all(|s| !s.dirty && s.safe >= s.version), "it changed at the last moment");
        let mut b = [&self.session[..], &self.info.size.to_le_bytes(), &(self.salts.len() as u64).to_le_bytes()].concat();
        for s in &self.salts { b.extend(s); }
        for n in m.order.values() { let s = &m.chunks[n]; for v in [*n, s.at, s.version, s.salt as u64, s.sum] { b.extend(v.to_le_bytes()); } } // oldest first
        let nonce: [u8; 24] = random();
        let sealed = XChaCha20Poly1305::new(&k.key.into()).encrypt(&nonce.into(), &b[..]).map_err(|_| anyhow::anyhow!("sealing the index"))?;
        let t = k.index.with_extension("new");
        std::fs::write(&t, [&nonce[..], &sealed].concat())?;
        File::options().write(true).open(&t)?.sync_all()?;
        std::fs::rename(t, &k.index)?;
        Ok(())
    }
}
const STRIPES: u64 = 4096;
/// Joins what two starts needed. A list that is much shorter than the old one comes from a run that was
/// ended early: then the old one stays, with what is new added.
pub fn merge(old: Ranges, new: Ranges) -> Ranges {
    let count = |r: &Ranges| r.iter().map(|(_, n)| *n as u64).sum::<u64>();
    if count(&new) * 2 >= count(&old) { return new; }
    let have: HashSet<u64> = old.iter().flat_map(|(a, n)| *a..a.saturating_add(*n as u64)).collect();
    let mut all = old;
    for n in new.into_iter().flat_map(|(a, n)| a..a.saturating_add(n as u64)).filter(|n| !have.contains(n)).take(2000) { match all.last_mut() { Some((a, k)) if *a + *k as u64 == n => *k += 1, _ => all.push((n, 1)) } }
    all
}
/// Takes an answer to a write or a flush apart: what happened, and the borrower's number.
fn answer(a: &[u8]) -> Option<(u8, u64)> { (a.len() == 9).then(|| (a[0], u64::from_be_bytes(a[1..].try_into().unwrap()))) }
fn sum(b: &[u8]) -> u64 { u64::from_le_bytes(blake3::hash(b).as_bytes()[..8].try_into().unwrap()) }

/// Reads the index of a kept copy, and removes it: from now until a clean end, the copy counts as lost.
fn restore(k: &Keep, info: &Disk, slots: u64) -> Result<(Map, Vec<[u8; 16]>)> {
    let f = std::fs::read(&k.index).context("there is none")?;
    // Emptied first, and that made certain: after a power cut, a deleted file can be back.
    { let f = File::options().write(true).open(&k.index)?; f.set_len(0)?; f.sync_all()?; }
    std::fs::remove_file(&k.index)?;
    ensure!(f.len() > 24, "its index is damaged");
    let nonce: [u8; 24] = f[..24].try_into()?;
    let b = XChaCha20Poly1305::new(&k.key.into()).decrypt(&nonce.into(), &f[24..]).map_err(|_| anyhow::anyhow!("it belongs to another key, or is damaged"))?;
    ensure!(b.len() >= 32 && k.previous.is_some_and(|p| p[..] == b[..16]), "the disk was used elsewhere since");
    let int = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    ensure!(int(16) == info.size, "the disk has another size");
    let n = int(24) as usize;
    let at = 32usize.saturating_add(n.saturating_mul(16));
    ensure!(b.len() >= at && (b.len() - at).is_multiple_of(40), "its index is damaged");
    let salts: Vec<[u8; 16]> = b[32..at].as_chunks().0.to_vec();
    let mut m = Map::default();
    let mut taken = HashSet::new();
    for e in (at..b.len()).step_by(40) {
        let [c, at, version, salt, sum] = [int(e), int(e + 8), int(e + 16), int(e + 24), int(e + 32)];
        if at >= slots { continue; } // the lender allows less than before
        ensure!((salt as usize) < salts.len() && taken.insert(at), "its index is damaged");
        m.tick += 1;
        m.order.insert(m.tick, c);
        m.chunks.insert(c, Slot { at, version, salt: salt as u32, sum, sent: version, safe: version, used: m.tick, dirty: false });
        m.next = m.next.max(at + 1);
    }
    m.free = (0..m.next).filter(|a| !taken.contains(a)).collect();
    // each run adds a salt; keep only those still in use
    let used: std::collections::BTreeSet<u32> = m.chunks.values().map(|s| s.salt).collect();
    let place: HashMap<u32, u32> = used.iter().enumerate().map(|(i, s)| (*s, i as u32)).collect();
    for s in m.chunks.values_mut() { s.salt = place[&s.salt]; }
    Ok((m, used.iter().map(|s| salts[*s as usize]).collect()))
}

/// Speaks NBD (the network disk protocol QEMU knows) on a private socket inside the sandbox folder.
pub fn nbd(sock: uds_windows::UnixStream, disks: Vec<Arc<Cache>>, rt: tokio::runtime::Handle) -> Result<()> {
    use std::io::{Read, Write};
    let (mut r, mut w) = (sock.try_clone()?, sock);
    w.write_all(b"NBDMAGICIHAVEOPT\0\x03")?;
    let mut f = [0; 4];
    r.read_exact(&mut f)?;
    let disk = loop {
        let mut h = [0; 16];
        r.read_exact(&mut h)?;
        ensure!(&h[..8] == b"IHAVEOPT", "not NBD");
        let (opt, len) = (u32::from_be_bytes(h[8..12].try_into()?), u32::from_be_bytes(h[12..].try_into()?) as usize);
        ensure!(len < 4096, "option too large");
        let mut d = vec![0; len];
        r.read_exact(&mut d)?;
        let mut say = |kind: u32, d: &[u8]| -> Result<()> { w.write_all(&[&0x3e889045565a9u64.to_be_bytes()[..], &opt.to_be_bytes(), &kind.to_be_bytes(), &(d.len() as u32).to_be_bytes(), d].concat())?; Ok(()) };
        match opt {
            6 | 7 if len >= 4 => {
                let n = u32::from_be_bytes(d[..4].try_into()?) as usize;
                let name = d.get(4..4 + n).and_then(|n| std::str::from_utf8(n).ok()).and_then(|n| n.parse::<usize>().ok());
                let Some(c) = name.and_then(|n| disks.get(n)) else { say(0x8000_0006, b"no such disk")?; continue };
                let flags: u16 = 1 | 4 | 8 | if c.info.read_only { 2 } else { 0 }; // flush and "write through" supported
                say(3, &[&0u16.to_be_bytes()[..], &c.info.size.to_be_bytes(), &flags.to_be_bytes()].concat())?;
                say(3, &[&3u16.to_be_bytes()[..], &512u32.to_be_bytes(), &(CHUNK as u32).to_be_bytes(), &(4u32 << 20).to_be_bytes()].concat())?;
                say(1, &[])?;
                if opt == 7 { break c.clone(); }
            }
            2 => { say(1, &[])?; bail!("closed") }
            _ => say(0x8000_0001, &[])?,
        }
    };
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
    std::thread::spawn(move || { for b in rx { if w.write_all(&b).is_err() { break; } } });
    let room = Arc::new(Semaphore::new(64));
    loop {
        let mut h = [0; 28];
        r.read_exact(&mut h)?;
        ensure!(h[..4] == 0x25609513u32.to_be_bytes(), "bad request");
        let (flags, op) = (u16::from_be_bytes(h[4..6].try_into()?), u16::from_be_bytes(h[6..8].try_into()?));
        let (id, off, len) = (h[8..16].to_vec(), u64::from_be_bytes(h[16..24].try_into()?), u32::from_be_bytes(h[24..].try_into()?) as usize);
        ensure!(len <= 32 << 20, "request too large");
        let mut body = vec![0; if op == 1 { len } else { 0 }];
        r.read_exact(&mut body)?;
        if op == 2 { return Ok(()); }
        let (c, tx) = (disk.clone(), tx.clone());
        let permit = rt.block_on(room.clone().acquire_owned())?;
        rt.spawn(async move {
            let _p = permit;
            let res = match op {
                0 => c.read(off, len).await,
                1 => match c.write(off, &body).await { Ok(()) if flags & 1 != 0 => c.flush().await.map(|_| vec![]), x => x.map(|_| vec![]) },
                3 => c.flush().await.map(|_| vec![]),
                _ => Err(anyhow::anyhow!("unknown request {op}")),
            };
            let (e, d) = match res { Ok(d) => (0u32, d), Err(e) => { eprintln!("disk: {e:#}"); (5, vec![]) } };
            let out = [&0x67446698u32.to_be_bytes()[..], &e.to_be_bytes(), &id, &d].concat();
            let _ = tokio::task::spawn_blocking(move || tx.send(out)).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Blocks of `size` bytes over a line of `rate` bytes a second with a round trip of `trip`: (share of the line used, delay by the queue).
    fn play(rate: f64, trip: f64) -> (f64, f64) {
        let (t0, mut e, size) = (Instant::now(), Early::default(), 40_000.0);
        let (mut now, mut free, mut got, mut late, mut n) = (0.0f64, 0.0f64, 0.0, 0.0, 0.0);
        let mut way: VecDeque<(f64, f64)> = VecDeque::new(); // asked at, here at
        while now < 60.0 {
            while (e.going as f64) < e.flow.most { e.going += 1; let begin = free.max(now + trip / 2.0); if now > 10.0 { late += begin - now - trip / 2.0; n += 1.0; } free = begin + size / rate; way.push_back((now, free + trip / 2.0)); }
            let (a, h) = way.pop_front().unwrap();
            now = h;
            got += size;
            e.going -= 1;
            let going = e.going;
            e.flow.done(h - a, going, t0 + Duration::from_secs_f64(h));
        }
        (got / now / rate, late / n)
    }
    #[test]
    fn reading_ahead_fills_the_line_without_a_long_queue() {
        for (rate, trip, share) in [(2.5e6, 0.18, 0.8), (1e6, 0.18, 0.8), (6e6, 0.05, 0.8), (5e4, 0.3, 0.8)] {
            let (used, late) = play(rate, trip);
            assert!(used > share && late < 0.35 + 3.0 * 40_000.0 / rate, "{rate} bytes/s, {trip} s: {used:.2} of the line, {late:.2} s of queue");
        }
    }
    #[test]
    fn versions_only_grow_even_if_the_clock_is_set_back() {
        let far = super::version(0) + 3_600_000_000; // a kept copy from a clock that was an hour ahead
        let a = version(far);
        assert!(a >= far && version(0) > a && version(far) > a);
    }
}
