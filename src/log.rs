//! What happened, in a file beside the settings: `log.txt`, and `log.old.txt` when it grew too long. Never
//! an invite, a key, or what goes through the machine. The lender may choose to show theirs to the borrower.
use std::{collections::VecDeque, fs::File, io::Write, path::{Path, PathBuf}, sync::{Mutex, OnceLock}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

const MOST: u64 = 5 << 20;
struct Log { path: PathBuf, file: Option<File>, size: u64, last: (String, u32, Instant), /** the newest lines, for the other side */ ring: VecDeque<String>, home: String }
static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

#[macro_export]
macro_rules! note { ($($t:tt)*) => { $crate::log::line(&format!($($t)*)) } }

pub fn open(dir: &Path) {
    let path = dir.join("log.txt");
    let file = File::options().create(true).append(true).open(&path).ok();
    let size = file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
    let _ = LOG.set(Mutex::new(Log { path, file, size, last: (String::new(), 0, Instant::now()), ring: VecDeque::new(), home: std::env::var("USERPROFILE").unwrap_or_default() }));
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| { line(&format!("CRASH: {p}")); old(p); }));
}
/// The date and time in UTC: the two PCs may be in different time zones.
fn now() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (s, days) = (t.as_secs() % 86400, (t.as_secs() / 86400) as i64 + 719_468);
    let (era, doe) = (days / 146_097, days % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{}-{m:02}-{d:02} {:02}:{:02}:{:02}.{}Z", yoe + era * 400 + (m <= 2) as i64, s / 3600, s / 60 % 60, s % 60, t.subsec_millis() / 100)
}
impl Log {
    fn put(&mut self, s: &str, ours: bool) {
        let l = format!("{} {s}", now());
        if self.size > MOST { self.file = None; let _ = std::fs::rename(&self.path, self.path.with_file_name("log.old.txt")); self.file = File::create(&self.path).ok(); self.size = 0; }
        if let Some(f) = &mut self.file { let _ = f.write_all(format!("{l}\r\n").as_bytes()); self.size += l.len() as u64 + 2; }
        if ours { if self.ring.len() >= 2000 { self.ring.pop_front(); } self.ring.push_back(l); }
    }
}
/// One line, without line breaks or this user's name in a path. The same line again within 10 seconds is only counted.
pub fn line(s: &str) {
    if cfg!(debug_assertions) { eprintln!("{s}"); }
    let Some(l) = LOG.get() else { return };
    let Ok(mut l) = l.lock() else { return };
    let mut s = clean(s, 900);
    if l.home.len() > 3 { s = s.replace(&l.home, "~"); }
    if s == l.last.0 && l.last.2.elapsed() < Duration::from_secs(10) { l.last.1 += 1; return; }
    if l.last.1 > 0 { let again = format!("({} more times: {})", l.last.1, clean(&l.last.0, 80)); l.put(&again, true); }
    l.put(&s, true);
    l.last = (s, 0, Instant::now());
}
fn clean(s: &str, most: usize) -> String { s.trim().chars().take(most).map(|c| if c.is_control() { ' ' } else { c }).collect() }
/// The lines that were not passed on yet, at most 60.
pub fn take() -> Vec<String> { LOG.get().and_then(|l| l.lock().ok()).map_or(vec![], |mut l| { let n = l.ring.len().min(60); l.ring.drain(..n).collect() }) }
/// Forgets what was not passed on yet.
pub fn fresh() { if let Some(Ok(mut l)) = LOG.get().map(|l| l.lock()) { l.ring.clear(); } }
/// Lines from the other side. They are only text from someone else's PC, so they are marked, and cut short.
pub fn other(lines: &[String]) { if let Some(Ok(mut l)) = LOG.get().map(|l| l.lock()) { for s in lines.iter().take(60) { let s = format!("lender | {}", clean(s, 950)); l.put(&s, false); } } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lines_are_dated_counted_and_marked() {
        let dir = std::env::temp_dir().join(format!("spare-room-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        open(&dir);
        for _ in 0..4 { crate::note!("the same\nline"); }
        crate::note!("another");
        other(&["2026-01-01 from there\r\nfake line".into()]);
        let t = std::fs::read_to_string(dir.join("log.txt")).unwrap();
        let l: Vec<_> = t.lines().collect();
        assert!(l.len() == 4 && l[0].ends_with("Z the same line") && l[1].contains("(3 more times: the same line)") && l[3].contains("Z lender | 2026-01-01 from there  fake line"), "{t}");
        assert!(l[0].starts_with("20") && l[0].len() > 25);
        assert!(take().len() == 3 && take().is_empty(), "what came from the other side is not sent back");
        let _ = std::fs::remove_dir_all(dir);
    }
}
