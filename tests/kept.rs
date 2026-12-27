//! A copy kept between starts must never bring back old data, whatever happened in between.
use spare_room::{disk::{self, CHUNK, Cache, Home, Keep, Session}, link::{self, Live, Meter}};
use std::{path::PathBuf, sync::{Arc, Mutex}, time::Duration};

const SIZE: u64 = 24 << 20;
struct Both { dir: PathBuf, homes: Arc<Mutex<Arc<Vec<Home>>>>, live: Live, _ends: (iroh::Endpoint, iroh::Endpoint) }
struct Run { c: Arc<Cache>, down: Arc<Meter> }
impl Both {
    async fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("spare-room-kept-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Home::create(&dir.join("home"), SIZE).unwrap();
        let homes = Arc::new(Mutex::new(Arc::new(vec![])));
        let (a, b) = (link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap(), link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap());
        let (to, h, a2) = (a.addr(), homes.clone(), a.clone());
        tokio::spawn(async move { while let Some(i) = a2.accept().await { let h = h.clone(); tokio::spawn(async move { let c = i.await.unwrap(); while let Ok((s, mut r)) = c.accept_bi().await {
            let h = h.lock().unwrap().clone();
            tokio::spawn(async move { let mut k = [0]; if r.read_exact(&mut k).await.is_ok() { let _ = disk::serve(h, s, r).await; } });
        } }); } });
        let live = Live::default();
        live.set(Some(b.connect(to, link::ALPN).await.unwrap()));
        Self { dir, homes, live, _ends: (a, b) }
    }
    fn start(&self, session: Session, previous: Option<Session>, key: u8, limit_mb: u64) -> Run {
        *self.homes.lock().unwrap() = Arc::new(vec![Home::open(&self.dir.join("home"), false, session).unwrap()]);
        let down = Arc::new(Meter::default());
        let info = link::Disk { size: SIZE, read_only: false };
        let keep = Keep { key: [key; 32], index: self.dir.join("index"), previous };
        Run { c: Cache::new(0, info, &self.dir.join("blocks"), limit_mb << 20, self.live.clone(), Default::default(), down.clone(), session, Some(keep)).unwrap(), down }
    }
    fn home(&self) -> Vec<u8> { std::fs::read(self.dir.join("home")).unwrap() }
}
fn noise(seed: u64, n: u64) -> Vec<u8> { let mut x = seed * 2 + 1; (0..n / 8).flat_map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x.to_le_bytes() }).collect() }
async fn all(r: &Run) -> Vec<u8> { let mut v = vec![]; for i in 0..SIZE >> 20 { v.extend(r.c.read(i << 20, 1 << 20).await.unwrap()); } v }
async fn end(r: Run) { assert!(r.c.finish(Duration::from_secs(10), || Duration::from_secs(10)).await); }
const LONG: u64 = 64;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_copy_is_used_again_and_little_is_sent() {
    let b = Both::new("clean").await;
    let a = b.start([1; 16], None, 7, LONG);
    a.c.write(0, &noise(1, SIZE)).await.unwrap();
    end(a).await;
    let r = b.start([2; 16], Some([1; 16]), 7, LONG);
    assert_eq!(r.c.kept.load(std::sync::atomic::Ordering::Relaxed), SIZE);
    r.c.write(5 * CHUNK + 512, &[9; 4096]).await.unwrap();
    let got = all(&r).await;
    assert_eq!(r.down.count() / CHUNK, 0, "nothing had to be sent again");
    end(r).await;
    assert!(got == b.home() && got[5 * CHUNK as usize + 512] == 9);
    // and a third time, after blocks from two different runs
    let r = b.start([3; 16], Some([2; 16]), 7, LONG);
    assert!(all(&r).await == b.home());
    assert_eq!(r.down.count() / CHUNK, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disk_used_elsewhere_since_makes_the_copy_worthless() {
    let b = Both::new("elsewhere").await;
    let a = b.start([1; 16], None, 7, LONG);
    a.c.write(0, &noise(1, SIZE)).await.unwrap();
    end(a).await;
    std::fs::write(b.dir.join("home"), noise(2, SIZE)).unwrap(); // another lender's PC, run 5
    let r = b.start([6; 16], Some([5; 16]), 7, LONG);
    assert_eq!(r.c.kept.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(all(&r).await == noise(2, SIZE));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_leaves_no_copy_to_use() {
    let b = Both::new("crash").await;
    let a = b.start([1; 16], None, 7, LONG);
    a.c.write(0, &noise(1, SIZE)).await.unwrap();
    end(a).await;
    // run 2 starts from the copy, changes things, and dies without an end
    let r = b.start([2; 16], Some([1; 16]), 7, LONG);
    r.c.write(0, &noise(3, 8 << 20)).await.unwrap();
    r.c.flush().await.unwrap();
    drop(r);
    assert!(!b.dir.join("index").exists());
    for previous in [[2; 16], [1; 16]] {
        let r = b.start([3; 16], Some(previous), 7, LONG);
        assert_eq!(r.c.kept.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(all(&r).await == b.home());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damage_a_wrong_key_and_a_smaller_limit() {
    let b = Both::new("damage").await;
    let a = b.start([1; 16], None, 7, LONG);
    a.c.write(0, &noise(1, SIZE)).await.unwrap();
    end(a).await;
    let index = std::fs::read(b.dir.join("index")).unwrap();
    // nothing readable is left: neither the data nor which blocks they are
    let blocks = std::fs::read(b.dir.join("blocks")).unwrap();
    let home = b.home();
    assert!(!blocks.windows(16).step_by(16).take(4096).any(|w| home.windows(16).step_by(16).take(64).any(|h| h == w)));
    // damaged blocks are noticed and fetched again
    let mut d = blocks.clone();
    for i in [10usize, 70_000, 5 << 20] { d[i] ^= 1; }
    std::fs::write(b.dir.join("blocks"), &d).unwrap();
    let r = b.start([2; 16], Some([1; 16]), 7, LONG);
    assert!(all(&r).await == b.home());
    assert_eq!(r.down.count() / CHUNK, 3);
    drop(r);
    // another key, a damaged index
    std::fs::write(b.dir.join("index"), &index).unwrap();
    assert_eq!(b.start([2; 16], Some([1; 16]), 8, LONG).c.kept.load(std::sync::atomic::Ordering::Relaxed), 0);
    let mut bad = index.clone(); bad[60] ^= 1;
    std::fs::write(b.dir.join("index"), &bad).unwrap();
    assert_eq!(b.start([2; 16], Some([1; 16]), 7, LONG).c.kept.load(std::sync::atomic::Ordering::Relaxed), 0);
    // the lender allows less than last time
    std::fs::write(b.dir.join("blocks"), &blocks).unwrap();
    std::fs::write(b.dir.join("index"), &index).unwrap();
    let r = b.start([2; 16], Some([1; 16]), 7, 8);
    assert!(std::fs::metadata(b.dir.join("blocks")).unwrap().len() <= 8 << 20);
    assert!(all(&r).await == b.home());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_from_inside_goes_on_writing() {
    let b = Both::new("restart").await;
    let a = b.start([1; 16], None, 7, LONG);
    for i in 0..50 { a.c.write(0, &noise(i, CHUNK)).await.unwrap(); a.c.flush().await.unwrap(); }
    end(a).await;
    // the same run, a new engine: the borrower's side was not told anything
    let homes = b.homes.lock().unwrap().clone();
    let r = b.start([1; 16], Some([1; 16]), 7, LONG);
    *b.homes.lock().unwrap() = homes;
    r.c.write(0, &noise(99, CHUNK)).await.unwrap();
    r.c.flush().await.unwrap();
    assert!(b.home()[..CHUNK as usize] == noise(99, CHUNK));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_from_an_earlier_run_is_refused() {
    let b = Both::new("late").await;
    let old = b.start([1; 16], None, 7, LONG);
    old.c.write(0, &noise(1, CHUNK)).await.unwrap();
    old.c.flush().await.unwrap();
    let new = b.start([2; 16], None, 7, LONG);
    new.c.write(0, &noise(2, CHUNK)).await.unwrap();
    new.c.flush().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(1), async { old.c.write(0, &noise(3, CHUNK)).await.unwrap(); old.c.flush().await }).await;
    assert!(b.home()[..CHUNK as usize] == noise(2, CHUNK));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_power_cut_at_the_borrower_loses_nothing_the_machine_was_promised() {
    let b = Both::new("power").await;
    let r = b.start([1; 16], None, 7, 8); // a small copy: blocks have to be dropped and fetched again
    let mut model = vec![0u8; SIZE as usize];
    let mut safe = b.home(); // what the borrower's disk would hold after a power cut
    for round in 0..12u64 {
        for i in 0..14 {
            let (at, d) = (((round * 7 + i * 13) % (SIZE / CHUNK)) * CHUNK, noise(round * 100 + i + 1, CHUNK));
            r.c.write(at, &d).await.unwrap();
            model[at as usize..][..CHUNK as usize].copy_from_slice(&d);
        }
        if round % 3 == 0 {
            r.c.flush().await.unwrap();
            safe = b.home();
            assert!(safe == model, "after a flush the disk holds everything");
        } else {
            tokio::time::sleep(Duration::from_millis(60)).await; // some of it arrives, none of it is safe
            // the power goes: whatever came since is gone, and the program starts again with the same run
            *b.homes.lock().unwrap() = Arc::new(vec![]);
            tokio::time::sleep(Duration::from_millis(20)).await;
            // (blocks made safe on their own, to make room, may be newer than our note of `safe`: so only
            // undo what the lender still holds, which is what a real cut could undo)
            let now = b.home();
            let held = r.c.loose();
            let mut after = now.clone();
            for n in held { let a = (n * CHUNK) as usize; after[a..a + CHUNK as usize].copy_from_slice(&safe[a..a + CHUNK as usize]); }
            std::fs::write(b.dir.join("home"), &after).unwrap();
            *b.homes.lock().unwrap() = Arc::new(vec![Home::open(&b.dir.join("home"), false, [1; 16]).unwrap()]);
        }
        assert!(all(&r).await == model, "the machine must not notice (round {round})");
    }
    r.c.flush().await.unwrap();
    assert!(b.home() == model);
    end(r).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_flush_needs_no_answer_and_an_offline_end_keeps_the_copy() {
    let b = Both::new("offline").await;
    let r = b.start([1; 16], None, 7, LONG);
    r.c.write(0, &noise(1, SIZE)).await.unwrap();
    r.c.flush().await.unwrap();
    // the borrower goes away for good
    *b.homes.lock().unwrap() = Arc::new(vec![]);
    let t = std::time::Instant::now();
    r.c.flush().await.unwrap();
    assert!(t.elapsed() < Duration::from_millis(50), "nothing new: no need to ask");
    end(r).await;
    let r = b.start([2; 16], Some([1; 16]), 7, LONG);
    assert_eq!(r.c.kept.load(std::sync::atomic::Ordering::Relaxed), SIZE);
    // but with something new, an offline end must not pretend
    r.c.write(0, &noise(2, CHUNK)).await.unwrap();
    *b.homes.lock().unwrap() = Arc::new(vec![]);
    assert!(!r.c.finish(Duration::from_millis(500), || Duration::from_millis(500)).await);
    assert!(!b.dir.join("index").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_writers_flush_at_once_with_a_tiny_copy() {
    let b = Both::new("many").await;
    let r = b.start([1; 16], None, 7, 4);
    let r = Arc::new(r);
    let mut jobs = vec![];
    for w in 0..8u64 { let r = r.clone(); jobs.push(tokio::spawn(async move {
        let part = SIZE / 8;
        let mut mine = vec![0u8; part as usize];
        for i in 0..60u64 {
            let len = 512 * (1 + (i * 37 + w * 11) % 300);
            let at = 512 * ((i * 7919 + w * 131) % ((part - len) / 512));
            let d = noise(w * 1000 + i + 1, len);
            r.c.write(w * part + at, &d).await.unwrap();
            mine[at as usize..][..len as usize].copy_from_slice(&d);
            if i % 5 == w % 5 { r.c.flush().await.unwrap(); }
            if i % 4 == 0 { assert!(r.c.read(w * part, part as usize).await.unwrap() == mine, "writer {w} step {i}"); }
        }
        mine
    })); }
    let mut model = vec![];
    for j in jobs { model.extend(tokio::time::timeout(Duration::from_secs(50), j).await.expect("it got stuck").unwrap()); }
    r.c.flush().await.unwrap();
    assert!(b.home() == model);
}

#[test]
fn a_short_run_does_not_spoil_the_list() {
    let old = vec![(0, 100), (500, 20)];
    assert_eq!(disk::merge(old.clone(), vec![(0, 90)]), vec![(0, 90)]);
    assert_eq!(disk::merge(old.clone(), vec![(98, 4), (700, 1)]), vec![(0, 100), (500, 20), (100, 2), (700, 1)]);
    assert_eq!(disk::merge(vec![], vec![(3, 1)]), vec![(3, 1)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_is_over_changes_nothing_any_more() {
    let b = Both::new("over").await;
    let a = b.start([1; 16], None, 7, LONG);
    a.c.write(0, &noise(1, SIZE)).await.unwrap();
    a.c.flush().await.unwrap();
    let old = b.homes.lock().unwrap().clone();
    // the borrower gives the disk to another run while changes of this one are still on their way
    old[0].close();
    a.c.write(0, &noise(3, CHUNK)).await.unwrap();
    assert!(!a.c.finish(Duration::from_secs(2), || Duration::from_secs(2)).await, "it cannot have arrived");
    assert!(b.home() == noise(1, SIZE), "a change of the old run came through");
    // and the working copy, which the next run may be using by now, is not touched either
    let before = std::fs::read(b.dir.join("blocks")).unwrap();
    assert!(a.c.write(0, &noise(4, CHUNK)).await.is_err());
    assert!(std::fs::read(b.dir.join("blocks")).unwrap() == before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_ends_while_another_program_keeps_writing() {
    let b = Both::new("busy").await;
    *b.homes.lock().unwrap() = Arc::new(vec![Home::open(&b.dir.join("home"), false, [1; 16]).unwrap()]);
    let up = Arc::new(Meter::default());
    up.set_rate(1_000_000); // the writer below is far faster than this
    let c = Cache::new(0, link::Disk { size: SIZE, read_only: false }, &b.dir.join("blocks"), LONG << 20, b.live.clone(), up, Default::default(), [1; 16], None).unwrap();
    let (c2, go) = (c.clone(), Arc::new(std::sync::atomic::AtomicBool::new(true)));
    let go2 = go.clone();
    let writer = tokio::spawn(async move { let mut i = 0; while go2.load(std::sync::atomic::Ordering::Relaxed) { c2.write((10 + i % 300) * CHUNK, &noise(i, CHUNK)).await.unwrap(); i += 1; tokio::time::sleep(Duration::from_millis(4)).await; } });
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.write(0, &noise(99, CHUNK)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(25), c.flush()).await.expect("the flush waited for the other program").unwrap();
    assert!(b.home()[..CHUNK as usize] == noise(99, CHUNK));
    go.store(false, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
}
