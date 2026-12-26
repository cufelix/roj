//! Shares: a file or directory cut into 1 MiB blocks and named by the hash of its manifest.
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

pub const BLOCK: u64 = 1 << 20;
/// Enough for about 1 TB in one share.
pub const MAX_MANIFEST: usize = 64 << 20;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FileEntry {
    /// Relative, `/` separated. Empty when the share is a single file.
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub exec: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Manifest {
    pub v: u8,
    pub name: String,
    pub files: Vec<FileEntry>,
    /// Hex BLAKE3 of every block of the concatenated files.
    pub blocks: Vec<String>,
}

/// A manifest bound to the place on disk where its files live.
pub struct Share {
    pub manifest: Manifest,
    pub root: PathBuf,
    offsets: Vec<u64>,
    /// Summing a million files for every block would be slow.
    size: u64,
    /// The file written last, by its number. On Windows a virus scan follows a close after writing, and opening and
    /// closing for each block took most of the time of a transfer.
    writing: Mutex<Option<(usize, Arc<File>)>>,
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.len() <= 255
        && !s.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
        && (cfg!(not(windows)) || windows_name(s))
}

/// Windows drops dots and spaces at the end, so "CLAUDE.md." would become the real thing,
/// and opens a device instead of a file for names like NUL or com1.txt.
fn windows_name(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n));
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str());
    !s.ends_with(['.', ' ']) && !s.contains(['<', '>', '"', '|', '?', '*']) && !device && !numbered("COM") && !numbered("LPT")
}

