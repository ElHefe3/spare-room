//! The machine's network, run on the *borrower's* PC. The machine's network card is a cable that
//! ends here: it has no path to the lender's network at all. What it opens to the internet leaves
//! through the borrower's own connection. The borrower's private network is closed to it too.
use anyhow::{Result, bail};
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::tcp,
    wire::{EthernetAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address as Ip4},
};
use std::{collections::{HashMap, VecDeque}, net::{IpAddr, Ipv4Addr, SocketAddr}, sync::Arc, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpStream, UdpSocket}, sync::{Notify, mpsc}, time::Instant};

pub const GATE: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 2];
pub const MTU: usize = 1500;

/// Addresses the machine may not reach: private networks, this PC, VPN ranges, multicast.
pub fn private(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast() || ip.is_unspecified()
        || o[0] == 0 || o[0] >= 240 || (o[0] == 100 && (64..128).contains(&o[1])) || (o[0] == 198 && (18..20).contains(&o[1])) || (o[0] == 192 && o[1] == 0 && o[2] == 0)
}

/// A connection made from this PC into the machine (used for SSH).
pub struct Inward { pub port: u16, pub stream: TcpStream }

#[derive(Default)]
struct Wire { rx: VecDeque<Vec<u8>>, tx: VecDeque<Vec<u8>> }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl RxToken for Rx { fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R { f(&self.0) } }
impl TxToken for Tx<'_> { fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, n: usize, f: F) -> R { let mut b = vec![0; n]; let r = f(&mut b); self.0.push_back(b); r } }
impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx, Tx<'_>)> { let f = self.rx.pop_front()?; Some((Rx(f), Tx(&mut self.tx))) }
    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Tx<'_>> { (self.tx.len() < 512).then_some(Tx(&mut self.tx)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        (c.medium, c.max_transmission_unit) = (Medium::Ethernet, MTU + 14);
        c.checksum.tcp = Checksum::Both;
        c
    }
}

struct Conn {
    out: Option<mpsc::Sender<Vec<u8>>>, // machine -> outside; dropped when the machine is done sending
    inn: mpsc::Receiver<Vec<u8>>,       // outside -> machine
    part: Vec<u8>, ended: bool,
}

fn sum(d: &[u8], start: u32) -> u16 {
    let mut s = d.chunks(2).fold(start, |s, c| s + u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])));
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    !(s as u16)
}
/// An Ethernet frame carrying one UDP packet to the machine.
fn udp(mac: [u8; 6], from: (Ipv4Addr, u16), to: (Ipv4Addr, u16), d: &[u8]) -> Vec<u8> {
    let mut u = [&from.1.to_be_bytes()[..], &to.1.to_be_bytes(), &(8 + d.len() as u16).to_be_bytes(), &[0, 0], d].concat();
    let ph = [&from.0.octets()[..], &to.0.octets(), &[0, 17], &(u.len() as u16).to_be_bytes()].concat();
    let c = match sum(&u, u32::from(!sum(&ph, 0))) { 0 => 0xffff, c => c };
    u[6..8].copy_from_slice(&c.to_be_bytes());
    let mut ip = [&[0x45, 0][..], &(20 + u.len() as u16).to_be_bytes(), &[0, 0, 0x40, 0, 64, 17, 0, 0], &from.0.octets(), &to.0.octets()].concat();
    let c = sum(&ip, 0);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    [&mac[..], &MAC, &[8, 0], &ip, &u].concat()
}
fn dhcp(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 240 || q[0] != 1 || q[236..240] != [99, 130, 83, 99] { return None; }
    let (mut i, mut kind) = (240, 0);
    while i + 1 < q.len() && q[i] != 255 { if q[i] == 0 { i += 1; continue } if q[i] == 53 { kind = *q.get(i + 2)?; } i += 2 + q[i + 1] as usize; }
    let answer = match kind { 1 => 2, 3 => 5, _ => return None };
    let mut a = q[..240].to_vec();
    a[0] = 2;
    a[8..12].fill(0);
    a[16..20].copy_from_slice(&GUEST.octets());
    a[20..24].copy_from_slice(&GATE.octets());
    a[44..236].fill(0);
    for (k, v) in [(53, vec![answer]), (54, GATE.octets().to_vec()), (51, 86400u32.to_be_bytes().to_vec()), (1, vec![255, 255, 255, 0]), (3, GATE.octets().to_vec()), (6, DNS.octets().to_vec()), (26, (MTU as u16).to_be_bytes().to_vec())] {
        a.extend([k, v.len() as u8]);
        a.extend(v);
    }
    a.push(255);
    a.resize(a.len().max(300), 0);
    Some(a)
}

