fn main() {
    println!("cargo::rerun-if-changed=locales/en.yml");
    println!("cargo::rerun-if-changed=locales/zh-CN.yml");
    println!("cargo::rerun-if-changed=locales/zh-TW.yml");

    // tensa GPU 后端统一平台判定：代码里只认 `cfg(tensa_available)`，不散落平台条件。
    //   --features tensa       + macOS            → Metal 后端可用
    //   --features tensa-cuda  （任意平台）         → CUDA 后端可用（运行时需 libnvrtc.so）
    //   --features tensa       + 非 macOS 无 cuda  → 构建报错（tensa 依赖本身也编不过，这里给出可读提示）
    // feature 变化会自动触发 build.rs 重跑，无需 rerun-if-env-changed。
    println!("cargo::rustc-check-cfg=cfg(tensa_available)");
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    let tensa = feature("TENSA");
    let tensa_cuda = feature("TENSA_CUDA");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    if tensa && (macos || tensa_cuda) {
        println!("cargo::rustc-cfg=tensa_available");
    } else if tensa {
        println!(
            "cargo::error=feature `tensa` 需要 macOS(Metal)；Linux/NVIDIA 请改用 `--features tensa-cuda`"
        );
    }
}
