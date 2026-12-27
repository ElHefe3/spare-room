//! One virtual machine: QEMU inside the sandbox, with its disk and network cable in our hands.
use crate::{disk::{Cache, Keep, nbd}, gateway::read_frame, grant::Rules, link::{Boot, Live, Meter, kind, unhex}, sandbox::{Boxed, Limits, Usage, forget}};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::{BufRead, BufReader, Read, Write}, path::{Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering::Relaxed}}, time::Duration};
use tokio::sync::mpsc;
use uds_windows::{UnixListener, UnixStream};

const PROFILE: &str = "SpareRoom.Machine";

/// Memory the engine needs beside the machine's own, in MB. Measured: about 100 without the
/// graphics card and 1100 with it (the card's driver).
pub fn extra_mb(gpu: bool) -> u32 { if gpu { 1200 } else { 200 } }

pub struct Machine {
    boxed: Boxed, qmp: Mutex<File>, dir: PathBuf, pub disks: Vec<Arc<Cache>>,
    /// The machine asked for a restart (QEMU ends; the caller starts it again).
    pub restart: Arc<AtomicBool>,
    pub cores: u32, pub ram_mb: u32, pub gpu: bool,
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
                std::thread::spawn(move || { if let Err(e) = nbd(s, c, h) { eprintln!("disk connection ended: {e:#}"); } });
            }
        });
        let l = listen(&dir.join("net.sock"))?;
        std::thread::spawn(move || { if let Ok((s, _)) = l.accept() { cable(s, live, up, down, rt); } });

        let s = |s: &str| s.to_string();
        let mut a: Vec<String> = ["-L"].map(s).to_vec();
        a.push(engine.join("share").to_string_lossy().into());
        for x in ["-nodefaults", "-no-user-config", "-no-reboot", "-accel", "whpx", "-machine", "q35,usb=off,vmport=off", "-cpu", "host",
            "-vnc", "unix:screen.sock", "-qmp", "stdio",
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
        let (r2, out) = (restart.clone(), pipes.stdout);
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if l.contains("\"SHUTDOWN\"") && l.contains("guest-reset") { r2.store(true, Relaxed); }
                else if l.contains("\"error\"") { eprintln!("machine: {l}"); }
            }
        });
        let m = Self { boxed, qmp: Mutex::new(pipes.stdin), dir, disks: caches, restart, cores: rules.cores, ram_mb: rules.ram_mb, gpu: rules.gpu };
        m.tell("{\"execute\":\"qmp_capabilities\"}");
        m.disks[0].ahead(boot.ahead.clone());
        Ok(m)
    }
    /// After the machine is off: sends the last changes and closes the copy. False: some did not arrive.
    pub async fn finish(&self, wait: Duration) -> bool { let mut ok = true; for d in &self.disks { ok &= d.finish(wait).await; } ok }
    fn tell(&self, s: &str) { let _ = self.qmp.lock().unwrap().write_all(format!("{s}\n").as_bytes()); }
    pub fn pause(&self) { self.tell("{\"execute\":\"stop\"}"); }
    pub fn resume(&self) { self.tell("{\"execute\":\"cont\"}"); }
    /// Presses the power button; the system inside shuts itself down.
    pub fn power_button(&self) { self.tell("{\"execute\":\"system_powerdown\"}"); }
    /// Ends it now, whatever it is doing.
    pub fn kill(&self) { self.boxed.kill(); }
    pub fn exited(&self) -> Option<u32> { self.boxed.exited() }
    pub fn usage(&self) -> Usage { self.boxed.usage() }
    pub fn set_cpu(&self, p: u32) { if let Err(e) = self.boxed.set_cpu(p) { eprintln!("{e:#}"); } }
    pub fn graphics_last(&self) -> bool { self.boxed.graphics_last() }
    pub fn pid(&self) -> u32 { self.boxed.pid }
    pub fn log(&self) -> String { std::fs::read_to_string(self.dir.with_extension("log")).unwrap_or_default() }

    /// Connects one viewer to the machine's screen.
    pub fn screen(&self, mut send: iroh::endpoint::SendStream, mut recv: iroh::endpoint::RecvStream, up: Arc<Meter>, down: Arc<Meter>) -> Result<()> {
        let s = UnixStream::connect(self.dir.join("screen.sock"))?;
        let (mut r, mut w) = (s.try_clone()?, s.try_clone()?);
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        std::thread::spawn(move || { let mut b = vec![0; 64 << 10]; while let Ok(n) = r.read(&mut b) { if n == 0 || tx.blocking_send(b[..n].to_vec()).is_err() { break; } } });
        tokio::spawn(async move { while let Some(b) = rx.recv().await { up.pass(b.len()).await; if send.write_all(&b).await.is_err() { break; } } let _ = send.finish(); });
        tokio::spawn(async move {
            let mut b = vec![0; 16 << 10];
            while let Ok(Some(n)) = recv.read(&mut b).await { down.pass(n).await; if w.write_all(&b[..n]).is_err() { break; } }
            let _ = s.shutdown(std::net::Shutdown::Both);
        });
        Ok(())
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
            let Ok((mut send, mut recv)) = crate::link::open(&c, kind::NET).await else { tokio::time::sleep(Duration::from_millis(300)).await; continue };
            let (btx, down) = (btx.clone(), down.clone());
            let mut back = tokio::spawn(async move {
                while let Ok(f) = read_frame(&mut recv).await { down.pass(f.len()).await; let _ = btx.try_send(f); } // full? drop, as any network does
            });
            loop { tokio::select! {
                _ = &mut back => break,
                f = rx.recv() => {
                    let Some(f) = f else { back.abort(); return };
                    up.pass(f.len()).await;
                    if send.write_all(&[&(f.len() as u32).to_be_bytes()[..], &f].concat()).await.is_err() { back.abort(); break; }
                }
            } }
        }
    });
}

/// Removes what Windows remembers about the sandbox.
pub fn uninstall() { forget(PROFILE); }
