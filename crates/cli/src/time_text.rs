//! 时间写成给人看的说法：多久以前、一段时长。

/// 多久以前，给人看的说法。
pub(crate) fn ago(now_ms: u64, at_ms: u64) -> String {
    let s = now_ms.saturating_sub(at_ms) / 1000;
    match s {
        0..60 => format!("{s} 秒前"),
        60..3600 => format!("{} 分钟前", s / 60),
        3600..86400 => format!("{} 小时前", s / 3600),
        _ => format!("{} 天前", s / 86400),
    }
}

/// 一段时长，给人看的说法。
pub(crate) fn length(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s} 秒"),
        60..3600 => format!("{} 分钟", s / 60),
        3600..86400 => format!("{} 小时", s / 3600),
        _ => format!("{} 天", s / 86400),
    }
}

pub(crate) use filestore_core::util::elapsed;

#[cfg(test)]
mod tests {
    use super::elapsed;

    #[test]
    fn elapsed_time_reads_like_the_web_interface() {
        let min = 60_000;
        assert_eq!(elapsed(0, 59_999), "不到 1 分钟");
        assert_eq!(elapsed(0, 59 * min), "59 分钟");
        assert_eq!(elapsed(0, 60 * min), "1 小时");
        assert_eq!(elapsed(0, 1439 * min), "23 小时");
        assert_eq!(elapsed(0, 3 * 1440 * min), "3 天");
        // 时钟往回调过：不出负数。
        assert_eq!(elapsed(5 * min, 0), "不到 1 分钟");
    }
}
