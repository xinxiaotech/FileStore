#!/usr/bin/env python3
"""生成 licenses/THIRD-PARTY-LICENSES.txt：编进发布的程序里的第三方组件和它们的许可文本。

  python3 licenses/generate.py           重新生成
  python3 licenses/generate.py --check   核对提交的那份和现在的依赖一致（CI 用），不一致时退出码是 1
  python3 licenses/generate.py --rust    升级 rustc 之后：从当前工具链重新抄 Rust 标准库的部分，再重新生成

要先构建过网页界面（`sh web/build.sh`，CI 里是 `npm run build`）：打进界面的 npm 包按构建结果算。
crate 按 Cargo.lock 和下面的发布平台算，不含只在编译时用的（构建脚本、过程宏、测试）。
有判断不了的（没见过的许可、找不到许可文本、没登记的 C 代码）就停下来说明，由人决定。
"""

import difflib
import html
import json
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
OUT = HERE / "THIRD-PARTY-LICENSES.txt"
RUST_STD = HERE / "rust-std.json"

# 发布哪些平台的程序，和 .github/workflows/ci.yml 的 build、container 任务一致。
TARGETS = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
]
PROGRAMS = ["filestore-cli", "filestore-driver-rclone"]

# 接受的许可，以及认出它的文本用的句子。有几种可选时选排在前面的。
# 都允许随 MIT 的程序分发，只要求带上文本。要加别的许可先确认这一点。
ACCEPTED = {
    "MIT": "The above copyright notice and this permission notice",
    "MIT-0": "Permission is hereby granted, free of charge",
    "BSD-2-Clause": "Redistributions in binary form must reproduce",
    "BSD-3-Clause": "Neither the name",
    "ISC": "Permission to use, copy, modify, and/or distribute",
    "Zlib": "This software is provided 'as-is'",
    "Unicode-3.0": "UNICODE LICENSE V3",
    "Apache-2.0": "TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION",
}

# 发布的包里没有附许可文本的：文本从上游抄来，放在 texts/ 里。
TEXTS = {
    "winfsp_wrs": "winfsp_wrs.txt",
    "winfsp_wrs_sys": "winfsp_wrs.txt",
    "block2": "objc2.txt",
    "dispatch2": "objc2.txt",
    "objc2": "objc2.txt",
    "objc2-encode": "objc2.txt",
}

# 带着 C 或汇编代码的 crate：里面是谁的代码、按什么许可。
# 值是 (名字, 许可, 地址, crate 里的许可文件或者直接写的说明)；None 是 crate 自己的代码，不另外列。
BUNDLED_C = {
    "blake3": None,
    "zstd-sys": ("Zstandard", "BSD-3-Clause", "https://github.com/facebook/zstd", Path("zstd/LICENSE")),
    "libsqlite3-sys": (
        "SQLite",
        "Public domain",
        "https://sqlite.org/copyright.html",
        "The author disclaims copyright to this source code. SQLite is in the public domain.\n",
    ),
}

# 标准库里不进程序、或者是标准库自己的一部分的 crate。
STD_OWN = {
    "alloc", "c", "compiler_builtins", "core", "panic_abort", "panic_unwind", "std", "std_detect",
    "sysroot", "unwind", "rustc_std_workspace_alloc", "rustc_std_workspace_core", "rustc_std_workspace_std",
}  # fmt: skip
STD_NOT_LINKED = {"getopts", "proc_macro", "profiler_builtins", "rustc_literal_escaper", "test"}


class Problem(Exception):
    pass


def run(*cmd):
    p = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True, encoding="utf-8")
    if p.returncode:
        raise Problem(f"{' '.join(cmd)} 失败")
    return p.stdout


def words(text):
    return re.sub(r"\s+", " ", text.replace("’", "'").replace("‘", "'"))


