//! The node: one QUIC endpoint, one connection per peer, requests flowing both ways.
use crate::{
    data::{self, BLOCK, MAX_MANIFEST, Manifest, Share},
    lane::{self, Cut, Keys, LaneId},
    store::{Envelope, Peer, Signed, Store},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr,
    endpoint::{
        BindOpts, Connection, IdleTimeout, QuicTransportConfig, RecvStream, SendStream, VarInt, presets,
        transports::{Addr, PathSelection, PathSelectionContext, PathSelector},
    },
};
use netdev::ipnet::IpNet;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, net::{TcpListener, TcpStream}, sync::{OwnedSemaphorePermit, Semaphore, watch}, task::JoinSet, time::timeout};

const ALPN: &[u8] = b"roj/1";
const MAX_FRAME: usize = 8 << 20;
pub const MAX_BODY: usize = 1 << 20;
const JOIN_TIME: Duration = Duration::from_secs(10);
/// Strangers connected at once, waiting to show an invite.
const MAX_STRANGERS: usize = 64;
/// Receive buffer of a connection before and after we know who it is.
const SMALL_WINDOW: u32 = 1 << 20;
const FULL_WINDOW: u32 = 128 << 20;
/// A source that delivers nothing for this long is dropped.
const SOURCE_STALL: Duration = Duration::from_secs(90);
/// Blocks requested at once from one source. 32 MiB in flight fills 1 Gbit/s at 250 ms.
const PARALLEL: usize = 32;
/// One connection is bound to one CPU core. Above this speed (MB/s) the core is the limit,
/// not the network, and more connections to the same source help.
const LANE_SPEED: f64 = 80.0;
/// TCP is worth trying on nearby sources much sooner: some systems get only 45 MB/s out of QUIC,
/// macOS among them, and would never reach the limit above.
const NEAR_SPEED: f64 = 10.0;
/// TCP pays off on short clean paths. Over long ones BBR in QUIC copes with loss better.
// ponytail: fixed limit, measure both and keep the faster if a path ever contradicts it.
const TCP_RTT: Duration = Duration::from_millis(5);
/// As in iroh: a path must be this much faster to replace one of the same kind, and IPv6 gets a bonus.
const SWITCH_RTT: Duration = Duration::from_millis(5);
const IPV4_MALUS: Duration = Duration::from_millis(3);
/// Lanes one peer may have, promised and open together. Each open one occupies a thread.
const MAX_LANES: usize = 16;
/// All peers together, well below the 512 threads that also read and write files.
const MAX_LANES_ALL: usize = 64;
const LANES: usize = 4;
const STALL: Duration = Duration::from_secs(600);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Req {
    Join { token: String, me: Peer },
    /// `boot` differs after every start of the node.
    Hello { me: Peer, boot: String, peers: Vec<Peer>, removed: Vec<String> },
    Msg(Signed),
    History,
    Who,
    /// Asks without giving the id away, see `probe`.
    Have { probe: String },
    Manifest { id: String },
    Chunk { id: String, n: u64 },
    /// Asks for one TCP connection to pull a share through. `aes`: the processor helps with AES.
    Lane { id: String, aes: bool },
}

#[derive(Serialize, Deserialize)]
pub struct Ticket {
    pub peer: Peer,
    pub token: String,
}

pub struct Config {
    pub home: PathBuf,
    pub name: String,
    pub port: Option<u16>,
    pub relay: String,
    pub addrs: Vec<String>,
}

/// Knowing a share's id is the right to read it, so asking around must not reveal it.
/// Only a node that knows the id recognises the question and can give the right answer.
fn probe(id: &str, what: &str, source: &str, receiver: &str) -> String {
    let key = blake3::derive_key("roj/1 have", id.as_bytes());
    blake3::keyed_hash(&key, format!("{what} {source} {receiver}").as_bytes()).to_hex().to_string()
}

/// A lane that was promised and waits for its TCP connection.
struct Promise {
    conn: Connection,
    keys: Keys,
    share: Arc<Share>,
    made: Instant,
    slots: [OwnedSemaphorePermit; 2],
}

