//! 加密一整份文件（元数据库快照和备份）：开头是锁好的密钥，后面按 1 MiB 一段加密，边写边做，不整个
//! 放进内存。
//!
//! | 长度 | 内容 |
//! |---|---|
//! | 7 | `FSSNAP` 和一个 0 字节 |
//! | 1 | 格式版本，现在是 1 |
//! | 16 | 主密钥的编号 |
//! | 16 | 文件系统 id |
//! | 72 | 这份文件自己的密钥，用主密钥锁着 |
//! | 4 | 锁着的旧主密钥有几把，大端 |
//! | 每把 112 | 编号 16、新建的时间 8（大端，毫秒）、锁着它的主密钥的编号 16、锁着的密钥 72 |
//! | 19 | 各段的随机数的开头 |
//! | 到末尾 | 各段：至多 1 MiB 内容和 16 字节认证码 |
//!
//! 各段用 STREAM 的做法（`aead-stream`，RustCrypto）：段的序号和是不是最后一段都算进随机数，少了、
//! 多了、换了先后都打不开。开头的全部内容和每一段一起认证。

use std::collections::HashMap;
use std::io::{self, Read, Write};

use aead_stream::{DecryptorBE32, EncryptorBE32};
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::Payload;
use zeroize::Zeroizing;

use super::cipher::{KeyId, SEALED, Secret, TAG};
use super::{ALGORITHM, LockedKey, open_chain};

const MAGIC: &[u8; 7] = b"FSSNAP\0";
const VERSION: u8 = 1;
const CHUNK: usize = 1 << 20;
const LOCKED: usize = 32 + SEALED;
const OLD: usize = 16 + 8 + 16 + LOCKED;
const PREFIX: usize = 19;
/// 旧主密钥再多也不会有这么多：开头坏了时不照着它分配内存。
const MAX_OLD: u32 = 10_000;

/// 加密的文件的开头。
pub(crate) struct Head {
    bytes: Vec<u8>,
    pub master: KeyId,
    pub fs: [u8; 16],
    /// 锁着的旧主密钥：有新的就打得开用旧的锁着的那些。
    pub old_masters: Vec<LockedKey>,
}