def chosen(expression, who):
    """许可的表达式里要遵守哪几个：OR 选一个，AND 全要。"""
    tokens = re.findall(r"[()]|[^\s()]+", expression.replace("/", " OR "))
    order = list(ACCEPTED)

    def either():
        options = [both()]
        while tokens and tokens[0] == "OR":
            tokens.pop(0)
            options.append(both())
        options = [o for o in options if o is not None]
        return min(options, key=lambda o: [order.index(i) for i in o], default=None)

    def both():
        parts = [one()]
        while tokens and tokens[0] == "AND":
            tokens.pop(0)
            parts.append(one())
        return None if None in parts else sorted({i for p in parts for i in p}, key=order.index)

    def one():
        t = tokens.pop(0)
        if t == "(":
            inner = either()
            tokens.pop(0)
            return inner
        # 附加的例外只会放宽；这里不认，另有可选的许可时选那个。
        if tokens and tokens[0] == "WITH":
            del tokens[:2]
            return None
        return [t] if t in ACCEPTED else None

    result = either()
    if tokens or not result:
        raise Problem(f"{who} 的许可是 {expression}：没有登记过能不能用，确认后改 ACCEPTED")
    return result


def matching(files, licence, who):
    """在 [(文件名, 内容)] 里找出这个许可的文本。文件名里写着这个许可的优先。"""
    # 写着“BSD-3-Clause AND BSD-2-Clause”的包各有一个文件，内容互相包含，所以先看文件名。
    fits = [(n, t) for n, t in files if words(ACCEPTED[licence]).lower() in words(t).lower()]
    plain = licence.lower().replace("-", "")
    named = [f for f in fits if plain in re.sub(r"[-_.]", "", f[0].lower())]
    family = [f for f in fits if licence.split("-")[0].lower() in f[0].lower()]
    # chrono 这样几种许可写在一个文件里的，整个文件都带上。
    for group in (named, family, fits):
        if group:
            return group[0][1]
    raise Problem(f"{who} 里找不到 {licence} 的文本：从上游抄一份放进 texts/，登记到 TEXTS")


def package_files(folder):
    pattern = re.compile(r"(?i)(un)?licen[sc]e|copying|notice|copyright")
    return [
        (f.name, f.read_text(encoding="utf-8"))
        for f in sorted(folder.iterdir())
        if f.is_file() and pattern.match(f.name)
    ]


def component(name, version, expression, url, files):
    who = f"{name} {version}".strip()
    licences = chosen(expression, who)
    texts = [matching(files, i, who) for i in licences]
    # Apache-2.0 第 4(d) 条：有 NOTICE 就要一起带上。
    texts += [t for n, t in files if n.lower().startswith("notice")]
    return {"name": who, "licence": " AND ".join(licences), "url": url, "texts": texts}


def has_c_code(folder):
    apart = {"test", "tests", "examples", "benches"}
    return any(
        f.suffix.lower() in (".c", ".s", ".asm", ".cpp", ".cc") and not apart & set(f.relative_to(folder).parts)
        for f in folder.rglob("*")
    )


def crates():
    metadata = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--all-features"))
    packages = {(p["name"], p["version"]): p for p in metadata["packages"]}
    shipped = set()
    for target in TARGETS:
        tree = run(
            "cargo", "tree", "--locked", "--all-features", "--target", target, "--no-dedupe",
            "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
            *(a for p in PROGRAMS for a in ("-p", p)),
        )  # fmt: skip
        for line in filter(None, tree.splitlines()):
            name, version = line.split()[:2]
            shipped.add((name, version.removeprefix("v")))
    for key in sorted(shipped):
        p = packages[key]
        if p["source"] is None:
            continue
        name, version = key
        folder = Path(p["manifest_path"]).parent
        if not p["license"]:
            raise Problem(f"{name} 没有写许可")
        files = package_files(folder)
        if name in TEXTS:
            files = [(TEXTS[name], (HERE / "texts" / TEXTS[name]).read_text(encoding="utf-8"))]
        url = (p["repository"] or f"https://crates.io/crates/{name}").removesuffix(".git")
        yield component(name, version, p["license"], url, files)

        if not has_c_code(folder):
            continue
        if name not in BUNDLED_C:
            raise Problem(f"{name} 带着 C 或汇编代码：看清是谁的、按什么许可，登记到 BUNDLED_C")
        if BUNDLED_C[name]:
            inner, licence, link, text = BUNDLED_C[name]
            if isinstance(text, Path):
                text = (folder / text).read_text(encoding="utf-8")
            yield {"name": f"{inner}（在 {name} {version} 里）", "licence": licence, "url": link, "texts": [text]}


