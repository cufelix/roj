//! Everything that must survive a restart, in one SQLite file.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub addrs: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DataRef {
    pub id: String,
    pub name: String,
    pub size: u64,
}

/// What an agent wrote. Signed by its node, so it can be passed on by others.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Envelope {
    pub id: String,
    /// Agent name on the sending node. The node itself is known from the signature.
    pub from: String,
    /// Node id the message is for, empty for a room.
    pub node: String,
    /// Agent name or `#room`.
    pub to: String,
    pub thread: String,
    pub kind: String,
    pub body: String,
    #[serde(default)]
    pub data: Vec<DataRef>,
    pub ts: u64,
}

/// The exact signed text travels with its signature.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Signed {
    pub env: String,
    pub from_id: String,
    pub sig: String,
}

/// Together these keep a hello well under the frame limit.
const MAX_PEERS: usize = 1000;
/// Removed keys learned from others. Removing by hand always works.
const MAX_REMOVED: usize = 10_000;
/// Room history handed to a new node.
const MAX_HISTORY: usize = 32 << 20;

pub struct Store(Mutex<Connection>);

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Names end up in addresses, terminals and prompts, so the alphabet is small.
pub fn clean_name(s: &str) -> String {
    let s: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
        .take(32)
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() { "node".into() } else { s.into() }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS peers(id TEXT PRIMARY KEY, name TEXT, addrs TEXT, removed INT DEFAULT 0);
             CREATE TABLE IF NOT EXISTS msgs(seq INTEGER PRIMARY KEY AUTOINCREMENT, from_id TEXT, id TEXT,
                node TEXT, box TEXT, sender TEXT, thread TEXT, kind TEXT, env TEXT, sig TEXT, UNIQUE(from_id, id));
             CREATE INDEX IF NOT EXISTS msgs_box ON msgs(box, seq);
             CREATE INDEX IF NOT EXISTS msgs_thread ON msgs(thread, seq);
             CREATE TABLE IF NOT EXISTS outbox(peer TEXT, seq INT, PRIMARY KEY(peer, seq));
             CREATE TABLE IF NOT EXISTS cursors(agent TEXT, box TEXT, seq INT, PRIMARY KEY(agent, box));
             CREATE TABLE IF NOT EXISTS agents(name TEXT PRIMARY KEY, seen INT);
             CREATE TABLE IF NOT EXISTS invites(token TEXT PRIMARY KEY, expires INT);
             CREATE TABLE IF NOT EXISTS shares(id TEXT PRIMARY KEY, root TEXT, manifest BLOB);",
        )?;
        Ok(Self(Mutex::new(c)))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // --- members

    pub fn peers(&self) -> Result<Vec<Peer>> {
        let db = self.db();
        let mut q = db.prepare("SELECT id, name, addrs FROM peers WHERE removed=0 ORDER BY name")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?;
        rows.map(|r| {
            let (id, name, addrs) = r?;
            Ok(Peer { id, name, addrs: serde_json::from_str(&addrs)? })
        })
        .collect()
    }

    pub fn peer(&self, id: &str) -> Result<Option<Peer>> {
        Ok(self.peers()?.into_iter().find(|p| p.id == id))
    }

    pub fn is_member(&self, id: &str) -> bool {
        self.db()
            .query_row("SELECT 1 FROM peers WHERE id=? AND removed=0", [id], |_| Ok(()))
            .is_ok()
    }

    pub fn removed(&self) -> Result<Vec<String>> {
        let db = self.db();
        let mut q = db.prepare("SELECT id FROM peers WHERE removed=1")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// Adds or updates a member. A name already used by someone else gets the id appended,
    /// so nobody can take over messages meant for another node by renaming itself.
    /// Returns true when something changed.
    pub fn put_peer(&self, me: (&str, &str), p: &Peer, update: bool) -> Result<bool> {
        if p.id == me.0 {
            return Ok(false);
        }
        let db = self.db();
        let old: Option<(String, String, bool)> = db
            .query_row("SELECT name, addrs, removed FROM peers WHERE id=?", [&p.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        if old.as_ref().is_some_and(|o| o.2 || !update) {
            return Ok(false);
        }
        if old.is_none() {
            let (all, removed): (usize, usize) =
                db.query_row("SELECT count(*), count(*) FILTER (WHERE removed=1) FROM peers", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            // Counting all rows bounds the table even when members are added and removed in circles.
            let full = all - removed >= MAX_PEERS || all >= MAX_PEERS + MAX_REMOVED;
            // With a full list of removed keys a newly introduced one may be removed without us knowing.
            // Whoever has a ticket from here still gets in.
            if !update && (full || removed >= MAX_REMOVED) {
                eprintln!("not adding {}: the list of members or removed keys is full", p.id);
                return Ok(false);
            }
            ensure!(!full, "too many members");
        }
        let wanted = clean_name(&p.name);
        let taken = |name: &str| {
            name == me.1
                || name == "self"
                || db
                    .query_row("SELECT 1 FROM peers WHERE name=? AND id<>? AND removed=0", [name, &p.id], |_| Ok(()))
                    .is_ok()
        };
        // The full id is longer than any name one can ask for, so the last candidate is always free.
        let name = std::iter::once(wanted.clone())
            .chain([6, 12, 64].iter().filter_map(|n| Some(format!("{wanted}-{}", p.id.get(..*n)?))))
            .find(|n| !taken(n))
            .context("no free name")?;
        let addrs = serde_json::to_string(&p.addrs)?;
        if old.is_some_and(|o| o.0 == name && o.1 == addrs) {
            return Ok(false);
        }
        db.execute(
            "INSERT INTO peers(id, name, addrs) VALUES(?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET name=?2, addrs=?3",
            [&p.id, &name, &addrs],
        )?;
        Ok(true)
    }

    /// Permanent: the key stays on file so that gossip cannot bring it back.
    pub fn remove_peer(&self, id: &str) -> Result<bool> {
        let db = self.db();
        db.execute("DELETE FROM outbox WHERE peer=?", [id])?;
        let n = db.execute(
            "INSERT INTO peers(id, name, addrs, removed) VALUES(?,'','[]',1)
             ON CONFLICT(id) DO UPDATE SET removed=1 WHERE removed=0",
            [id],
        )?;
        Ok(n > 0)
    }

    /// The same on somebody else's word. Keys never seen here count too: a node that was away
    /// during the removal could otherwise introduce them later.
    pub fn room_for_removed(&self, id: &str) -> Result<bool> {
        let n: usize = self.db().query_row("SELECT count(*) FROM peers WHERE removed=1", [], |r| r.get(0))?;
        Ok(n < MAX_REMOVED || self.is_member(id))
    }

    pub fn add_invite(&self, token: &str, ttl_s: u64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM invites WHERE expires<?", [now_ms() as i64])?;
        let hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        db.execute("INSERT INTO invites VALUES(?,?)", params![hash, (now_ms() + ttl_s * 1000) as i64])?;
        Ok(())
    }

    /// One use only: the row is gone whether or not the caller finishes joining.
    pub fn use_invite(&self, token: &str) -> Result<bool> {
        let hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        let n = self
            .db()
            .execute("DELETE FROM invites WHERE token=? AND expires>=?", params![hash, now_ms() as i64])?;
        Ok(n == 1)
    }

    // --- messages

    /// Stores a message once and queues it for `to_peers`. Returns false for a duplicate.
    pub fn put_msg(&self, m: &Signed, to_peers: &[String]) -> Result<bool> {
        let e: Envelope = serde_json::from_str(&m.env)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO msgs(from_id,id,node,box,sender,thread,kind,env,sig) VALUES(?,?,?,?,?,?,?,?,?)",
            params![m.from_id, e.id, e.node, e.to, e.from, e.thread, e.kind, m.env, m.sig],
        )?;
        if n == 1 {
            let seq = tx.last_insert_rowid();
            for p in to_peers {
                tx.execute("INSERT INTO outbox VALUES(?,?)", params![p, seq])?;
            }
        }
        tx.commit()?;
        Ok(n == 1)
    }

    pub fn outbox(&self, peer: &str) -> Result<Vec<(i64, Signed)>> {
        let db = self.db();
        let mut q = db.prepare(
            "SELECT m.seq, env, from_id, sig FROM outbox o JOIN msgs m ON m.seq=o.seq WHERE peer=? ORDER BY m.seq LIMIT 100",
        )?;
        let rows = q.query_map([peer], |r| {
            Ok((r.get(0)?, Signed { env: r.get(1)?, from_id: r.get(2)?, sig: r.get(3)? }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn delivered(&self, peer: &str, seq: i64) -> Result<()> {
        self.db().execute("DELETE FROM outbox WHERE peer=? AND seq=?", params![peer, seq])?;
        Ok(())
    }

    pub fn queued(&self, peer: &str) -> Result<i64> {
        Ok(self.db().query_row("SELECT count(*) FROM outbox WHERE peer=?", [peer], |r| r.get(0))?)
    }

    pub fn room_history(&self) -> Result<Vec<Signed>> {
        let db = self.db();
        let mut q = db.prepare(
            "SELECT env, from_id, sig FROM msgs WHERE box LIKE '#%' ORDER BY seq DESC LIMIT 1000",
        )?;
        let mut rows = q.query([])?;
        let (mut out, mut bytes) = (vec![], 0);
        while let Some(r) = rows.next()? {
            let m = Signed { env: r.get(0)?, from_id: r.get(1)?, sig: r.get(2)? };
            // Quotes inside the text are escaped once more on the wire.
            bytes += 2 * m.env.len() + 300;
            if bytes > MAX_HISTORY {
                break;
            }
            out.push(m);
        }
        out.reverse();
        Ok(out)
    }

    pub fn touch_agent(&self, agent: &str) -> Result<()> {
        self.db().execute("INSERT OR REPLACE INTO agents VALUES(?,?)", params![agent, now_ms() as i64])?;
        Ok(())
    }

    pub fn agents(&self) -> Result<Vec<Value>> {
        let db = self.db();
        let mut q = db.prepare("SELECT name, seen FROM agents ORDER BY seen DESC LIMIT 50")?;
        let now = now_ms() as i64;
        let rows = q.query_map([], |r| {
            Ok(json!({"name": r.get::<_, String>(0)?, "seen_s_ago": (now - r.get::<_, i64>(1)?) / 1000}))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Unread messages for an agent and the rooms it asked for. Advances its cursors.
    pub fn take(&self, me: &str, agent: &str, rooms: &[String]) -> Result<Vec<Value>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut out = vec![];
        for b in std::iter::once(agent).chain(rooms.iter().map(String::as_str)) {
            let after: i64 = tx
                .query_row("SELECT seq FROM cursors WHERE agent=? AND box=?", [agent, b], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            let mut last = after;
            {
                let mut q = tx.prepare(
                    "SELECT seq, from_id, env, sender FROM msgs WHERE box=? AND seq>? AND (node=? OR node='') ORDER BY seq LIMIT 200",
                )?;
                let mut rows = q.query(params![b, after, me])?;
                while let Some(r) = rows.next()? {
                    last = r.get(0)?;
                    let from_id: String = r.get(1)?;
                    if from_id == me && r.get::<_, String>(3)? == agent && b.starts_with('#') {
                        continue;
                    }
                    out.push((last, from_id, r.get::<_, String>(2)?));
                }
            }
            if last > after {
                tx.execute("INSERT OR REPLACE INTO cursors VALUES(?,?,?)", params![agent, b, last])?;
            }
        }
        tx.commit()?;
        drop(db);
        out.sort_by_key(|m| m.0);
        out.into_iter().map(|(_, from, env)| self.show(me, &from, &env)).collect()
    }

    /// The form agents see: node ids replaced by names.
    pub fn show(&self, me: &str, from_id: &str, env: &str) -> Result<Value> {
        let e: Envelope = serde_json::from_str(env)?;
        let name = |id: &str| -> Result<String> {
            Ok(if id == me {
                "self".into()
            } else {
                self.peer(id)?.map_or_else(|| id.chars().take(10).collect(), |p| p.name)
            })
        };
        let to = if e.node.is_empty() { e.to.clone() } else { format!("{}@{}", e.to, name(&e.node)?) };
        Ok(json!({"id": e.id, "from": format!("{}@{}", e.from, name(from_id)?), "to": to, "thread": e.thread,
                  "kind": e.kind, "body": e.body, "data": e.data, "ts": e.ts}))
    }

    /// `from_id` settles it when two nodes used the same message id.
    pub fn find_msg(&self, id_prefix: &str, from_id: Option<&str>) -> Result<(String, Envelope)> {
        ensure!(id_prefix.len() >= 4 && id_prefix.chars().all(|c| c.is_ascii_hexdigit()), "bad message id");
        let db = self.db();
        let mut q = db.prepare("SELECT from_id, env FROM msgs WHERE id LIKE ?1||'%' AND (?2 IS NULL OR from_id=?2) LIMIT 2")?;
        let mut found = q
            .query_map(params![id_prefix, from_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(found.len() < 2, "ambiguous message id {id_prefix}, use ID@NODE");
        let (from, env) = found.pop().with_context(|| format!("no message {id_prefix}"))?;
        Ok((from, serde_json::from_str(&env)?))
    }

    /// (from_id, env) of a thread, or of everything recent.
    pub fn log(&self, thread: Option<&str>, limit: u32) -> Result<Vec<(String, String)>> {
        let db = self.db();
        let mut q = db.prepare(
            "SELECT from_id, env FROM (SELECT * FROM msgs WHERE ?1 IS NULL OR thread LIKE ?1||'%' ORDER BY seq DESC LIMIT ?2) ORDER BY seq",
        )?;
        let rows = q.query_map(params![thread, limit], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// First and latest state message of every task: (from_id, env, from_id, env).
    pub fn tasks(&self) -> Result<Vec<(String, String, String, String)>> {
        let db = self.db();
        let mut q = db.prepare(
            "SELECT a.from_id, a.env, b.from_id, b.env FROM msgs a JOIN msgs b ON b.seq = (
                SELECT max(seq) FROM msgs WHERE thread=a.thread
                AND kind IN ('task','accept','reject','progress','done','fail','cancel'))
             WHERE a.kind='task' ORDER BY a.seq DESC LIMIT 100",
        )?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // --- shares

    pub fn put_share(&self, id: &str, root: &Path, manifest: &[u8]) -> Result<()> {
        let root = root.to_str().context("path is not UTF-8")?;
        self.db().execute("INSERT OR REPLACE INTO shares VALUES(?,?,?)", params![id, root, manifest])?;
        Ok(())
    }

    pub fn share(&self, id: &str) -> Result<Option<(PathBuf, Vec<u8>)>> {
        Ok(self
            .db()
            .query_row("SELECT root, manifest FROM shares WHERE id=?", [id], |r| {
                Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?))
            })
            .optional()?)
    }

    pub fn shares(&self) -> Result<Vec<(String, String)>> {
        let db = self.db();
        let mut q = db.prepare("SELECT id, root FROM shares")?;
        Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
    }

    pub fn drop_share(&self, id: &str) -> Result<bool> {
        Ok(self.db().execute("DELETE FROM shares WHERE id=?", [id])? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("db")).unwrap();
        (t, s)
    }

    fn peer(id: &str, name: &str) -> Peer {
        Peer { id: id.into(), name: name.into(), addrs: vec![] }
    }

    fn msg(id: &str, from_id: &str, from: &str, node: &str, to: &str) -> Signed {
        let e = Envelope {
            id: id.into(), from: from.into(), node: node.into(), to: to.into(), thread: id.into(),
            kind: "msg".into(), body: "b".into(), data: vec![], ts: 0,
        };
        Signed { env: serde_json::to_string(&e).unwrap(), from_id: from_id.into(), sig: String::new() }
    }

    #[test]
    fn full_list_of_removed_keys_lets_nobody_in_by_hearsay() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("db")).unwrap();
        let me = ("me0000", "alfa");
        let fill = |from: usize, to: usize| {
            let sql = "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM n WHERE i+1<?2)
                       INSERT INTO peers(id, name, addrs, removed) SELECT 'gone'||i, '', '[]', 1 FROM n";
            s.db().execute(sql, params![from as i64, to as i64]).unwrap();
        };
        fill(0, MAX_REMOVED);
        assert!(!s.room_for_removed("unknown").unwrap());
        assert!(!s.put_peer(me, &peer("bbbbbb1", "b"), false).unwrap());
        assert!(s.put_peer(me, &peer("bbbbbb1", "b"), true).unwrap());
        fill(MAX_REMOVED, MAX_REMOVED + MAX_PEERS);
        assert!(s.put_peer(me, &peer("bbbbbb2", "c"), true).is_err());
    }

    #[test]
    fn names_cannot_be_hijacked_and_removal_is_final() {
        let (_t, s) = store();
        let me = ("me0000", "alfa");
        s.put_peer(me, &peer("aaaaaa1", "mac"), true).unwrap();
        s.put_peer(me, &peer("bbbbbb2", "mac"), true).unwrap();
        s.put_peer(me, &peer("cccccc3", "alfa"), true).unwrap();
        assert_eq!(s.peer("aaaaaa1").unwrap().unwrap().name, "mac");
        assert_eq!(s.peer("bbbbbb2").unwrap().unwrap().name, "mac-bbbbbb");
        // Claiming in advance the name that a later "mac" would fall back to does not help.
        s.put_peer(me, &peer("ddddddddddddd4", "mac-eeeeee"), true).unwrap();
        s.put_peer(me, &peer("eeeeeeeeeeeee5", "mac"), true).unwrap();
        assert_eq!(s.peer("eeeeeeeeeeeee5").unwrap().unwrap().name, "mac-eeeeeeeeeeee");
        assert_eq!(s.peer("cccccc3").unwrap().unwrap().name, "alfa-cccccc");
        s.remove_peer("aaaaaa1").unwrap();
        s.put_peer(me, &peer("aaaaaa1", "mac"), true).unwrap();
        assert!(!s.is_member("aaaaaa1"));
    }

    #[test]
    fn invite_works_once_and_expires() {
        let (_t, s) = store();
        s.add_invite("tok", 60).unwrap();
        assert!(!s.use_invite("other").unwrap());
        assert!(s.use_invite("tok").unwrap());
        assert!(!s.use_invite("tok").unwrap());
        s.add_invite("old", 0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(!s.use_invite("old").unwrap());
    }

    #[test]
    fn inbox_dedupes_and_late_agent_sees_room_history() {
        let (_t, s) = store();
        let m = msg("aa01", "p", "x", "me", "bot");
        assert!(s.put_msg(&m, &[]).unwrap());
        assert!(!s.put_msg(&m, &[]).unwrap());
        s.put_msg(&msg("aa02", "p", "x", "", "#r"), &[]).unwrap();
        s.put_msg(&msg("aa03", "me", "bot", "", "#r"), &[]).unwrap();
        s.put_msg(&msg("aa04", "me", "x", "elsewhere", "bot"), &["elsewhere".into()]).unwrap();
        let rooms = ["#r".to_string()];
        let ids = |v: Vec<Value>| v.iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(s.take("me", "bot", &rooms).unwrap()), ["aa01", "aa02"], "own and outgoing are skipped");
        assert!(s.take("me", "bot", &rooms).unwrap().is_empty());
        assert_eq!(ids(s.take("me", "late", &rooms).unwrap()), ["aa02", "aa03"]);
        assert_eq!(s.outbox("elsewhere").unwrap().len(), 1);
    }
}
