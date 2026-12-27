//! The connection between the two PCs: encrypted, mutually authenticated by public key (iroh/QUIC).
//! The lender always connects outward, so nothing has to be opened on their router.
use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey, TransportAddr, endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets}};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{path::Path, sync::{Arc, Mutex}, time::{Duration, Instant}};
use tokio::sync::watch;

pub const ALPN: &[u8] = b"spare-room/2";
/// First byte of every stream: what it carries.
pub mod kind { pub const CONTROL: u8 = b'C'; pub const DISK: u8 = b'D'; pub const NET: u8 = b'N'; pub const SCREEN: u8 = b'V'; }

/// Reads this PC's key, making one the first time.
pub fn key(path: &Path) -> Result<SecretKey> {
    if let Ok(b) = std::fs::read(path) {
        return Ok(SecretKey::from_bytes(&b.try_into().map_err(|_| anyhow::anyhow!("{} is damaged", path.display()))?));
    }
    let k = SecretKey::generate();
    std::fs::write(path, k.to_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(k)
}

/// `internet`: also use iroh's public relays to find a path between two homes. Off, only direct
/// addresses are used (same network, or a VPN) and nothing is told to anyone else.
/// `port`: fixed on the borrower's PC, so that the lender finds it again after a restart; 0 = any.
/// `relay`: the borrower's own relay instead of the public ones. The lender needs no setting for it:
/// the invite says where to go.
pub async fn endpoint(key: SecretKey, internet: bool, port: u16, relay: Option<RelayUrl>) -> Result<Endpoint> {
    let b = if let Some(r) = relay.filter(|_| internet) { Endpoint::builder(presets::N0).relay_mode(RelayMode::custom([r])) } else if internet { Endpoint::builder(presets::N0) } else { Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled) };
    let b = b.bind_addr((std::net::Ipv4Addr::UNSPECIFIED, port)).map_err(|e| anyhow::anyhow!("network: {e}"))?;
    // development builds only: pretend that no direct path exists
    let b = if cfg!(debug_assertions) && std::env::var_os("SPARE_ROOM_RELAY").is_some() { b.clear_ip_transports() } else { b };
    b.transport_config(transport()).secret_key(key).alpns(vec![ALPN.to_vec()]).bind().await.map_err(|e| anyhow::anyhow!("network: {e}"))
}

/// Settings for a long line between two homes, where one round trip can take 200 ms.
fn transport() -> QuicTransportConfig {
    // Start with a burst of 256 KB: the usual 12 KB makes the first 64 KB block take four round trips.
    let mut speed = noq_proto::congestion::CubicConfig::default();
    speed.initial_window(256 << 10);
    QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(speed))
        .max_concurrent_bidi_streams(1024u32.into()) // each block asked for is a stream
        .stream_receive_window((4u32 << 20).into())
        .receive_window((32u32 << 20).into()) // or the other side could fill this PC's memory
        // notice a dead path in seconds, not in half a minute
        .default_path_keep_alive_interval(Duration::from_secs(2))
        .default_path_max_idle_timeout(Duration::from_secs(8))
        .max_idle_timeout(Some(Duration::from_secs(15).try_into().expect("a short time")))
        .build()
}
/// Checks the address of an own relay. Empty means none.
pub fn relay(s: &str) -> Result<Option<RelayUrl>> {
    let s = s.trim();
    if s.is_empty() { return Ok(None); }
    let s = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    let u: RelayUrl = s.parse().map_err(|_| anyhow::anyhow!("{s} is not an address"))?;
    if !public_name(&u) && !cfg!(debug_assertions) { bail!("A relay needs a public name, and its address starts with https://"); }
    Ok(Some(u))
}
fn public_name(u: &RelayUrl) -> bool {
    let name = u.domain().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
    u.scheme() == "https" && name.contains('.') && !["localhost", "local", "internal", "lan", "home", "arpa"].contains(&name.rsplit('.').next().unwrap_or(""))
}
/// What is left of an address that the other side sent: this PC will knock at all of it, again and
/// again, so it must not be a list of strangers or of things in this house.
pub fn tidy(to: EndpointAddr) -> EndpointAddr {
    let relay = to.relay_urls().find(|u| public_name(u) || cfg!(debug_assertions)).cloned().map(TransportAddr::Relay);
    let ips = to.ip_addrs().filter(|a| a.port() != 0 && !(a.ip().is_loopback() || a.ip().is_unspecified() || a.ip().is_multicast())).take(16).copied().map(TransportAddr::Ip);
    EndpointAddr::from_parts(to.id, relay.into_iter().chain(ips).collect::<Vec<_>>())
}
/// Whether this relay lets this PC in. Tried apart from the connection in use, and told to nobody.
pub async fn relay_answers(key: SecretKey, relay: RelayUrl) -> bool {
    let Ok(e) = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom([relay])).clear_ip_transports().secret_key(key).bind().await else { return false };
    let ok = tokio::time::timeout(Duration::from_secs(10), e.online()).await.is_ok();
    e.close().await;
    ok
}
/// How the two PCs are connected right now: (direct?, round trip in ms, the relay's name).
pub fn path(c: &Connection) -> Option<(bool, u32, String)> {
    let paths = c.paths();
    let p = paths.iter().find(|p| p.is_selected())?;
    let name = match p.remote_addr() { iroh::TransportAddr::Relay(u) => u.host_str().unwrap_or("").trim_end_matches('.').to_string(), _ => String::new() };
    Some((p.is_ip(), p.rtt().as_millis() as u32, name))
}

