//! 测速的量法：在一个对象（存储位置、文件系统里的目录、普通目录）上写、读几轮大块和小块。

use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const MIB: u64 = 1024 * 1024;
/// 小文件的大小。
pub const SMALL: u64 = 4096;
/// 试写用的时间不超过它，才用更大的块：一次读写开始之后停不下来。
const PROBE_FAST: Duration = Duration::from_millis(125);

/// 量多少。初值，只在几种盘上量过。
#[derive(Clone, Debug)]
pub struct Limits {
    pub rounds: usize,
    /// 先试写这么大的一块，看能不能用更大的。
    pub probe: u64,
    /// 一轮里大块的写和读各最多用多久、多少字节。
    pub large_time: Duration,
    pub large_bytes: u64,
    /// 一轮里小块的写和读各最多用多久、多少个。
    pub small_time: Duration,
    pub small_count: usize,
    /// 读写已经用掉这么久，就不再开始下一轮。
    pub stop_after: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        // 端到端测试用：只看流程，不等真的测完。
        if std::env::var_os("FILESTORE_SPEED_TEST_TINY").is_some() {
            return Limits {
                rounds: 1,
                probe: 64 << 10,
                large_time: Duration::from_millis(50),
                large_bytes: 2 * MIB,
                small_time: Duration::from_millis(50),
                small_count: 3,
                stop_after: Duration::ZERO,
            };
        }
        Limits {
            rounds: 3,
            probe: MIB,
            large_time: Duration::from_secs(4),
            large_bytes: 128 * MIB,
            small_time: Duration::from_millis(2500),
            small_count: 200,
            stop_after: Duration::from_secs(40),
        }
    }
}

impl Limits {
    /// 网络上的存储位置少传一些。
    pub fn network() -> Self {
        let l = Self::default();
        Limits {
            large_bytes: l.large_bytes.min(32 * MIB),
            small_count: l.small_count.min(50),
            ..l
        }
    }

    /// 一轮最多写多少字节；读的也这么多。
    pub fn round_bytes(&self) -> u64 {
        self.large_bytes + self.small_count as u64 * SMALL
    }

    /// 总共最多写多少字节；读的也这么多。
    pub fn total_bytes(&self) -> u64 {
        self.round_bytes() * self.rounds as u64 + self.probe
    }
}

/// 从某个固定时刻算起过了多久；测试里换成假的。
pub type Now = Arc<dyn Fn() -> Duration + Send + Sync>;

pub fn real_time() -> Now {
    let start = Instant::now();
    Arc::new(move || start.elapsed())
}

/// 为什么停下。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    /// 给人看的原因。
    Because(String),
}

impl<E: std::fmt::Display> From<E> for Stop {
    fn from(e: E) -> Self {
        Stop::Because(e.to_string())
    }
}

/// 测的对象。一轮从 `begin` 到 `end`；这之间按序号写、读，`end` 删掉这一轮写的全部东西。
pub(super) trait Target {
    /// 大块最小、最大多大。
    fn sizes(&self) -> (u64, u64);
    /// 这一轮最多写 `n` 个，序号从 0 起。
    fn begin(&mut self, n: usize) -> Result<(), Stop>;
    /// 不计时：每次写 `bytes` 字节（读是 0）之前看看还能不能接着做。
    fn check(&mut self, bytes: u64) -> Result<(), Stop>;
    fn write(&mut self, i: usize, data: &[u8]) -> Result<(), Stop>;
    /// 不计时：让之后读到的来自设备；做不到返回假。
    fn drop_cache(&mut self, i: usize) -> bool;
    fn read(&mut self, i: usize) -> Result<Vec<u8>, Stop>;
    fn end(&mut self);
}

/// 一轮量到的。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Round {
    /// 每秒字节数。
    pub write: f64,
    pub read: f64,
    /// 每秒个数。
    pub small_write: f64,
    /// 每个多少毫秒。
    pub small_read_ms: f64,
}

#[derive(Debug)]
pub(super) struct Measured {
    pub rounds: Vec<Round>,
    pub large_size: u64,
    /// 有的读可能来自系统缓存。
    pub cached: bool,
    /// 没有测完全部的轮数：为什么。
    pub stopped: Option<Stop>,
}

/// 每一轮分四步，进度按步计。
const STEPS: usize = 4;

struct Run<'a> {
    target: &'a mut dyn Target,
    now: &'a Now,
    progress: &'a mut dyn FnMut(usize, usize) -> bool,
    step: usize,
    steps: usize,
    used: Duration,
    cached: bool,
    seed: u64,
}

/// 随机样子的内容，每次不同：压缩、去重占不到便宜。
fn fill(seed: u64, len: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len as usize + 8);
    while (out.len() as u64) < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
    }
    out.truncate(len as usize);
    out
}

