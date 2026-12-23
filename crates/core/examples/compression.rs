//! 压缩的开销和效果：开关交替着写、读同样的数据，量速度、处理器时间、存下的比例和内存。用法：
//! `cargo run --release -p filestore-core --example compression -- <目录> <写者个数> <轮数> <文件或目录>...`
//! 给文件时每个写者把它的内容反复写满 64 MiB（一个 blob），读完再整体检查一遍（每份副本读出、核对，每个 object 解一遍），然后随机改写 200 次 4 KiB、每次刷出；给目录时各个文件一个 blob，写完一个刷出
//! 一个。处理器时间和内存只在 Linux 上量得到。
//! 第一个参数前面加 `--encryption` 时，开关的是加密，压缩一直开着。
//! 改写会引起整理，每次平均重写几 MiB：在真的盘上，一个写者一轮要写约 1 GiB，盘上要留得下 64 MiB 的几倍。

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use filestore_core::clock::SystemClock;
use filestore_core::compression;
use filestore_core::data::{BlobId, DataLayer, Options};
use filestore_core::keys;
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::DesiredState;
use filestore_core::storage::{Config, builtin_drivers};

const MIB: usize = 1 << 20;
const PER_WRITER: usize = 64 * MIB;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let encryption = args.first().is_some_and(|a| a == "--encryption");
    if encryption {
        args.remove(0);
    }
    let [root, writers, rounds, inputs @ ..] = &args[..] else {
        panic!("要给目录、写者个数、轮数和至少一个文件或目录");
    };
    let writers: usize = writers.parse().unwrap();
    println!(
        "{:<14} {:>4} {:>4} {:>12} {:>14} {:>12} {:>14} {:>6} {:>10} {:>12} {:>12} {:>14}",
        "数据",
        "写者",
        if encryption { "加密" } else { "压缩" },
        "写 MiB/s",
        "写 CPU 毫秒/MiB",
        "读 MiB/s",
        "读 CPU 毫秒/MiB",
        "比例",
        "最多内存",
        "改 4 KiB 毫秒",
        "检查 MiB/s",
        "检查 CPU 毫秒/MiB"
    );
    for input in inputs {
        let files = contents(Path::new(input));
        let mut results = [Vec::new(), Vec::new()];
        for round in 0..rounds.parse().unwrap() {
            for on in [round % 2 == 0, round % 2 != 0] {
                results[usize::from(on)].push(run(
                    Path::new(root),
                    &files,
                    writers,
                    on,
                    encryption,
                ));
            }
        }
        for (on, mut r) in results.into_iter().enumerate() {
            let mut mid = |i: usize| {
                r.sort_by(|a, b| a[i].total_cmp(&b[i]));
                (r[0][i], r[r.len() / 2][i], r[r.len() - 1][i])
            };
            let speed =
                |(low, mid, high): (f64, f64, f64)| format!("{mid:.0}（{low:.0}–{high:.0}）");
            let cpu = |(low, mid, high): (f64, f64, f64)| format!("{mid:.2}（{low:.2}–{high:.2}）");
            println!(
                "{:<14} {writers:>4} {:>4} {:>12} {:>14} {:>12} {:>14} {:>6.3} {:>6.0} MiB {:>12} {:>12} {:>14}",
                Path::new(input).file_name().unwrap().to_string_lossy(),
                if on == 1 { "开" } else { "关" },
                speed(mid(0)),
                cpu(mid(1)),
                speed(mid(2)),
                cpu(mid(3)),
                mid(4).1,
                mid(5).1,
                cpu(mid(6)),
                speed(mid(7)),
                cpu(mid(8)),
            );
        }
    }
}

/// 一个文件的内容；或者一个目录里（含各层）全部文件的。
fn contents(p: &Path) -> Vec<Vec<u8>> {
    if !p.is_dir() {
        return vec![std::fs::read(p).unwrap()];
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(p).unwrap() {
        out.extend(contents(&e.unwrap().path()));
    }
    out
}

/// 处理器时间（秒），进程里全部线程的。
fn cpu() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or_default();
    let fields = after.split_whitespace().skip(11).take(2);
    fields.filter_map(|f| f.parse::<f64>().ok()).sum::<f64>() / 100.0
}

/// 从上次清零起最多占过多少内存（MiB）。
fn peak() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    let kib = line.and_then(|l| l.split_whitespace().next()?.parse::<f64>().ok());
    kib.unwrap_or_default() / 1024.0
}

