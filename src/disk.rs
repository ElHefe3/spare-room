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
use crate::link::{Disk, Live, Meter, kind};
use anyhow::{Context, Result, bail, ensure};
use chacha20::{XChaCha20, cipher::{KeyIvInit, StreamCipher}};
use chacha20poly1305::{XChaCha20Poly1305, aead::{Aead, KeyInit}};
use iroh::endpoint::{RecvStream, SendStream};
use std::{collections::{BTreeMap, HashMap, HashSet}, fs::File, os::windows::fs::FileExt, path::{Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}}, time::{Duration, Instant}};
use tokio::sync::{Notify, Semaphore};

pub const CHUNK: u64 = 64 << 10;
const READ: u8 = 1;
const WRITE: u8 = 2;
const FLUSH: u8 = 3;
/// A read nobody waits for yet: it goes after everything else on the line.
const AHEAD: u8 = 4;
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

pub struct Home { file: File, pub info: Disk, session: Session, /** newest version written per block */ newest: Mutex<HashMap<u64, u64>> }
impl Home {
    pub fn open(path: &Path, read_only: bool, session: Session) -> Result<Self> {
        let file = File::options().read(true).write(!read_only).open(path).with_context(|| format!("opening {}", path.display()))?;
        let size = file.metadata()?.len();
        Ok(Self { file, info: Disk { size: size.div_ceil(512) * 512, read_only }, session, newest: Default::default() })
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
        let mut newest = self.newest.lock().unwrap();
        let v = newest.entry(off).or_default();
        if version < *v { return Ok(()); }
        *v = version;
        let mut n = 0;
        while n < d.len() { n += self.file.seek_write(&d[n..], off + n as u64)?; }
        Ok(())
    }
}
#[cfg(windows)]
pub fn sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    let mut n = 0;
    unsafe { windows_sys::Win32::System::IO::DeviceIoControl(f.as_raw_handle() as _, 0x900c4 /* FSCTL_SET_SPARSE */, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut n, std::ptr::null_mut()); }
}

/// Answers one request from the lender's PC.
pub async fn serve(disks: Arc<Vec<Home>>, mut s: SendStream, mut r: RecvStream) -> Result<()> {
    let mut h = [0; 38];
    r.read_exact(&mut h).await?;
    let (op, disk, off, len) = (h[0], h[1] as usize, u64::from_be_bytes(h[2..10].try_into()?), u32::from_be_bytes(h[10..14].try_into()?) as usize);
    let (version, session) = (u64::from_be_bytes(h[14..22].try_into()?), h[22..].to_vec());
    if op == AHEAD { s.set_priority(-1)?; }
    let body = r.read_to_end(CHUNK as usize + 1024).await?;
    ensure!(len as u64 <= CHUNK, "request too large");
    let out = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let d = disks.get(disk).context("no such disk")?;
        ensure!(d.session[..] == session[..], "a request from an earlier run");
        Ok(match op {
            READ | AHEAD => pack(&d.read(off, len)?),
            WRITE => { d.write(off, version, &unpack(&body, len)?)?; vec![0] }
            FLUSH => { if !d.info.read_only { d.file.sync_data()?; } vec![0] }
            _ => bail!("unknown request"),
        })
    }).await??;
    #[cfg(debug_assertions)]
    slow_line(out.len()).await;
    s.write_all(&out).await?;
    s.finish()?;
    Ok(())
}
/// Development builds only: SPARE_ROOM_LINE="50,20" acts like a line with 50 ms delay and 20 Mbps.
#[cfg(debug_assertions)]
async fn slow_line(n: usize) {
    static LINE: std::sync::OnceLock<Option<(u64, Meter)>> = std::sync::OnceLock::new();
    let l = LINE.get_or_init(|| { let v = std::env::var("SPARE_ROOM_LINE").ok()?; let (ms, mbps) = v.split_once(',')?; let m = Meter::default(); m.set_rate(mbps.parse::<u64>().ok()? * 125_000); Some((ms.parse().ok()?, m)) });
    if let Some((ms, m)) = l { tokio::time::sleep(Duration::from_millis(*ms)).await; m.pass(n).await; }
}

// ---------------------------------------------------------------- lender's side

#[derive(Clone, Copy)]
struct Slot { at: u64, version: u64, /** which of `Cache::salts` */ salt: u32, /** checksum of the encrypted block */ sum: u64, /** newest version the borrower has */ sent: u64, used: u64, dirty: bool }
#[derive(Default)]
struct Map { chunks: HashMap<u64, Slot>, order: BTreeMap<u64, u64>, dirty: BTreeMap<u64, ()>, free: Vec<u64>, next: u64, tick: u64 }

/// What the borrower sends so that the copy can be used again, and where its index is.
#[derive(Clone)]
pub struct Keep { pub key: [u8; 32], pub index: PathBuf, /** the run before this one, according to the borrower */ pub previous: Option<Session> }

/// Blocks as (first, how many).
pub type Ranges = Vec<(u64, u32)>;
/// Which blocks a start needs, in order, so that the next start can have them sent at once.
struct Seen { all: HashSet<u64>, list: Vec<u64>, until: Instant, told: bool }

