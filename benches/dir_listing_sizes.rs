use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use std::path::{Path, PathBuf};

use static_web_server::directory_listing::{DirSizes, DirSizesOpts};

/// Creates `width` directories on each of `depth` levels below `dir`, one small file in each.
fn create_tree(dir: &Path, width: usize, depth: usize) {
    if depth == 0 {
        return;
    }
    for i in 0..width {
        let sub = dir.join(format!("dir-{i:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), b"x").unwrap();
        create_tree(&sub, width, depth - 1);
    }
}

fn dir_sizes_get_benchmark(c: &mut Criterion) {
    let tmp = std::env::temp_dir().join(format!("sws-bench-dir-sizes-{}", std::process::id()));
    create_tree(&tmp, 8, 4);
    let root = tmp.canonicalize().unwrap();
    let opts = DirSizesOpts {
        include_hidden: false,
        follow_symlinks: false,
    };
    let sizes = DirSizes::compute(std::slice::from_ref(&root), opts).unwrap();

    let dirs: [(&str, PathBuf); 2] = [
        ("depth_1", root.join("dir-03")),
        ("depth_4", root.join("dir-03/dir-05/dir-07/dir-01")),
    ];
    for (name, dir) in &dirs {
        c.bench_with_input(BenchmarkId::new("dir_sizes_get", name), dir, |b, dir| {
            b.iter(|| sizes.get(&root, dir))
        });
    }

    std::fs::remove_dir_all(&tmp).unwrap();
}

criterion_group!(dir_listing_sizes_bench, dir_sizes_get_benchmark);
criterion_main!(dir_listing_sizes_bench);
