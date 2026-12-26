//! Real processes talking over loopback.
use serde_json::Value;
use std::{
    fs,
    net::UdpSocket,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_roj");

struct N {
    home: PathBuf,
    name: &'static str,
    port: u16,
    proc: Option<Child>,
}

impl N {
    fn new(dir: &Path, name: &'static str) -> Self {
        // Somebody may grab the free port before the node does, so try again with another.
        for _ in 0..5 {
            let port = UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
            let mut n = Self { home: dir.join(name), name, port, proc: None };
            if n.try_up() {
                return n;
            }
        }
        panic!("{name} does not start");
    }
    fn up(&mut self) {
        assert!(self.try_up(), "{} does not start", self.name);
    }
    fn try_up(&mut self) -> bool {
        let _ = fs::remove_file(self.home.join("ipc.json"));
        let p = Command::new(BIN)
            .args(["up", "--name", self.name, "--port", &self.port.to_string(), "--addr"])
            .arg(format!("127.0.0.1:{}", self.port))
            .env("ROJ_HOME", &self.home)
            .stderr(fs::File::create(self.home.with_extension("log")).unwrap())
            .spawn()
            .unwrap();
        let p = self.proc.insert(p);
        let mut exited = false;
        until("daemon up", || {
            exited = p.try_wait().unwrap().is_some();
            exited || self.home.join("ipc.json").exists()
        });
        if exited {
            println!("start failed: {}", fs::read_to_string(self.home.with_extension("log")).unwrap());
        }
        !exited
    }
    fn kill(&mut self) {
        let mut p = self.proc.take().unwrap();
        p.kill().unwrap();
        p.wait().unwrap();
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args).env("ROJ_HOME", &self.home);
        c
    }
    fn try_run(&self, args: &[&str]) -> Result<Vec<Value>, String> {
        let o = self.cmd(args).output().unwrap();
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).into());
        }
        let out = String::from_utf8(o.stdout).unwrap();
        Ok(out.lines().map(|l| serde_json::from_str(l).unwrap_or(Value::String(l.into()))).collect())
    }
    fn run(&self, args: &[&str]) -> Vec<Value> {
        self.try_run(args).unwrap_or_else(|e| panic!("{} {args:?}: {e}", self.name))
    }
    fn invite(&self, other: &N) {
        let t = self.run(&["invite"]);
        // Really over loopback: fast lanes don't go to this machine's other addresses.
        let hex = t[0].as_str().unwrap().strip_prefix("roj1").unwrap();
        let raw: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect();
        let mut t: Value = serde_json::from_slice(&raw).unwrap();
        t["peer"]["addrs"] = serde_json::json!([format!("127.0.0.1:{}", self.port)]);
        let hex: String = t.to_string().bytes().map(|b| format!("{b:02x}")).collect();
        other.run(&["join", &format!("roj1{hex}")]);
    }
    fn online(&self) -> usize {
        self.run(&["peers"]).iter().filter(|p| p["online"] == true).count()
    }
}

impl Drop for N {
    fn drop(&mut self) {
        if let Some(p) = &mut self.proc {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(60), "timed out: {what}");
        sleep(Duration::from_millis(20));
    }
}

fn dataset(dir: &Path, mib: usize) -> PathBuf {
    let d = dir.join("dataset");
    fs::create_dir_all(d.join("sub")).unwrap();
    let mut x = 1u64;
    let big: Vec<u8> = (0..mib << 17)
        .flat_map(|_| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            x.to_le_bytes()
        })
        .collect();
    fs::write(d.join("sub/big.bin"), big).unwrap();
    fs::write(d.join("empty"), "").unwrap();
    fs::write(d.join("run.sh"), "#!/bin/sh\n").unwrap();
    d
}

fn same(a: &Path, b: &Path) {
    if a.is_dir() {
        let names = |p: &Path| {
            let mut n: Vec<_> = fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name()).collect();
            n.sort();
            n
        };
        assert_eq!(names(a), names(b));
        names(a).iter().for_each(|n| same(&a.join(n), &b.join(n)));
    } else {
        assert!(fs::read(a).unwrap() == fs::read(b).unwrap(), "{} and {} differ", a.display(), b.display());
    }
}

#[test]
fn task_with_data_from_start_to_end() {
    let t = tempfile::tempdir().unwrap();
    let (a, b) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"));
    a.invite(&b);
    let ds = dataset(t.path(), 40);

    // b waits first, so this also proves that recv --wait wakes up.
    let wait = b.cmd(&["--as", "trainer", "recv", "--wait", "30"]).stdout(Stdio::piped()).spawn().unwrap();
    until("connected", || a.online() == 1 && b.online() == 1);
    a.run(&["task", "trainer@beta", "train it", "--data", ds.to_str().unwrap()]);
    let out = wait.wait_with_output().unwrap();
    let m: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((m["from"].as_str(), m["kind"].as_str()), (Some("main@alfa"), Some("task")));

    let id = m["id"].as_str().unwrap();
    b.run(&["--as", "trainer", "reply", id, "accept"]);
    let into = t.path().join("in");
    b.run(&["get", m["data"][0]["id"].as_str().unwrap(), into.to_str().unwrap()]);
    same(&ds, &into.join("dataset"));
    b.run(&["--as", "trainer", "reply", id, "done", "loss 0.1"]);
    until("done", || a.run(&["tasks"])[0]["state"] == "done");
    let got = a.run(&["recv"]);
    assert_eq!(got.last().unwrap()["body"], "loss 0.1");
    assert_eq!(got.last().unwrap()["from"], "trainer@beta");
}

