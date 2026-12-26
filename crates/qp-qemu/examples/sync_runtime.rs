//! Refreshes cached Android 13 and Android 17 runtime images under `~/.cache/qemuplay/runtime/`
//! (initrds and Teto/NDK bridge overlays) without touching user config or instance userdata.

use std::path::PathBuf;

use qp_core::paths::AppPaths;
use qp_qemu::{
    ensure_a17_runtime, ensure_initrd_current, ensure_teto_overlay, InitrdPatchConfig,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let discovered = AppPaths::from_xdg()?;
    let scratch = std::env::temp_dir().join("qp-sync-runtime-dummy");
    let paths = AppPaths::with_base(
        scratch.join("cfg"),
        scratch.join("data"),
        discovered.cache_dir.clone(),
        scratch.join("run"),
    );

    println!("[sync-runtime] cache_dir={}", paths.cache_dir.display());

    let mut log_progress = |p: qp_qemu::ProvisionProgress| {
        println!(
            "[sync-runtime] {:?}: {} ({:.0}%)",
            p.stage,
            p.artifact,
            p.fraction * 100.0
        );
    };

    let rebuilt_initrd = ensure_initrd_current(&paths, &InitrdPatchConfig::default())?;
    println!("[sync-runtime] A13 initrd-gki61.img rebuilt={rebuilt_initrd}");

    let overlay: PathBuf = ensure_teto_overlay(&paths, &mut log_progress)?;
    println!("[sync-runtime] A13 teto-overlay.img ready: {}", overlay.display());

    ensure_a17_runtime(&paths, &mut log_progress)?;
    println!(
        "[sync-runtime] A17 runtime ready: initrd={} bridge={}",
        paths.a17_initrd().display(),
        paths.a17_bridge().display()
    );

    Ok(())
}