/// 写一遍、读一遍：[写的速度，每 MiB 写的处理器毫秒，读的速度，每 MiB 读的，存下的比例，写时最多内存，改写一次 4 KiB
/// 几毫秒，检查的速度，每 MiB 检查的（MiB 按内容算）]。
fn run(root: &Path, files: &[Vec<u8>], writers: usize, on: bool, encryption: bool) -> [f64; 9] {
    let dir = root.join("compression-bench");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("disk")).unwrap();
    let meta = Arc::new(Meta::open(&dir.join("fs.db")).unwrap());
    meta.init_tile_size(64 << 20).unwrap();
    let config = Config::new().with("path", dir.join("disk").to_str().unwrap());
    let drivers = builtin_drivers();
    if encryption && on {
        meta.keep_master_keys_in(dir.join("keys"));
        let id = keys::prepare_master(&meta, false).unwrap();
        let groups = keys::show(&keys::export_master(&meta, id).unwrap());
        let typed = [(1, groups[0].clone()), (2, groups[1].clone())];
        keys::confirm_backup(&meta, id, &typed).unwrap();
    }
    let sealed = encryption && on;
    locations::add_with(
        &meta,
        &drivers,
        &SystemClock,
        "d",
        "local-dir",
        config,
        sealed,
    )
    .unwrap();
    locations::set_desired(&meta, "d", DesiredState::Enabled).unwrap();
    compression::set(&meta, Some(on || encryption)).unwrap();
    let stores = locations::attach_all(&meta, &drivers).unwrap().stores;
    // 不留在内存里：每次读都取回、核对、解压。
    let options = Options {
        memory_cache_bytes: 0,
        ..Options::default()
    };
    let layer = DataLayer::new(meta.clone(), stores, Arc::new(SystemClock), options).unwrap();

    let whole = files.len() == 1;
    let write = |t: usize| -> Vec<(BlobId, usize)> {
        if whole {
            let id = layer.create().unwrap();
            let mut at = 0;
            for piece in files[0].chunks(MIB).cycle() {
                let piece = &piece[..piece.len().min(PER_WRITER - at)];
                layer.write_at(id, at as u64, piece).unwrap();
                at += piece.len();
                if at == PER_WRITER {
                    break;
                }
            }
            layer.flush(id).unwrap();
            return vec![(id, at)];
        }
        let mine = files.iter().skip(t).step_by(writers);
        let blobs = mine.map(|f| {
            let id = layer.create().unwrap();
            layer.write_at(id, 0, f).unwrap();
            layer.flush(id).unwrap();
            (id, f.len())
        });
        blobs.collect()
    };
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let (start, busy) = (Instant::now(), cpu());
    let blobs: Vec<Vec<(BlobId, usize)>> = std::thread::scope(|s| {
        let write = &write;
        let all: Vec<_> = (0..writers).map(|t| s.spawn(move || write(t))).collect();
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let (wrote, wrote_cpu, memory) = (start.elapsed().as_secs_f64(), cpu() - busy, peak());
    let (start, busy) = (Instant::now(), cpu());
    std::thread::scope(|s| {
        for mine in &blobs {
            let layer = &layer;
            s.spawn(move || {
                for (id, len) in mine {
                    for at in (0..*len).step_by(8 * MIB) {
                        let got = layer.read_at(*id, at as u64, 8 * MIB as u64).unwrap();
                        assert_eq!(got.len(), (len - at).min(8 * MIB));
                    }
                }
            });
        }
    });
    let (read, read_cpu) = (start.elapsed().as_secs_f64(), cpu() - busy);
    let o = locations::overview(&meta, 1).unwrap();
    let (start, busy) = (Instant::now(), cpu());
    let checked = layer.check().unwrap();
    assert!(checked.undecodable.is_empty() && checked.good == checked.checked);
    let (check, check_cpu) = (start.elapsed().as_secs_f64(), cpu() - busy);
    let start = Instant::now();
    let mut x = 12345u64;
    let rewrites = if whole { 200 } else { 0 };
    for _ in 0..rewrites {
        x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(11);
        let from = (x >> 20) as usize % (files[0].len() / 4096) * 4096;
        let to = (x >> 30) % (PER_WRITER as u64 / 4096) * 4096;
        let id = blobs[0][0].0;
        layer
            .write_at(id, to, &files[0][from..from + 4096])
            .unwrap();
        layer.flush(id).unwrap();
    }
    let rewrite = start.elapsed().as_secs_f64() * 1000.0 / f64::from(rewrites.max(1));
    let mib = blobs.iter().flatten().map(|b| b.1).sum::<usize>() as f64 / MIB as f64;
    drop(layer);
    let _ = std::fs::remove_dir_all(&dir);
    [
        mib / wrote,
        wrote_cpu * 1000.0 / mib,
        mib / read,
        read_cpu * 1000.0 / mib,
        o.stored_bytes as f64 / o.object_bytes as f64,
        memory,
        rewrite,
        mib / check,
        check_cpu * 1000.0 / mib,
    ]
}
