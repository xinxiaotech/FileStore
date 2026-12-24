//! 主密钥写给人抄、存成文件的样子。
//!
//! 14 组，每组 5 个字符，用 Crockford 的 32 个字符（没有 I、L、O、U；输入时 I、L 当 1，O 当 0，不分
//! 大小写）。前 13 组每组 4 个字符是密钥（一共 260 位，最后 4 位是 0），第 5 个核对这一组：输错时说得
//! 出是哪一组。最后一组核对整把密钥。

use std::fmt;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::cipher::Secret;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 装着密钥的组数，后面还有一组核对整把的。
pub const KEY_GROUPS: usize = 13;
pub const GROUPS: usize = KEY_GROUPS + 1;
pub const GROUP_LEN: usize = 5;

/// 存成文件时密钥前面的一行。
const HEADING: &str = "主密钥：";

/// 输入的主密钥读不懂。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mistyped {
    /// 字符数不对。
    Length(usize),
    /// 这几组输错了（从 1 数）。
    Groups(Vec<usize>),
    /// 每一组看着都对，整把对不上。
    Whole,
}

impl fmt::Display for Mistyped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mistyped::Length(n) => write!(
                f,
                "主密钥没有输全或者多输了：应当有 {GROUPS} 组、每组 {GROUP_LEN} 个字符，一共 {} 个，现在是 {n} 个",
                GROUPS * GROUP_LEN
            ),
            Mistyped::Groups(g) => {
                let g: Vec<String> = g.iter().map(|n| n.to_string()).collect();
                write!(
                    f,
                    "主密钥输错了：第 {} 组不对，对照抄下的再看一遍",
                    g.join("、")
                )
            }
            Mistyped::Whole => write!(f, "主密钥输错了，但看不出是哪一组：对照抄下的逐组再看一遍"),
        }
    }
}

fn check_char(group: usize, chars: &[u8]) -> u8 {
    let mut h = Sha256::new();
    h.update(b"filestore master key group 1\0");
    h.update([group as u8]);
    h.update(chars);
    ALPHABET[(h.finalize()[0] >> 3) as usize]
}

fn whole_check(secret: &Secret) -> [u8; GROUP_LEN] {
    let mut h = Sha256::new();
    h.update(b"filestore master key check 1\0");
    h.update(secret.0);
    let d = h.finalize();
    std::array::from_fn(|i| ALPHABET[(d[i] >> 3) as usize])
}

/// 各组，按先后。
pub fn groups(secret: &Secret) -> Zeroizing<Vec<String>> {
    let bits = |at: usize| -> u8 {
        // 从第 at 位起的 5 位，超出 256 位的是 0。
        (0..5).fold(0, |v, i| {
            let bit = at + i;
            let b = secret.0.get(bit / 8).map_or(0, |b| b >> (7 - bit % 8) & 1);
            v << 1 | b
        })
    };
    let mut out = Zeroizing::new(Vec::with_capacity(GROUPS));
    for g in 0..KEY_GROUPS {
        let mut s: Vec<u8> = (0..4)
            .map(|i| ALPHABET[bits((g * 4 + i) * 5) as usize])
            .collect();
        s.push(check_char(g, &s));
        out.push(String::from_utf8(s).expect("都是 ASCII"));
    }
    out.push(String::from_utf8(whole_check(secret).to_vec()).expect("都是 ASCII"));
    out
}

/// 写成两行，组之间用 `-`。
pub fn text(secret: &Secret) -> Zeroizing<String> {
    let g = groups(secret);
    Zeroizing::new(format!(
        "{}\n{}",
        g[..GROUPS / 2].join("-"),
        g[GROUPS / 2..].join("-")
    ))
}

/// 存成文件的内容。
pub fn file_text(secret: &Secret, fs_id: &str, fs_name: &str) -> Zeroizing<String> {
    let name = match fs_name.trim() {
        "" => String::new(),
        n => format!("文件系统名称：{}\n", n.replace(['\n', '\r'], " ")),
    };
    Zeroizing::new(format!(
        "FileStore 主密钥的备份\n\n\
         {name}文件系统：{fs_id}\n\
         主密钥编号：{}\n\n\
         {HEADING}\n{}\n\n\
         换了机器，或者这台机器坏了的时候，用它打开加密的存储位置和元数据库快照。\n\
         拿到它和你的盘的人能看到全部内容；丢了它，机器又坏了，加密的内容谁也打不开。\n\
         把它放在安全的地方，不要和加密的盘放在一起。\n",
        secret.master_id().short(),
        text(secret).as_str(),
    ))
}

fn digit(c: char) -> Option<u8> {
    let c = match c.to_ascii_uppercase() {
        'I' | 'L' => '1',
        'O' => '0',
        c => c,
    };
    ALPHABET
        .iter()
        .position(|a| *a as char == c)
        .map(|i| i as u8)
}

