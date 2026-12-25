//! 小工具。

use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) const HOUR_MS: u64 = 3600 * 1000;
pub(crate) const DAY_MS: u64 = 24 * HOUR_MS;

/// `30d`、`12h`、`2 天` 这样的一段时间（毫秒）；只写数字的按 `unit` 算。看不懂、太大时是 `None`。
pub(crate) fn parse_span(s: &str, unit: u64) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, name) = s.split_at(split);
    let unit = match name.trim().to_ascii_lowercase().as_str() {
        "" => unit,
        "d" | "天" => DAY_MS,
        "h" | "小时" => HOUR_MS,
        _ => return None,
    };
    num.parse::<u64>().ok()?.checked_mul(unit)
}

/// 从 `at` 到 `now`（都是毫秒）过了多久，说法和网页界面一样：“不到 1 分钟”“3 小时”“2 天”。
pub fn elapsed(at: u64, now: u64) -> String {
    let minutes = now.saturating_sub(at) / 60_000;
    match minutes {
        0 => "不到 1 分钟".into(),
        1..60 => format!("{minutes} 分钟"),
        60..1440 => format!("{} 小时", minutes / 60),
        _ => format!("{} 天", minutes / 1440),
    }
}

/// 128 位随机数，用作各种 id。
pub(crate) fn random16() -> [u8; 16] {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("系统随机数不可用");
    b
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    let s = s.trim();
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 做 `f`；中途崩溃（panic）时返回它说的话，这个线程接着用。`f` 改到一半的东西由调用方负责：不能再用，
/// 或者崩溃了也是完整的。
pub fn caught<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|e| {
        let text = e.downcast_ref::<&str>().map(|s| s.to_string());
        text.or_else(|| e.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "没有说明".into())
    })
}

/// 拿锁；拿着它的线程中途崩溃过也照样拿。只用在里面的东西那时也是完整的、或者只为写下和报告数据而读的
/// 地方：别的宁可失败，不从坏掉的状态出发做下去。
pub fn even_if_poisoned<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 系统时钟现在的时间（毫秒）。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