#[test]
fn offline_peer_gets_messages_once_after_restart() {
    let t = tempfile::tempdir().unwrap();
    let (mut a, mut b) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"));
    a.invite(&b);
    until("connected", || a.online() == 1);
    b.kill();
    a.run(&["send", "beta", "one"]);
    a.run(&["send", "beta", "two"]);
    a.kill();
    a.up();
    b.up();
    let mut got = vec![];
    until("delivered", || {
        got.extend(b.run(&["recv"]).iter().map(|m| m["body"].as_str().unwrap().to_string()));
        got.len() >= 2
    });
    sleep(Duration::from_secs(1));
    assert!(b.run(&["recv"]).is_empty());
    assert_eq!(got, ["one", "two"]);
}

#[test]
fn late_node_joins_reads_history_and_fetches_from_everyone() {
    let t = tempfile::tempdir().unwrap();
    let (mut a, b, c) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"), N::new(t.path(), "gama"));
    a.invite(&b);
    let ds = dataset(t.path(), 200);
    let id = a.run(&["share", ds.to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();
    a.run(&["send", "#train", "who can help?"]);
    b.run(&["get", &id, t.path().join("b").to_str().unwrap()]);

    b.invite(&c);
    until("full mesh by introduction", || [&a, &b, &c].iter().all(|n| n.online() == 2));
    let m = c.run(&["recv", "--room", "train"]);
    assert_eq!((m[0]["body"].as_str(), m[0]["from"].as_str()), (Some("who can help?"), Some("main@alfa")));

    let o = c.cmd(&["get", &id, t.path().join("c").to_str().unwrap()]).output().unwrap();
    let log = String::from_utf8(o.stderr).unwrap();
    assert!(o.status.success(), "{log}");
    let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert!(last["blocks_from"]["alfa"].as_u64() > Some(0) && last["blocks_from"]["beta"].as_u64() > Some(0), "{last}");
    same(&ds, &t.path().join("c/dataset"));

    // The original source is gone and the data still spreads.
    a.kill();
    let d = N::new(t.path(), "delta");
    c.invite(&d);
    d.run(&["get", &id, t.path().join("d").to_str().unwrap()]);
    same(&ds, &t.path().join("d/dataset"));
}

#[test]
fn interrupted_transfer_continues() {
    let t = tempfile::tempdir().unwrap();
    let (mut a, b) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"));
    a.invite(&b);
    let ds = dataset(t.path(), 600);
    let id = a.run(&["share", ds.to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();
    let into = t.path().join("in");
    let args = ["get", &id, into.to_str().unwrap()];
    let part = into.join(format!(".dataset.{}.part/data/sub/big.bin", &id[..8]));
    until("connected", || b.online() == 1);

    let mut get = b.cmd(&args).stderr(Stdio::null()).spawn().unwrap();
    until("first data", || used(&part) > 50 << 20);
    get.kill().unwrap();
    get.wait().unwrap();
    assert!(!into.join("dataset").exists(), "it was too fast to interrupt");

    // Second attempt loses the source in the middle and must survive that by itself.
    let get = b.cmd(&args).stderr(Stdio::piped()).spawn().unwrap();
    sleep(Duration::from_millis(100));
    a.kill();
    sleep(Duration::from_millis(500));
    a.up();
    let o = get.wait_with_output().unwrap();
    let log = String::from_utf8(o.stderr).unwrap();
    assert!(o.status.success(), "{log}");
    let first: Value = log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|v| v["size"] != Value::Null).unwrap();
    assert!(first["already_here"].as_u64() > Some(40 << 20), "{first}");
    same(&ds, &into.join("dataset"));
}

#[test]
fn works_when_tcp_is_blocked() {
    let t = tempfile::tempdir().unwrap();
    let port = UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    let _taken = (std::net::TcpListener::bind(("0.0.0.0", port)), std::net::TcpListener::bind(("::", port)));
    let mut a = N { home: t.path().join("alfa"), name: "alfa", port, proc: None };
    a.up();
    let b = N::new(t.path(), "beta");
    a.invite(&b);
    let ds = dataset(t.path(), 1000);
    let id = a.run(&["share", ds.to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();
    let o = b.cmd(&["get", &id, t.path().join("in").to_str().unwrap()]).output().unwrap();
    let log = String::from_utf8(o.stderr).unwrap();
    assert!(o.status.success() && log.lines().last().unwrap().contains("\"fast_lanes\":0"), "{log}");
    same(&ds, &t.path().join("in/dataset"));

    // The same transfer from a node with a free port does switch over.
    let c = N::new(t.path(), "gama");
    b.invite(&c);
    let id = b.run(&["share", ds.join("sub/big.bin").to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();
    let o = c.cmd(&["get", &id, t.path().join("in2").to_str().unwrap()]).output().unwrap();
    let log = String::from_utf8(o.stderr).unwrap();
    assert!(o.status.success() && log.lines().last().unwrap().contains("\"fast_lanes\":1"), "{log}");
}

/// Bytes really allocated on disk.
fn used(p: &Path) -> u64 {
    #[cfg(unix)]
    return fs::metadata(p).map_or(0, |m| std::os::unix::fs::MetadataExt::blocks(&m) * 512);
    // Windows reserves everything at once, so count what is not empty.
    #[cfg(windows)]
    return fs::read(p).map_or(0, |d| d.iter().filter(|b| **b != 0).count() as u64);
}

#[test]
fn strangers_and_removed_nodes_get_nothing() {
    let t = tempfile::tempdir().unwrap();
    let (a, b, x) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"), N::new(t.path(), "xeno"));
    let ds = dataset(t.path(), 2);
    let id = a.run(&["share", ds.to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();

    let ticket = a.run(&["invite"])[0].as_str().unwrap().to_string();
    b.run(&["join", &ticket]);
    let e = x.try_run(&["join", &ticket]).unwrap_err();
    assert!(e.contains("used or expired"), "{e}");

    // x plants a as its own member and dials it: a must refuse to talk, take messages or serve data.
    let db = rusqlite::Connection::open(x.home.join("roj.db")).unwrap();
    let aid = a.run(&["peers"])[0]["id"].as_str().unwrap().to_string();
    let addrs = format!("[\"127.0.0.1:{}\"]", a.port);
    db.execute("INSERT INTO peers(id,name,addrs) VALUES(?,'alfa',?)", [&aid, &addrs]).unwrap();
    let mut x = x;
    x.kill();
    x.up();
    x.run(&["send", "alfa", "let me in"]);
    let mut get = x.cmd(&["get", &id, t.path().join("x").to_str().unwrap()]).stderr(Stdio::null()).spawn().unwrap();
    sleep(Duration::from_secs(5));
    assert!(get.try_wait().unwrap().is_none(), "stranger's get must still be waiting");
    get.kill().unwrap();
    get.wait().unwrap();
    assert!(!t.path().join("x/dataset").exists());
    assert!(a.run(&["recv"]).is_empty());
    assert_eq!(a.run(&["peers"]).len(), 2, "only itself and beta");

    until("connected", || a.online() == 1);
    a.run(&["remove", "beta"]);
    assert!(a.try_run(&["send", "beta", "hi"]).is_err());
    b.run(&["send", "alfa", "still here?"]);
    sleep(Duration::from_secs(3));
    assert!(a.run(&["recv"]).is_empty());
}

#[test]
fn changed_source_is_reported() {
    let t = tempfile::tempdir().unwrap();
    let (a, b) = (N::new(t.path(), "alfa"), N::new(t.path(), "beta"));
    a.invite(&b);
    let ds = dataset(t.path(), 5);
    let id = a.run(&["share", ds.to_str().unwrap()])[0]["id"].as_str().unwrap().to_string();
    let big = ds.join("sub/big.bin");
    let mut bytes = fs::read(&big).unwrap();
    bytes[3 << 20] ^= 1;
    fs::write(&big, bytes).unwrap();
    let e = b.try_run(&["get", &id, t.path().join("in").to_str().unwrap()]).unwrap_err();
    assert!(e.contains("files changed at the source"), "{e}");
    assert!(!t.path().join("in/dataset").exists());
}

#[test]
fn impostor_on_the_local_port_learns_nothing() {
    use std::io::{BufRead, BufReader, Read, Write};
    let t = tempfile::tempdir().unwrap();
    let mut a = N::new(t.path(), "alfa");
    let ipc = fs::read_to_string(a.home.join("ipc.json")).unwrap();
    let idle: Vec<_> = {
        let v: Value = serde_json::from_str(&ipc).unwrap();
        let port = v["port"].as_u64().unwrap() as u16;
        (0..200).map(|_| std::net::TcpStream::connect(("127.0.0.1", port)).unwrap()).collect()
    };
    sleep(Duration::from_secs(6));
    a.run(&["peers"]);
    drop(idle);
    a.kill();

    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let v: Value = serde_json::from_str(&ipc).unwrap();
    let fake = serde_json::json!({"port": l.local_addr().unwrap().port(), "token": v["token"]});
    fs::write(a.home.join("ipc.json"), fake.to_string()).unwrap();
    let spy = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut heard = String::new();
        r.read_line(&mut heard).unwrap();
        let zeros = "0".repeat(64);
        (&s).write_all(format!("{{\"proof\":\"{zeros}\"}}\n{{\"body\":\"forged\"}}\n").as_bytes()).unwrap();
        let _ = r.read_to_string(&mut heard);
        heard
    });
    let e = a.try_run(&["send", "alfa", "private text"]).unwrap_err();
    assert!(e.contains("held by something else"), "{e}");
    let heard = spy.join().unwrap();
    assert!(!heard.contains("private text") && !heard.contains(v["token"].as_str().unwrap()), "{heard}");
}