pub struct Node {
    pub id: String,
    pub name: String,
    pub port: u16,
    pub store: Store,
    key: SecretKey,
    ep: Endpoint,
    relay: Option<String>,
    addrs: Vec<String>,
    boot: String,
    /// Usually one per peer, two when both sides dialed at once. The newest is used.
    conns: Mutex<HashMap<String, Vec<Connection>>>,
    boots: Mutex<HashMap<String, String>>,
    running: Mutex<HashSet<String>>,
    fetching: Mutex<HashSet<PathBuf>>,
    strangers: Arc<Semaphore>,
    /// Big answers being sent, per peer.
    heavy: Mutex<HashMap<String, Arc<Semaphore>>>,
    shares: Mutex<HashMap<String, Arc<Share>>>,
    promises: Mutex<HashMap<LaneId, Promise>>,
    /// Relays switched on by the user.
    relays: RelayMap,
    lane_slots: Mutex<HashMap<String, Arc<Semaphore>>>,
    all_lanes: Arc<Semaphore>,
    /// Same number as the UDP port, 0 when it was taken.
    tcp_port: u16,
    /// Bumped whenever a peer task may have something to do.
    pub changed: watch::Sender<u64>,
    /// Bumped when the member list changed, so that everyone gets a new hello.
    roster: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn random_hex<const N: usize>() -> Result<String> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn sign_text(env: &str) -> Vec<u8> {
    [b"roj/1 msg\n", env.as_bytes()].concat()
}

fn verify(m: &Signed) -> Result<()> {
    let id: EndpointId = m.from_id.parse().map_err(|_| anyhow!("bad sender id"))?;
    let mut sig = [0u8; 64];
    ensure!(m.sig.len() == 128 && m.sig.is_ascii(), "bad signature");
    for (i, b) in sig.iter_mut().enumerate() {
        *b = u8::from_str_radix(&m.sig[2 * i..2 * i + 2], 16)?;
    }
    id.verify(&sign_text(&m.env), &iroh::Signature::from_bytes(&sig)).map_err(|_| anyhow!("bad signature"))
}

fn valid_agent(s: &str) -> bool {
    let s = s.strip_prefix('#').unwrap_or(s);
    !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// iroh accepts several spellings of a key; only one may ever reach the database.
fn canonical(id: &str) -> Result<String> {
    Ok(id.parse::<EndpointId>().map_err(|_| anyhow!("bad node id"))?.to_string())
}

/// The same rules for sending and receiving, so a peer never gets what it must refuse.
fn check_envelope(e: &Envelope, len: usize) -> Result<()> {
    ensure!(len <= MAX_FRAME / 2 && e.body.len() <= MAX_BODY, "message too large, send it as --data");
    ensure!(valid_agent(&e.to) && valid_agent(&e.from) && !e.from.starts_with('#'), "bad agent name");
    let hex = |s: &str| s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit());
    ensure!(hex(&e.id) && hex(&e.thread), "bad message or thread id");
    let kind = &e.kind;
    ensure!(!kind.is_empty() && kind.len() <= 32 && kind.chars().all(|c| c.is_ascii_alphanumeric()), "bad kind");
    ensure!(e.data.len() <= 64, "over 64 attachments, share a folder instead");
    ensure!(e.data.iter().all(|d| d.id.len() == 64 && data::valid_name(&d.name)), "bad attachment");
    Ok(())
}

/// Reads to the end of a stream that must keep moving.
async fn read_all(r: &mut RecvStream, max: usize) -> Result<Vec<u8>> {
    let mut out = vec![];
    let mut buf = vec![0; 64 << 10];
    while let Some(n) = timeout(Duration::from_secs(30), r.read(&mut buf)).await.context("peer stalled")?? {
        ensure!(out.len() + n <= max, "answer over the limit");
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

async fn write_frame(s: &mut SendStream, v: &impl Serialize) -> Result<()> {
    let raw = serde_json::to_vec(v)?;
    ensure!(raw.len() <= MAX_FRAME, "message too large");
    s.write_all(&(raw.len() as u32).to_be_bytes()).await?;
    s.write_all(&raw).await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(r: &mut RecvStream, max: usize) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    ensure!(len <= max, "frame of {len} bytes is over the limit");
    let mut raw = vec![0; len];
    r.read_exact(&mut raw).await?;
    Ok(serde_json::from_slice(&raw)?)
}

/// One request, one stream. Returns the answer and the stream with whatever follows it.
async fn call(c: &Connection, req: &Req) -> Result<(Value, RecvStream)> {
    let (mut s, mut r) = c.open_bi().await?;
    s.set_priority(10)?;
    write_frame(&mut s, req).await?;
    s.finish()?;
    let v: Value = read_frame(&mut r, MAX_FRAME).await?;
    if let Some(e) = v["error"].as_str() {
        bail!("peer refused: {}", e.chars().filter(|c| !c.is_control()).take(300).collect::<String>());
    }
    Ok((v, r))
}

impl Node {
    pub async fn start(cfg: Config) -> Result<Arc<Self>> {
        let key = load_key(&cfg.home.join("key"))?;
        // Stable per node but different between nodes: a userspace tailscaled occupies the sender's
        // port number on the receiving machine, so equal ports would keep that node from starting.
        let id = key.public();
        let port = cfg.port.unwrap_or(47100 + u16::from_be_bytes([id.as_bytes()[0], id.as_bytes()[1]]) % 1000);
        let transport = QuicTransportConfig::builder()
            // CUBIC takes every lost packet for congestion. On a 100 ms path with 1 % loss it made
            // 0.3 MB/s where BBR makes 42, and it lets queues grow until messages wait a second.
            .congestion_controller_factory(Arc::new(noq_proto::congestion::Bbr3Config::default()))
            .max_concurrent_bidi_streams(VarInt::from_u32(1024))
            .stream_receive_window(VarInt::from_u32(8 << 20))
            .receive_window(VarInt::from_u32(SMALL_WINDOW))
            .send_window(128 << 20)
            .keep_alive_interval(Duration::from_secs(5))
            .max_idle_timeout(Some(IdleTimeout::try_from(Duration::from_secs(15))?))
            .build();
        let (mode, relay) = match cfg.relay.as_str() {
            "none" => (RelayMode::Disabled, None),
            "n0" => (RelayMode::Default, None),
            url => {
                let url: RelayUrl = url.parse().context("--relay takes none, n0 or a URL")?;
                (RelayMode::Custom(url.clone().into()), Some(format!("relay:{url}")))
            }
        };
        let relays = mode.relay_map();
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(key.clone())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(mode)
            .transport_config(transport)
            .path_selector(Arc::new(LanFirst))
            .bind_addr(("0.0.0.0".parse::<std::net::Ipv4Addr>()?, port))
            .map_err(|e| anyhow!("{e}"))?
            // The same number, so that others can tell our lanes from a port somebody made up.
            // It works without IPv6 too.
            .bind_addr_with_opts((std::net::Ipv6Addr::UNSPECIFIED, port), BindOpts::default().set_is_required(false))
            .map_err(|e| anyhow!("{e}"))?
            .bind()
            .await
            .with_context(|| format!("cannot use UDP port {port}, try another with --port"))?;
        // Without it everything still works, only slower on very fast networks.
        // Where "::" also covers IPv4 the second one just fails, on Windows both are needed.
        let mut tcp = vec![];
        for any in ["::", "0.0.0.0"] {
            tcp.extend(TcpListener::bind((any, port)).await);
        }
        let node = Arc::new(Self {
            id: ep.id().to_string(),
            name: cfg.name,
            port,
            store: Store::open(&cfg.home.join("roj.db"))?,
            key,
            ep,
            relay,
            addrs: cfg.addrs.iter().map(|a| with_port(a, port)).collect(),
            boot: random_hex::<8>()?,
            conns: Default::default(),
            boots: Default::default(),
            running: Default::default(),
            fetching: Default::default(),
            strangers: Arc::new(Semaphore::new(MAX_STRANGERS)),
            heavy: Default::default(),
            shares: Default::default(),
            promises: Default::default(),
            relays,
            lane_slots: Default::default(),
            all_lanes: Arc::new(Semaphore::new(MAX_LANES_ALL)),
            tcp_port: if !tcp.is_empty() { port } else { 0 },
            changed: watch::Sender::new(0),
            roster: AtomicU64::new(1),
        });
        node.spawn_peers()?;
        for l in tcp {
            tokio::spawn(node.clone().accept_lanes(l));
        }
        let n = node.clone();
        tokio::spawn(async move {
            while let Some(inc) = n.ep.accept().await {
                let n = n.clone();
                tokio::spawn(async move {
                    if let Ok(accepting) = inc.accept()
                        && let Ok(Ok(c)) = timeout(JOIN_TIME, accepting).await
                    {
                        n.adopt(c);
                    }
                });
            }
        });
        Ok(node)
    }

    fn bump(&self) {
        self.changed.send_modify(|v| *v += 1);
    }

    /// Where others may try to reach this node: configured addresses first.
    fn me(&self) -> Peer {
        let mut addrs = self.addrs.clone();
        let a = self.ep.addr();
        addrs.extend(self.relay.clone());
        addrs.extend(a.relay_urls().map(|u| format!("relay:{u}")));
        addrs.extend(a.ip_addrs().map(|a| a.to_string()));
        let mut seen = HashSet::new();
        addrs.retain(|a| seen.insert(a.clone()));
        Peer { id: self.id.clone(), name: self.name.clone(), addrs }
    }

    fn conn(&self, id: &str) -> Option<Connection> {
        lock(&self.conns).get(id)?.iter().rev().find(|c| c.close_reason().is_none()).cloned()
    }

    /// Starts answering requests on a connection, no matter which side opened it.
    fn adopt(self: &Arc<Self>, c: Connection) {
        let id = c.remote_id().to_string();
        let n = self.clone();
        tokio::spawn(async move {
            let opened = Instant::now();
            let mut wake = n.changed.subscribe();
            let mut was_member = n.store.is_member(&id);
            let _slot = if was_member { None } else { n.strangers.clone().try_acquire_owned().ok() };
            if !was_member && _slot.is_none() {
                c.close(1u32.into(), b"busy");
                return;
            }
            loop {
                let member = n.store.is_member(&id);
                // Strangers get a few seconds to present an invite. Removal ends every connection at once.
                if !member && (was_member || opened.elapsed() >= JOIN_TIME) {
                    c.close(1u32.into(), b"not a member");
                    break;
                }
                was_member |= member;
                let (s, r) = tokio::select! {
                    next = c.accept_bi() => match next {
                        Ok(x) => x,
                        Err(_) => break,
                    },
                    _ = wake.changed() => continue,
                    _ = tokio::time::sleep(JOIN_TIME.saturating_sub(opened.elapsed())), if !member => continue,
                };
                // Errors here are the other side hanging up or talking nonsense.
                if member {
                    let (n, c) = (n.clone(), c.clone());
                    tokio::spawn(async move {
                        let _ = n.serve(&c, s, r).await;
                    });
                } else {
                    // One request at a time.
                    let _ = timeout(JOIN_TIME, n.serve(&c, s, r)).await;
                }
            }
            let mut conns = lock(&n.conns);
            if let Some(all) = conns.get_mut(&id) {
                if all.iter().any(|x| x.stable_id() == c.stable_id()) {
                    let why = c.close_reason().map(|r| r.to_string()).unwrap_or_default();
                    eprintln!("{} lost {}: {why}", crate::store::now_ms() / 1000, c.remote_id().fmt_short());
                }
                all.retain(|x| x.stable_id() != c.stable_id());
                if all.is_empty() {
                    conns.remove(&id);
                }
            }
            drop(conns);
            n.bump();
        });
    }

    fn register(&self, c: &Connection) {
        if !self.store.is_member(&c.remote_id().to_string()) {
            return;
        }
        c.set_receive_window(VarInt::from_u32(FULL_WINDOW));
        let mut conns = lock(&self.conns);
        let all = conns.entry(c.remote_id().to_string()).or_default();
        if c.close_reason().is_some() || all.iter().any(|x| x.stable_id() == c.stable_id()) {
            return;
        }
        all.push(c.clone());
        drop(conns);
        eprintln!("{} connected to {}", crate::store::now_ms() / 1000, c.remote_id().fmt_short());
        self.bump();
    }

    async fn serve(self: &Arc<Self>, c: &Connection, mut s: SendStream, mut r: RecvStream) -> Result<()> {
        let peer = c.remote_id().to_string();
        let member = self.store.is_member(&peer);
        let req = if member {
            read_frame::<Req>(&mut r, MAX_FRAME).await
        } else {
            timeout(JOIN_TIME, read_frame::<Req>(&mut r, 64 << 10)).await?
        };
        // Asked again: a slow request may have started before its sender was removed.
        let member = self.store.is_member(&peer);
        let _permit = match &req {
            Ok(Req::Manifest { .. } | Req::History) if member => {
                let sem = lock(&self.heavy).entry(peer.clone()).or_insert_with(|| Arc::new(Semaphore::new(2))).clone();
                Some(sem.acquire_owned().await?)
            }
            _ => None,
        };
        let answer = match req {
            Err(e) => Err(anyhow!("bad request: {e}")),
            Ok(req) if member || matches!(req, Req::Join { .. }) => self.answer(c, &peer, req).await,
            Ok(_) => Err(anyhow!("not a member")),
        };
        match answer {
            Ok((v, tail, bulk)) => {
                s.set_priority(if bulk { 0 } else { 10 })?;
                // Finish blocks in order instead of trickling all of them: less is lost on a cut.
                s.set_incremental(!bulk)?;
                write_frame(&mut s, &v).await?;
                if !tail.is_empty() {
                    s.write_chunk(tail).await?;
                }
            }
            Err(e) => write_frame(&mut s, &json!({"error": format!("{e:#}")})).await?,
        }
        s.finish()?;
        Ok(())
    }

    async fn answer(self: &Arc<Self>, c: &Connection, peer: &str, req: Req) -> Result<(Value, Bytes, bool)> {
        let ok = |v| Ok((v, Bytes::new(), false));
        match req {
            Req::Join { token, me } => {
                ensure!(!self.store.removed()?.iter().any(|r| r == peer), "this key was removed from the mesh");
                ensure!(self.store.use_invite(&token)?, "invite is wrong, used or expired");
                self.learn(Peer { id: peer.into(), ..me }, true)?;
                self.register(c);
                eprintln!("joined: {peer}");
                ok(json!({"me": self.me(), "peers": self.store.peers()?, "removed": self.store.removed()?}))
            }
            Req::Hello { me, boot, peers, removed } => {
                // The peer was restarted: whatever hangs on its previous life would only time out.
                let before = lock(&self.boots).insert(peer.into(), boot.clone());
                if before.is_some_and(|b| b != boot) {
                    for old in lock(&self.conns).get(peer).into_iter().flatten() {
                        if old.stable_id() != c.stable_id() {
                            old.close(0u32.into(), b"restarted");
                        }
                    }
                }
                self.learn_removed(removed)?;
                ensure!(self.store.is_member(peer), "not a member");
                self.learn(Peer { id: peer.into(), ..me }, true)?;
                for p in peers {
                    self.learn(p, false)?;
                }
                // Only connections that said hello carry messages; the rest are data lanes.
                self.register(c);
                ok(json!({"ok": true}))
            }
            Req::Msg(m) => {
                ensure!(m.from_id == peer, "sender mismatch");
                self.accept_msg(&m)?;
                ok(json!({"ok": true}))
            }
            Req::History => {
                let raw = serde_json::to_vec(&self.store.room_history()?)?;
                Ok((json!({"ok": true}), raw.into(), false))
            }
            Req::Who => ok(json!({"agents": self.store.agents()?})),
            Req::Have { probe: asked } => {
                let known = self.store.shares()?.into_iter().find(|(id, _)| probe(id, "ask", &self.id, peer) == asked);
                ok(json!({"have": known.map(|(id, _)| probe(&id, "have", &self.id, peer))}))
            }
            Req::Manifest { id } => {
                let (_, raw) = self.store.share(&id)?.context("no such share")?;
                Ok((json!({"ok": true}), raw.into(), true))
            }
            Req::Chunk { id, n } => {
                let share = self.share(&id)?.context("no such share")?;
                let data = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let data = share.read_block(n)?;
                    // Never hand out what the file contains now if it is not what was shared.
                    ensure!(share.matches(n, &data), "the files changed at the source since they were shared");
                    Ok(data)
                })
                .await??;
                Ok((json!({"ok": true}), data.into(), true))
            }
            Req::Lane { id, aes } => {
                ensure!(self.tcp_port != 0, "no fast lane here");
                let share = self.share(&id)?.context("no such share")?;
                let mut lane = LaneId::default();
                getrandom::fill(&mut lane).map_err(|e| anyhow!("no randomness: {e}"))?;
                let aes = aes && lane::has_aes();
                let keys = Keys::new(c, &lane, aes)?;
                let mut all = lock(&self.promises);
                all.retain(|_, p| p.made.elapsed() < JOIN_TIME);
                let slots = lock(&self.lane_slots)
                    .entry(peer.into())
                    .or_insert_with(|| Arc::new(Semaphore::new(MAX_LANES)))
                    .clone();
                let slots = [slots, self.all_lanes.clone()].map(|s| s.try_acquire_owned());
                let [Ok(one), Ok(two)] = slots else { bail!("too many lanes") };
                all.insert(lane, Promise { conn: c.clone(), keys, share, made: Instant::now(), slots: [one, two] });
                ok(json!({"lane": lane.map(|b| format!("{b:02x}")).concat(), "port": self.tcp_port, "aes": aes}))
            }
        }
    }

    /// The first 16 bytes name a promise made over QUIC. The keys behind it do the rest: whoever
    /// does not have them cannot ask for anything or read anything.
    async fn accept_lanes(self: Arc<Self>, l: TcpListener) {
        let slots = Arc::new(Semaphore::new(MAX_STRANGERS));
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
            let n = self.clone();
            tokio::spawn(async move {
                let mut id = LaneId::default();
                if !matches!(timeout(Duration::from_secs(5), s.read_exact(&mut id)).await, Ok(Ok(_))) {
                    return;
                }
                let Some(p) = lock(&n.promises).remove(&id).filter(|p| p.made.elapsed() < JOIN_TIME) else { return };
                drop(slot);
                // The lane lives only as long as the QUIC connection that vouches for it, so
                // removing a member cuts it too.
                let Ok(s) = s.into_std() else { return };
                let Ok(_cut) = Cut::new(&s) else { return };
                let Promise { conn, keys, share, slots, .. } = p;
                let work = tokio::task::spawn_blocking(move || {
                    let _slots = slots;
                    lane::serve(s, &keys, &share)
                });
                tokio::select! {
                    _ = conn.closed() => {}
                    // An error means the other side left or sent garbage.
                    _ = work => {}
                }
            });
        }
    }