def npm_packages():
    ui = ROOT / "web" / "ui"
    built = ui / "dist" / "bundled-packages.json"
    if not built.is_file():
        raise Problem("没有 web/ui/dist/bundled-packages.json：先构建网页界面（sh web/build.sh）")
    for name in json.loads(built.read_text(encoding="utf-8")):
        folder = ui / "node_modules" / name
        if not folder.is_dir():
            raise Problem(f"网页界面里有 {name}，但 web/ui/node_modules 里没有这个包")
        p = json.loads((folder / "package.json").read_text(encoding="utf-8"))
        url = p.get("repository") or f"https://www.npmjs.com/package/{name}"
        url = url["url"] if isinstance(url, dict) else url
        url = re.sub(r"^git\+|\.git$", "", url)
        # vite 在自己的许可后面附了它这个工具带着的全部依赖，那些不进界面。
        files = [(n, t.split("\n# Licenses of bundled dependencies")[0]) for n, t in package_files(folder)]
        yield component(name, p["version"], p["license"], url, files)


def copy_rust_std():
    """从工具链自带的版权说明里抄出编进程序的那几个。"""
    sysroot = Path(run("rustc", "--print", "sysroot").strip())
    docs = sysroot / "share" / "doc" / "rust"
    page = (docs / "COPYRIGHT-library.html").read_text(encoding="utf-8")
    listed = {}
    for block in page.split("<h3>")[1:]:
        title = html.unescape(block.split("</h3>")[0]).split()[-1]
        name = re.sub(r"-\d.*$", "", title)
        expression = html.unescape(re.search(r"License:</b>([^<]*)", block)[1]).strip()
        files = [
            (html.unescape(n), html.unescape(t).strip("\n") + "\n")
            for n, t in re.findall(r"<summary><code>(.*?)</code></summary>\s*<pre>(.*?)</pre>", block, re.S)
        ]
        listed.setdefault(name.replace("-", "_"), []).append((name, expression, files))

    # 三个系统的标准库用的 crate 不一样，都要看到；同一个系统的几种工具链用的一样。
    libs = []
    for system in ("linux-gnu", "apple-darwin", "pc-windows-*"):
        here = list((sysroot / "lib" / "rustlib").glob(f"*{system}/lib/*.rlib"))
        if not here:
            raise Problem(f"当前工具链没有装 {system} 的标准库：用 rustup target add 装一个")
        libs += here
    linked = {re.sub(r"^lib(.*)-[0-9a-f]+\.rlib$", r"\1", p.name) for p in libs}
    found = []
    for crate in sorted(linked - STD_OWN - STD_NOT_LINKED):
        if crate == "addr2line":  # 工具链的说明里漏了它。
            text = (HERE / "texts" / "addr2line.txt").read_text(encoding="utf-8")
            listed[crate] = [("addr2line", "Apache-2.0 OR MIT", [("LICENSE-MIT", text)])]
        if crate not in listed:
            raise Problem(f"标准库里有 {crate}，工具链的版权说明里没有它")
        # 说明里同一个 crate 可能有几个版本，看不出标准库用的是哪个：不写版本，文本不同的都带上。
        texts = []
        for name, expression, files in listed[crate]:
            c = component(name, "", expression, f"https://crates.io/crates/{name}", files)
            texts += [t for t in c["texts"] if t not in texts]
        found.append({**c, "texts": texts})

    def licence_text(name):
        return (docs / "licenses" / f"{name}.txt").read_text(encoding="utf-8")

    own = {
        "name": "Rust standard library",
        "licence": "MIT AND Apache-2.0 WITH LLVM-exception AND Unicode-3.0",
        "url": "https://github.com/rust-lang/rust",
        "texts": [
            "Copyright (c) The Rust Project Developers (see https://thanks.rust-lang.org)\n"
            "Parts: Copyright (c) 2014 Alex Crichton; Copyright (c) 2019 The Crossbeam Project Developers\n\n"
            + (licence_text("MIT").split("\n\n", 2)[2]),
            "compiler-builtins, part of the Rust standard library:\n"
            "Copyright (c) 2003-2019 University of Illinois at Urbana-Champaign\n\n"
            + licence_text("Apache-2.0").rstrip("\n") + "\n\n" + licence_text("LLVM-exception"),
            licence_text("Unicode-3.0"),
        ],
    }
    data = {"rustc": run("rustc", "--version").strip(), "components": [own, *found]}
    RUST_STD.write_text(json.dumps(data, ensure_ascii=False, indent=1) + "\n", encoding="utf-8", newline="\n")


