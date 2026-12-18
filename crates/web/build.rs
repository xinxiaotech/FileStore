// 网页界面的构建产物不提交进仓库，由 `sh web/build.sh` 生成，编译时嵌入服务端。
// 文件缺失时在这里报错并给出提示，比 `include_str!` 的路径错误更容易看懂。
use std::path::Path;
use std::process::exit;

const INDEX: &str = "assets/index.html";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={INDEX}");
    if !Path::new(INDEX).is_file() {
        eprintln!(
            "错误：缺少网页界面的构建产物 crates/web/{INDEX}。\n\
             请先在仓库根目录运行 `sh web/build.sh`（需要 Docker），再重新编译。"
        );
        exit(1);
    }
}