fn key_context(clear: &[u8]) -> Vec<u8> {
    [b"filestore snapshot key 1\0", clear].concat()
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// 边写边加密；写完一定要 [`Self::finish`]，不然最后一段没有写出去，读的时候打不开。
pub(crate) struct Sealer<W: Write> {
    out: W,
    head: Vec<u8>,
    cipher: EncryptorBE32<XChaCha20Poly1305>,
    chunk: Vec<u8>,
}

impl<W: Write> Sealer<W> {
    pub fn new(
        mut out: W,
        fs: [u8; 16],
        master: (KeyId, &Secret),
        old_masters: &[LockedKey],
    ) -> io::Result<Self> {
        let secret = Secret::random();
        let mut head = MAGIC.to_vec();
        head.push(VERSION);
        head.extend_from_slice(&master.0.0);
        head.extend_from_slice(&fs);
        let locked = master.1.seal(&key_context(&head), &secret.0);
        head.extend_from_slice(&locked);
        head.extend_from_slice(&(old_masters.len() as u32).to_be_bytes());
        for k in old_masters {
            if k.sealed.len() != LOCKED || k.algorithm != ALGORITHM {
                return Err(bad("锁着的旧主密钥的记录坏了"));
            }
            head.extend_from_slice(&k.id.0);
            head.extend_from_slice(&k.created_at_ms.to_be_bytes());
            head.extend_from_slice(&k.locked_by.0);
            head.extend_from_slice(&k.sealed);
        }
        let mut prefix = [0u8; PREFIX];
        getrandom::fill(&mut prefix).expect("系统随机数不可用");
        head.extend_from_slice(&prefix);
        out.write_all(&head)?;
        Ok(Self {
            out,
            head,
            cipher: EncryptorBE32::from_aead(secret.cipher(), &prefix.into()),
            chunk: Vec::with_capacity(CHUNK),
        })
    }

    /// 写出最后一段，返回里面的输出。
    pub fn finish(mut self) -> io::Result<W> {
        let payload = Payload {
            msg: &self.chunk,
            aad: &self.head,
        };
        let sealed = self
            .cipher
            .encrypt_last(payload)
            .map_err(|_| io::Error::other("加密失败"))?;
        self.out.write_all(&sealed)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // 满了的一段等到确定后面还有内容才写：最后一段的写法不同。
        if self.chunk.len() == CHUNK && !buf.is_empty() {
            let payload = Payload {
                msg: &self.chunk,
                aad: &self.head,
            };
            let sealed = self
                .cipher
                .encrypt_next(payload)
                .map_err(|_| io::Error::other("加密失败"))?;
            self.out.write_all(&sealed)?;
            self.chunk.clear();
        }
        let n = buf.len().min(CHUNK - self.chunk.len());
        self.chunk.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        // 不到一段的留着：只有写完时才能写出去。
        self.out.flush()
    }
}

impl Head {
    /// 读出开头；不是这种文件、读不懂时说明。
    pub fn read(src: &mut impl Read) -> io::Result<Head> {
        let mut bytes = Vec::new();
        let mut take = |n: usize| -> io::Result<Vec<u8>> {
            let mut b = vec![0; n];
            src.read_exact(&mut b)
                .map_err(|_| bad("文件不完整，开头都没有读全"))?;
            bytes.extend_from_slice(&b);
            Ok(b)
        };
        let id = |b: &[u8]| -> [u8; 16] { b.try_into().expect("取的正好是 16 字节") };
        let magic = take(8)?;
        if magic[..7] != MAGIC[..] {
            return Err(bad("不是加密的元数据库快照"));
        }
        if magic[7] != VERSION {
            return Err(bad("加密的格式版本不认识，可能是更新的版本写的"));
        }
        let master = KeyId(id(&take(16)?));
        let fs = id(&take(16)?);
        take(LOCKED)?;
        let n = u32::from_be_bytes(take(4)?.try_into().expect("取的正好是 4 字节"));
        if n > MAX_OLD {
            return Err(bad("开头坏了"));
        }
        let mut old_masters = Vec::new();
        for _ in 0..n {
            let b = take(OLD)?;
            old_masters.push(LockedKey {
                id: KeyId(id(&b[..16])),
                algorithm: ALGORITHM.into(),
                created_at_ms: u64::from_be_bytes(b[16..24].try_into().expect("正好 8 字节")),
                locked_by: KeyId(id(&b[24..40])),
                sealed: b[40..].to_vec(),
                // 只用来打开它锁着的，不看这个。
                leaked: false,
            });
        }
        take(PREFIX)?;
        Ok(Head {
            bytes,
            master,
            fs,
            old_masters,
        })
    }

    /// 是不是加密的文件（看开头几个字节）。
    pub fn looks_encrypted(start: &[u8]) -> bool {
        start.starts_with(MAGIC)
    }

    /// 用 `masters` 里的主密钥（包括靠开头带着的旧主密钥打开的）解开后面的内容，写进 `out`。
    pub fn open(
        &self,
        masters: &mut HashMap<KeyId, Secret>,
        src: &mut impl Read,
        out: &mut impl Write,
    ) -> Result<(), OpenError> {
        open_chain(self.fs, masters, &self.old_masters);
        let master = masters
            .get(&self.master)
            .ok_or(OpenError::NoMaster(self.master))?;
        let damaged = || OpenError::Damaged("解不开：内容改过、不完整，或者坏了".into());
        let clear = 8 + 16 + 16;
        let secret = master
            .open_secret(
                &key_context(&self.bytes[..clear]),
                &self.bytes[clear..clear + LOCKED],
            )
            .map_err(|_| damaged())?;
        let prefix: [u8; PREFIX] = self.bytes[self.bytes.len() - PREFIX..]
            .try_into()
            .expect("正好这么长");
        let mut cipher =
            DecryptorBE32::<XChaCha20Poly1305>::from_aead(secret.cipher(), &prefix.into());
        let read = |src: &mut dyn Read| -> Result<Vec<u8>, OpenError> {
            let mut b = Vec::with_capacity(CHUNK + TAG);
            Read::take(src, (CHUNK + TAG) as u64)
                .read_to_end(&mut b)
                .map_err(OpenError::Io)?;
            Ok(b)
        };
        let mut chunk = read(src)?;
        loop {
            let next = read(src)?;
            let payload = Payload {
                msg: &chunk,
                aad: &self.bytes,
            };
            if next.is_empty() {
                let plain = Zeroizing::new(cipher.decrypt_last(payload).map_err(|_| damaged())?);
                return out.write_all(&plain).map_err(OpenError::Write);
            }
            let plain = Zeroizing::new(cipher.decrypt_next(payload).map_err(|_| damaged())?);
            out.write_all(&plain).map_err(OpenError::Write)?;
            chunk = next;
        }
    }
}

/// 解不开一份加密的文件的原因。
#[derive(Debug)]
pub(crate) enum OpenError {
    /// 给出的主密钥里没有锁着它的那一把。
    NoMaster(KeyId),
    /// 主密钥是对的，内容坏了或者改过。
    Damaged(String),
    Io(io::Error),
    /// 写出去的那一侧出的错。
    Write(io::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NoMaster(id) => {
                write!(f, "它是加密的，要用编号 {} 的主密钥打开", id.short())
            }
            OpenError::Damaged(m) => write!(f, "{m}"),
            OpenError::Io(e) => write!(f, "读不出来：{e}"),
            OpenError::Write(e) => write!(f, "写不进去：{e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Holds;
    use super::*;

    const FS: [u8; 16] = [4; 16];

    fn seal(content: &[u8], master: &Secret, old: &[LockedKey]) -> Vec<u8> {
        let mut s = Sealer::new(Vec::new(), FS, (master.master_id(), master), old).unwrap();
        // 每次写的长短不同，写出来都是一样的分段。
        for part in content.chunks(700_001) {
            s.write_all(part).unwrap();
        }
        s.finish().unwrap()
    }

    fn open(file: &[u8], masters: &[&Secret]) -> Result<Vec<u8>, String> {
        let mut src = file;
        let head = Head::read(&mut src).map_err(|e| e.to_string())?;
        let mut m: HashMap<KeyId, Secret> = masters
            .iter()
            .map(|s| (s.master_id(), (*s).clone()))
            .collect();
        let mut out = Vec::new();
        head.open(&mut m, &mut src, &mut out)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    #[test]
    fn files_of_every_length_come_back() {
        let m = Secret::random();
        for len in [
            0,
            1,
            5000,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            2 * CHUNK,
            2 * CHUNK + 77,
        ] {
            let content: Vec<u8> = (0..len).map(|i| ((i * 31) >> 3) as u8).collect();
            let file = seal(&content, &m, &[]);
            assert!(Head::looks_encrypted(&file));
            assert_eq!(open(&file, &[&m]).unwrap(), content, "{len}");
        }
    }

    #[test]
    fn changed_cut_or_reordered_files_do_not_open() {
        let m = Secret::random();
        let content = vec![7u8; 2 * CHUNK + 100];
        let file = seal(&content, &m, &[]);
        let head = file.len() - content.len() - 3 * TAG;
        let positions = (0..head).chain([head + 5, head + CHUNK + 20, file.len() - 1]);
        for i in positions {
            let mut bad = file.clone();
            bad[i] ^= 1;
            assert!(open(&bad, &[&m]).is_err(), "第 {i} 个字节");
        }
        let step = CHUNK + TAG;
        for cut in [
            0,
            5,
            head,
            head + 3,
            head + step,
            head + 2 * step,
            file.len() - 1,
        ] {
            assert!(open(&file[..cut], &[&m]).is_err(), "截到 {cut}");
        }
        let mut swapped = file[..head].to_vec();
        swapped.extend_from_slice(&file[head + step..head + 2 * step]);
        swapped.extend_from_slice(&file[head..head + step]);
        swapped.extend_from_slice(&file[head + 2 * step..]);
        assert!(open(&swapped, &[&m]).is_err());
    }

    #[test]
    fn a_newer_master_key_opens_what_an_older_one_locked() {
        let (a, b, c) = (Secret::random(), Secret::random(), Secret::random());
        let lock = |old: &Secret, new: &Secret| {
            LockedKey::lock(
                FS,
                Holds::Master,
                (old.master_id(), old, 1),
                (new.master_id(), new),
            )
        };
        let chain = [lock(&a, &b), lock(&b, &c)];
        // 用最旧的锁着的文件，开头带着整条链：最新的打得开。
        let file = seal(b"x", &a, &chain);
        assert_eq!(open(&file, &[&c]).unwrap(), b"x");
        let e = open(&seal(b"x", &a, &[]), &[&c]).unwrap_err();
        assert!(e.contains(&a.master_id().short()), "{e}");
    }
}
