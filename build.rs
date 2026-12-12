//! 构建时注入语义化版本号，并在每次重新编译时自动递增 patch 位。
//!
//! - `version.txt` 保存"本次编译使用的版本"
//! - 构建脚本运行时：把当前值注入 `VEEE_VERSION`，再把文件写成下一版本（patch + 1）
//! - 只有源码 / 构建脚本变化导致重新编译时才递增，无变化的重复构建不会空增

use std::fs;
use std::path::PathBuf;

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = dir.join("version.txt");
    let current = fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0.1.0".to_string());

    println!("cargo:rustc-env=VEEE_VERSION={current}");
    let next = bump_patch(&current);
    let _ = fs::write(&path, format!("{next}\n"));

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=build.rs");
}

/// 0.1.0 -> 0.1.1
fn bump_patch(v: &str) -> String {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() == 3 {
        if let (Ok(a), Ok(b), Ok(c)) = (
            parts[0].parse::<u64>(),
            parts[1].parse::<u64>(),
            parts[2].parse::<u64>(),
        ) {
            return format!("{a}.{b}.{}", c + 1);
        }
    }
    "0.1.0".to_string()
}
