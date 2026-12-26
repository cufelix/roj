//! roj: messages, tasks and bulk data between agents on different machines. See SPEC.md.
mod data;
mod lane;
mod node;
mod setup;
mod store;
#[cfg(windows)]
mod win;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use node::{Config, Node, Ticket};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::{DataRef, Envelope};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

/// Messages, tasks and bulk data between agents on different machines.
///
/// Addresses: agent@node, node (its agent "main"), agent@self, '#room'.
/// Output is one JSON object per line.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// State directory [default: ~/.roj]
    #[arg(long, env = "ROJ_HOME", global = true)]
    home: Option<PathBuf>,
    /// Which agent you are on this node
    #[arg(long = "as", env = "ROJ_AGENT", default_value = "main", global = true)]
    agent: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Set this machine up: service, skill for your agent, and joining if you have a ticket
    Setup {
        /// From `roj invite` on another machine
        ticket: Option<String>,
        /// Name of this machine [default: hostname]
        #[arg(long)]
        name: Option<String>,
        /// UDP and TCP port [default: derived from the node's key, 47100-48099]
        #[arg(long)]
        port: Option<u16>,
        /// Extra HOST[:PORT] others can reach this machine at (repeatable)
        #[arg(long)]
        addr: Vec<String>,
        /// none, n0 (public relays by n0.computer) or the URL of your own iroh relay
        #[arg(long)]
        relay: Option<String>,
        /// Undo the setup, keeping this machine's key and messages
        #[arg(long)]
        remove: bool,
    },
    /// Run the node (stays in the foreground)
    Up {
        /// Name of this machine [default: hostname]
        #[arg(long, env = "ROJ_NAME")]
        name: Option<String>,
        /// UDP and TCP port [default: derived from the node's key, 47100-48099]
        #[arg(long, env = "ROJ_PORT")]
        port: Option<u16>,
        /// Extra HOST[:PORT] others can reach this node at (repeatable)
        #[arg(long)]
        addr: Vec<String>,
        /// none, n0 (public relays by n0.computer) or the URL of your own iroh relay
        #[arg(long, env = "ROJ_RELAY", default_value = "none")]
        relay: String,
        /// Run in the background
        #[cfg(windows)]
        #[arg(long)]
        detach: bool,
    },
    /// Print a one-time ticket that lets one machine in
    Invite {
        /// Valid for this many seconds
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
    },
    /// Join with a ticket ("-" reads it from stdin)
    Join { ticket: String },
    /// Members, whether they are online, and their agents
    Peers,
    /// Remove a node from the mesh for good
    Remove { node: String },
    /// Send a message
    Send {
        to: String,
        /// Text, or "-" for stdin
        body: String,
        /// File, directory or share id to attach (repeatable)
        #[arg(long)]
        data: Vec<String>,
        #[arg(long, default_value = "msg")]
        kind: String,
        #[arg(long, default_value = "")]
        thread: String,
    },
    /// Give another agent a task (send --kind task)
    Task {
        to: String,
        body: String,
        #[arg(long)]
        data: Vec<String>,
    },
    /// Answer a message in its thread. ID may be ID@NODE. KIND: msg accept reject progress done fail cancel
    Reply {
        id: String,
        kind: String,
        #[arg(default_value = "")]
        body: String,
        #[arg(long)]
        data: Vec<String>,
    },
    /// Print unread messages; with --wait block until there is one
    Recv {
        /// Also read this room (repeatable), including what was said before you came
        #[arg(long)]
        room: Vec<String>,
        /// Seconds to wait
        #[arg(long, num_args = 0..=1, default_missing_value = "86400", default_value_t = 0)]
        wait: u64,
    },
    /// Past messages, optionally of one thread
    Log {
        thread: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Tasks and their latest state
    Tasks,
    /// Offer a file or directory without sending a message
    Share { path: String },
    /// Fetch shared data into DIR/<name>; run again to continue after an interruption
    Get {
        id: String,
        dir: PathBuf,
    },
    /// What this node offers
    Shares,
    /// Stop offering (files stay)
    Unshare { id: String },
}

