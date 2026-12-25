fn main() {
    let cyd = std::env::var("CARGO_FEATURE_CYD").is_ok();
    let entry = if cyd {
        "../../ui/cyd/shell.slint"
    } else {
        "../../ui/slint/shell.slint"
    };

    // Embed pre-rendered bitmap fonts for the software renderer so both
    // headless --screenshot and interactive desktop windows render identically
    // to the hardware firmware (and work with zero system font dependency).
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config(entry, config)
        .unwrap_or_else(|e| panic!("failed to compile {entry}: {e}"));

    println!("cargo:rerun-if-changed=../../ui/slint");
    if cyd {
        println!("cargo:rerun-if-changed=../../ui/cyd");
    }
}
