//! 说明文件 `driver.json`：驱动对自己的描述，和按它检查用户填的配置。

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::storage::Config;

pub const FILE: &str = "driver.json";

/// 认得的协议版本。
pub const PROTOCOL: u64 = 1;

/// 一个驱动最多能说自己同时做几个请求。
const MAX_CONCURRENCY: usize = 64;

/// 说明文件最大多大。
const MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Choice,
    Secret,
    Path,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Choice => "choice",
            Self::Secret => "secret",
            Self::Path => "path",
        }
    }
}

/// 一个配置项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub key: String,
    pub label: String,
    pub kind: Kind,
    /// `kind` 是 `Choice` 时可选的值。
    pub choices: Vec<String>,
    pub required: bool,
    pub default: Option<String>,
    pub help: String,
    /// 值是一个用 `/` 分隔的目录，测试命令在它下面另起一个子目录。
    pub test_subdir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// 在这个平台上怎么启动；不支持这个平台时是 `None`。
    pub command: Option<Vec<String>>,
    pub settings: Vec<Setting>,
    pub network: bool,
    pub unknown_space: bool,
    /// 最多同时交给它几个请求。
    pub concurrency: usize,
}

/// 驱动的 id 是否合法：小写字母、数字、`-`，不以 `-` 开头。
pub fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn text(m: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        // 控制字符会弄乱终端和日志。
        Some(Value::String(s)) if s.chars().any(|c| c.is_control() && c != '\n') => {
            Err(format!("{key} 里有控制字符"))
        }
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} 要写成字符串")),
    }
}

fn needed(m: &Map<String, Value>, key: &str) -> Result<String, String> {
    text(m, key)?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("缺少 {key}"))
}

fn yes(m: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} 要写成 true 或 false")),
    }
}

fn strings(v: &Value, what: &str) -> Result<Vec<String>, String> {
    let bad = || format!("{what} 要写成字符串的数组");
    v.as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|s| s.as_str().map(str::to_string).ok_or_else(bad))
        .collect()
}

fn command(v: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let list = match v {
        Some(Value::Object(by_os)) => match by_os.get(std::env::consts::OS) {
            Some(v) => v,
            None => return Ok(None),
        },
        Some(v @ Value::Array(_)) => v,
        _ => return Err("缺少 command（程序和参数的数组，或者按平台分开写）".into()),
    };
    let list = strings(list, "command")?;
    let program = list.first().filter(|p| !p.is_empty());
    let Some(program) = program else {
        return Err("command 里没有写程序".into());
    };
    if Path::new(program)
        .components()
        .any(|c| c == Component::ParentDir)
    {
        return Err("command 的程序不能用 .. 指到驱动目录外面".into());
    }
    if list.iter().any(|a| a.contains('\0')) {
        return Err("command 里有空字符".into());
    }
    Ok(Some(list))
}

fn setting(v: &Value) -> Result<Setting, String> {
    let m = v.as_object().ok_or("要写成对象")?;
    let key = needed(m, "key")?;
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if key.len() > 64 || !key.bytes().all(ok) {
        return Err(format!("key 只能用字母、数字、- 和 _：{key}"));
    }
    let kind = match needed(m, "kind")?.as_str() {
        "text" => Kind::Text,
        "number" => Kind::Number,
        "choice" => Kind::Choice,
        "secret" => Kind::Secret,
        "path" => Kind::Path,
        other => return Err(format!("{key} 的 kind 不认识：{other}")),
    };
    let choices = match m.get("choices") {
        Some(v) => strings(v, "choices")?,
        None => Vec::new(),
    };
    if (kind == Kind::Choice) == choices.is_empty() {
        return Err(format!("{key}：kind 是 choice 时要有 choices，别的不能有"));
    }
    let s = Setting {
        label: text(m, "label")?.unwrap_or_else(|| key.clone()),
        kind,
        choices,
        required: yes(m, "required")?,
        default: text(m, "default")?,
        help: text(m, "help")?.unwrap_or_default(),
        test_subdir: yes(m, "test_subdir")?,
        key,
    };
    if s.kind == Kind::Secret && s.default.is_some() {
        return Err(format!("{}：密钥不能有默认值", s.key));
    }
    if s.test_subdir && !matches!(s.kind, Kind::Text | Kind::Path) {
        return Err(format!("{}：test_subdir 只能用在 text 和 path 上", s.key));
    }
    if let Some(d) = s.default.as_deref().filter(|d| !d.is_empty()) {
        s.check(d)?;
    }
    Ok(s)
}