/// Windows answers with `\\?\C:\dir`, which many programs do not understand.
pub fn canonical(p: &Path) -> std::io::Result<PathBuf> {
    let full = fs::canonicalize(p)?;
    let short = full.to_str().and_then(|s| s.strip_prefix(r"\\?\")).filter(|s| s.as_bytes().get(1) == Some(&b':'));
    Ok(short.map(PathBuf::from).unwrap_or(full))
}

/// Names that tools and agents read by themselves must not appear in a directory by surprise.
fn safe_share_name(s: &str) -> bool {
    let low = s.to_lowercase();
    // Also CLAUDE.local.md, AGENTS.override.md and whatever comes next.
    let instructions = low.ends_with(".md") && ["claude", "agent", "gemini"].iter().any(|a| low.starts_with(a));
    valid_name(s) && !s.starts_with('.') && !instructions
}

impl Manifest {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn encode(&self) -> Result<(String, Vec<u8>)> {
        let raw = serde_json::to_vec(self)?;
        Ok((blake3::hash(&raw).to_hex().to_string(), raw))
    }

    /// Parse bytes that came from another machine. Nothing in them is trusted.
    pub fn decode(id: &str, raw: &[u8]) -> Result<Self> {
        ensure!(blake3::hash(raw).to_hex().as_str() == id, "manifest does not match its id");
        let m: Self = serde_json::from_slice(raw).context("bad manifest")?;
        ensure!(m.v == 1, "unsupported manifest version {}", m.v);
        ensure!(safe_share_name(&m.name), "unsafe share name {:?}", m.name);
        let single = m.files.len() == 1 && m.files[0].path.is_empty();
        let mut seen = HashSet::new();
        let mut total = 0u64;
        for f in &m.files {
            ensure!(single || f.path.split('/').all(valid_name), "it contains {:?}, a name this system cannot store safely", f.path);
            ensure!(seen.insert(&f.path), "duplicate path {:?}", f.path);
            total = total.checked_add(f.size).context("size overflow")?;
        }
        ensure!(m.blocks.len() as u64 == total.div_ceil(BLOCK), "wrong number of blocks");
        Ok(m)
    }
}

impl Share {
    pub fn new(manifest: Manifest, root: PathBuf) -> Self {
        let mut at = 0;
        let offsets = manifest
            .files
            .iter()
            .map(|f| {
                let start = at;
                at += f.size;
                start
            })
            .collect();
        Self { size: manifest.size(), manifest, root, offsets, writing: Mutex::default() }
    }

    fn path(&self, i: usize) -> PathBuf {
        let rel = &self.manifest.files[i].path;
        if rel.is_empty() { self.root.clone() } else { self.root.join(rel) }
    }

    /// Calls `f(file_number, offset_in_file, range_in_block)` for every file piece inside a block.
    fn pieces(
        &self,
        block: u64,
        mut f: impl FnMut(usize, u64, std::ops::Range<usize>) -> Result<()>,
    ) -> Result<()> {
        let size = self.size;
        let start = block.checked_mul(BLOCK).filter(|s| *s < size).context("no such block")?;
        let end = (start + BLOCK).min(size);
        let first = self.offsets.partition_point(|o| *o <= start) - 1;
        for i in first..self.offsets.len() {
            let (o, len) = (self.offsets[i], self.manifest.files[i].size);
            if o >= end {
                break;
            }
            let (a, b) = (start.max(o), end.min(o + len));
            if a < b {
                f(i, a - o, (a - start) as usize..(b - start) as usize)?;
            }
        }
        Ok(())
    }

    /// Zero for a block that does not exist.
    pub fn block_len(&self, block: u64) -> usize {
        self.size.saturating_sub(block.saturating_mul(BLOCK)).min(BLOCK) as usize
    }

    pub fn read_block(&self, block: u64) -> Result<Vec<u8>> {
        let mut buf = vec![0; self.block_len(block)];
        self.read_into(block, &mut buf)?;
        Ok(buf)
    }

    /// `buf` has to be `block_len` long.
    pub fn read_into(&self, block: u64, buf: &mut [u8]) -> Result<()> {
        self.pieces(block, |i, at, range| {
            let path = self.path(i);
            let mut f = File::open(&path).with_context(|| format!("open {}", path.display()))?;
            f.seek(SeekFrom::Start(at))?;
            f.read_exact(&mut buf[range]).with_context(|| format!("{} changed", path.display()))
        })
    }

    /// Verifies a received block and writes it. Returns false when the hash does not match.
    pub fn write_block(&self, block: u64, data: &[u8]) -> Result<bool> {
        if !self.matches(block, data) {
            return Ok(false);
        }
        self.pieces(block, |i, at, range| Ok(write_at(&*self.writer(i)?, &data[range], at)?))?;
        Ok(true)
    }

    fn last_written(&self) -> MutexGuard<'_, Option<(usize, Arc<File>)>> {
        self.writing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn writer(&self, i: usize) -> Result<Arc<File>> {
        let last = self.last_written().clone();
        if let Some((n, f)) = last && n == i {
            return Ok(f);
        }
        let f = Arc::new(OpenOptions::new().write(true).open(self.path(i))?);
        // Closed only at the end, without the lock, because it may take long.
        // Elsewhere closing costs nothing, and it makes macOS start writing to disk in time.
        let _old = cfg!(windows).then(|| self.last_written().replace((i, f.clone())));
        Ok(f)
    }

    pub fn matches(&self, block: u64, data: &[u8]) -> bool {
        data.len() == self.block_len(block) && self.manifest.blocks.get(block as usize).map(String::as_str)
            == Some(blake3::hash(data).to_hex().as_str())
    }

    /// Blocks that are not on disk yet. After a crash this is the only truth we rely on.
    pub fn missing(&self) -> Vec<u64> {
        (0..self.manifest.blocks.len() as u64)
            .into_par_iter()
            .filter(|b| !self.read_block(*b).is_ok_and(|d| self.matches(*b, &d)))
            .collect()
    }

    /// Creates empty files of the final size. `create_new` catches names that differ
    /// on the sender but collide here (case-insensitive disks).
    pub fn allocate(&self) -> Result<()> {
        for (i, e) in self.manifest.files.iter().enumerate() {
            let p = self.path(i);
            fs::create_dir_all(p.parent().context("no parent")?)?;
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&p)
                .with_context(|| format!("create {}", p.display()))?;
            f.set_len(e.size)?;
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        // Windows does not rename a folder with an open file inside.
        self.last_written().take();
        for (i, _e) in self.manifest.files.iter().enumerate() {
            let f = OpenOptions::new().write(true).open(self.path(i))?;
            #[cfg(unix)]
            if _e.exec {
                use std::os::unix::fs::PermissionsExt;
                let mode = f.metadata()?.permissions().mode();
                f.set_permissions(fs::Permissions::from_mode(mode | (mode & 0o444) >> 2))?;
            }
            f.sync_all()?;
        }
        Ok(())
    }
}

/// Several lanes share the file, so its own position must not be used.
fn write_at(f: &File, data: &[u8], at: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(f, data, at);
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < data.len() {
            match std::os::windows::fs::FileExt::seek_write(f, &data[done..], at + done as u64)? {
                0 => return Err(std::io::ErrorKind::WriteZero.into()),
                n => done += n,
            }
        }
        Ok(())
    }
}

fn is_exec(_m: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        _m.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    false
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<FileEntry>) -> Result<()> {
    let mut items = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    items.sort_by_key(|e| e.file_name());
    for e in items {
        let name = e.file_name().into_string().map_err(|n| anyhow::anyhow!("name is not UTF-8: {n:?}"))?;
        ensure!(valid_name(&name), "name not portable: {name:?}");
        let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let meta = fs::metadata(e.path()).with_context(|| format!("stat {path}"))?;
        if meta.is_dir() {
            ensure!(!e.file_type()?.is_symlink(), "symlink to a directory: {path}");
            walk(&e.path(), &path, out)?;
        } else if meta.is_file() {
            out.push(FileEntry { path, size: meta.len(), exec: is_exec(&meta) });
        } else {
            bail!("not a regular file: {path}");
        }
    }
    Ok(())
}

/// Hashes a file or directory on all cores.
pub fn build(path: &Path) -> Result<Share> {
    let root = canonical(path).with_context(|| format!("no such path {}", path.display()))?;
    let name = match root.components().next_back() {
        Some(Component::Normal(n)) => n.to_str().context("name is not UTF-8")?.to_string(),
        _ => bail!("cannot share {}", root.display()),
    };
    ensure!(safe_share_name(&name), "cannot share under the name {name:?}, put it into a folder or rename it");
    let meta = fs::metadata(&root)?;
    let mut files = vec![];
    if meta.is_dir() {
        walk(&root, "", &mut files)?;
    } else {
        files.push(FileEntry { path: String::new(), size: meta.len(), exec: is_exec(&meta) });
    }
    let mut share = Share::new(Manifest { v: 1, name, files, blocks: vec![] }, root);
    let n = share.manifest.size().div_ceil(BLOCK);
    let blocks = (0..n)
        .into_par_iter()
        .map(|b| Ok(blake3::hash(&share.read_block(b)?).to_hex().to_string()))
        .collect::<Result<Vec<_>>>()?;
    share.manifest.blocks = blocks;
    Ok(share)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(dir: &Path) {
        fs::create_dir_all(dir.join("sub")).unwrap();
        let big: Vec<u8> = (0..2_500_000u32).flat_map(|i| (i as u8 ^ (i >> 8) as u8).to_le_bytes()).collect();
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join("empty"), b"").unwrap();
        fs::write(dir.join("sub/big"), big).unwrap();
        fs::write(dir.join("z"), b"tail").unwrap();
    }

    #[test]
    fn roundtrip_and_resume() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        sample(&src);
        let a = build(&src).unwrap();
        let (id, raw) = a.manifest.encode().unwrap();
        let b = Share::new(Manifest::decode(&id, &raw).unwrap(), t.path().join("dst"));
        b.allocate().unwrap();
        assert_eq!(b.missing(), vec![0, 1, 2]);
        assert!(!b.write_block(0, b"garbage").unwrap());
        assert!(b.write_block(1, &a.read_block(1).unwrap()).unwrap());
        assert_eq!(b.missing(), vec![0, 2], "only unfinished blocks are fetched again");
        for i in [0, 2] {
            b.write_block(i, &a.read_block(i).unwrap()).unwrap();
        }
        assert!(b.missing().is_empty());
        for f in ["a.txt", "empty", "sub/big", "z"] {
            assert_eq!(fs::read(src.join(f)).unwrap(), fs::read(t.path().join("dst").join(f)).unwrap());
        }
        assert!(a.read_block(3).is_err() && a.read_block(u64::MAX).is_err());
    }

    #[test]
    fn parallel_writes_land_in_place_and_leave_nothing_open() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        sample(&src);
        for i in 0..40u8 {
            fs::write(src.join(format!("part{i}")), vec![i; 700_000]).unwrap();
        }
        let a = build(&src).unwrap();
        let part = t.path().join("part");
        let b = Share::new(a.manifest.clone(), part.clone());
        b.allocate().unwrap();
        (0..a.manifest.blocks.len() as u64).into_par_iter().for_each(|n| {
            assert!(b.write_block(n, &a.read_block(n).unwrap()).unwrap());
        });
        b.finish().unwrap();
        // Windows refuses this while a file inside is open.
        fs::rename(&part, t.path().join("dst")).unwrap();
        let c = Share::new(a.manifest.clone(), t.path().join("dst"));
        assert!(c.missing().is_empty());
    }

    #[test]
    fn hostile_manifests_are_refused() {
        for path in ["../x", "/etc/passwd", "a/../../x", "a//b", "C:x", "a\\b", "."] {
            let files = vec![
                FileEntry { path: path.into(), size: 0, exec: false },
                FileEntry { path: "ok".into(), size: 0, exec: false },
            ];
            let (id, raw) = Manifest { v: 1, name: "n".into(), files, blocks: vec![] }.encode().unwrap();
            assert!(Manifest::decode(&id, &raw).is_err(), "{path}");
        }
        let (id, raw) = Manifest { v: 1, name: "../n".into(), files: vec![], blocks: vec![] }.encode().unwrap();
        assert!(Manifest::decode(&id, &raw).is_err());
        assert!(Manifest::decode(&"0".repeat(64), &raw).is_err());
        for name in [".envrc", "Claude.md"] {
            let (id, raw) = Manifest { v: 1, name: name.into(), files: vec![], blocks: vec![] }.encode().unwrap();
            assert!(Manifest::decode(&id, &raw).is_err(), "{name}");
        }
        // A hash of too few bytes must not reach the slicing in write_block.
        let files = vec![FileEntry { path: String::new(), size: 100, exec: false }];
        let blocks = vec![blake3::hash(b"short").to_hex().to_string()];
        let s = Share::new(Manifest { v: 1, name: "n".into(), files, blocks }, "/nonexistent".into());
        assert!(!s.write_block(0, b"short").unwrap());
        let files = ["a", "b"].map(|p| FileEntry { path: p.into(), size: u64::MAX, exec: false });
        let (id, raw) = Manifest { v: 1, name: "n".into(), files: files.into(), blocks: vec![] }.encode().unwrap();
        assert!(Manifest::decode(&id, &raw).is_err());
    }

    #[test]
    fn names_that_mean_something_else_on_windows() {
        for ok in ["a.txt", "console", "com10", "nul-1.csv", ".gitignore", "č e.md", "COM"] {
            assert!(windows_name(ok), "{ok:?}");
        }
        for bad in ["CLAUDE.md.", "CLAUDE.md ", "nul", "NUL.txt", "con .log", "Com1", "lpt9.x", "COM¹", "a?", "a|b", "a*"] {
            assert!(!windows_name(bad), "{bad:?}");
        }
    }
}