    async fn open_lane(&self, c: &Connection, id: &str) -> Result<(std::net::TcpStream, LaneId, Keys)> {
        // Only where the peer has proven to be: QUIC has a working path there. Never where it claims to be.
        let to = c
            .paths()
            .iter()
            .find(|p| p.is_selected())
            .and_then(|p| match p.remote_addr() {
                TransportAddr::Ip(a) => Some(*a),
                _ => None,
            })
            .context("no direct path")?;
        let aes = lane::has_aes();
        let (v, _) = timeout(JOIN_TIME, call(c, &Req::Lane { id: id.into(), aes })).await??;
        let hex = v["lane"].as_str().filter(|h| h.len() == 32 && h.is_ascii()).context("bad lane")?;
        let mut lane = LaneId::default();
        for (i, b) in lane.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
        }
        let port = v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).context("bad port")?;
        ensure!(lane_allowed(to, port, &own_nets(), &own_ips()), "the lane leads elsewhere than QUIC");
        let keys = Keys::new(c, &lane, aes && v["aes"] == true)?;
        let s = timeout(Duration::from_secs(2), TcpStream::connect((to.ip(), port))).await??;
        Ok((s.into_std()?, lane, keys))
    }

    fn learn(self: &Arc<Self>, mut p: Peer, update: bool) -> Result<()> {
        p.id = canonical(&p.id)?;
        p.addrs.retain(|a| a.len() <= 128);
        p.addrs.truncate(32);
        if self.store.put_peer((&self.id, &self.name), &p, update)? {
            self.roster.fetch_add(1, Ordering::Relaxed);
            self.spawn_peers()?;
            self.bump();
        }
        Ok(())
    }

    fn learn_removed(self: &Arc<Self>, removed: Vec<String>) -> Result<()> {
        for id in removed {
            let id = canonical(&id)?;
            if id != self.id && self.store.room_for_removed(&id)? {
                self.remove(&id)?;
            }
        }
        Ok(())
    }

    pub fn remove(self: &Arc<Self>, id: &str) -> Result<()> {
        let id = &canonical(id)?;
        if self.store.remove_peer(id)? {
            for c in lock(&self.conns).remove(id).into_iter().flatten() {
                c.close(1u32.into(), b"removed");
            }
            self.roster.fetch_add(1, Ordering::Relaxed);
            self.bump();
        }
        Ok(())
    }

    fn accept_msg(&self, m: &Signed) -> Result<()> {
        verify(m)?;
        let e: Envelope = serde_json::from_str(&m.env)?;
        check_envelope(&e, m.env.len())?;
        ensure!(e.node == self.id || (e.node.is_empty() && e.to.starts_with('#')), "not addressed to this node");
        if self.store.put_msg(m, &[])? {
            self.bump();
        }
        Ok(())
    }

    // --- keeping peers connected and their queues empty

    fn spawn_peers(self: &Arc<Self>) -> Result<()> {
        for p in self.store.peers()? {
            if lock(&self.running).insert(p.id.clone()) {
                let n = self.clone();
                tokio::spawn(async move {
                    n.peer_loop(&p.id).await;
                    lock(&n.running).remove(&p.id);
                });
            }
        }
        Ok(())
    }

    async fn peer_loop(self: &Arc<Self>, id: &str) {
        let mut wake = self.changed.subscribe();
        let mut backoff = 1;
        let mut greeted = (0, 0, vec![]);
        loop {
            wake.borrow_and_update();
            let Ok(Some(peer)) = self.store.peer(id) else { return };
            let c = match self.conn(id) {
                Some(c) => c,
                None => match self.dial(&peer).await {
                    Ok(c) => {
                        self.register(&c);
                        self.adopt(c.clone());
                        c
                    }
                    Err(_) => {
                        // Woken early when there is news, but never in a tight loop.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let _ = timeout(Duration::from_secs(backoff), wake.changed()).await;
                        backoff = (backoff * 2).min(30);
                        continue;
                    }
                },
            };
            backoff = 1;
            // Peers must hear about new addresses while there still is a way to tell them.
            let now = (c.stable_id(), self.roster.load(Ordering::Relaxed), self.me().addrs);
            if now != greeted && self.greet(&c).await.is_ok() {
                greeted = now;
            }
            if let Err(e) = self.flush(id, &c).await {
                eprintln!("delivery to {}: {e:#}", peer.name);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            tokio::select! {
                _ = c.closed() => {}
                _ = wake.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
    }

    async fn dial(&self, p: &Peer) -> Result<Connection> {
        let mut addrs = vec![];
        for a in &p.addrs {
            if let Some(url) = a.strip_prefix("relay:") {
                // Only relays the user switched on here are ever contacted.
                if let Ok(url) = url.parse::<RelayUrl>()
                    && self.relays.contains(&url)
                {
                    addrs.push(TransportAddr::Relay(url));
                }
            } else if let Ok(Ok(found)) = timeout(Duration::from_secs(3), tokio::net::lookup_host(a)).await {
                addrs.extend(found.map(TransportAddr::Ip));
            }
        }
        ensure!(!addrs.is_empty(), "no address known");
        let id: EndpointId = p.id.parse().map_err(|_| anyhow!("bad node id"))?;
        let c = timeout(JOIN_TIME, self.ep.connect(EndpointAddr::from_parts(id, addrs), ALPN)).await??;
        c.set_receive_window(VarInt::from_u32(FULL_WINDOW));
        Ok(c)
    }

    async fn greet(&self, c: &Connection) -> Result<()> {
        let hello = Req::Hello { me: self.me(), boot: self.boot.clone(), peers: self.store.peers()?, removed: self.store.removed()? };
        timeout(Duration::from_secs(30), call(c, &hello)).await??;
        Ok(())
    }

    async fn flush(&self, id: &str, c: &Connection) -> Result<()> {
        loop {
            let batch = self.store.outbox(id)?;
            if batch.is_empty() {
                return Ok(());
            }
            let mut refused = None;
            for (seq, m) in batch {
                match timeout(Duration::from_secs(60), call(c, &Req::Msg(m))).await? {
                    Ok(_) => self.store.delivered(id, seq)?,
                    // One message the peer does not like must not hold up the others.
                    Err(e) if c.close_reason().is_none() => refused = Some(e),
                    Err(e) => return Err(e),
                }
            }
            if let Some(e) = refused {
                return Err(e);
            }
        }
    }

    // --- what agents can do

    pub fn invite(&self, ttl_s: u64) -> Result<Ticket> {
        let token = random_hex::<32>()?;
        self.store.add_invite(&token, ttl_s)?;
        Ok(Ticket { peer: self.me(), token })
    }

    pub async fn join(self: &Arc<Self>, mut t: Ticket) -> Result<Value> {
        t.peer.id = canonical(&t.peer.id)?;
        ensure!(t.peer.id != self.id, "this invite was made by this very node");
        let c = self.dial(&t.peer).await.context(
            "cannot reach the inviting node (its roj port must be reachable from here; otherwise invite in the other direction)",
        )?;
        let (v, _) = timeout(JOIN_TIME, call(&c, &Req::Join { token: t.token, me: self.me() })).await??;
        // The ticket's addresses worked just now, so keep them rather than the peer's own guess.
        self.learn(t.peer.clone(), true)?;
        self.register(&c);
        self.adopt(c.clone());
        self.learn_removed(serde_json::from_value(v["removed"].clone())?)?;
        for p in serde_json::from_value::<Vec<Peer>>(v["peers"].clone())? {
            self.learn(p, false)?;
        }
        let (_, mut r) = timeout(Duration::from_secs(60), call(&c, &Req::History)).await??;
        let history: Vec<Signed> = serde_json::from_slice(&read_all(&mut r, MAX_MANIFEST).await?)?;
        for m in history {
            if self.store.is_member(&m.from_id) {
                // One bad old message must not block joining.
                let _ = self.accept_msg(&m);
            }
        }
        Ok(json!({"joined": self.store.peer(&t.peer.id)?.map(|p| p.name), "peers": self.store.peers()?.len()}))
    }

    pub fn find_peer(&self, name: &str) -> Result<Peer> {
        let peers = self.store.peers()?;
        // A name that is also the start of somebody else's id counts as ambiguous, not as a match.
        let mut hits = peers.iter().filter(|p| p.name == name || (name.len() >= 6 && p.id.starts_with(name)));
        match (hits.next(), hits.next()) {
            (Some(p), None) => Ok(p.clone()),
            (Some(_), Some(_)) => bail!("{name:?} is ambiguous, use a longer part of the id"),
            _ => bail!("unknown node {name:?}, known: {}", peers.iter().map(|p| &*p.name).collect::<Vec<_>>().join(", ")),
        }
    }

    /// `to` is `agent@node`, `node`, `agent@self` or `#room`.
    pub fn resolve(&self, to: &str) -> Result<(String, String)> {
        if to.starts_with('#') {
            ensure!(valid_agent(to), "bad room name {to:?}");
            return Ok((String::new(), to.to_string()));
        }
        let (agent, node) = to.split_once('@').unwrap_or(("main", to));
        ensure!(valid_agent(agent) && !agent.starts_with('#'), "bad agent name {agent:?}");
        let id = if node == "self" || node == self.name { self.id.clone() } else { self.find_peer(node)?.id };
        Ok((id, agent.to_string()))
    }

    pub fn send(&self, mut e: Envelope) -> Result<Value> {
        e.id = random_hex::<16>()?;
        if e.thread.is_empty() {
            e.thread = e.id.clone();
        }
        let env = serde_json::to_string(&e)?;
        check_envelope(&e, env.len())?;
        let sig = self.key.sign(&sign_text(&env)).to_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let to: Vec<String> = match e.node.as_str() {
            "" => self.store.peers()?.into_iter().map(|p| p.id).collect(),
            n if n == self.id => vec![],
            n => vec![n.to_string()],
        };
        let online = to.iter().filter(|p| self.conn(p).is_some()).count();
        self.store.put_msg(&Signed { env, from_id: self.id.clone(), sig }, &to)?;
        self.bump();
        Ok(json!({"id": e.id, "thread": e.thread, "nodes": to.len(), "online": online}))
    }

    pub async fn peers_view(&self) -> Result<Value> {
        let mut set = JoinSet::new();
        for (i, p) in self.store.peers()?.into_iter().enumerate() {
            let c = self.conn(&p.id);
            let queued = self.store.queued(&p.id)?;
            set.spawn(async move {
                let mut v = json!({"name": p.name, "id": p.id, "online": false, "queued": queued});
                if let Some(c) = c {
                    let t = Instant::now();
                    if let Ok(Ok((who, _))) = timeout(Duration::from_secs(5), call(&c, &Req::Who)).await {
                        v["online"] = true.into();
                        v["rtt_ms"] = (t.elapsed().as_micros() as f64 / 1000.0).into();
                        v["agents"] = who["agents"].clone();
                        v["via"] = c.paths().iter().find(|p| p.is_selected()).map(|p| p.remote_addr().to_string()).into();
                    }
                }
                (i, v)
            });
        }
        let mut all = set.join_all().await;
        all.sort_by_key(|x| x.0);
        Ok(all.into_iter().map(|x| x.1).collect())
    }

    // --- data

    fn share(&self, id: &str) -> Result<Option<Arc<Share>>> {
        if let Some(s) = lock(&self.shares).get(id) {
            return Ok(Some(s.clone()));
        }
        let Some((root, raw)) = self.store.share(id)? else { return Ok(None) };
        let s = Arc::new(Share::new(Manifest::decode(id, &raw)?, root));
        lock(&self.shares).insert(id.into(), s.clone());
        Ok(Some(s))
    }

    pub fn unshare(&self, id: &str) -> Result<bool> {
        lock(&self.shares).remove(id);
        self.store.drop_share(id)
    }

    fn add_share(&self, share: Share) -> Result<(String, Arc<Share>)> {
        let (id, raw) = share.manifest.encode()?;
        ensure!(raw.len() <= MAX_MANIFEST, "too many files or blocks for one share");
        self.store.put_share(&id, &share.root, &raw)?;
        let share = Arc::new(share);
        lock(&self.shares).insert(id.clone(), share.clone());
        Ok((id, share))
    }

    pub async fn share_path(&self, path: PathBuf) -> Result<(String, Arc<Share>)> {
        let share = tokio::task::spawn_blocking(move || data::build(&path)).await??;
        self.add_share(share)
    }

    pub fn known_share(&self, id: &str) -> Result<Option<Arc<Share>>> {
        self.share(id)
    }

    /// Everyone connected who has the share.
    async fn sources(&self, id: &str, skip: &HashSet<String>) -> Vec<(String, Connection)> {
        let ids: Vec<String> = lock(&self.conns).keys().cloned().collect();
        let conns: Vec<_> = ids.into_iter().filter_map(|p| self.conn(&p).map(|c| (p, c))).collect();
        let mut set = JoinSet::new();
        for (peer, c) in conns {
            if !skip.contains(&peer) {
                let (ask, have) = (probe(id, "ask", &peer, &self.id), probe(id, "have", &peer, &self.id));
                set.spawn(async move {
                    let r = timeout(Duration::from_secs(10), call(&c, &Req::Have { probe: ask })).await;
                    matches!(r, Ok(Ok((v, _))) if v["have"] == have).then_some((peer, c))
                });
            }
        }
        set.join_all().await.into_iter().flatten().collect()
    }

    /// Fetches a share into `dir/<name>`, from all peers that have it at once.
    pub async fn fetch(&self, id: &str, dir: &Path, progress: impl Fn(Value)) -> Result<PathBuf> {
        ensure!(id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()), "bad share id");
        let waiting = Instant::now();
        let manifest = loop {
            if let Some((_, raw)) = self.store.share(id)? {
                break Manifest::decode(id, &raw)?;
            }
            let mut got = None;
            for (_, c) in self.sources(id, &HashSet::new()).await {
                let try_it = async {
                    let req = Req::Manifest { id: id.into() };
                    let (_, mut r) = timeout(Duration::from_secs(60), call(&c, &req)).await??;
                    read_all(&mut r, MAX_MANIFEST).await
                };
                // What matches the id is the same from everyone, so if we cannot accept it, asking on is pointless.
                got = try_it.await.ok().filter(|raw| blake3::hash(raw).to_hex().as_str() == id);
                if got.is_some() {
                    break;
                }
            }
            if let Some(raw) = got {
                break Manifest::decode(id, &raw)?;
            }
            ensure!(waiting.elapsed() < STALL, "nobody online has this share");
            progress(json!({"waiting": "nobody online has this share"}));
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        tokio::fs::create_dir_all(dir).await?;
        let dir = crate::data::canonical(dir)?;
        let target = dir.join(&manifest.name);
        ensure!(!target.exists(), "{} already exists", target.display());
        let part = dir.join(format!(".{}.{}.part", manifest.name, &id[..8]));
        ensure!(lock(&self.fetching).insert(part.clone()), "already being fetched there");
        // Released on drop, because an impatient client cancels this future midway.
        let _claim = Claim(&self.fetching, part.clone());
        self.fetch_into(id, manifest, &part, &target, progress).await?;
        Ok(target)
    }

    async fn fetch_into(
        &self, id: &str, manifest: Manifest, part: &Path, target: &Path, progress: impl Fn(Value),
    ) -> Result<()> {
        let size = manifest.size();
        let share = Arc::new(Share::new(manifest, part.join("data")));
        let s = share.clone();
        let p = part.to_path_buf();
        let missing = tokio::task::spawn_blocking(move || -> Result<Vec<u64>> {
            if p.exists() {
                return Ok(s.missing());
            }
            let free = fs4::available_space(p.parent().context("no parent")?)?;
            ensure!(free > size, "not enough space: need {size} bytes, {free} free");
            std::fs::create_dir(&p)?;
            if s.manifest.files.iter().all(|f| !f.path.is_empty()) {
                std::fs::create_dir(p.join("data"))?;
            }
            if let Err(e) = s.allocate() {
                std::fs::remove_dir_all(&p)?;
                return Err(e);
            }
            Ok((0..s.manifest.blocks.len() as u64).collect())
        })
        .await??;
        let resumed = size.saturating_sub(missing.len() as u64 * BLOCK);
        progress(json!({"name": share.manifest.name, "size": size, "already_here": resumed}));
        self.pull(id, &share, missing, &progress).await?;
        let (p, t, s) = (part.to_path_buf(), target.to_path_buf(), share.clone());
        tokio::task::spawn_blocking(move || -> Result<()> {
            s.finish()?;
            ensure!(!t.exists(), "{} appeared meanwhile, data stays in {}", t.display(), p.display());
            std::fs::rename(p.join("data"), &t)?;
            Ok(std::fs::remove_dir(&p)?)
        })
        .await??;
        // From now on this node is a source too.
        self.add_share(Share::new(share.manifest.clone(), target.to_path_buf()))?;
        Ok(())
    }

    // ponytail: the last blocks may wait for the slowest source; race them on idle
    // sources if very uneven peers become common.
    async fn pull(&self, id: &str, share: &Arc<Share>, missing: Vec<u64>, progress: &impl Fn(Value)) -> Result<()> {
        let total = missing.len();
        let queue = Arc::new(Mutex::new(missing.into_iter().collect::<BTreeSet<_>>()));
        let mut workers: JoinSet<(String, Result<()>)> = JoinSet::new();
        let mut active: HashMap<String, usize> = HashMap::new();
        let mut bad: HashSet<String> = HashSet::new();
        let done = Arc::new(Mutex::new(Done::new()));
        let started = Instant::now();
        let mut last = (0, Instant::now());
        let mut widened: HashSet<String> = HashSet::new();
        // Set to true to send the QUIC workers of a source home.
        let mut stop: HashMap<String, Arc<AtomicBool>> = HashMap::new();
        // Judged before the transfer starts, load makes every path look long.
        let mut near: HashSet<String> = HashSet::new();
        let mut no_tcp: HashSet<String> = HashSet::new();
        // Sources that ever got a fast lane, for the report.
        let mut fast: HashSet<String> = HashSet::new();
        let mut ticks = 0u32;
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            let finished: usize = lock(&done).values().map(|d| d.0).sum();
            if finished == total {
                break;
            }
            if finished > last.0 {
                last = (finished, Instant::now());
            }
            ensure!(last.1.elapsed() < STALL, "no data for 10 minutes; run the same command again to continue");
            tokio::select! {
                _ = tick.tick() => {
                    let skip = active.keys().chain(&bad).cloned().collect();
                    ticks += 1;
                    let look = ticks % 4 == 1 || active.is_empty();
                    let mut fresh = if look { self.sources(id, &skip).await } else { vec![] };
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    for peer in active.keys().filter(|p| !widened.contains(*p)).cloned().collect::<Vec<_>>() {
                        let n = lock(&done).get(&peer).map_or(0, |d| d.0);
                        let speed = (n as u64 * BLOCK) as f64 / secs / 1e6;
                        let near = self.conn(&peer).filter(|_| near.contains(&peer) && !no_tcp.contains(&peer));
                        if speed > if near.is_some() { NEAR_SPEED } else { LANE_SPEED } {
                            let mut lanes = vec![];
                            if let Some(c) = &near {
                                for _ in 0..LANES {
                                    match self.open_lane(c, id).await {
                                        Ok(l) => lanes.push((l, c.clone())),
                                        Err(_) => break,
                                    }
                                }
                            }
                            if lanes.is_empty() && near.is_some() {
                                no_tcp.insert(peer.clone());
                                if speed <= LANE_SPEED {
                                    continue;
                                }
                            }
                            widened.insert(peer.clone());
                            if !lanes.is_empty() {
                                fast.insert(peer.clone());
                                if let Some(s) = stop.get(&peer) {
                                    s.store(true, Ordering::Relaxed);
                                }
                                *active.entry(peer.clone()).or_default() += lanes.len();
                                for ((s, lane, keys), c) in lanes {
                                    let cut = Cut::new(&s)?;
                                    let (share, queue, done, p) = (share.clone(), queue.clone(), done.clone(), peer.clone());
                                    let peer = peer.clone();
                                    workers.spawn(async move {
                                        let mut work = tokio::task::spawn_blocking(move || {
                                            lane::pull(s, &lane, &keys, &share,
                                                || lock(&queue).pop_first(),
                                                |n| { lock(&queue).insert(n); },
                                                || arrived(&done, &p))
                                        });
                                        // The source cuts its end too, but it may be the one we just removed.
                                        let r = tokio::select! {
                                            r = &mut work => r,
                                            _ = c.closed() => {
                                                drop(cut);
                                                work.await
                                            }
                                        };
                                        (peer, r.map_err(Into::into).and_then(|r| r).context("fast lane"))
                                    });
                                }
                                continue;
                            }
                            if let Some(p) = self.store.peer(&peer)? {
                                for _ in 1..LANES {
                                    // Fails when only the source can dial us; one lane still works.
                                    let Ok(c) = self.dial(&p).await else { break };
                                    fresh.push((peer.clone(), c));
                                }
                            }
                        }
                    }
                    for (peer, c) in fresh {
                        // An idle Wi-Fi answers late, so on our own network the round trip does not matter.
                        let close = |p: iroh::endpoint::Path| p.rtt() < TCP_RTT || matches!(p.remote_addr(), TransportAddr::Ip(a) if on_lan(a.ip(), &own_nets()));
                        if !active.contains_key(&peer) && c.paths().iter().any(|p| p.is_selected() && close(p)) {
                            near.insert(peer.clone());
                        }
                        *active.entry(peer.clone()).or_default() += PARALLEL;
                        lock(&done).entry(peer.clone()).or_insert((0, Instant::now())).1 = Instant::now();
                        let stop = stop.entry(peer.clone()).or_default().clone();
                        for _ in 0..PARALLEL {
                            let w = pull_worker(c.clone(), id.into(), share.clone(), queue.clone(), done.clone(), peer.clone(), stop.clone());
                            let peer = peer.clone();
                            workers.spawn(async move { (peer, w.await) });
                        }
                    }
                    if look {
                        progress(json!({"blocks": finished, "of": total, "sources": active.len(), "fast_lanes": fast.len(),
                        "MB_per_s": ((finished as u64 * BLOCK) as f64 / secs / 1e4).round() / 100.0}));
                    }
                }
                Some(r) = workers.join_next() => {
                    let (peer, r) = r?;
                    if let Err(e) = r {
                        let text = format!("{e:#}");
                        if text.starts_with("fast lane") {
                            no_tcp.insert(peer.clone());
                        }
                        // Only our own words count, not what a peer put into its error.
                        if text.starts_with("local disk") || text.starts_with("fast lane: local disk") {
                            bail!(text);
                        }
                        let useless = ["do not match", "refused", "stalled"].iter().any(|w| text.contains(w))
                            // Something may block only TCP. QUIC gets its chance before we give up.
                            && text != "fast lane: stalled";
                        if useless && !bad.contains(&peer) {
                            progress(json!({"bad_source": peer, "error": text}));
                        }
                        if useless {
                            bad.insert(peer.clone());
                            let others = active.keys().any(|p| !bad.contains(p));
                            if !others && self.sources(id, &bad).await.is_empty() {
                                bail!("{text}; no other source");
                            }
                        }
                    }
                    if let Some(n) = active.get_mut(&peer) {
                        *n -= 1;
                        // Gone entirely: a later tick may pick it up again after a reconnect.
                        if *n == 0 {
                            active.remove(&peer);
                            widened.remove(&peer);
                            stop.remove(&peer);
                        }
                    }
                }
            }
        }
        let by = lock(&done).clone();
        let secs = started.elapsed().as_secs_f64();
        let named: Value = by
            .into_iter()
            .map(|(p, (n, _))| (self.store.peer(&p).ok().flatten().map_or(p, |x| x.name), json!(n)))
            .collect::<serde_json::Map<_, _>>()
            .into();
        progress(json!({"blocks": total, "seconds": (secs * 100.0).round() / 100.0, "blocks_from": named, "fast_lanes": fast.len(),
            "MB_per_s": ((total as u64 * BLOCK) as f64 / secs.max(0.001) / 1e4).round() / 100.0}));
        Ok(())
    }
}

/// Blocks delivered by each source, and when the last one came.
type Done = HashMap<String, (usize, Instant)>;

struct Claim<'a>(&'a Mutex<HashSet<PathBuf>>, PathBuf);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

