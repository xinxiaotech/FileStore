//! 小工具。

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

/// 系统时钟现在的时间（毫秒）。
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
