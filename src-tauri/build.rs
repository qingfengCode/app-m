fn main() {
    tauri_build::build();
    // 输出目录里有带应用清单的资源文件。tauri-build 只把它链接给可执行目标，
    // 测试程序靠 src/models.rs 的测试支持模块自己带上，需要能在这里找到它。
    // 只是多一个库查找目录，对其它目标没有影响
    println!(
        "cargo:rustc-link-search=native={}",
        std::env::var("OUT_DIR").expect("OUT_DIR 应由 cargo 设置")
    );
}