def document():
    std = json.loads(RUST_STD.read_text(encoding="utf-8"))
    sections = [
        ("Rust 标准库", std["components"]),
        ("Rust crate 和它们带着的 C 库", list(crates())),
        ("网页界面里的 npm 包", list(npm_packages())),
    ]
    numbers, users, lists = {}, {}, []
    for title, components in sections:
        lists += ["", title, ""]
        for c in components:
            refs = []
            for t in c["texts"]:
                t = "\n".join(line.rstrip() for line in t.replace("\r\n", "\n").strip("\n").split("\n"))
                # 只差换行和空格的算同一份。
                n = numbers.setdefault(words(t).strip(), (len(numbers) + 1, t))[0]
                users.setdefault(n, []).append(c["name"])
                refs.append(f"[{n}]")
            lists.append(f"  {c['name']}  {c['licence']}  {' '.join(dict.fromkeys(refs))}")
            lists.append(f"      {c['url']}")
    lines = [
        "FileStore 使用的第三方组件",
        "Third-party components in FileStore",
        "",
        "FileStore 自己按 MIT 许可发布。编进它的程序（filestore、filestore-driver-rclone）和网页界面的",
        "第三方组件列在下面，写着选用的许可，方括号里是后面许可文本的编号。",
        "各平台、各种构建用到的组件不完全一样，这里列的是全部。",
        "",
        "FileStore itself is released under the MIT license. The third-party components built into its",
        "programs and web interface are listed below with the license that applies; the numbers in",
        "brackets refer to the license texts that follow. The list covers all platforms and builds.",
        "",
        "Windows 上的挂载使用 WinFsp，它不包含在 FileStore 里，要另外安装：",
        "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos",
        "https://github.com/winfsp/winfsp",
        *lists,
    ]
    for number, text in numbers.values():
        lines += ["", "=" * 80, f"[{number}] {', '.join(dict.fromkeys(users[number]))}", "=" * 80, "", text]
    return "\n".join(lines) + "\n"


def main(args):
    if args not in ([], ["--check"], ["--rust"]):
        print(__doc__, file=sys.stderr)
        return 2
    if args == ["--rust"]:
        copy_rust_std()
    new = document()
    if args != ["--check"]:
        OUT.write_text(new, encoding="utf-8", newline="\n")
        return 0
    old = OUT.read_text(encoding="utf-8")
    if new == old:
        return 0
    diff = list(difflib.unified_diff(old.splitlines(), new.splitlines(), "提交的", "现在的依赖", lineterm="", n=0))
    print("\n".join(diff[:80]), file=sys.stderr)
    raise Problem("THIRD-PARTY-LICENSES.txt 和现在的依赖不一致：运行 python3 licenses/generate.py 并提交")


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except Problem as e:
        print(f"错误：{e}", file=sys.stderr)
        sys.exit(1)
