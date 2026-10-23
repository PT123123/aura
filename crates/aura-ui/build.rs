use std::fs;
use std::path::{Path, PathBuf};

const APP_ICON_RESOURCE_ID: u16 = 1;
/// Same embedded icon the tray uses; the window process loads it for
/// WM_SETICON so the taskbar and Task Manager show the application art.
const TRAY_ICON_RESOURCE_ID: u16 = 101;

fn main() {
    println!("cargo:rerun-if-changed=ui/settings.slint");
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is required"));
    let out_dir = PathBuf::from(
        std::env::var("OUT_DIR").expect("OUT_DIR is required for resource generation"),
    );

    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
        slint_build::compile_with_config("ui/settings.slint", config)
            .expect("failed to compile settings UI");
        generate_windows_resources(&manifest_dir, &out_dir);
    }
}

/// Embed the application icon twice: as resource 1 (the convention Explorer
/// and Task Manager use for the executable's icon) and as resource 101, which
/// the window code loads for WM_SETICON.
fn generate_windows_resources(manifest_dir: &Path, out_dir: &Path) {
    let source_png = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("tray.png");
    if !source_png.exists() {
        panic!("missing source tray image: {}", source_png.display());
    }

    let generated_ico = out_dir.join("tray.ico");
    generate_multi_size_ico(&source_png, &generated_ico);

    let generated_rc = out_dir.join("aura-ui-auto.rc");
    let ico_path_for_rc = generated_ico.to_string_lossy().replace('\\', "/");
    let rc_payload = format!(
        "{} ICON \"{}\"\n{} ICON \"{}\"\n",
        APP_ICON_RESOURCE_ID, ico_path_for_rc, TRAY_ICON_RESOURCE_ID, ico_path_for_rc
    );
    fs::write(&generated_rc, rc_payload).expect("failed to write generated rc file");

    let generated_rc_str = generated_rc
        .to_str()
        .expect("generated rc path must be valid UTF-8");
    let _ = embed_resource::compile(generated_rc_str, embed_resource::NONE);
}

fn generate_multi_size_ico(source_png: &Path, output_ico: &Path) {
    let source = image::open(source_png)
        .unwrap_or_else(|e| panic!("failed to load {}: {}", source_png.display(), e))
        .to_rgba8();

    let sizes = [16u32, 20, 24, 32, 48, 64, 256];

    let mut icon_dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in sizes {
        let resized =
            image::imageops::resize(&source, size, size, image::imageops::FilterType::Lanczos3);
        let icon_image = ico::IconImage::from_rgba_data(size, size, resized.into_raw());
        let entry = ico::IconDirEntry::encode(&icon_image)
            .unwrap_or_else(|e| panic!("failed to encode {}x{} icon entry: {}", size, size, e));
        icon_dir.add_entry(entry);
    }

    let mut file = fs::File::create(output_ico)
        .unwrap_or_else(|e| panic!("failed to create {}: {}", output_ico.display(), e));
    icon_dir
        .write(&mut file)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", output_ico.display(), e));
}
