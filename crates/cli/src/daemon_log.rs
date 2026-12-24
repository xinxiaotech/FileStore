//! 常驻进程自己说的话：后台发生的事写成日志和网页事件里的一行。

use filestore_core::locations::Waiting;
use filestore_core::meta::Meta;

/// 新发现的解不开的 object 写成日志里的几行，说出是哪个文件；很多时只列前几个。
pub(crate) fn undecodable_lines(
    meta: &Meta,
    news: &[(
        Option<filestore_core::data::BlobId>,
        filestore_core::data::Undecodable,
    )],
) -> Vec<String> {
    const SHOWN: usize = 10;
    let blobs: Vec<_> = news.iter().take(SHOWN).filter_map(|n| n.0).collect();
    let files = filestore_core::naming::path::files_of_blobs(meta, &blobs).unwrap_or_default();
    let mut out: Vec<String> = news
        .iter()
        .take(SHOWN)
        .map(|(blob, (object, why))| {
            let file = blob
                .and_then(|b| files.get(&b).map(|f| f.path.clone()))
                .unwrap_or("（没有找到所属的文件）".into());
            format!("{file} 有内容读不出来：object {object} 的副本完好，但解不开（{why}）。不是存储位置的问题")
        })
        .collect();
    if news.len() > SHOWN {
        out.push(format!(
            "另有 {} 个 object 也解不开，运行一次检查看全部",
            news.len() - SHOWN
        ));
    }
    out
}

/// 新出现的等着上线的存储位置各说一句，又能访问了时、自动接入很久没有回应时再说一句；没有变化的
/// 不重复。
/// `seen` 是上一次看到的。
pub(crate) fn new_waiting(seen: &mut Vec<Waiting>, now: Vec<Waiting>) -> Vec<String> {
    let stuck = |w: &Waiting| w.auto.as_ref().is_some_and(|a| a.stuck);
    let lines = now
        .iter()
        .filter(|w| {
            !seen
                .iter()
                .any(|s| s.id == w.id && (s.reachable || !w.reachable) && (stuck(s) || !stuck(w)))
        })
        .map(Waiting::describe)
        .collect();
    *seen = now;
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_location_waiting_for_the_user_is_logged_when_that_is_news() {
        let w = |attached: bool, reachable: bool, reason: Option<&str>| Waiting {
            id: filestore_core::storage::LocationId([1; 16]),
            name: "d1".into(),
            attached,
            reachable,
            auto: None,
            reason: reason.map(Into::into),
        };
        let mut seen = Vec::new();
        let mut log = |now: Vec<Waiting>| new_waiting(&mut seen, now).join("|");
        assert_eq!(log(vec![]), "");
        let lost = log(vec![w(true, false, Some("拔掉了"))]);
        assert!(
            lost.contains("d1 离线了（拔掉了）") && lost.contains("location online d1"),
            "{lost}"
        );
        // 没有变化的不重复；又能访问了再说一句，只说一次。
        assert_eq!(log(vec![w(true, false, Some("拔掉了"))]), "");
        assert!(log(vec![w(true, true, None)]).contains("又能访问了"));
        assert_eq!(log(vec![w(true, true, None)]), "");
        assert_eq!(log(vec![w(true, false, None)]), "");
        // 上线之后又丢了：重新说。没有接入的说法不同。
        assert_eq!(log(vec![]), "");
        assert!(log(vec![w(false, false, Some("没有挂载"))]).contains("没有接入（没有挂载）"));
        assert_eq!(log(vec![]), "");
        assert!(log(vec![w(false, false, None)]).contains("改期望状态不会接入它"));
        // 自动接入很久没有回应：说一次。
        assert_eq!(log(vec![]), "");
        let coming = |stuck: bool| Waiting {
            auto: Some(filestore_core::locations::AutoBack {
                wait: std::time::Duration::from_secs(10),
                back_in: Some(std::time::Duration::ZERO),
                failed: None,
                stuck,
            }),
            ..w(false, true, None)
        };
        assert!(log(vec![coming(false)]).contains("马上自动上线"));
        assert!(log(vec![coming(true)]).contains("还没有回应"));
        assert_eq!(log(vec![coming(true)]), "");
    }
}