async fn pull_worker(
    c: Connection, id: String, share: Arc<Share>, queue: Arc<Mutex<BTreeSet<u64>>>,
    done: Arc<Mutex<Done>>, peer: String, stop: Arc<AtomicBool>,
) -> Result<()> {
    while !stop.load(Ordering::Relaxed) {
        let Some(n) = lock(&queue).pop_first() else { return Ok(()) };
        let one = async {
            let (_, mut r) = call(&c, &Req::Chunk { id: id.clone(), n }).await?;
            let data = r.read_to_end(BLOCK as usize).await?;
            let s = share.clone();
            let good = tokio::task::spawn_blocking(move || s.write_block(n, &data)).await?.context("local disk")?;
            ensure!(good, "blocks do not match their hash (did the files change at the source?)");
            Ok(())
        };
        tokio::pin!(one);
        let result = loop {
            match timeout(Duration::from_secs(10), &mut one).await {
                Ok(r) => break r,
                // Slow is fine as long as the source delivers something.
                Err(_) if lock(&done).get(&peer).is_some_and(|d| d.1.elapsed() > SOURCE_STALL) => {
                    break Err(anyhow!("source stalled"));
                }
                Err(_) => {}
            }
        };
        if let Err(e) = result {
            lock(&queue).insert(n);
            return Err(e);
        }
        arrived(&done, &peer);
    }
    Ok(())
}

