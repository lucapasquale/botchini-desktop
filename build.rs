use embed_manifest::{embed_manifest, manifest::DpiAwareness, new_manifest};

fn main() {
    // Themed controls, and real pixels instead of a blurry upscale on scaled displays
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest(new_manifest("Botchini.Desktop").dpi_awareness(DpiAwareness::System))
            .expect("embedding the manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
