//! Not a check, a measurement: `cargo test --test speed -- --nocapture`
use spare_room::{disk::{self, CHUNK, Cache, Home}, link::{self, Live}};
use std::{sync::Arc, time::Instant};
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn speed() {
    let dir = std::env::temp_dir().join(format!("spare-room-speed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("home.img");
    let mut x = 1u64;
    std::fs::write(&img, (0..64 << 20).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect::<Vec<u8>>()).unwrap();
    let homes = Arc::new(vec![Home::open(&img, false, [1; 16]).unwrap()]);
    let (a, b) = (link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap(), link::endpoint(iroh::SecretKey::generate(), false, 0, None).await.unwrap());
    let to = a.addr();
    let h = homes.clone();
    tokio::spawn(async move { let c = a.accept().await.unwrap().await.unwrap(); while let Ok((s, mut r)) = c.accept_bi().await { let h = h.clone(); tokio::spawn(async move { let mut k = [0]; r.read_exact(&mut k).await.unwrap(); let _ = disk::serve(h, s, r).await; }); } });
    let live = Live::default();
    live.set(Some(b.connect(to, link::ALPN).await.unwrap()));
    let c = Cache::new(0, homes[0].info.clone(), &dir.join("copy"), 128 << 20, live.clone(), Default::default(), Default::default(), [1; 16], None).unwrap();
    let t = Instant::now(); for n in 0..100 { c.read(n * CHUNK, 4096).await.unwrap(); } println!("first read of a block: {:.2} ms", t.elapsed().as_secs_f64() * 10.0);
    let t = Instant::now(); for n in 0..100 { c.read(n * CHUNK, 4096).await.unwrap(); } println!("again, from the copy: {:.2} ms", t.elapsed().as_secs_f64() * 10.0);
    let t = Instant::now(); for n in 0..20 { c.read((20 + n * 2) << 20, 1 << 20).await.unwrap(); } println!("large reads: {:.0} MB/s", 20.0 / t.elapsed().as_secs_f64());
    let d = vec![7u8; 1 << 20];
    let t = Instant::now(); for n in 0..20 { c.write(n << 20, &d).await.unwrap(); } println!("large writes: {:.0} MB/s", 20.0 / t.elapsed().as_secs_f64());
    let t = Instant::now(); c.flush().await.unwrap(); println!("flush after them: {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    let t = Instant::now(); for n in 0..20 { c.write(n * CHUNK, &d[..4096]).await.unwrap(); c.flush().await.unwrap(); } println!("small write and flush: {:.1} ms", t.elapsed().as_secs_f64() * 50.0);
    let _ = std::fs::remove_dir_all(&dir);
}