/// What the borrower sends the lender, once, over any trusted channel.
#[derive(Serialize, Deserialize, Clone)]
pub struct Invite { pub to: EndpointAddr, pub secret: String, pub from: String }
const HEAD: &str = "SPAREROOM-";
impl Invite {
    pub fn code(&self) -> String { format!("{HEAD}{}", data_encoding::BASE64URL_NOPAD.encode(&serde_json::to_vec(self).unwrap())) }
    pub fn read(code: &str) -> Result<Self> {
        let code: String = code.split_whitespace().collect();
        let Some(b) = code.strip_prefix(HEAD) else { bail!("That is not a Spare Room invite. It should start with {HEAD}") };
        let b = data_encoding::BASE64URL_NOPAD.decode(b.as_bytes()).context("The invite is incomplete. Copy all of it")?;
        let i: Self = serde_json::from_slice(&b).context("The invite is damaged")?;
        let to = tidy(i.to);
        if to.is_empty() { bail!("The invite holds no address that this PC can use"); }
        Ok(Self { to, ..i })
    }
}

/// Six digits both sides show, so that two people can check they reached each other.
pub fn check_number(a: &[u8; 32], b: &[u8; 32], secret: &str) -> String {
    use sha2::{Digest, Sha256};
    let (a, b) = if a < b { (a, b) } else { (b, a) };
    let h = Sha256::new().chain_update(b"spare-room check").chain_update(a).chain_update(b).chain_update(secret).finalize();
    let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

/// `first`: streams with a higher number are sent first. It has to be set before the first byte, for what
/// already waits to be sent keeps its place.
pub async fn open(c: &Connection, kind: u8, first: i32) -> Result<(SendStream, RecvStream)> {
    let (mut s, r) = c.open_bi().await?;
    let _ = s.set_priority(first);
    s.write_all(&[kind]).await?;
    Ok((s, r))
}

/// One JSON message with its length in front.
pub async fn send<T: Serialize>(s: &mut SendStream, v: &T) -> Result<()> {
    let b = serde_json::to_vec(v)?;
    s.write_all(&(b.len() as u32).to_be_bytes()).await?;
    s.write_all(&b).await?;
    Ok(())
}
pub async fn recv<T: DeserializeOwned>(r: &mut RecvStream) -> Result<T> {
    let mut n = [0; 4];
    r.read_exact(&mut n).await?;
    let n = u32::from_be_bytes(n) as usize;
    if n > 1 << 20 { bail!("message too large"); }
    let mut b = vec![0; n];
    r.read_exact(&mut b).await?;
    Ok(serde_json::from_slice(&b)?)
}

/// Lender -> borrower.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t")]
pub enum Tell {
    Hello { secret: Option<String>, name: String },
    Status(crate::grant::Shared),
    /// Lines of the lender's log, if the lender allows it.
    Log { lines: Vec<String> },
    /// The answer to `Ask::Start`: until it comes, the borrower does not know which run its disk belongs to.
    Started { session: String, why: Option<String> },
    /// The blocks this start needed: worth sending at once the next time.
    Needed { blocks: crate::disk::Ranges },
}
/// Borrower -> lender. These are requests; the lender's own rules decide.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t")]
pub enum Ask {
    /// `to`: where the borrower can be found now; the lender remembers it for the next time. Sent again
    /// when that changes.
    Welcome { name: String, to: EndpointAddr },
    No { why: String },
    Start(Boot),
    Stop { now: bool },
    /// Freeze the machine and keep it in the lender's memory, for as long as the lender allows; or go on.
    Hold { on: bool },
}
/// What a machine starts from. The key and the run numbers are only of use to a kept copy.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Boot { pub disks: Vec<Disk>, pub session: String, pub previous: Option<String>, pub key: String, pub ahead: crate::disk::Ranges }
/// Reads bytes written as text.
pub fn unhex<const N: usize>(s: &str) -> Result<[u8; N]> { data_encoding::HEXLOWER.decode(s.as_bytes()).ok().and_then(|b| b.try_into().ok()).context("damaged number") }
pub fn hex(b: &[u8]) -> String { data_encoding::HEXLOWER.encode(b) }

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Disk { pub size: u64, pub read_only: bool }

/// The current connection, for everything that has to survive it dropping and coming back.
#[derive(Clone)]
pub struct Live { tx: Arc<watch::Sender<Option<Connection>>> }
impl Default for Live { fn default() -> Self { Self { tx: Arc::new(watch::channel(None).0) } } }
impl Live {
    pub fn set(&self, c: Option<Connection>) { self.tx.send_replace(c); }
    pub fn now(&self) -> Option<Connection> { self.tx.borrow().clone() }
    /// Waits until there is a connection.
    pub async fn get(&self) -> Connection {
        let mut rx = self.tx.subscribe();
        loop {
            if let Some(c) = rx.borrow_and_update().clone() { if c.close_reason().is_none() { return c; } }
            if rx.changed().await.is_err() { std::future::pending::<()>().await; }
        }
    }
}

/// Speed limit and counter for one direction. 0 bytes per second means no limit. Two queues: what somebody
/// waits for only waits for its like; the rest waits for everything.
pub struct Meter { rate: std::sync::atomic::AtomicU64, pub total: std::sync::atomic::AtomicU64, next: Mutex<[Instant; 2]> }
impl Default for Meter { fn default() -> Self { Self { rate: 0.into(), total: 0.into(), next: Mutex::new([Instant::now(); 2]) } } }
impl Meter {
    pub fn set_rate(&self, bytes_per_s: u64) { self.rate.store(bytes_per_s, std::sync::atomic::Ordering::Relaxed); }
    pub fn count(&self) -> u64 { self.total.load(std::sync::atomic::Ordering::Relaxed) }
    /// Counts `n` bytes and waits as long as the limit requires. `urgent`: somebody waits for this.
    pub async fn pass(&self, n: usize, urgent: bool) {
        let Some(t) = self.charge(n, urgent) else { return };
        // given up while waiting? Then it was not sent, and is not to be paid for either
        struct Back<'a>(&'a Meter, usize, bool);
        impl Drop for Back<'_> { fn drop(&mut self) { self.0.back(self.1, self.2); } }
        let b = Back(self, n, urgent);
        tokio::time::sleep_until(t.into()).await;
        std::mem::forget(b);
    }
    fn back(&self, n: usize, urgent: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        self.total.fetch_sub(n as u64, Relaxed);
        let rate = self.rate.load(Relaxed);
        if rate == 0 { return; }
        let d = Duration::from_secs_f64(n as f64 / rate as f64);
        for (i, t) in self.next.lock().unwrap().iter_mut().enumerate() { if i == 1 || urgent { *t = t.checked_sub(d).unwrap_or(*t); } }
    }
    /// Counts `n` bytes that are too few to hold up; what comes later waits for them instead.
    pub fn small(&self, n: usize) { self.charge(n, true); }
    fn charge(&self, n: usize, urgent: bool) -> Option<Instant> {
        use std::sync::atomic::Ordering::Relaxed;
        self.total.fetch_add(n as u64, Relaxed);
        let rate = self.rate.load(Relaxed);
        if rate == 0 { return None; }
        let now = Instant::now();
        // up to 100 ms of unused time may be caught up, so short bursts stay quick
        let least = now.checked_sub(Duration::from_millis(100)).unwrap_or(now);
        let mut next = self.next.lock().unwrap();
        for (i, t) in next.iter_mut().enumerate() { if i == 1 || urgent { *t = (*t).max(least) + Duration::from_secs_f64(n as f64 / rate as f64); } }
        Some(next[!urgent as usize]).filter(|t| *t > now)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn the_limit_holds_and_what_is_waited_for_goes_first() {
        let m = Meter::default();
        m.set_rate(1_000_000);
        for _ in 0..20 { m.charge(100_000, false); } // two seconds of changes to the disk
        let t = Instant::now();
        m.pass(1000, true).await;
        assert!(t.elapsed() < Duration::from_millis(60), "a frame waited behind the disk");
        assert!(m.charge(0, false).unwrap() - t > Duration::from_millis(1800));
        let before = m.count();
        assert!(tokio::time::timeout(Duration::from_millis(20), m.pass(500_000, false)).await.is_err());
        assert!(m.count() == before && m.charge(0, false).unwrap() - t < Duration::from_millis(2100), "paid for what was not sent");
        for _ in 0..5 { m.pass(100_000, true).await; }
        assert!(t.elapsed() > Duration::from_millis(380), "the limit was not kept: {:?}", t.elapsed());
    }
    #[test]
    fn an_address_from_outside_is_cut_down() {
        let id = SecretKey::generate().public();
        let ip = |s: &str| TransportAddr::Ip(s.parse().unwrap());
        let mut a = vec![ip("127.0.0.1:80"), ip("[::1]:80"), ip("0.0.0.0:1"), ip("8.8.8.8:0"), ip("192.168.1.5:47800")];
        a.extend((0..100).map(|i| ip(&format!("8.8.4.{i}:53"))));
        a.extend(["https://a.example.org", "https://b.example.org"].map(|u| TransportAddr::Relay(u.parse().unwrap())));
        let t = tidy(EndpointAddr::from_parts(id, a));
        assert!(t.id == id && t.relay_urls().count() == 1 && t.ip_addrs().count() == 16 && t.ip_addrs().all(|a| !a.ip().is_loopback() && a.port() != 0));
        for (u, ok) in [("https://relay.example.org", true), ("http://relay.example.org", false), ("https://localhost", false), ("https://192.168.1.1", false), ("https://[::1]", false), ("https://router.lan", false), ("https://nas", false)] { assert_eq!(public_name(&u.parse().unwrap()), ok, "{u}"); }
    }
}
