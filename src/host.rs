//! Facts about this PC, read from Windows. They are shown to the owner only.
use crate::note;
use crate::grant::Pc;
use std::mem::{size_of, zeroed};
use windows_sys::Win32::{Foundation::FILETIME, System::{SystemInformation::*, Threading::GetSystemTimes}, UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO}};

fn memory() -> MEMORYSTATUSEX { unsafe { let mut m: MEMORYSTATUSEX = zeroed(); m.dwLength = size_of::<MEMORYSTATUSEX>() as u32; GlobalMemoryStatusEx(&mut m); m } }
pub fn pc() -> Pc { Pc { cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32), ram_mb: (memory().ullTotalPhys >> 20) as u32 } }
pub fn free_ram_mb() -> u32 { (memory().ullAvailPhys >> 20) as u32 }

#[derive(Default)]
pub struct Cpu { last: (u64, u64) }
impl Cpu {
    /// Percent of the whole processor in use since the last call, by everything on this PC.
    pub fn percent(&mut self) -> f64 {
        let n = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
        let (idle, all) = unsafe { let (mut i, mut k, mut u) = (zeroed(), zeroed(), zeroed()); GetSystemTimes(&mut i, &mut k, &mut u); (n(i), n(k) + n(u)) };
        let (di, da) = (idle.wrapping_sub(self.last.0), all.wrapping_sub(self.last.1));
        self.last = (idle, all);
        if da == 0 { 0.0 } else { (100.0 * (1.0 - di as f64 / da as f64)).clamp(0.0, 100.0) }
    }
}
/// Seconds since the owner last touched the keyboard or mouse.
pub fn idle_s() -> u64 {
    unsafe { let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 }; GetLastInputInfo(&mut l); (GetTickCount().wrapping_sub(l.dwTime) / 1000) as u64 }
}
/// Minutes after midnight, local time.
pub fn minute() -> u16 { unsafe { let mut t = zeroed(); GetLocalTime(&mut t); t.wHour * 60 + t.wMinute } }
pub fn unix() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) }

/// Where settings live: `--data FOLDER`, or the user's own application data.
pub fn data_dir(name: &str) -> anyhow::Result<std::path::PathBuf> {
    let a: Vec<String> = std::env::args().collect();
    let d = match a.iter().position(|x| x == "--data").and_then(|i| a.get(i + 1)) { Some(d) => d.into(), None => std::path::PathBuf::from(std::env::var("LOCALAPPDATA")?).join("SpareRoom").join(name) };
    std::fs::create_dir_all(&d)?;
    Ok(std::path::absolute(d)?)
}
/// The engine folder: beside the program, or in a folder above it while developing.
pub fn engine_dir() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.ancestors().skip(1).map(|d| d.join("engine")).find(|d| d.join("bin").exists()).unwrap_or_else(|| exe.with_file_name("engine"))
}
/// Writes a settings file so that a crash or a power cut leaves the old one or the new one, never half of one.
pub fn save(path: &std::path::Path, v: &impl serde::Serialize) {
    let t = path.with_extension("new");
    let go = || -> std::io::Result<()> {
        use std::io::Write;
        let b = serde_json::to_vec_pretty(v).map_err(std::io::Error::other)?;
        if std::fs::read(path).is_ok_and(|old| old == b) { return Ok(()); }
        let mut f = std::fs::File::create(&t)?;
        f.write_all(&b)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&t, path)
    };
    if let Err(e) = go() { note!("saving {}: {e}", path.display()); }
}