fn arrived(done: &Mutex<Done>, peer: &str) {
    if let Some(d) = lock(done).get_mut(peer) {
        *d = (d.0 + 1, Instant::now());
    }
}

/// iroh stays on the path it has until another one is 5 ms faster, so two machines on one LAN could
/// keep talking through a VPN. Here a path inside our own networks always wins. Only paths on
/// which the peer has already answered get here, and the losing ones are closed.
#[derive(Debug)]
struct LanFirst;

impl PathSelector for LanFirst {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let nets = own_nets();
        let ranked: Vec<_> = ctx
            .paths()
            .filter_map(|p| {
                let ip = match p.network_path().remote() {
                    Addr::Ip(a) => Some(a.ip()),
                    _ => None,
                };
                Some((rank(ip, p.stats()?.rtt, &nets), p))
            })
            .collect();
        let mut selection = PathSelection::none();
        let current = ranked.iter().filter(|(_, p)| Some(p.network_path()) == ctx.current()).map(|(r, _)| *r).min();
        if let Some((best, p)) = ranked.iter().min_by_key(|(r, _)| *r)
            && current.is_none_or(|now| best.0 < now.0 || best.1 + SWITCH_RTT <= now.1)
        {
            selection.set(p);
        }
        selection
    }
}

/// Lower is better: our own network, any other address, relay. Then the round trip.
fn rank(ip: Option<IpAddr>, rtt: Duration, nets: &[IpNet]) -> (u8, Duration) {
    match ip {
        Some(ip) => (!on_lan(ip, nets) as u8, if ip.is_ipv4() { rtt + IPV4_MALUS } else { rtt }),
        None => (2, rtt),
    }
}

