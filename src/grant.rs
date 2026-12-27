//! What the lender allows, and what it costs. Only the lender's PC reads or changes this file;
//! the borrower can ask for things, never set them.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Rules {
    /// The main switch.
    pub open: bool,
    pub cores: u32,
    /// Share of the whole processor.
    pub cpu_percent: u32,
    pub ram_mb: u32,
    /// Most space the encrypted working copy may take on this PC.
    pub storage_gb: u32,
    /// Leave the encrypted copy on this PC between starts. The borrower has the key.
    pub keep_copy: bool,
    /// How long a paused machine may stay in this PC's memory, in minutes. The borrower can pause it,
    /// and it pauses by itself when the connection is gone.
    pub hold_minutes: u32,
    /// Speed limit in each direction, megabits per second. 0 = no limit.
    pub net_mbps: u32,
    /// Lend the graphics card. Its work always waits for the owner's own programs.
    pub gpu: bool,
    /// Kept to by pausing the machine for moments, so it is approximate. 100 = no limit.
    pub gpu_percent: u32,
    /// Allowed hours as minutes after midnight; may run past midnight. None = any time.
    pub hours: Option<(u16, u16)>,
    /// Pause while the owner is using the PC.
    pub away_only: bool,
    pub credits: Credits,
    pub prices: Prices,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Credits { pub on: bool, pub left: f64, pub refill: f64, pub every: Every, pub next: u64 }
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Every { Never, Day, Week, Month }
/// Credits per unit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Prices { pub core_hour: f64, pub ram_gb_hour: f64, pub net_gb: f64, pub gpu_hour: f64 }

impl Default for Rules {
    fn default() -> Self {
        Self { open: false, cores: 2, cpu_percent: 25, ram_mb: 2048, storage_gb: 5, keep_copy: false, hold_minutes: 30, net_mbps: 50, gpu: false, gpu_percent: 50, hours: None, away_only: false, credits: Default::default(), prices: Default::default() }
    }
}
impl Default for Credits { fn default() -> Self { Self { on: true, left: 100.0, refill: 100.0, every: Every::Week, next: 0 } } }
impl Default for Prices { fn default() -> Self { Self { core_hour: 1.0, ram_gb_hour: 0.25, net_gb: 0.5, gpu_hour: 5.0 } } }

/// What this PC has.
#[derive(Serialize, Clone, Copy, Debug, Default)]
pub struct Pc { pub cores: u32, pub ram_mb: u32 }

impl Rules {
    /// Keeps every value within what the PC can give without hurting its owner.
    pub fn fit(&mut self, pc: Pc) {
        self.cores = self.cores.clamp(1, pc.cores.saturating_sub(1).max(1));
        self.cpu_percent = self.cpu_percent.clamp(5, 90);
        self.ram_mb = self.ram_mb.clamp(512, (pc.ram_mb / 4 * 3).max(512));
        self.gpu_percent = self.gpu_percent.clamp(10, 100);
        self.storage_gb = self.storage_gb.clamp(1, 2000);
        self.hold_minutes = self.hold_minutes.clamp(5, 7 * 24 * 60);
        let ok = |v: f64, most: f64| if v.is_finite() { v.clamp(0.0, most) } else { 0.0 };
        (self.credits.left, self.credits.refill) = (ok(self.credits.left, 1e6), ok(self.credits.refill, 1e6));
        let p = &mut self.prices;
        for v in [&mut p.core_hour, &mut p.ram_gb_hour, &mut p.net_gb, &mut p.gpu_hour] { *v = ok(*v, 1e4); }
        if let Some((a, b)) = &mut self.hours { *a %= 1440; *b %= 1440; }
    }
    pub fn in_hours(&self, minute: u16) -> bool {
        match self.hours { None => true, Some((a, b)) if a == b => true, Some((a, b)) if a < b => (a..b).contains(&minute), Some((a, b)) => minute >= a || minute < b }
    }
}
impl Credits {
    /// Tops the balance up when its time has come. Unused credits do not pile up.
    pub fn refill(&mut self, now: u64) -> bool {
        let step = match self.every { Every::Never => return false, Every::Day => 86400, Every::Week => 7 * 86400, Every::Month => 30 * 86400 };
        if self.next == 0 { self.next = now + step; return true; }
        if now < self.next { return false; }
        while self.next <= now { self.next += step; }
        self.left = self.left.max(self.refill);
        true
    }
}

/// Amounts used during one step of time.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spent { pub core_s: f64, pub ram_gb_s: f64, pub net_bytes: u64, pub gpu_s: f64 }
impl Prices {
    pub fn cost(&self, s: Spent) -> f64 {
        (s.core_s * self.core_hour + s.ram_gb_s * self.ram_gb_hour + s.gpu_s * self.gpu_hour) / 3600.0 + s.net_bytes as f64 / 1e9 * self.net_gb
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum State { #[default] Off, Starting, Running, Paused, Stopping }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default)]
pub struct Now { pub cpu: f64, pub ram_mb: u32, pub storage_mb: u32, pub unsent_mb: u32, pub up_mbps: f64, pub down_mbps: f64, pub gpu: f64, pub gpu_mb: u32 }

/// Everything the borrower is told. Nothing else about the PC is sent.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Shared {
    pub state: State, pub why: String, pub can_start: bool,
    pub cores: u32, pub cpu_percent: u32, pub ram_mb: u32, pub storage_gb: u32, pub keep_copy: bool,
    /// paused because the borrower asked; and how long a paused machine may stay
    pub held: bool, pub hold_minutes: u32,
    pub net_mbps: u32, pub gpu: bool, pub gpu_percent: u32,
    pub credits: Option<f64>, pub per_hour: f64, pub now: Now,
}

/// "30 minutes", "2 hours", "3 days".
pub fn span(minutes: u32) -> String {
    let (n, w) = if minutes.is_multiple_of(1440) { (minutes / 1440, "day") } else if minutes.is_multiple_of(60) { (minutes / 60, "hour") } else { (minutes, "minute") };
    format!("{n} {w}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hours_may_cross_midnight() {
        let r = Rules { hours: Some((22 * 60, 6 * 60)), ..Default::default() };
        assert!(r.in_hours(23 * 60) && r.in_hours(0) && r.in_hours(359) && !r.in_hours(360) && !r.in_hours(720));
        assert!(Rules::default().in_hours(5));
    }
    #[test]
    fn limits_stay_inside_the_pc() {
        let pc = Pc { cores: 8, ram_mb: 16000 };
        let mut r = Rules { cores: 99, cpu_percent: 100, ram_mb: 999_999, ..Default::default() };
        r.credits.left = f64::NAN;
        r.fit(pc);
        assert_eq!((r.cores, r.cpu_percent, r.ram_mb, r.credits.left), (7, 90, 12000, 0.0));
    }
    #[test]
    fn credits_refill_once_and_do_not_pile_up() {
        let mut c = Credits { on: true, left: 3.0, refill: 100.0, every: Every::Day, next: 1000 };
        assert!(!c.refill(999) && c.left == 3.0);
        assert!(c.refill(1000 + 5 * 86400) && c.left == 100.0 && c.next > 1000 + 5 * 86400);
        assert!(!c.refill(1001 + 5 * 86400));
    }
    #[test]
    fn cost_adds_up() {
        let c = Prices::default().cost(Spent { core_s: 3600.0, ram_gb_s: 4.0 * 3600.0, net_bytes: 2_000_000_000, gpu_s: 0.0 });
        assert!((c - 3.0).abs() < 1e-9, "{c}");
    }
}
