//! Fast lane: blocks over plain kernel TCP, sealed with keys taken from the QUIC session.
//!
//! QUIC proves who is who and agrees on fresh secrets. It is slow only because every small
//! packet passes through this process. TCP leaves packets to the kernel and network card, so
//! here only whole blocks are encrypted. Nothing is accepted that fails authentication.
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::aead::{AES_256_GCM, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use std::{
    io::{ErrorKind, Read, Write},
    net::{Shutdown, TcpStream},
    time::{Duration, Instant},
};

use crate::data::{BLOCK, Share};

pub type LaneId = [u8; 16];
/// Requests on the way per lane. With four lanes 64 MiB, enough for 10 Gbit/s at 50 ms.
const AHEAD: usize = 16;
const HEAD: usize = 4;
const TAG: usize = 16;
/// Block number and status in front of the data.
const INFO: usize = 9;
/// For a whole frame, so that trickling single bytes does not hold a thread.
const PATIENCE: Duration = Duration::from_secs(20);

/// Different keys for each direction, used for one TCP connection and never again.
pub struct Keys {
    pub aes: bool,
    raw: [u8; 64],
}

impl Keys {
    pub fn new(c: &iroh::endpoint::Connection, id: &LaneId, aes: bool) -> Result<Self> {
        let mut raw = [0; 64];
        c.export_keying_material(&mut raw, b"EXPORTER-roj/1 lane", &[&id[..], &[aes as u8]].concat()).map_err(|_| anyhow!("no keys from QUIC"))?;
        Ok(Self { aes, raw })
    }

    fn cipher(&self, half: usize) -> Result<Cipher> {
        let alg = if self.aes { &AES_256_GCM } else { &CHACHA20_POLY1305 };
        let key = UnboundKey::new(alg, &self.raw[half * 32..][..32]).map_err(|_| anyhow!("bad key"))?;
        Ok(Cipher { key: LessSafeKey::new(key), count: 0 })
    }
}

/// AES without processor support is slow, ChaCha20 is not.
pub fn has_aes() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("aes") && std::arch::is_x86_feature_detected!("pclmulqdq");
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("aes");
    #[allow(unreachable_code)]
    false
}

/// Frame: length of the data (4 bytes, authenticated), data, tag. The nonce is the frame's
/// position, so a dropped, repeated or reordered frame fails like a forged one.
struct Cipher {
    key: LessSafeKey,
    count: u64,
}

impl Cipher {
    fn nonce(&mut self) -> Result<Nonce> {
        let mut n = [0; 12];
        n[4..].copy_from_slice(&self.count.to_be_bytes());
        self.count = self.count.checked_add(1).context("nonces used up")?;
        Ok(Nonce::assume_unique_for_key(n))
    }

    /// `buf` starts with HEAD free bytes followed by the data.
    fn send(&mut self, s: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
        let head = ((buf.len() - HEAD) as u32).to_be_bytes();
        buf[..HEAD].copy_from_slice(&head);
        let nonce = self.nonce()?;
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::from(head), &mut buf[HEAD..])
            .map_err(|_| anyhow!("encryption failed"))?;
        buf.extend_from_slice(tag.as_ref());
        write_full(s, buf, Instant::now() + PATIENCE)
    }

    /// Returns the data inside `buf`, or None when the other side is done.
    fn recv<'a>(&mut self, s: &mut TcpStream, buf: &'a mut Vec<u8>, max: usize) -> Result<Option<&'a [u8]>> {
        let until = Instant::now() + PATIENCE;
        let mut head = [0; HEAD];
        if !read_full(s, &mut head, until)? {
            return Ok(None);
        }
        let len = u32::from_be_bytes(head) as usize;
        ensure!(len <= max, "frame over the limit");
        buf.resize(len + TAG, 0);
        ensure!(read_full(s, buf, until)?, "lane closed");
        let nonce = self.nonce()?;
        let data = self.key.open_in_place(nonce, Aad::from(head), buf).map_err(|_| anyhow!("forged frame"))?;
        Ok(Some(data))
    }
}

fn prepare(s: &TcpStream) -> Result<()> {
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    Ok(())
}

fn left(until: Instant) -> Result<Option<Duration>> {
    let left = until.saturating_duration_since(Instant::now());
    ensure!(!left.is_zero(), "stalled");
    Ok(Some(left))
}

