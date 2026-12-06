//! 把 icon.ico + 版本信息资源编译进 exe，任务栏/资源管理器显示抖音图标。
//!
//! 只用 Windows SDK 自带的 rc.exe，不引入额外 crate（避免离线环境拉不到依赖）。

use std::path::PathBuf;
use std::process::Command;

/// Windows SDK 的 Include 目录（rc.exe 不带默认头文件搜索路径，必须显式 /I）。
fn sdk_include_dirs(rc: &std::path::Path) -> Vec<PathBuf> {
    // rc 路径形如 .../Windows Kits/10/bin/<version>/x64/rc.exe，往上找到 10，再拼 Include/<version>。
    let mut dirs = Vec::new();
    let Some(version_dir) = rc.parent().and_then(|p| p.parent()) else {
        return dirs;
    };
    let Some(kits10) = version_dir.parent().and_then(|p| p.parent()) else {
        return dirs;
    };
    let Some(version) = version_dir.file_name() else {
        return dirs;
    };
    let include_root = kits10.join("Include").join(version);
    for sub in ["um", "shared", "ucrt"] {
        let dir = include_root.join(sub);
        if dir.is_dir() {
            dirs.push(dir);
        }
    }
    dirs
}

fn find_rc() -> Option<PathBuf> {
    if let Ok(exe) = std::env::var("RC_EXE") {
        let p = PathBuf::from(exe);
        if p.exists() {
            return Some(p);
        }
    }
    // 常见 SDK 安装位置，取版本号最大的一个。
    let roots = [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ];
    let mut versions: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            for arch in ["x64", "x86"] {
                let candidate = dir.join(arch).join("rc.exe");
                if candidate.exists() {
                    versions.push(candidate);
                }
            }
        }
    }
    versions.sort();
    versions.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=icon.ico");

    if !cfg!(target_os = "windows") {
        return;
    }

    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; exe icon will stay default");
        return;
    };
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res = out_dir.join("app.res");
    let mut cmd = Command::new(&rc);
    cmd.arg("/nologo");
    for dir in sdk_include_dirs(&rc) {
        cmd.arg(format!("/I{}", dir.display()));
    }
    let status = cmd.arg("/fo").arg(&res).arg("app.rc").status();
    match status {
        Ok(s) if s.success() && res.exists() => {
            println!("cargo:rustc-link-arg={}", res.display());
        }
        _ => println!("cargo:warning=rc.exe failed; exe icon will stay default"),
    }
}