/// This PC's own DNS server, asked on the machine's behalf.
#[cfg(windows)]
fn system_dns() -> Option<IpAddr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{FIXED_INFO_W2KSP1, GetNetworkParams};
    unsafe {
        let mut n = 0;
        GetNetworkParams(std::ptr::null_mut(), &mut n);
        let mut b = vec![0u64; n as usize / 8 + 1];
        let p = b.as_mut_ptr() as *mut FIXED_INFO_W2KSP1;
        if GetNetworkParams(p, &mut n) != 0 { return None; }
        let s: Vec<u8> = (*p).DnsServerList.IpAddress.String.iter().map(|c| *c as u8).take_while(|c| *c != 0).collect();
        String::from_utf8(s).ok()?.parse().ok()
    }
}

/// What the machine finds at http://10.0.2.2/ : its first-start settings.
pub type Pages = Arc<HashMap<String, String>>;

async fn page(pages: Pages, mut rx: mpsc::Receiver<Vec<u8>>, tx: mpsc::Sender<Vec<u8>>) {
    let mut q = vec![];
    while !q.windows(4).any(|w| w == b"\r\n\r\n") && q.len() < 8192 { match rx.recv().await { Some(d) => q.extend(d), None => return } }
    let path = String::from_utf8_lossy(&q).split(' ').nth(1).unwrap_or("").to_string();
    let (code, body) = match pages.get(&path) { Some(b) => ("200 OK", b.as_str()), None => ("404 Not Found", "") };
    let _ = tx.send(format!("HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()).await;
}

async fn carry(s: TcpStream, mut rx: mpsc::Receiver<Vec<u8>>, tx: mpsc::Sender<Vec<u8>>, wake: Arc<Notify>) {
    let _ = s.set_nodelay(true);
    let (mut r, mut w) = s.into_split();
    let up = async { while let Some(d) = rx.recv().await { wake.notify_one(); if w.write_all(&d).await.is_err() { return; } } let _ = w.shutdown().await; };
    let down = async {
        let mut b = vec![0; 32 << 10];
        while let Ok(n) = r.read(&mut b).await { if n == 0 || tx.send(b[..n].to_vec()).await.is_err() { break; } wake.notify_one(); }
        drop(tx);
        wake.notify_one();
    };
    tokio::join!(up, down);
}

/// Runs until the cable is pulled. `from` and `to` carry whole Ethernet frames.
pub async fn run(mut from: mpsc::Receiver<Vec<u8>>, to: mpsc::Sender<Vec<u8>>, mut inward: mpsc::Receiver<Inward>, pages: Pages) -> Result<()> {
    let t0 = Instant::now();
    let now = || smoltcp::time::Instant::from_micros(t0.elapsed().as_micros() as i64);
    let mut dev = Wire::default();
    let mut iface = Interface::new(Config::new(EthernetAddress(MAC).into()), &mut dev, now());
    iface.update_ip_addrs(|a| { let _ = a.push(IpCidr::new(IpAddress::Ipv4(GATE), 24)); });
    iface.routes_mut().add_default_ipv4_route(GATE).map_err(|_| anyhow::anyhow!("route"))?;
    iface.set_any_ip(true);
    let mut sockets = SocketSet::new(vec![]);
    let mut conns: HashMap<SocketHandle, Conn> = HashMap::new();
    let mut syns: HashMap<(u16, Ipv4Addr, u16), SocketHandle> = HashMap::new();
    let wake = Arc::new(Notify::new());
    let mut flows: HashMap<(u16, Ipv4Addr, u16), (mpsc::Sender<Vec<u8>>, Instant)> = HashMap::new();
    let (udp_tx, mut udp_rx) = mpsc::channel::<Vec<u8>>(256);
    // Not always from the same one: after this program was restarted, the machine still knows the ports of before,
    // and takes a new connection from one of those for an old one.
    let mut next_port = 49152 + u16::from_le_bytes(crate::disk::random::<2>()) % 16384;
    let buf = |n| tcp::SocketBuffer::new(vec![0; n]);
    let socket = || { let mut s = tcp::Socket::new(buf(1 << 20), buf(2 << 20)); s.set_nagle_enabled(false); s.set_ack_delay(None); s.set_keep_alive(Some(smoltcp::time::Duration::from_secs(60))); s };
    loop {
        // everything that can move, moves
        iface.poll(now(), &mut dev, &mut sockets);
        let mut gone = vec![];
        for (h, c) in conns.iter_mut() {
            let s = sockets.get_mut::<tcp::Socket>(*h);
            while s.can_recv() {
                let Some(out) = c.out.clone() else { break };
                match out.try_reserve() {
                    Ok(p) => { if let Ok(d) = s.recv(|b| { let n = b.len().min(32 << 10); (n, b[..n].to_vec()) }) { p.send(d); } }
                    Err(mpsc::error::TrySendError::Full(_)) => break,
                    Err(_) => { c.out = None; s.abort(); }
                };
            }
            if !s.may_recv() && !s.can_recv() && !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived | tcp::State::SynSent) { c.out = None; }
            while s.can_send() {
                if c.part.is_empty() {
                    match c.inn.try_recv() { Ok(d) => c.part = d, Err(mpsc::error::TryRecvError::Empty) => break, Err(_) => { if !c.ended { c.ended = true; s.close(); } break } }
                }
                let n = s.send_slice(&c.part).unwrap_or(0);
                if n == 0 { break; }
                c.part.drain(..n);
            }
            if !s.is_open() || (c.ended && matches!(s.state(), tcp::State::TimeWait)) { gone.push(*h); }
        }
        for h in gone { conns.remove(&h); syns.retain(|_, x| *x != h); sockets.remove(h); }
        iface.poll(now(), &mut dev, &mut sockets);
        while let Some(f) = dev.tx.pop_front() { if to.send(f).await.is_err() { return Ok(()); } }
        flows.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(120));

        let delay = iface.poll_delay(now(), &sockets).map_or(Duration::from_secs(1), |d| Duration::from_micros(d.total_micros())).min(Duration::from_secs(1));
        tokio::select! {
            f = from.recv() => {
                let Some(mut f) = f else { return Ok(()) };
                for _ in 0..64 {
                    frame(f, &mut dev, &mut sockets, &mut conns, &mut syns, &mut flows, &udp_tx, &wake, &pages, &socket);
                    match from.try_recv() { Ok(x) => f = x, Err(_) => break }
                }
            }
            Some(f) = udp_rx.recv() => dev.tx.push_back(f),
            Some(i) = inward.recv() => {
                let mut s = socket();
                next_port = if next_port == 65535 { 49152 } else { next_port + 1 };
                if s.connect(iface.context(), IpEndpoint::new(IpAddress::Ipv4(GUEST), i.port), IpEndpoint::new(IpAddress::Ipv4(GATE), next_port)).is_ok() {
                    let (a, b, c, d) = pair();
                    conns.insert(sockets.add(s), Conn { out: Some(a), inn: d, part: vec![], ended: false });
                    tokio::spawn(carry(i.stream, b, c, wake.clone()));
                }
            }
            _ = wake.notified() => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[allow(clippy::type_complexity)]
fn pair() -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>, mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
    let (a, b) = mpsc::channel(8);
    let (c, d) = mpsc::channel(8);
    (a, b, c, d)
}

type Flow = (u16, Ipv4Addr, u16);
#[allow(clippy::too_many_arguments)]
fn frame(f: Vec<u8>, dev: &mut Wire, sockets: &mut SocketSet<'static>, conns: &mut HashMap<SocketHandle, Conn>, syns: &mut HashMap<Flow, SocketHandle>,
    flows: &mut HashMap<Flow, (mpsc::Sender<Vec<u8>>, Instant)>, back: &mpsc::Sender<Vec<u8>>, wake: &Arc<Notify>, pages: &Pages, socket: &dyn Fn() -> tcp::Socket<'static>) {
    if f.len() < 14 || f.len() > MTU + 14 { return; }
    if f[12..14] != [8, 0] { if f[12..14] == [8, 6] { dev.rx.push_back(f); } return; } // only IPv4 and ARP
    let ip = &f[14..];
    if ip.len() < 20 || ip[0] >> 4 != 4 { return; }
    let (hl, total) = (((ip[0] & 15) * 4) as usize, u16::from_be_bytes([ip[2], ip[3]]) as usize);
    if hl < 20 || total > ip.len() || total < hl + 8 { return; }
    let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
    let p = &ip[hl..total];
    let (sp, dp) = (u16::from_be_bytes([p[0], p[1]]), u16::from_be_bytes([p[2], p[3]]));
    let mac: [u8; 6] = f[6..12].try_into().unwrap();
    match ip[9] {
        6 => {
            let syn = p.len() >= 20 && p[13] & 0x12 == 0x02;
            if syn && !syns.contains_key(&(sp, dst, dp)) {
                let inside = dst == GATE && dp == 80;
                if (!inside && private(dst)) || conns.len() >= 512 { /* no socket: the machine gets "connection refused" */ }
                else {
                    let mut s = socket();
                    if s.listen((IpAddress::Ipv4(Ip4::from(dst)), dp)).is_ok() {
                        let h = sockets.add(s);
                        let (a, b, c, d) = pair();
                        conns.insert(h, Conn { out: Some(a), inn: d, part: vec![], ended: false });
                        syns.insert((sp, dst, dp), h);
                        let (wake, pages) = (wake.clone(), pages.clone());
                        tokio::spawn(async move {
                            if inside { page(pages, b, c).await; wake.notify_one(); return; }
                            match tokio::time::timeout(Duration::from_secs(15), TcpStream::connect((dst, dp))).await {
                                Ok(Ok(s)) => carry(s, b, c, wake).await,
                                _ => { drop((b, c)); wake.notify_one(); }
                            }
                        });
                    }
                }
            }
            dev.rx.push_back(f);
        }
        17 => {
            let d = &p[8..];
            if dp == 67 { if let Some(a) = dhcp(d) { dev.tx.push_back(udp(mac, (GATE, 67), (Ipv4Addr::BROADCAST, 68), &a)); } return; }
            let to = if dst == DNS && dp == 53 { system_dns().map(|i| SocketAddr::new(i, 53)) } else if private(dst) { None } else { Some((dst, dp).into()) };
            let Some(to) = to else { return };
            if flows.len() > 1024 { return; }
            let e = flows.entry((sp, dst, dp)).or_insert_with(|| {
                let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
                let back = back.clone();
                tokio::spawn(async move {
                    let any: SocketAddr = if to.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { "[::]:0".parse().unwrap() };
                    let Ok(s) = UdpSocket::bind(any).await else { return };
                    if s.connect(to).await.is_err() { return; }
                    let mut b = vec![0; 65536];
                    loop { tokio::select! {
                        d = rx.recv() => { let Some(d) = d else { return }; let _ = s.send(&d).await; }
                        n = s.recv(&mut b) => if let Ok(n) = n && n <= MTU - 28 && back.send(udp(mac, (dst, dp), (GUEST, sp), &b[..n])).await.is_err() { return },
                    } }
                });
                (tx, Instant::now())
            });
            e.1 = Instant::now();
            let _ = e.0.try_send(d.to_vec());
        }
        _ => {}
    }
}

/// Frames over a byte stream: four bytes of length, then the frame (also what QEMU speaks).
pub async fn read_frame(r: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let n = r.read_u32().await? as usize;
    if n > 65536 + 64 { bail!("frame too large"); }
    let mut b = vec![0; n];
    r.read_exact(&mut b).await?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_networks_are_closed() {
        for a in ["10.0.0.1", "192.168.1.1", "172.16.5.4", "127.0.0.1", "169.254.169.254", "100.100.1.1", "224.0.0.251", "255.255.255.255", "0.0.0.0"] { assert!(private(a.parse().unwrap()), "{a}"); }
        for a in ["1.1.1.1", "93.184.216.34", "172.32.0.1", "100.128.0.1"] { assert!(!private(a.parse().unwrap()), "{a}"); }
    }
}