/// Reads how much of the graphics card one program uses, from Windows' own counters.
pub struct Gpu { query: isize, busy: isize, memory: isize }
unsafe impl Send for Gpu {}
impl Gpu {
    pub fn of(pid: u32) -> Option<Self> {
        use windows_sys::Win32::System::Performance::*;
        let w = |s: String| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        unsafe {
            let (mut query, mut busy, mut memory) = (zeroed(), zeroed(), zeroed());
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 { return None; }
            PdhAddEnglishCounterW(query, w(format!("\\GPU Engine(pid_{pid}_*)\\Utilization Percentage")).as_ptr(), 0, &mut busy);
            PdhAddEnglishCounterW(query, w(format!("\\GPU Process Memory(pid_{pid}_*)\\Dedicated Usage")).as_ptr(), 0, &mut memory);
            PdhCollectQueryData(query);
            Some(Self { query: query as isize, busy: busy as isize, memory: memory as isize })
        }
    }
    fn values(&self, counter: isize) -> Vec<f64> {
        use windows_sys::Win32::System::Performance::*;
        unsafe {
            let (mut size, mut n) = (0, 0);
            PdhGetFormattedCounterArrayW(counter as _, PDH_FMT_DOUBLE, &mut size, &mut n, std::ptr::null_mut());
            if size == 0 { return vec![]; }
            let mut b = vec![0u64; size as usize / 8 + 1];
            let p = b.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(counter as _, PDH_FMT_DOUBLE, &mut size, &mut n, p) != 0 { return vec![]; }
            (0..n as usize).map(|i| (*p.add(i)).FmtValue.Anonymous.doubleValue).collect()
        }
    }
    /// (percent of the busiest part of the card, memory in MB) since the last call.
    pub fn read(&self) -> (f64, u32) {
        unsafe { windows_sys::Win32::System::Performance::PdhCollectQueryData(self.query as _); }
        (self.values(self.busy).into_iter().fold(0.0, f64::max).min(100.0), (self.values(self.memory).iter().sum::<f64>() / 1048576.0) as u32)
    }
}
impl Drop for Gpu { fn drop(&mut self) { unsafe { windows_sys::Win32::System::Performance::PdhCloseQuery(self.query as _); } } }

/// Held while the program runs, so that a second start shows the first one's window instead.
pub struct Only { _lock: std::fs::File, show: std::path::PathBuf }
impl Only {
    /// None: it is running already, and has been asked to show itself.
    pub fn one(dir: &std::path::Path) -> Option<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        let show = dir.join("show");
        match std::fs::File::options().write(true).create(true).truncate(false).share_mode(0).open(dir.join("running")) {
            Ok(l) => { let _ = std::fs::remove_file(&show); Some(Self { _lock: l, show }) }
            Err(_) => { let _ = std::fs::write(&show, ""); None }
        }
    }
    /// Has a second start asked for the window?
    pub fn asked(&self) -> bool { self.show.exists() && std::fs::remove_file(&self.show).is_ok() }
}

/// These programs may start without a console: without this, an error at the start would go unseen.
pub fn complain(e: &anyhow::Error) {
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    note!("{e:#}");
    if std::env::args().any(|a| a == "--quiet") { return; }
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), w(&format!("Spare Room could not start.\n\n{e:#}")).as_ptr(), w("Spare Room").as_ptr(), 0x10); }
}

/// Windows normally wakes a waiting program only every 15.6 ms, too coarse for sending data evenly.
/// Asked for only while a machine is on, because it costs a little power.
pub fn fine_timers(on: bool) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    static ON: AtomicBool = AtomicBool::new(false);
    #[link(name = "winmm")]
    unsafe extern "system" { fn timeBeginPeriod(ms: u32) -> u32; fn timeEndPeriod(ms: u32) -> u32; }
    if ON.swap(on, Relaxed) == on { return; }
    unsafe {
        if on {
            timeBeginPeriod(1);
            // Windows 11 ignores the request of a program without a visible window unless told not to
            use windows_sys::Win32::System::Threading::*;
            let s = PROCESS_POWER_THROTTLING_STATE { Version: 1, ControlMask: 4 /* IGNORE_TIMER_RESOLUTION */, StateMask: 0 };
            SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &s as *const _ as _, size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32);
        } else { timeEndPeriod(1); }
    }
}
/// Shows a file in its folder.
pub fn show_file(p: &std::path::Path) { let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", p.display())).spawn(); }
/// This PC's address in its own network, for setting up the router.
pub fn lan_address() -> Option<std::net::Ipv4Addr> {
    // no packet is sent: this only asks Windows which way it would go
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() { std::net::IpAddr::V4(a) => Some(a), _ => None }
}