impl Setting {
    /// 一个填了的值是否合法。错误里不带密钥的值。
    fn check(&self, v: &str) -> Result<(), String> {
        let label = &self.label;
        if v.contains(['\n', '\r', '\0']) {
            return Err(format!("{label} 里不能有换行"));
        }
        match self.kind {
            Kind::Number if v.parse::<u64>().is_err() => {
                Err(format!("{label} 要写成非负整数：{v}"))
            }
            Kind::Choice if !self.choices.iter().any(|c| c == v) => {
                Err(format!("{label} 只能是 {}：{v}", self.choices.join("、")))
            }
            Kind::Path if !Path::new(v).is_absolute() => {
                Err(format!("{label} 要写成绝对路径：{v}"))
            }
            _ => Ok(()),
        }
    }
}

impl Manifest {
    /// 读一个驱动目录里的说明文件。`id` 是目录名。
    pub fn load(dir: &Path, id: &str) -> Result<Self, String> {
        let path = dir.join(FILE);
        let read = || -> std::io::Result<Vec<u8>> {
            use std::io::Read;
            let mut b = Vec::new();
            std::fs::File::open(&path)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut b)?;
            Ok(b)
        };
        let bytes = read().map_err(|e| format!("读不了 {FILE}：{e}"))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(format!("{FILE} 太大"));
        }
        let m = Self::parse(&bytes).map_err(|e| format!("{FILE} 不对：{e}"))?;
        if m.id != id {
            return Err(format!("{FILE} 里的 id 是 {}，和目录名 {id} 不一样", m.id));
        }
        Ok(m)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let m = v.as_object().ok_or("最外层要是一个对象")?;
        let id = needed(m, "id")?;
        if !id_ok(&id) {
            return Err("id 只能用小写字母、数字和 -，不超过 40 个字符".into());
        }
        match m.get("protocol").and_then(Value::as_u64) {
            Some(PROTOCOL) => {}
            Some(p) => {
                return Err(format!(
                    "协议版本是 {p}，这个版本的 FileStore 只认 {PROTOCOL}"
                ));
            }
            None => return Err("缺少 protocol（协议版本，整数）".into()),
        }
        let mut settings: Vec<Setting> = Vec::new();
        if let Some(list) = m.get("settings") {
            for v in list.as_array().ok_or("settings 要写成数组")? {
                let s = setting(v).map_err(|e| format!("settings：{e}"))?;
                if settings.iter().any(|x| x.key == s.key) {
                    return Err(format!("settings 里 {} 重复了", s.key));
                }
                settings.push(s);
            }
        }
        let concurrency = match m.get("concurrency") {
            None | Some(Value::Null) => 1,
            Some(v) => (v.as_u64().and_then(|n| usize::try_from(n).ok()))
                .filter(|n| (1..=MAX_CONCURRENCY).contains(n))
                .ok_or_else(|| format!("concurrency 要写成 1 到 {MAX_CONCURRENCY} 的整数"))?,
        };
        if settings.iter().filter(|s| s.test_subdir).count() > 1 {
            return Err("至多一个配置项能写 test_subdir".into());
        }
        Ok(Self {
            id,
            name: needed(m, "name")?,
            version: needed(m, "version")?,
            description: text(m, "description")?.unwrap_or_default(),
            command: command(m.get("command"))?,
            settings,
            network: yes(m, "network")?,
            unknown_space: yes(m, "unknown_space")?,
            concurrency,
        })
    }

    /// 要运行的程序：驱动目录里有这个文件就用它，否则到系统的程序搜索路径里找。参数里的 `{dir}`
    /// 换成驱动目录：驱动不在自己的目录里运行，免得往里写了东西、下次就算程序变了。
    pub fn program(&self, dir: &Path) -> Result<(PathBuf, Vec<String>), String> {
        let c = self
            .command
            .as_deref()
            .ok_or_else(|| format!("这个驱动不支持这个平台（{}）", std::env::consts::OS))?;
        let (program, args) = c.split_first().ok_or("command 是空的")?;
        let lost = args.iter().find(|a| !a.is_empty() && dir.join(a).is_file());
        if let Some(a) = lost.filter(|a| !Path::new(a).is_absolute()) {
            return Err(format!(
                "command 的参数 {a} 是驱动目录里的文件，要写成 {{dir}}/{a}：驱动不在自己的目录里运行"
            ));
        }
        let shown = dir.to_str().ok_or("驱动目录的路径不是有效的 UTF-8")?;
        let args = args.iter().map(|a| a.replace("{dir}", shown)).collect();
        let own = dir.join(program);
        if own.is_file() {
            return Ok((own, args));
        }
        if Path::new(program).components().count() > 1 && !Path::new(program).is_absolute() {
            return Err(format!("驱动目录里没有 {program}"));
        }
        Ok((PathBuf::from(program), args))
    }

    /// 将要运行的命令，给用户看的：`{dir}` 已经换掉。
    pub fn shown_command(&self, dir: &Path) -> Option<String> {
        let c = self.command.as_deref()?;
        Some(c.join(" ").replace("{dir}", &dir.to_string_lossy()))
    }

    /// 补上用户没填的项的默认值，去掉空的。默认值在添加存储位置时就记下来：以后的版本改了默认值，
    /// 不能让已有的存储位置换到别的地方去。
    pub fn complete(&self, config: &Config) -> Config {
        let mut out = Config::new();
        for (k, v) in &config.0 {
            if !v.is_empty() {
                out = out.with(k, v);
            }
        }
        for s in &self.settings {
            if let Some(d) = s.default.as_deref().filter(|d| !d.is_empty())
                && out.get(&s.key).is_none()
            {
                out = out.with(&s.key, d);
            }
        }
        out
    }

    /// 配置是否合乎说明。
    pub fn check(&self, config: &Config) -> Result<(), String> {
        for (k, v) in &config.0 {
            let s = self.settings.iter().find(|s| s.key == *k);
            let Some(s) = s else {
                let known: Vec<_> = self.settings.iter().map(|s| s.key.as_str()).collect();
                return Err(format!("没有配置项 {k}，有的是：{}", known.join("、")));
            };
            s.check(v)?;
        }
        for s in self.settings.iter().filter(|s| s.required) {
            if config.get(&s.key).is_none_or(str::is_empty) {
                return Err(format!("缺少配置项 {}（{}）", s.key, s.label));
            }
        }
        Ok(())
    }

    /// 配置里密钥的值：日志和错误说明里要遮住。
    pub fn secrets(&self, config: &Config) -> Vec<String> {
        self.settings
            .iter()
            .filter(|s| s.kind == Kind::Secret)
            .filter_map(|s| config.get(&s.key))
            // 太短的值遮不住什么，反而把说明弄得没法读。
            .filter(|v| v.len() >= 4)
            .map(str::to_string)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"id":"demo","name":"示例","version":"1","protocol":1,
        "command":["run","a b"],"settings":[
        {"key":"path","kind":"text","label":"目录","required":true,"test_subdir":true},
        {"key":"n","kind":"number","default":"3"},
        {"key":"mode","kind":"choice","choices":["a","b"]},
        {"key":"token","kind":"secret","label":"令牌"}]}"#;

    #[test]
    fn settings_are_checked_against_the_manifest_and_defaults_are_written_down() {
        let m = Manifest::parse(GOOD.as_bytes()).unwrap();
        let c = m.complete(&Config::new().with("path", "/x").with("mode", ""));
        assert_eq!(c, Config::new().with("path", "/x").with("n", "3"));
        m.check(&c).unwrap();
        let refused = |c: Config| m.check(&c).unwrap_err();
        assert!(refused(Config::new()).contains("path"));
        let ok = || Config::new().with("path", "/x");
        assert!(refused(ok().with("n", "-1")).contains("整数"));
        assert!(refused(ok().with("mode", "c")).contains("a、b"));
        assert!(refused(ok().with("other", "c")).contains("没有配置项 other"));
        // 说明里不带密钥的值。
        let e = refused(ok().with("token", "hunter2\nx"));
        assert!(e.contains("令牌") && !e.contains("hunter2"), "{e}");
        assert_eq!(m.secrets(&ok().with("token", "hunter2")), ["hunter2"]);
    }

    #[test]
    fn a_manifest_that_makes_no_sense_is_refused_with_the_reason() {
        for (from, to, why) in [
            ("\"demo\"", "\"../x\"", "id"),
            ("\"protocol\":1", "\"protocol\":2", "协议版本是 2"),
            ("[\"run\",\"a b\"]", "[]", "没有写程序"),
            ("[\"run\",\"a b\"]", "[\"../run\"]", ".."),
            ("\"number\"", "\"float\"", "kind"),
            ("\"key\":\"n\"", "\"key\":\"path\"", "重复"),
            ("\"key\":\"n\"", "\"key\":\"a=b\"", "key"),
            ("\"version\":\"1\"", "\"version\":1", "version"),
            (
                "\"protocol\":1",
                "\"protocol\":1,\"concurrency\":0",
                "concurrency",
            ),
        ] {
            let text = GOOD.replacen(from, to, 1);
            assert_ne!(text, GOOD);
            let e = Manifest::parse(text.as_bytes()).unwrap_err();
            assert!(e.contains(why), "{from} → {to}：{e}");
        }
        assert!(Manifest::parse(b"[]").is_err());
        let none = GOOD.replacen("[\"run\",\"a b\"]", "{\"plan9\":[\"x\"]}", 1);
        assert_eq!(Manifest::parse(none.as_bytes()).unwrap().command, None);
    }
}
