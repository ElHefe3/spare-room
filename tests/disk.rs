//! The disk must hold exactly what was written, although the working copy is far smaller than the
//! disk and the connection keeps being cut.
use spare_room::{disk::{self, CHUNK, Cache, Home}, link::{self, Live, Meter}};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}};

struct Rng(u64);
impl Rng { fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 } fn below(&mut self, n: u64) -> u64 { self.next() % n } }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survives_cuts_and_a_small_copy() {
    let dir = std::env::temp_dir().join(format!("spare-room-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    const SIZE: u64 = 40 << 20;
    let seed = std::env::var("SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1u64);
    let img = dir.join("home.img");
    Home::create(&img, SIZE).unwrap();
    let homes = Arc::new(vec![Home::open(&img, false, [1; 16]).unwrap()]);
    let (a, b) = (link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap(), link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap());
    let to = a.addr();
    let h = homes.clone();
    tokio::spawn(async move {
        while let Some(i) = a.accept().await {
            let h = h.clone();
            tokio::spawn(async move {
                let c = i.await.unwrap();
                while let Ok((s, mut r)) = c.accept_bi().await { let h = h.clone(); tokio::spawn(async move { let mut k = [0]; if r.read_exact(&mut k).await.is_ok() { let _ = disk::serve(h, s, r).await; } }); }
            });
        }
    });
    let (live, done, cuts) = (Live::default(), Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (l, d, n) = (live.clone(), done.clone(), cuts.clone());
    let cutter = tokio::spawn(async move {
        loop {
            let c = b.connect(to.clone(), link::ALPN).await.unwrap();
            l.set(Some(c.clone()));
            for _ in 0..15 { tokio::time::sleep(std::time::Duration::from_millis(50)).await; if d.load(Relaxed) { return; } }
            c.close(0u32.into(), b"cut"); l.set(None); n.fetch_add(1, Relaxed);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    // room for 4 MB of a 40 MB disk
    let cache = Cache::new(0, homes[0].info.clone(), &dir.join("copy"), 4 << 20, live, Arc::new(Meter::default()), Arc::new(Meter::default()), [1; 16], None).unwrap();
    let mut model = vec![0u8; SIZE as usize];
    let mut r = Rng(0x9E3779B97F4A7C15 ^ seed << 7);
    let t = std::time::Instant::now();
    let mut ops = 0;
    while t.elapsed().as_secs() < 12 {
        // several at once, on separate parts, as a real system does
        let mut jobs = vec![];
        let part = SIZE / 8;
        for p in 0..8 {
            let most = if r.below(4) == 0 { 600 } else { 16 };
            let len = 512 * (1 + r.below(most));
            let off = p * part + 512 * r.below((part - len) / 512);
            let c = cache.clone();
            if r.below(2) == 0 {
                let mut d = vec![0u8; len as usize];
                match r.below(3) { 0 => {} 1 => d.fill(r.next() as u8), _ => d.iter_mut().for_each(|b| *b = r.next() as u8) }
                model[off as usize..(off + len) as usize].copy_from_slice(&d);
                jobs.push(tokio::spawn(async move { c.write(off, &d).await.unwrap(); None }));
            } else { jobs.push(tokio::spawn(async move { Some((off, c.read(off, len as usize).await.unwrap())) })); }
        }
        for j in jobs { if let Some((off, d)) = j.await.unwrap() { assert!(d == model[off as usize..off as usize + d.len()], "wrong data at {off}"); } ops += 1; }
        if r.below(60) == 0 { cache.flush().await.unwrap(); assert!(std::fs::read(&img).unwrap() == model, "after a flush the borrower's disk must hold everything"); }
    }
    cache.flush().await.unwrap();
    done.store(true, Relaxed);
    cutter.await.unwrap();
    assert!(std::fs::read(&img).unwrap() == model);
    // the owner's side: small, and unreadable
    let copy = std::fs::read(dir.join("copy")).unwrap();
    assert!(copy.len() as u64 <= (4 << 20) + CHUNK);
    assert!(!copy.windows(64).step_by(16).any(|w| w.iter().all(|b| *b == w[0])), "the copy must look like noise");
    println!("{ops} operations, {} cuts, all bytes right", cuts.load(Relaxed));
    drop(cache);
    let _ = std::fs::remove_dir_all(&dir);
}