#[tokio::main]
async fn main() {
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let home = match cli.home {
        Some(h) => h,
        None => std::env::home_dir().context("no home directory, set ROJ_HOME")?.join(".roj"),
    };
    let abs = |v: Vec<String>| -> Result<Vec<String>> {
        v.into_iter()
            .map(|d| {
                if is_id(&d) && !Path::new(&d).exists() {
                    return Ok(d);
                }
                Ok(std::path::absolute(&d)?.to_str().context("path is not UTF-8")?.to_string())
            })
            .collect()
    };
    let text = |b: String| -> Result<String> {
        if b != "-" {
            return Ok(b);
        }
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s)
    };
    let mut req = match cli.cmd {
        Cmd::Setup { remove: true, .. } => return setup::remove(&home).await,
        Cmd::Setup { ticket, name, port, addr, relay, .. } => {
            let one = |flag: &str, v: Option<String>| v.map(|v| [format!("--{flag}"), v]).into_iter().flatten();
            let args = one("name", name.map(|n| store::clean_name(&n)))
                .chain(one("port", port.map(|p| p.to_string())))
                .chain(one("relay", relay))
                .chain(addr.into_iter().flat_map(|a| ["--addr".into(), a]))
                .collect();
            return setup::setup(&home, args, ticket).await;
        }
        #[cfg(windows)]
        Cmd::Up { detach: true, .. } => return win::detach(&home),
        Cmd::Up { name, port, addr, relay, .. } => {
            let name = name.unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned());
            // "mac.local" is the machine "mac".
            let name = store::clean_name(name.split('.').next().unwrap_or(&name));
            return serve(Config { home, name, port, relay, addrs: addr }).await;
        }
        Cmd::Invite { ttl } => json!({"cmd": "invite", "ttl": ttl}),
        Cmd::Join { ticket } => json!({"cmd": "join", "ticket": text(ticket)?.trim()}),
        Cmd::Peers => json!({"cmd": "peers"}),
        Cmd::Remove { node } => json!({"cmd": "remove", "node": node}),
        Cmd::Send { to, body, data, kind, thread } => {
            json!({"cmd": "send", "to": to, "body": text(body)?, "data": abs(data)?, "kind": kind, "thread": thread})
        }
        Cmd::Task { to, body, data } => {
            json!({"cmd": "send", "to": to, "body": text(body)?, "data": abs(data)?, "kind": "task"})
        }
        Cmd::Reply { id, kind, body, data } => {
            json!({"cmd": "reply", "id": id, "kind": kind, "body": text(body)?, "data": abs(data)?})
        }
        Cmd::Recv { room, wait } => {
            let rooms: Vec<_> = room.iter().map(|r| format!("#{}", r.trim_start_matches('#'))).collect();
            json!({"cmd": "recv", "rooms": rooms, "wait": wait})
        }
        Cmd::Log { thread, limit } => json!({"cmd": "log", "thread": thread, "limit": limit}),
        Cmd::Tasks => json!({"cmd": "tasks"}),
        Cmd::Share { path } => json!({"cmd": "share", "path": abs(vec![path])?[0]}),
        Cmd::Get { id, dir } => json!({"cmd": "get", "id": id, "dir": std::path::absolute(dir)?}),
        Cmd::Shares => json!({"cmd": "shares"}),
        Cmd::Unshare { id } => json!({"cmd": "unshare", "id": id}),
    };
    req["agent"] = cli.agent.into();
    client(&home, req).await
}