/// 读回来：用户输入的，或者存成的文件的全部内容。空白和 `-` 不管。
pub fn parse(input: &str) -> Result<Secret, Mistyped> {
    // 是存成的文件：只看标题后面的几行。
    // 前面有文件系统的名称，里面写什么都行，所以找最后一个。
    let input = match input.rsplit_once(HEADING) {
        Some((_, rest)) => rest
            .trim_start()
            .split("\n\n")
            .next()
            .unwrap_or_default()
            .split("\r\n\r\n")
            .next()
            .unwrap_or_default(),
        None => input,
    };
    let chars: Zeroizing<Vec<char>> = Zeroizing::new(
        input
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '－' | '—' | '\u{feff}'))
            .collect(),
    );
    if chars.len() != GROUPS * GROUP_LEN {
        return Err(Mistyped::Length(chars.len()));
    }
    let mut secret = Secret([0; 32]);
    let mut wrong = Vec::new();
    let mut spare = 0;
    for (g, group) in chars.chunks(GROUP_LEN).enumerate() {
        let digits: Option<Vec<u8>> = group.iter().map(|c| digit(*c)).collect();
        let Some(digits) = digits.map(Zeroizing::new) else {
            wrong.push(g + 1);
            continue;
        };
        if g == KEY_GROUPS {
            continue;
        }
        let plain: Zeroizing<Vec<u8>> =
            Zeroizing::new(digits.iter().map(|d| ALPHABET[*d as usize]).collect());
        if check_char(g, &plain[..4]) != plain[4] {
            wrong.push(g + 1);
            continue;
        }
        for (i, d) in digits[..4].iter().enumerate() {
            for b in 0..5 {
                let at = (g * 4 + i) * 5 + b;
                let bit = d >> (4 - b) & 1;
                match secret.0.get_mut(at / 8) {
                    Some(byte) => *byte |= bit << (7 - at % 8),
                    None => spare |= bit,
                }
            }
        }
    }
    if !wrong.is_empty() {
        return Err(Mistyped::Groups(wrong));
    }
    let last: Vec<u8> = chars[KEY_GROUPS * GROUP_LEN..]
        .iter()
        .filter_map(|c| digit(*c))
        .map(|d| ALPHABET[d as usize])
        .collect();
    if spare != 0 || last != whole_check(&secret) {
        return Err(Mistyped::Whole);
    }
    Ok(secret)
}

/// 用户输回来的第 `group` 组（从 1 数）对不对。
pub fn group_matches(secret: &Secret, group: usize, typed: &str) -> bool {
    let clean: Option<Vec<u8>> = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| digit(c).map(|d| ALPHABET[d as usize]))
        .collect();
    group
        .checked_sub(1)
        .and_then(|i| groups(secret).get(i).cloned())
        .is_some_and(|g| clean.as_deref() == Some(g.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> Secret {
        Secret(std::array::from_fn(|i| i as u8 * 7))
    }

    /// 写法不能变：以后的版本要读得回现在抄下的。
    #[test]
    fn the_written_form_is_fixed_and_reads_back() {
        let s = fixed();
        assert_eq!(
            text(&s).as_str(),
            "003GM-W58WM-4CN3M-2E1ZK-8S6N8-8PV26-D5R7X\nEZM5S-HJ9SD-N8D85-NYVBJ-VH6BS-TBCGX-NQ54W"
        );
        for s in [
            fixed(),
            Secret([0; 32]),
            Secret([255; 32]),
            Secret::random(),
        ] {
            assert_eq!(parse(&text(&s)).unwrap().0, s.0);
            let sloppy = text(&s)
                .to_lowercase()
                .replace('-', "  ")
                .replace('1', "l")
                .replace('0', "o");
            assert_eq!(parse(&sloppy).unwrap().0, s.0);
            let file = file_text(&s, "00", "主密钥：家里");
            assert_eq!(parse(&file).unwrap().0, s.0);
            let file = file_text(&s, "00", "家里\n的");
            assert_eq!(parse(&file).unwrap().0, s.0);
            assert_eq!(parse(&file.replace('\n', "\r\n")).unwrap().0, s.0);
        }
    }

    #[test]
    fn a_mistyped_group_is_named() {
        let s = fixed();
        let g = groups(&s);
        // 随机的核对字符认不出三十二分之一的错：那时由最后一组说整把不对。
        let mut located = 0;
        let mut tried = 0;
        for at in 0..GROUPS {
            for i in 0..GROUP_LEN {
                for c in ALPHABET {
                    let mut bad = g.clone();
                    let mut b = bad[at].clone().into_bytes();
                    if b[i] == *c {
                        continue;
                    }
                    b[i] = *c;
                    bad[at] = String::from_utf8(b).unwrap();
                    tried += 1;
                    match parse(&bad.join("-")) {
                        Err(Mistyped::Groups(w)) => {
                            assert_eq!(w, [at + 1]);
                            located += 1;
                        }
                        Err(Mistyped::Whole) => {}
                        r => panic!("{at} {i}：{r:?}"),
                    }
                }
            }
        }
        assert!(located * 100 / tried >= 85, "{located} / {tried}");
        // 两组换了位置。
        let mut swapped = g.clone();
        swapped.swap(2, 5);
        assert!(parse(&swapped.join(" ")).is_err());
        assert_eq!(parse(&g[..13].join("-")).unwrap_err(), Mistyped::Length(65));
        assert_eq!(parse("").unwrap_err(), Mistyped::Length(0));
        let mut odd = g.clone();
        odd[3] = "AB!DE".into();
        assert_eq!(
            parse(&odd.join("-")).unwrap_err(),
            Mistyped::Groups(vec![4])
        );
    }

    #[test]
    fn typed_back_groups_are_compared_loosely() {
        let s = fixed();
        let g = groups(&s);
        assert!(group_matches(&s, 3, &format!(" {} ", g[2].to_lowercase())));
        assert!(!group_matches(&s, 4, &g[2]));
        for (n, t) in [(0, g[0].as_str()), (15, g[0].as_str()), (3, ""), (3, "？")] {
            assert!(!group_matches(&s, n, t));
        }
    }
}