pub struct Cache {
    index: u8, pub info: Disk, file: File, slots: u64, key: [u8; 32], session: Session, salts: Vec<[u8; 16]>, keep: Option<Keep>,
    closed: AtomicBool, looking: Arc<Semaphore>, runs: Mutex<Vec<Run>>, seen: Mutex<Seen>, pub kept: AtomicU64,
    map: Mutex<Map>, locks: Vec<tokio::sync::Mutex<()>>, sends: Vec<tokio::sync::Mutex<()>>, version: AtomicU64,
    live: Live, up: Arc<Meter>, down: Arc<Meter>,
    work: Notify, clean: Notify, sending: Semaphore,
    pub used: AtomicU64, pub waiting: AtomicU64,
}
/// One place where the system is reading in order.
struct Run { next: u64, ahead: u64, upto: u64, tick: Instant }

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
        // later than any earlier run, so that the borrower's PC can tell old from new
        let first = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_micros() as u64;
        let used = map.next * CHUNK;
        let c = Arc::new(Self { index, info, file, slots, key, session, salts, keep, closed: false.into(), looking: Arc::new(Semaphore::new(10)), runs: Default::default(), kept: kept.into(),
            seen: Mutex::new(Seen { all: HashSet::new(), list: vec![], until: Instant::now() + Duration::from_secs(180), told: false }), map: Mutex::new(map), locks: (0..STRIPES).map(|_| Default::default()).collect(), sends: (0..STRIPES).map(|_| Default::default()).collect(),
            version: first.into(), live, up, down, work: Notify::new(), clean: Notify::new(), sending: Semaphore::new(16), used: used.into(), waiting: 0.into() });
        let weak = Arc::downgrade(&c);
        tokio::spawn(async move {
            while let Some(c) = weak.upgrade() {
                if c.closed.load(Relaxed) { return; }
                // the oldest unsent block that is not already on its way
                let next = { let m = c.map.lock().unwrap(); m.dirty.keys().next().copied() };
                match next {
                    Some(n) => {
                        let p = c.clone();
                        c.map.lock().unwrap().dirty.remove(&n);
                        let permit = c.sending.acquire().await;
                        std::mem::forget(permit);
                        tokio::spawn(async move { p.send_home(n).await; p.sending.add_permits(1); });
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
            let one = async {
                let (mut s, mut r) = crate::link::open(&c, kind::DISK).await?;
                let mut h = vec![op, self.index];
                h.extend(off.to_be_bytes());
                h.extend(len.to_be_bytes());
                h.extend(version.to_be_bytes());
                h.extend(self.session);
                h.extend(body);
                self.up.pass(h.len()).await;
                s.write_all(&h).await?;
                s.finish()?;
                let b = r.read_to_end(CHUNK as usize + 1024).await?;
                ensure!(!b.is_empty(), "refused");
                self.down.pass(b.len()).await;
                anyhow::Ok(b)
            };
            match tokio::time::timeout(Duration::from_secs(60), one).await {
                Ok(Ok(b)) => return Some(b),
                Ok(Err(e)) => if turn == 3 { eprintln!("disk: {e:#}; still trying") },
                Err(_) => eprintln!("disk: no answer; trying again"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        unreachable!()
    }

    async fn fetch(&self, n: u64, op: u8) -> Result<Vec<u8>> { unpack(&self.ask(op, n * CHUNK, CHUNK as u32, 0, &[]).await.context("this run is over")?, CHUNK as usize) }

    /// Finds an empty place, dropping the block unused for longest if the limit is reached. It is never
    /// the place a block is in now: that one stays whole until its replacement is written, and no other
    /// block can be given it meanwhile.
    async fn place(&self) -> u64 {
        loop {
            {
                let mut m = self.map.lock().unwrap();
                if let Some(s) = m.free.pop() { return s; }
                if m.next < self.slots { m.next += 1; self.used.store(m.next * CHUNK, Relaxed); return m.next - 1; }
                let old = m.order.iter().map(|(t, c)| (*t, *c)).find(|(_, c)| !m.chunks[c].dirty);
                if let Some((t, c)) = old { m.order.remove(&t); return m.chunks.remove(&c).unwrap().at; }
            }
            // everything held here is still on its way to the borrower: wait for room
            let _ = tokio::time::timeout(Duration::from_millis(200), self.clean.notified()).await;
        }
    }
    async fn store(&self, n: u64, d: &[u8], dirty: bool) -> Result<()> {
        let at = self.place().await;
        let version = self.version.fetch_add(1, Relaxed);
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
        let sent = if dirty { m.chunks.get(&n).map_or(0, |o| o.sent) } else { version };
        if let Some(o) = m.chunks.insert(n, Slot { at, version, salt, sum, sent, used, dirty }) { m.order.remove(&o.used); m.free.push(o.at); if !o.dirty && dirty { self.waiting.fetch_add(CHUNK, Relaxed); } }
        else if dirty { self.waiting.fetch_add(CHUNK, Relaxed); }
        m.order.insert(used, n);
        if dirty { m.dirty.insert(n, ()); drop(m); self.work.notify_one(); }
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
            let mut m = self.map.lock().unwrap();
            let Some(x) = m.chunks.get(&n).copied().filter(|x| x.version == s.version) else { continue };
            if d.is_ok() || x.dirty { return d; }
            // damaged on the lender's disk, but the borrower has it: drop it and fetch it again
            eprintln!("disk: a block of the working copy was damaged; fetching it again");
            m.chunks.remove(&n); m.order.remove(&x.used); m.free.push(x.at);
        }
        let d = self.fetch(n, op).await?;
        self.store(n, &d, false).await?;
        Ok(d)
    }
    async fn send_home(&self, n: u64) {
        // one at a time per block, or an older version could arrive after a newer one
        let _s = self.sends[(n % STRIPES) as usize].lock().await;
        let (slot, d) = {
            let _l = self.locks[(n % STRIPES) as usize].lock().await;
            let Some(s) = self.map.lock().unwrap().chunks.get(&n).copied().filter(|s| s.dirty) else { return };
            match self.load(s) { Ok(d) => (s, d), Err(e) => { eprintln!("disk: {e:#}"); return } }
        };
        if self.ask(WRITE, n * CHUNK, CHUNK as u32, slot.version, &pack(&d)).await.is_none() { return; }
        let mut m = self.map.lock().unwrap();
        // written again meanwhile? then the newer version is already queued
        if let Some(s) = m.chunks.get_mut(&n) { s.sent = slot.version; if s.version == slot.version { s.dirty = false; self.waiting.fetch_sub(CHUNK, Relaxed); } }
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
            else { let mut b = self.block(n, READ).await?; b[s..s + l].copy_from_slice(&d[k..k + l]); self.store(n, &b, true).await?; }
            k += l;
        }
        Ok(())
    }
    /// Returns once everything written before this call is on the borrower's disk.
    pub async fn flush(&self) -> Result<()> {
        if self.info.read_only { return Ok(()); }
        let mut left: Vec<(u64, u64)> = self.map.lock().unwrap().chunks.iter().filter(|(_, s)| s.dirty).map(|(n, s)| (*n, s.version)).collect();
        while !left.is_empty() {
            let wait = self.clean.notified();
            left.retain(|(n, v)| self.map.lock().unwrap().chunks.get(n).is_some_and(|s| s.sent < *v));
            if left.is_empty() { break; }
            let _ = tokio::time::timeout(Duration::from_millis(100), wait).await;
        }
        self.ask(FLUSH, 0, 0, 0, &[]).await.context("this run is over")?;
        Ok(())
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
                    0..0
                }
            }
        };
        if !go.is_empty() { self.ahead(vec![(go.start, (go.end - go.start) as u32)]); }
    }
    /// Fetches these blocks in the background, unless they are here already. At most half the copy.
    pub fn ahead(self: &Arc<Self>, ranges: Ranges) {
        let me = Arc::downgrade(self);
        let (end, most, looking) = (self.info.size.div_ceil(CHUNK), self.slots as usize / 2, self.looking.clone());
        tokio::spawn(async move {
            for n in ranges.into_iter().flat_map(|(a, n)| a..a.saturating_add(n as u64)).take_while(|n| *n < end).take(most) {
                let Ok(permit) = looking.clone().acquire_owned().await else { return };
                let Some(c) = me.upgrade().filter(|c| !c.closed.load(Relaxed)) else { return };
                if c.map.lock().unwrap().chunks.contains_key(&n) { continue; }
                tokio::spawn(async move {
                    let _p = permit;
                    let _l = c.locks[(n % STRIPES) as usize].lock().await;
                    if !c.map.lock().unwrap().chunks.contains_key(&n) && let Ok(d) = c.fetch(n, AHEAD).await { let _ = c.store(n, &d, false).await; }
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

    /// Ends this run: waits a while for the last changes to reach the borrower, then writes the index
    /// of the kept copy. True: everything arrived.
    pub async fn finish(&self, wait: Duration) -> bool {
        let ok = self.info.read_only || matches!(tokio::time::timeout(wait, self.flush()).await, Ok(Ok(())));
        self.closed.store(true, Relaxed);
        // only after the borrower confirmed that all is safely on disk; otherwise the next start begins afresh
        if ok && let Some(k) = &self.keep && let Err(e) = self.write_index(k) { eprintln!("the copy will not be kept: {e:#}"); }
        ok
    }
    fn write_index(&self, k: &Keep) -> Result<()> {
        self.file.sync_data()?;
        let m = self.map.lock().unwrap();
        ensure!(m.chunks.values().all(|s| !s.dirty), "it changed at the last moment");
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
fn sum(b: &[u8]) -> u64 { u64::from_le_bytes(blake3::hash(b).as_bytes()[..8].try_into().unwrap()) }

/// Reads the index of a kept copy, and removes it: from now until a clean end, the copy counts as lost.
fn restore(k: &Keep, info: &Disk, slots: u64) -> Result<(Map, Vec<[u8; 16]>)> {
    let f = std::fs::read(&k.index).context("there is none")?;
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
        m.chunks.insert(c, Slot { at, version, salt: salt as u32, sum, sent: version, used: m.tick, dirty: false });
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