impl Run<'_> {
    fn go_on(&mut self, bytes: u64) -> Result<(), Stop> {
        if !(self.progress)(self.step, self.steps) {
            return Err(Stop::Cancelled);
        }
        self.target.check(bytes)
    }

    fn timed<T>(
        &mut self,
        op: impl FnOnce(&mut dyn Target) -> Result<T, Stop>,
    ) -> Result<(T, Duration), Stop> {
        let from = (self.now)();
        let r = op(self.target)?;
        let took = (self.now)().saturating_sub(from);
        self.used += took;
        Ok((r, took))
    }

    /// 从 `first` 起写最多 `max` 个 `size` 字节的，读回来。返回写了几个、写和读各花了多久、读了几个。
    fn write_and_read(
        &mut self,
        first: usize,
        max: usize,
        size: u64,
        budget: Duration,
    ) -> Result<(usize, Duration, usize, Duration), Stop> {
        let mut sums = Vec::new();
        let mut writing = Duration::ZERO;
        while sums.is_empty() || (sums.len() < max && writing < budget) {
            self.go_on(size)?;
            self.seed = self.seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let data = fill(self.seed, size);
            let i = first + sums.len();
            let (_, took) = self.timed(|t| t.write(i, &data))?;
            writing += took;
            sums.push(crc32fast::hash(&data));
        }
        self.step += 1;
        let (mut read, mut reading) = (0, Duration::ZERO);
        while read == 0 || (read < sums.len() && reading < budget) {
            self.go_on(0)?;
            self.cached |= !self.target.drop_cache(first + read);
            let (data, took) = self.timed(|t| t.read(first + read))?;
            if data.len() as u64 != size || crc32fast::hash(&data) != sums[read] {
                return Err(Stop::Because(
                    "读回来的内容和刚写的不同：这里可能有问题，先做一次完整性检查".into(),
                ));
            }
            reading += took;
            read += 1;
        }
        self.step += 1;
        Ok((sums.len(), writing, read, reading))
    }

    fn round(&mut self, limits: &Limits, size: u64) -> Result<Round, Stop> {
        let large = (limits.large_bytes / size).max(1) as usize;
        self.target.begin(large + limits.small_count)?;
        let r = (|| {
            let (w, wt, r, rt) = self.write_and_read(0, large, size, limits.large_time)?;
            let (sw, swt, sr, srt) =
                self.write_and_read(large, limits.small_count, SMALL, limits.small_time)?;
            // 时钟太粗、量出 0 时按 1 微秒算，不除以零。
            let secs = |d: Duration| d.as_secs_f64().max(1e-6);
            Ok(Round {
                write: w as f64 * size as f64 / secs(wt),
                read: r as f64 * size as f64 / secs(rt),
                small_write: sw as f64 / secs(swt),
                small_read_ms: secs(srt) * 1000.0 / sr as f64,
            })
        })();
        self.target.end();
        r
    }

    /// 试写一次，定大块用多大。
    fn probe(&mut self, size: u64) -> Result<u64, Stop> {
        let (min, max) = self.target.sizes();
        let size = size.clamp(min, max.max(min));
        self.target.begin(1)?;
        let took = self.go_on(size).and_then(|()| {
            let data = fill(self.seed, size);
            self.timed(|t| t.write(0, &data))
        });
        self.target.end();
        Ok(if took?.1 <= PROBE_FAST {
            max.max(size)
        } else {
            size
        })
    }
}

/// 量几轮。每次读写之前调用 `progress(做完的步数, 总步数)`，它返回假时停下。
pub(super) fn measure(
    target: &mut dyn Target,
    limits: &Limits,
    now: &Now,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Measured {
    let mut seed = [0u8; 8];
    seed.copy_from_slice(&crate::util::random16()[..8]);
    let steps = limits.rounds * STEPS;
    let mut run = Run {
        target,
        now,
        progress,
        step: 0,
        steps,
        used: Duration::ZERO,
        cached: false,
        seed: u64::from_le_bytes(seed),
    };
    let mut out = Measured {
        rounds: Vec::new(),
        large_size: 0,
        cached: false,
        stopped: None,
    };
    match run.probe(limits.probe) {
        Err(e) => out.stopped = Some(e),
        Ok(size) => {
            out.large_size = size;
            for i in 0..limits.rounds {
                if i > 0 && run.used >= limits.stop_after {
                    break;
                }
                match run.round(limits, size) {
                    Ok(r) => out.rounds.push(r),
                    Err(e) => {
                        out.stopped = Some(e);
                        break;
                    }
                }
            }
        }
    }
    out.cached = run.cached;
    if out.stopped.is_none() {
        let _ = (run.progress)(steps, steps);
    }
    out
}
