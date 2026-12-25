use std::path::PathBuf;

fn main() {
    // Compile the .slint scene with resources (fonts/images) pre-rendered for
    // the no_std software renderer. Isolated in its own crate so root-crate
    // build.rs changes (stamp_build_sigil watching src/, crates/, .git/*,
    // OTA_BUILD) do not trigger a Slint recompile on every Rust edit.
    //
    // PER-BOARD SCENE ROOT (#cyd-c5). The Slint layouts are absolute-positioned
    // for a specific panel, so each board compiles its own root:
    //
    //   default (board-waveshare-c6) -> ui/slint/shell.slint  (410x502 portrait)
    //   feature `cyd` (C5 / S3 CYD)  -> ui/cyd/shell.slint    (320x240 landscape)
    //
    // Both roots must export the same component surface (WatchShell + its
    // properties/callbacks) — slint_shell.rs compiles against whichever is
    // selected. The CYD set may import shared pieces from ui/slint/ (theme,
    // controls) where their fixed sizes fit the smaller panel; that judgement
    // is the layout work's, not this build script's.
    //
    // FALLBACK while the CYD set is being built: if the CYD root does not exist
    // yet, compile the C6 scene and say so loudly — a 410x502 scene on a 320x240
    // panel renders cropped garbage, but it LINKS, which is what the C5 arm
    // needs for stack/image measurement before the layouts land. The warning is
    // the discriminator between "wrong layout by fallback" and "wrong layout by
    // bug".
    // The S3 CYD is the same 320x240 landscape class, so it shares the ui/cyd
    // scene set until a layout pass says otherwise (board_es3c28p.rs's panel
    // facts differ driver-side — MADCTL/inversion — not scene-side).
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/watch-ui must live two levels below the repo root");

    let cyd = std::env::var("CARGO_FEATURE_CYD").is_ok();
    let cyd_root = repo_root.join("ui/cyd/shell.slint");
    let ui_root = if cyd && cyd_root.exists() {
        cyd_root
    } else {
        if cyd {
            println!(
                "cargo:warning=cyd-class board: ui/cyd/shell.slint not present yet — compiling the C6 scene as a LINK-ONLY fallback (renders cropped on this panel)"
            );
        }
        repo_root.join("ui/slint/shell.slint")
    };
    let slint_config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config(&ui_root, slint_config)
        .unwrap_or_else(|e| panic!("failed to compile {}: {e}", ui_root.display()));
}