/// Windows also asks the router for its hardware address, which takes seconds when it does not answer.
/// The other tasks must not wait for that.
fn interfaces() -> Vec<netdev::Interface> {
    tokio::task::block_in_place(netdev::get_interfaces)
}

/// Networks this machine is directly in. Tailscale, WireGuard and other tunnels have no broadcast.
fn own_nets() -> Vec<IpNet> {
    interfaces()
        .iter()
        .filter(|i| i.is_up() && i.is_broadcast() && !i.is_point_to_point())
        .flat_map(|i| i.ip_addrs_with_prefix())
        .collect()
}

/// Of all interfaces, tunnels included.
fn own_ips() -> Vec<IpAddr> {
    interfaces().iter().flat_map(|i| i.ip_addrs()).collect()
}

/// Other machines in our networks, and nodes on this one that talk over loopback.
fn on_lan(ip: IpAddr, nets: &[IpNet]) -> bool {
    ip.is_loopback() || nets.iter().any(|n| n.contains(&ip)) && nets.iter().all(|n| n.addr() != ip)
}

/// The peer has proven one UDP address and names a TCP port. Only a NAT in front of a public IPv4
/// address is a reason for a different number, anywhere else it could be a service of somebody else.
fn lane_allowed(quic: SocketAddr, tcp: u16, nets: &[IpNet], own: &[IpAddr]) -> bool {
    let ip = quic.ip().to_canonical();
    if own.contains(&ip) && !ip.is_loopback() {
        return false;
    }
    let public = match ip {
        IpAddr::V4(ip) => match ip.octets() {
            [0 | 127 | 224.., ..] | [100, 64..=127, ..] | [192, 0, 0, _] | [198, 18 | 19, ..] => false,
            _ => !ip.is_private() && !ip.is_link_local() && !ip.is_documentation(),
        },
        IpAddr::V6(_) => false,
    };
    tcp != 0 && (quic.port() == tcp || public && !nets.iter().any(|n| n.contains(&ip)))
}