fn is_id(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

// --- local interface: JSON lines on 127.0.0.1, guarded by a token only this user can read

const PENDING_TIME: Duration = Duration::from_secs(5);
/// Local connections that have not shown the token yet.
const MAX_PENDING: usize = 64;

fn prove(token: &str, nonce: &str) -> blake3::Hash {
    blake3::keyed_hash(&blake3::derive_key("roj 1 local interface", token.as_bytes()), nonce.as_bytes())
}

async fn client(home: &Path, req: Value) -> Result<()> {
    ask(home, req, |v| match (&v["progress"], v["ticket"].as_str()) {
        (Value::Null, Some(t)) => {
            println!("{t}");
            eprintln!("\nOn the other machine: roj join TICKET\nWithout roj there yet:\n\n{}", setup::install_lines(t));
        }
        (Value::Null, None) => println!("{v}"),
        (p, _) => eprintln!("{p}"),
    })
    .await
}

/// Sends one request to the local node and hands over its answers.
async fn ask(home: &Path, mut req: Value, mut each: impl FnMut(Value)) -> Result<()> {
    if req["agent"].is_null() {
        req["agent"] = "main".into();
    }
    let hint = "is the node running? start it with: roj up";
    let ipc: Value = serde_json::from_slice(&std::fs::read(home.join("ipc.json")).context(hint)?)?;
    let port = ipc["port"].as_u64().context("bad ipc.json")? as u16;
    let token = ipc["token"].as_str().context("bad ipc.json")?;
    let s = TcpStream::connect(("127.0.0.1", port)).await.context(hint)?;
    let (r, mut w) = s.into_split();
    let mut lines = BufReader::new(r).lines();
    // After a crash somebody else may hold the port. The node proves itself before it hears anything.
    let nonce = node::random_hex::<32>()?;
    w.write_all(format!("{}\n", json!({"nonce": nonce})).as_bytes()).await?;
    let hello = tokio::time::timeout(PENDING_TIME, lines.next_line()).await.context(hint)??;
    let proof: Value = serde_json::from_str(&hello.context(hint)?).context(hint)?;
    let given = blake3::Hash::from_hex(proof["proof"].as_str().unwrap_or("")).ok();
    ensure!(given == Some(prove(token, &nonce)), "port {port} is held by something else; {hint}");
    req["token"] = token.into();
    w.write_all(format!("{req}\n").as_bytes()).await?;
    while let Some(line) = lines.next_line().await? {
        let v: Value = serde_json::from_str(&line)?;
        if v["end"] == true {
            return Ok(());
        }
        if let Some(e) = v["error"].as_str() {
            bail!("{e}");
        }
        each(v);
    }
    bail!("the node stopped before answering")
}

async fn serve(cfg: Config) -> Result<()> {
    std::fs::create_dir_all(&cfg.home)?;
    #[cfg(unix)]
    std::fs::set_permissions(&cfg.home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    #[cfg(windows)]
    win::private_dir(&cfg.home)?;
    let lock = std::fs::File::create(cfg.home.join("lock"))?;
    ensure!(lock.try_lock().is_ok(), "a node already runs with {}", cfg.home.display());
    let home = cfg.home.clone();
    let node = Node::start(cfg).await?;
    let l = TcpListener::bind(("127.0.0.1", 0)).await?;
    let token = node::random_hex::<32>()?;
    let ipc = json!({"port": l.local_addr()?.port(), "token": token});
    node::write_private(&home.join("ipc.json"), ipc.to_string().as_bytes())?;
    eprintln!("roj: {} is up on port {} (UDP and TCP), id {}", node.name, node.port, node.id);
    let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING));
    loop {
        let s = match l.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                eprintln!("local interface: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(slot) = pending.clone().try_acquire_owned() else { continue };
        let (node, token) = (node.clone(), token.clone());
        tokio::spawn(async move {
            // The client is gone if this fails, nobody is left to tell.
            let _ = handle(node, token, s, slot).await;
        });
    }
}

async fn handle(node: Arc<Node>, token: String, s: TcpStream, slot: tokio::sync::OwnedSemaphorePermit) -> Result<()> {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r.take(16 << 20));
    let mut line = String::new();
    tokio::time::timeout(PENDING_TIME, r.read_line(&mut line)).await??;
    let hello: Value = serde_json::from_str(&line)?;
    let proof = prove(&token, hello["nonce"].as_str().context("no nonce")?).to_hex();
    w.write_all(format!("{}\n", json!({"proof": proof.as_str()})).as_bytes()).await?;
    line.clear();
    tokio::time::timeout(PENDING_TIME, r.read_line(&mut line)).await??;
    let req: Value = serde_json::from_str(&line)?;
    // Comparing hashes keeps the comparison constant-time.
    let given = blake3::hash(req["token"].as_str().unwrap_or("").as_bytes());
    ensure!(given == blake3::hash(token.as_bytes()), "bad token");
    drop(slot);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let work = tokio::spawn(async move {
        let end = match command(&node, &req, &tx).await {
            Ok(()) => json!({"end": true}),
            Err(e) => json!({"error": format!("{e:#}")}),
        };
        let _ = tx.send(end);
    });
    let mut byte = [0u8; 1];
    loop {
        tokio::select! {
            v = rx.recv() => match v {
                Some(v) => w.write_all(format!("{v}\n").as_bytes()).await?,
                None => return Ok(()),
            },
            // The client sends nothing more, so this means it quit: stop waiting or fetching.
            _ = r.read(&mut byte) => {
                work.abort();
                return Ok(());
            }
        }
    }
}

type Out = tokio::sync::mpsc::UnboundedSender<Value>;

