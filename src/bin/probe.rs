// probe EXE DIR SECONDS CPU% MEM -- args : run something in the sandbox and show what it did
use spare_room::sandbox::*;
use std::{io::Read, path::Path, time::{Duration, Instant}};
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (exe, dir) = (Path::new(&a[0]), Path::new(&a[1]));
    std::fs::create_dir_all(dir).unwrap();
    let engine = exe.parent().unwrap().parent().unwrap();
    let (b, mut p) = Boxed::spawn("SpareRoom.Probe", exe, &a[6..], dir, &[engine], &[dir], &dir.join("err.log"), &Limits { cpu_percent: a[3].parse().unwrap(), memory_mb: a[4].parse().unwrap() }).unwrap();
    std::thread::spawn(move || { let mut s = [0; 4096]; while let Ok(n) = p.stdout.read(&mut s) { if n == 0 { break } print!("{}", String::from_utf8_lossy(&s[..n])); } });
    let t = Instant::now(); let mut u0 = b.usage();
    while t.elapsed() < Duration::from_secs(a[2].parse().unwrap()) {
        std::thread::sleep(Duration::from_secs(2));
        if let Some(c) = b.exited() { println!("exited {c:#x}"); break }
        let u = b.usage(); println!("[{:.0}s] cpu {:.0}% of one core, mem {} MB", t.elapsed().as_secs_f32(), (u.cpu_100ns - u0.cpu_100ns) as f64 / 2e5, u.memory >> 20); u0 = u;
    }
    b.kill(); drop(p.stdin);
    println!("--- err.log\n{}", std::fs::read_to_string(dir.join("err.log")).unwrap_or_default());
}