/// "host", "1.2.3.4" and "fd7a::1" get our port, "host:123" stays.
fn with_port(a: &str, port: u16) -> String {
    match a.parse::<std::net::IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port).to_string(),
        Err(_) if a.contains(':') => a.into(),
        Err(_) => format!("{a}:{port}"),
    }
}

fn load_key(path: &Path) -> Result<SecretKey> {
    if path.exists() {
        let raw: [u8; 32] = std::fs::read(path)?.try_into().map_err(|_| anyhow!("{} is damaged", path.display()))?;
        return Ok(SecretKey::from_bytes(&raw));
    }
    let key = SecretKey::generate();
    write_private(path, &key.to_bytes())?;
    Ok(key)
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(std::fs::rename(tmp, path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn node(dir: &Path, name: &str) -> Arc<Node> {
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        let addrs = vec!["127.0.0.1".into()];
        // Ports derived from keys collide now and then with this many nodes at once.
        let port = std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
        let cfg = Config { home, name: name.into(), port: Some(port), relay: "none".into(), addrs };
        Node::start(cfg).await.unwrap()
    }

    /// Over loopback only: lanes don't go to this machine's other addresses.
    fn local_invite(n: &Node) -> Ticket {
        let mut t = n.invite(60).unwrap();
        t.peer.addrs.retain(|a| a.starts_with("127."));
        t
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_key_stays_out_even_where_it_was_never_known() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, x) = (node(t.path(), "a").await, node(t.path(), "b").await, node(t.path(), "x").await);
        x.join(a.invite(60).unwrap()).await.unwrap();
        a.remove(&x.id).unwrap();
        b.join(a.invite(60).unwrap()).await.unwrap();
        // Somebody who slept through the removal introduces it.
        b.learn(x.me(), false).unwrap();
        assert!(!b.store.is_member(&x.id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn asking_for_sources_does_not_reveal_the_id() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (node(t.path(), "a").await, node(t.path(), "b").await);
        b.join(a.invite(60).unwrap()).await.unwrap();
        let file = t.path().join("f");
        std::fs::write(&file, b"secret").unwrap();
        let (id, _) = a.share_path(file).await.unwrap();
        assert_eq!(b.sources(&id, &HashSet::new()).await.len(), 1);

        let c = b.conn(&a.id).unwrap();
        let ask = probe(&id, "ask", &a.id, &b.id);
        assert!(!ask.contains(&id));
        let (v, _) = call(&c, &Req::Have { probe: ask.clone() }).await.unwrap();
        // The answer is no copy of the question, so a node without the id cannot pretend.
        assert!(v["have"].is_string() && v["have"] != ask.as_str());
        let (v, _) = call(&c, &Req::Have { probe: id }).await.unwrap();
        assert!(v["have"].is_null());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_member_cannot_choose_our_relay() {
        let t = tempfile::tempdir().unwrap();
        let cfg = Config {
            home: t.path().join("a"),
            name: "a".into(),
            port: None,
            relay: "https://mine.invalid".into(),
            addrs: vec![],
        };
        std::fs::create_dir_all(&cfg.home).unwrap();
        let a = Node::start(cfg).await.unwrap();
        let id = SecretKey::generate().public().to_string();
        let p = Peer { id, name: "x".into(), addrs: vec!["relay:https://other.invalid".into()] };
        assert!(a.dial(&p).await.unwrap_err().to_string().contains("no address known"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removal_ends_requests_already_under_way() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, x) = (node(t.path(), "a").await, node(t.path(), "b").await, node(t.path(), "x").await);
        b.join(a.invite(60).unwrap()).await.unwrap();

        // b opens a second connection, never says hello on it and holds a request back.
        let c = b.dial(&a.me()).await.unwrap();
        let (mut s, mut r) = c.open_bi().await.unwrap();
        let hello = Req::Hello { me: b.me(), boot: "x".into(), peers: vec![x.me()], removed: vec![] };
        let raw = serde_json::to_vec(&hello).unwrap();
        s.write_all(&(raw.len() as u32).to_be_bytes()).await.unwrap();
        s.write_all(&raw[..raw.len() - 1]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        a.remove(&b.id).unwrap();
        let _ = s.write_all(&raw[raw.len() - 1..]).await;
        if let Ok(v) = read_frame::<Value>(&mut r, MAX_FRAME).await {
            assert!(v["error"].is_string(), "{v}");
        }
        timeout(Duration::from_secs(3), c.closed()).await.expect("removal closes every connection");
        assert!(a.store.peers().unwrap().is_empty());
        assert!(!a.store.is_member(&x.id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_key_is_one_member() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (node(t.path(), "a").await, node(t.path(), "b").await);
        b.join(a.invite(60).unwrap()).await.unwrap();
        let key: EndpointId = b.id.parse().unwrap();
        let other = data_encoding_base32(key.as_bytes());
        assert_eq!(canonical(&other).unwrap(), b.id, "iroh reads this spelling as the same key");
        a.learn(Peer { id: other.clone(), name: "alias".into(), addrs: vec![] }, false).unwrap();
        assert_eq!(a.store.peers().unwrap().len(), 1);
        a.remove(&other).unwrap();
        assert!(a.store.peers().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lane_needs_the_right_keys_and_dies_with_membership() {
        use std::io::{Read, Write};
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (node(t.path(), "a").await, node(t.path(), "b").await);
        b.join(local_invite(&a)).await.unwrap();
        let file = t.path().join("f");
        std::fs::write(&file, vec![7; 3_000_000]).unwrap();
        let (id, share) = a.share_path(file).await.unwrap();
        let c = b.conn(&a.id).unwrap();
        let copy = Arc::new(Share::new(share.manifest.clone(), t.path().join("copy")));
        copy.allocate().unwrap();

        // The happy path.
        let (s, lane, keys) = b.open_lane(&c, &id).await.unwrap();
        let (to, todo) = (copy.clone(), Mutex::new(vec![0u64, 1, 2]));
        tokio::task::spawn_blocking(move || lane::pull(s, &lane, &keys, &to, || lock(&todo).pop(), |_| {}, || {}))
            .await
            .unwrap()
            .unwrap();
        assert!(copy.missing().is_empty());

        // Someone who saw the lane id but has other keys gets not a single byte.
        let (mut s, lane, _) = b.open_lane(&c, &id).await.unwrap();
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&lane).unwrap();
        s.write_all(&[&8u32.to_be_bytes()[..], &[1; 24]].concat()).unwrap();
        assert_eq!(s.read(&mut [0; 1]).unwrap_or(0), 0);

        // An open lane does not outlive its owner's membership.
        let (mut s, lane, _) = b.open_lane(&c, &id).await.unwrap();
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&lane).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        a.remove(&b.id).unwrap();
        let started = Instant::now();
        assert_eq!(s.read(&mut [0; 1]).unwrap_or(0), 0);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(b.open_lane(&c, &id).await.is_err());
    }

    #[test]
    fn our_own_network_wins_over_vpn_and_relay() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let ms = Duration::from_millis;
        let nets: Vec<IpNet> = ["192.168.1.7/24", "fd00::7/64"].map(|n| n.parse().unwrap()).into();
        let best_first = [
            (ip("fd00::9"), ms(1)), (ip("192.168.1.9"), ms(1)), (ip("192.168.1.9"), ms(80)),
            (ip("fd7a:115c:a1e0::9"), ms(1)), (ip("100.64.0.9"), ms(1)), (ip("192.168.2.9"), ms(2)), (None, ms(0)),
        ];
        assert!(best_first.map(|(ip, rtt)| rank(ip, rtt, &nets)).is_sorted());

        assert!(on_lan(ip("127.0.0.1").unwrap(), &nets) && !on_lan(ip("192.168.1.7").unwrap(), &nets));
    }

    #[test]
    fn lanes_only_go_to_the_proven_port() {
        let nets: Vec<IpNet> = ["192.168.1.7/24", "9.9.9.1/24", "fd00::7/64", "2001:db8::7/64"].map(|n| n.parse().unwrap()).into();
        let own: Vec<IpAddr> = ["127.0.0.1", "192.168.1.7", "100.64.0.7", "fd00::7", "::1"].map(|n| n.parse().unwrap()).into();
        // Address, allowed with the port of QUIC, allowed with another one.
        for (ip, same, other) in [
            ("8.8.8.8", true, true),
            ("9.9.9.9", true, false), // public, but in our own network
            ("192.168.1.1", true, false),
            ("10.1.2.3", true, false),
            ("172.17.0.1", true, false),
            ("169.254.1.1", true, false),
            ("100.64.0.9", true, false),
            ("100.127.255.1", true, false),
            ("100.128.0.1", true, true),
            ("0.0.0.0", true, false),
            ("224.0.0.1", true, false),
            ("::ffff:10.1.2.3", true, false),
            ("fd00::9", true, false),
            ("fd7a:115c:a1e0::9", true, false),
            ("fe80::9", true, false),
            ("2001:db8::9", true, false),
            ("2606:4700::1", true, false),
            ("127.0.0.1", true, false),
            ("::1", true, false),
            ("192.168.1.7", false, false),
            ("100.64.0.7", false, false),
            ("fd00::7", false, false),
            ("::ffff:192.168.1.7", false, false),
        ] {
            let quic = SocketAddr::new(ip.parse().unwrap(), 47200);
            assert_eq!(lane_allowed(quic, 47200, &nets, &own), same, "{ip}, same port");
            assert_eq!(lane_allowed(quic, 80, &nets, &own), other, "{ip}, other port");
            assert!(!lane_allowed(quic, 0, &nets, &own));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lying_member_cannot_point_a_lane_at_another_service() {
        let t = tempfile::tempdir().unwrap();
        let b = node(t.path(), "b").await;
        let victim = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        victim.set_nonblocking(true).unwrap();
        let port = victim.local_addr().unwrap().port();

        // A member with a proven address that answers everything with a lane to somebody else's port.
        let liar = Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let at = liar.bound_sockets().into_iter().find(|a| a.is_ipv4()).unwrap();
        let p = Peer { id: liar.id().to_string(), name: "liar".into(), addrs: vec![at.to_string()] };
        tokio::spawn(async move {
            while let Some(inc) = liar.accept().await {
                tokio::spawn(async move {
                    let c = inc.await.unwrap();
                    while let Ok((mut s, mut r)) = c.accept_bi().await {
                        let _: Value = read_frame(&mut r, MAX_FRAME).await.unwrap();
                        write_frame(&mut s, &json!({"lane": "00".repeat(16), "port": port, "aes": false})).await.unwrap();
                        s.finish().unwrap();
                    }
                });
            }
        });
        b.learn(p.clone(), true).unwrap();
        let c = b.dial(&p).await.unwrap();
        let e = b.open_lane(&c, &"0".repeat(64)).await.map(|_| ()).unwrap_err();
        assert_eq!(victim.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "nobody may have come");
        assert!(e.to_string().contains("elsewhere"), "{e}");
    }

    /// RFC 4648 base32 without padding, lower case.
    fn data_encoding_base32(b: &[u8]) -> String {
        let bits: String = b.iter().map(|x| format!("{x:08b}")).collect();
        bits.as_bytes()
            .chunks(5)
            .map(|c| {
                let v = u8::from_str_radix(&format!("{:0<5}", std::str::from_utf8(c).unwrap()), 2).unwrap();
                b"abcdefghijklmnopqrstuvwxyz234567"[v as usize] as char
            })
            .collect()
    }
}