async fn command(node: &Arc<Node>, req: &Value, out: &Out) -> Result<()> {
    let s = |k: &str| req[k].as_str().unwrap_or("").to_string();
    let list = |k: &str| -> Vec<String> { serde_json::from_value(req[k].clone()).unwrap_or_default() };
    let say = |v: Value| {
        let _ = out.send(v);
    };
    let all = |v: Value| v.as_array().into_iter().flatten().for_each(|x| say(x.clone()));
    let agent = s("agent");
    node.store.touch_agent(&agent)?;
    match s("cmd").as_str() {
        "stop" => {
            say(json!({"stopping": node.name}));
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                std::process::exit(0);
            });
        }
        "invite" => {
            let t = node.invite(req["ttl"].as_u64().unwrap_or(3600).min(30 * 86400))?;
            say(json!({"ticket": encode_ticket(&t)?}));
        }
        "join" => say(node.join(decode_ticket(&s("ticket"))?).await?),
        "peers" => {
            say(json!({"name": node.name, "id": node.id, "self": true, "port": node.port, "agents": node.store.agents()?}));
            all(node.peers_view().await?);
        }
        "remove" => {
            let p = node.find_peer(&s("node"))?;
            node.remove(&p.id)?;
            say(json!({"removed": p.name}));
        }
        "send" => {
            let (to_node, to) = node.resolve(&s("to"))?;
            say(send(node, req, agent, to_node, to, s("thread")).await?);
        }
        "reply" => {
            let id = s("id");
            let (id, from) = match id.split_once('@') {
                Some((id, "self")) => (id, Some(node.id.clone())),
                Some((id, n)) => (id, Some(node.find_peer(n)?.id)),
                None => (&*id, None),
            };
            let (from, m) = node.store.find_msg(id, from.as_deref())?;
            // A room message is answered in the room, my own message goes to whoever got it.
            let (to_node, to) = if m.node.is_empty() || from == node.id { (m.node, m.to) } else { (from, m.from) };
            say(send(node, req, agent, to_node, to, m.thread).await?);
        }
        "recv" => {
            let wait = Duration::from_secs(req["wait"].as_u64().unwrap_or(0));
            let until = tokio::time::Instant::now() + wait;
            let rooms = list("rooms");
            let mut wake = node.changed.subscribe();
            loop {
                wake.borrow_and_update();
                let got = node.store.take(&node.id, &agent, &rooms)?;
                let empty = got.is_empty();
                got.into_iter().for_each(&say);
                if !empty || tokio::time::timeout_at(until, wake.changed()).await.is_err() {
                    break;
                }
            }
        }
        "log" => {
            for (from, env) in node.store.log(req["thread"].as_str(), req["limit"].as_u64().unwrap_or(50) as u32)? {
                say(node.store.show(&node.id, &from, &env)?);
            }
        }
        "tasks" => {
            for (af, a, bf, b) in node.store.tasks()? {
                let (a, b) = (node.store.show(&node.id, &af, &a)?, node.store.show(&node.id, &bf, &b)?);
                say(json!({"id": a["id"], "from": a["from"], "to": a["to"], "task": a["body"],
                    "state": b["kind"], "by": b["from"], "note": if a["id"] == b["id"] { Value::Null } else { b["body"].clone() }}));
            }
        }
        "share" => {
            let (id, sh) = node.share_path(s("path").into()).await?;
            say(json!({"id": id, "name": sh.manifest.name, "size": sh.manifest.size(), "files": sh.manifest.files.len()}));
        }
        "get" => {
            let path = node.fetch(&s("id"), Path::new(&s("dir")), |p| say(json!({"progress": p}))).await?;
            say(json!({"path": path}));
        }
        "shares" => {
            for (id, root) in node.store.shares()? {
                say(json!({"id": id, "path": root}));
            }
        }
        "unshare" => {
            ensure!(node.unshare(&s("id"))?, "no such share");
            say(json!({"ok": true}));
        }
        c => bail!("unknown command {c:?}"),
    }
    Ok(())
}

async fn send(node: &Node, req: &Value, from: String, to_node: String, to: String, thread: String) -> Result<Value> {
    let mut data = vec![];
    for d in req["data"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let (id, sh) = match is_id(d).then(|| node.known_share(d)).transpose()?.flatten() {
            Some(sh) => (d.to_string(), sh),
            None => node.share_path(d.into()).await?,
        };
        data.push(DataRef { id, name: sh.manifest.name.clone(), size: sh.manifest.size() });
    }
    let kind = req["kind"].as_str().unwrap_or("msg");
    node.send(Envelope {
        id: String::new(),
        from,
        node: to_node,
        to,
        thread,
        kind: kind.into(),
        body: req["body"].as_str().unwrap_or("").into(),
        data,
        ts: store::now_ms(),
    })
}

/// Hex keeps tickets safe to paste into any shell or chat.
fn encode_ticket(t: &Ticket) -> Result<String> {
    Ok(format!("roj1{}", serde_json::to_vec(t)?.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

fn decode_ticket(s: &str) -> Result<Ticket> {
    let hex = s.strip_prefix("roj1").context("not a roj ticket")?;
    ensure!(hex.len() % 2 == 0 && hex.is_ascii(), "damaged ticket");
    let raw = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .context("damaged ticket")?;
    serde_json::from_slice(&raw).context("damaged ticket")
}