/// What a read or write moved. None: nothing yet, look at the clock and try again.
fn moved(r: std::io::Result<usize>) -> Result<Option<usize>> {
    match r {
        Ok(n) => Ok(Some(n)),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// False when the stream ended before the first byte.
fn read_full(s: &mut TcpStream, buf: &mut [u8], until: Instant) -> Result<bool> {
    let mut at = 0;
    while at < buf.len() {
        s.set_read_timeout(left(until)?)?;
        match moved(s.read(&mut buf[at..]))? {
            Some(0) if at == 0 => return Ok(false),
            Some(0) => bail!("lane closed"),
            Some(n) => at += n,
            None => {}
        }
    }
    Ok(true)
}

fn write_full(s: &mut TcpStream, buf: &[u8], until: Instant) -> Result<()> {
    let mut at = 0;
    while at < buf.len() {
        s.set_write_timeout(left(until)?)?;
        match moved(s.write(&buf[at..]))? {
            Some(0) => bail!("lane closed"),
            Some(n) => at += n,
            None => {}
        }
    }
    Ok(())
}

/// Ends the lane when dropped, which also wakes the thread working on it.
pub struct Cut(TcpStream);

impl Cut {
    pub fn new(s: &TcpStream) -> Result<Self> {
        Ok(Self(s.try_clone()?))
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        // Fails only when it is closed already.
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// Source side: answers block numbers with blocks until the other side leaves.
pub fn serve(mut s: TcpStream, keys: &Keys, share: &Share) -> Result<()> {
    prepare(&s)?;
    let (mut rx, mut tx) = (keys.cipher(0)?, keys.cipher(1)?);
    let (mut ask, mut out) = (vec![], vec![]);
    while let Some(n) = rx.recv(&mut s, &mut ask, 8)? {
        let n = u64::from_be_bytes((&*n).try_into()?);
        let len = share.block_len(n);
        out.clear();
        out.resize(HEAD + INFO + len, 0);
        let good = share.read_into(n, &mut out[HEAD + INFO..]).is_ok() && share.matches(n, &out[HEAD + INFO..]);
        if !good {
            out.truncate(HEAD + INFO);
        }
        out[HEAD..HEAD + 8].copy_from_slice(&n.to_be_bytes());
        out[HEAD + 8] = good as u8;
        tx.send(&mut s, &mut out)?;
    }
    Ok(())
}

/// Receiving side. `next` hands out block numbers, `back` returns those that did not arrive.
pub fn pull(
    mut s: TcpStream, id: &LaneId, keys: &Keys, share: &Share,
    next: impl Fn() -> Option<u64>, back: impl Fn(u64), arrived: impl Fn(),
) -> Result<()> {
    let mut waiting = vec![];
    let result = (|| {
        prepare(&s)?;
        s.write_all(id)?;
        let (mut tx, mut rx) = (keys.cipher(0)?, keys.cipher(1)?);
        let (mut ask, mut buf) = (vec![], vec![]);
        loop {
            while waiting.len() < AHEAD {
                let Some(n) = next() else { break };
                waiting.push(n);
                ask.clear();
                ask.resize(HEAD, 0);
                ask.extend_from_slice(&n.to_be_bytes());
                tx.send(&mut s, &mut ask)?;
            }
            if waiting.is_empty() {
                return Ok(());
            }
            let got = rx.recv(&mut s, &mut buf, INFO + BLOCK as usize)?.context("lane closed")?;
            ensure!(got.len() >= INFO, "short frame");
            let n = u64::from_be_bytes(got[..8].try_into()?);
            let at = waiting.iter().position(|w| *w == n).context("a block nobody asked for")?;
            ensure!(got[8] == 1, "peer refused: the files changed at the source since they were shared");
            ensure!(share.write_block(n, &got[INFO..]).context("local disk")?, "blocks do not match their hash");
            waiting.swap_remove(at);
            arrived();
        }
    })();
    waiting.into_iter().for_each(back);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    fn frame(c: &mut Cipher, text: &[u8]) -> Vec<u8> {
        let (mut a, mut b) = pair();
        let mut buf = [&[0; HEAD], text].concat();
        c.send(&mut a, &mut buf).unwrap();
        drop(a);
        let mut out = vec![];
        b.read_to_end(&mut out).unwrap();
        out
    }

    fn open(c: &mut Cipher, raw: &[u8]) -> Result<Vec<u8>> {
        let (mut a, mut b) = pair();
        a.write_all(raw).unwrap();
        drop(a);
        Ok(c.recv(&mut b, &mut vec![], 1000)?.context("closed")?.to_vec())
    }

    #[test]
    fn trickled_bytes_do_not_extend_the_deadline() {
        let (mut a, mut b) = pair();
        std::thread::spawn(move || while a.write_all(&[0]).is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        });
        let start = Instant::now();
        assert!(read_full(&mut b, &mut [0; 1000], start + Duration::from_millis(300)).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn only_the_exact_sequence_of_frames_is_accepted() {
        for aes in [true, false] {
            let keys = Keys { aes, raw: std::array::from_fn(|i| i as u8) };
            let mut tx = keys.cipher(0).unwrap();
            let (one, two) = (frame(&mut tx, b"one"), frame(&mut tx, b"two"));
            assert!(!one.windows(3).any(|w| w == b"one"));

            let mut rx = keys.cipher(0).unwrap();
            assert_eq!(open(&mut rx, &one).unwrap(), b"one");
            assert_eq!(open(&mut rx, &two).unwrap(), b"two");

            assert!(open(&mut keys.cipher(0).unwrap(), &two).is_err(), "skipped frame");
            let mut rx = keys.cipher(0).unwrap();
            open(&mut rx, &one).unwrap();
            assert!(open(&mut rx, &one).is_err(), "replay");
            assert!(open(&mut keys.cipher(1).unwrap(), &one).is_err(), "other direction's key");
            for i in 0..one.len() {
                let mut bad = one.clone();
                bad[i] ^= 1;
                assert!(open(&mut keys.cipher(0).unwrap(), &bad).is_err(), "flipped byte {i}");
            }
        }
    }
}
