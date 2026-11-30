use std::env;
use std::path::PathBuf;

fn main() {
    // Plain "fluent" (not "fluent-dark") so AppWindow can switch the stock
    // widgets between dark and light at runtime via Palette.color-scheme.
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".to_string()),
    )
    .expect("Slint compilation failed");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    #[cfg(target_os = "windows")]
    if target_os == "windows" {
        // winres fills FileVersion/ProductVersion from CARGO_PKG_VERSION, which
        // is what Windows shows under Properties > Details.
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/logo.ico");
        res.set("ProductName", "Third Eye");
        res.set("LegalCopyright", env!("CARGO_PKG_LICENSE"));
        if let Err(e) = res.compile() {
            println!("cargo:warning=Failed to embed Windows icon: {e}");
        }
        return;
    }

    if target_os != "macos" {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let template_path = manifest_dir.join("macos").join("Info.plist");
    println!("cargo:rerun-if-changed={}", template_path.display());

    // The checked-in plist is a template: fill in the Cargo version so the
    // macOS About box always matches Cargo.toml.
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION must be set");
    let template =
        std::fs::read_to_string(&template_path).expect("failed to read macos/Info.plist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let plist_path = out_dir.join("Info.plist");
    std::fs::write(&plist_path, template.replace("@APP_VERSION@", &version))
        .expect("failed to write generated Info.plist");

    println!(
        "cargo:rustc-link-arg-bin=third-eye-client=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist_path.display()
    );
}
