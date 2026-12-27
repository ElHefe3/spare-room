//! The connection between the two PCs: encrypted, mutually authenticated by public key (iroh/QUIC).
//! The lender always connects outward, so nothing has to be opened on their router.
use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::{Connection, RecvStream, SendStream, presets}};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{path::Path, sync::Arc, time::{Duration, Instant}};
use tokio::sync::{Mutex, watch};

pub const ALPN: &[u8] = b"spare-room/1";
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
pub async fn endpoint(key: SecretKey, internet: bool, port: u16) -> Result<Endpoint> {
    let b = if internet { Endpoint::builder(presets::N0) } else { Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled) };
    let b = b.bind_addr((std::net::Ipv4Addr::UNSPECIFIED, port)).map_err(|e| anyhow::anyhow!("network: {e}"))?;
    // development builds only: pretend that no direct path exists
    let b = if cfg!(debug_assertions) && std::env::var_os("SPARE_ROOM_RELAY").is_some() { b.clear_ip_transports() } else { b };
    b.secret_key(key).alpns(vec![ALPN.to_vec()]).bind().await.map_err(|e| anyhow::anyhow!("network: {e}"))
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
        serde_json::from_slice(&b).context("The invite is damaged")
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

pub async fn open(c: &Connection, kind: u8) -> Result<(SendStream, RecvStream)> {
    let (mut s, r) = c.open_bi().await?;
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
    /// The blocks this start needed: worth sending at once the next time.
    Needed { blocks: crate::disk::Ranges },
}
/// Borrower -> lender. These are requests; the lender's own rules decide.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t")]
pub enum Ask {
    Welcome { name: String },
    No { why: String },
    Start(Boot),
    Stop { now: bool },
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

/// Speed limit and counter for one direction. 0 bytes per second means no limit.
pub struct Meter { rate: std::sync::atomic::AtomicU64, pub total: std::sync::atomic::AtomicU64, next: Mutex<Instant> }
impl Default for Meter { fn default() -> Self { Self { rate: 0.into(), total: 0.into(), next: Mutex::new(Instant::now()) } } }
impl Meter {
    pub fn set_rate(&self, bytes_per_s: u64) { self.rate.store(bytes_per_s, std::sync::atomic::Ordering::Relaxed); }
    pub fn count(&self) -> u64 { self.total.load(std::sync::atomic::Ordering::Relaxed) }
    /// Counts `n` bytes and waits as long as the limit requires.
    pub async fn pass(&self, n: usize) {
        self.total.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        let rate = self.rate.load(std::sync::atomic::Ordering::Relaxed);
        if rate == 0 { return; }
        let mut next = self.next.lock().await;
        let now = Instant::now();
        // up to 100 ms of unused time may be caught up, so short bursts stay quick
        let start = (*next).max(now.checked_sub(Duration::from_millis(100)).unwrap_or(now));
        *next = start + Duration::from_secs_f64(n as f64 / rate as f64);
        let until = *next;
        drop(next);
        if until > now { tokio::time::sleep(until - now).await; }
    }
}
