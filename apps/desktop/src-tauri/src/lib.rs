#[cfg(all(not(debug_assertions), not(test), dev))]
compile_error!(
    "Release builds of haxsd-byok-desktop must embed the frontend via `npm --prefix apps/desktop run tauri:build` (or `--features tauri/custom-protocol`), never bare `cargo build --release`."
);

mod ca_install;
mod desktop;
#[cfg(not(dev))]
mod frontend;
mod portable;
mod resource_limits;
mod startup;
mod tray;
mod update;

// mimalloc 在释放时主动向操作系统归还内存,避免 glibc 保留页导致
// 长时间运行后的空闲内存无法回落到启动水平。
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub fn run() -> std::process::ExitCode {
    desktop::run()
}
