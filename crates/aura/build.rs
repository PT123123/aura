use std::fs;
use std::path::{Path, PathBuf};

const APP_ICON_RESOURCE_ID: u16 = 1;
const TRAY_ICON_RESOURCE_ID: u16 = 101;
const NEXT_BACKGROUND_ICON_RESOURCE_ID: u16 = 203;
const REFRESH_ICON_RESOURCE_ID: u16 = 204;
const RELOAD_SETTINGS_ICON_RESOURCE_ID: u16 = 205;
const SETTINGS_ICON_RESOURCE_ID: u16 = 201;
const EXIT_ICON_RESOURCE_ID: u16 = 202;
const NEXT_BACKGROUND_ICON_FALLBACK_RESOURCE_ID: u16 = 303;
const REFRESH_ICON_FALLBACK_RESOURCE_ID: u16 = 304;
const RELOAD_SETTINGS_ICON_FALLBACK_RESOURCE_ID: u16 = 305;
const SETTINGS_ICON_FALLBACK_RESOURCE_ID: u16 = 301;
const EXIT_ICON_FALLBACK_RESOURCE_ID: u16 = 302;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for asset in [
        "tray.png",
        "menu-next-background.png",
        "menu-refresh.png",
        "rotate-reload.png",
        "menu-settings.png",
        "menu-exit.png",
    ] {
        println!("cargo:rerun-if-changed=../../assets/{asset}");
    }

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is required"));
    let out_dir = PathBuf::from(
        std::env::var("OUT_DIR").expect("OUT_DIR is required for resource generation"),
    );

    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        generate_windows_resources(&manifest_dir, &out_dir);
    }
}

fn generate_windows_resources(manifest_dir: &Path, out_dir: &Path) {
    let source_png = manifest_dir.join("..").join("..").join("assets").join("tray.png");
    if !source_png.exists() {
        panic!("missing source tray image: {}", source_png.display());
    }
    let next_background_source_png = manifest_dir.join("..").join("..").join("assets").join("menu-next-background.png");
    if !next_background_source_png.exists() {
        panic!(
            "missing source menu next background image: {}",
            next_background_source_png.display()
        );
    }
    let refresh_source_png = manifest_dir.join("..").join("..").join("assets").join("menu-refresh.png");
    if !refresh_source_png.exists() {
        panic!(
            "missing source menu refresh image: {}",
            refresh_source_png.display()
        );
    }
    let reload_settings_source_png = manifest_dir.join("..").join("..").join("assets").join("rotate-reload.png");
    if !reload_settings_source_png.exists() {
        panic!(
            "missing source menu reload settings image: {}",
            reload_settings_source_png.display()
        );
    }
    let settings_source_png = manifest_dir.join("..").join("..").join("assets").join("menu-settings.png");
    if !settings_source_png.exists() {
        panic!(
            "missing source menu settings image: {}",
            settings_source_png.display()
        );
    }
    let exit_source_png = manifest_dir.join("..").join("..").join("assets").join("menu-exit.png");
    if !exit_source_png.exists() {
        panic!(
            "missing source menu exit image: {}",
            exit_source_png.display()
        );
    }

    let generated_ico = out_dir.join("tray.ico");
    generate_multi_size_ico(&source_png, &generated_ico);
    let generated_next_background_bmp = out_dir.join("menu-next-background.bmp");
    generate_menu_bitmap(&next_background_source_png, &generated_next_background_bmp);
    let generated_refresh_bmp = out_dir.join("menu-refresh.bmp");
    generate_menu_bitmap(&refresh_source_png, &generated_refresh_bmp);
    let generated_reload_settings_bmp = out_dir.join("menu-rotate-reload.bmp");
    generate_menu_bitmap(&reload_settings_source_png, &generated_reload_settings_bmp);
    let generated_settings_bmp = out_dir.join("menu-settings.bmp");
    generate_menu_bitmap(&settings_source_png, &generated_settings_bmp);
    let generated_exit_bmp = out_dir.join("menu-exit.bmp");
    generate_menu_bitmap(&exit_source_png, &generated_exit_bmp);
    let generated_next_background_ico = out_dir.join("menu-next-background.ico");
    generate_menu_icon(&next_background_source_png, &generated_next_background_ico);
    let generated_refresh_ico = out_dir.join("menu-refresh.ico");
    generate_menu_icon(&refresh_source_png, &generated_refresh_ico);
    let generated_reload_settings_ico = out_dir.join("menu-rotate-reload.ico");
    generate_menu_icon(&reload_settings_source_png, &generated_reload_settings_ico);
    let generated_settings_ico = out_dir.join("menu-settings.ico");
    generate_menu_icon(&settings_source_png, &generated_settings_ico);
    let generated_exit_ico = out_dir.join("menu-exit.ico");
    generate_menu_icon(&exit_source_png, &generated_exit_ico);

    let generated_rc = out_dir.join("aura-auto.rc");
    let ico_path_for_rc = generated_ico.to_string_lossy().replace('\\', "/");
    let next_background_bmp_path_for_rc = generated_next_background_bmp
        .to_string_lossy()
        .replace('\\', "/");
    let refresh_bmp_path_for_rc = generated_refresh_bmp.to_string_lossy().replace('\\', "/");
    let reload_settings_bmp_path_for_rc = generated_reload_settings_bmp
        .to_string_lossy()
        .replace('\\', "/");
    let settings_bmp_path_for_rc = generated_settings_bmp.to_string_lossy().replace('\\', "/");
    let exit_bmp_path_for_rc = generated_exit_bmp.to_string_lossy().replace('\\', "/");
    let next_background_ico_path_for_rc = generated_next_background_ico
        .to_string_lossy()
        .replace('\\', "/");
    let refresh_ico_path_for_rc = generated_refresh_ico.to_string_lossy().replace('\\', "/");
    let reload_settings_ico_path_for_rc = generated_reload_settings_ico
        .to_string_lossy()
        .replace('\\', "/");
    let settings_ico_path_for_rc = generated_settings_ico.to_string_lossy().replace('\\', "/");
    let exit_ico_path_for_rc = generated_exit_ico.to_string_lossy().replace('\\', "/");
    let rc_payload = format!(
        "{} ICON \"{}\"\n{} ICON \"{}\"\n{} BITMAP \"{}\"\n{} BITMAP \"{}\"\n{} BITMAP \"{}\"\n{} BITMAP \"{}\"\n{} BITMAP \"{}\"\n{} ICON \"{}\"\n{} ICON \"{}\"\n{} ICON \"{}\"\n{} ICON \"{}\"\n{} ICON \"{}\"\n",
        APP_ICON_RESOURCE_ID,
        ico_path_for_rc,
        TRAY_ICON_RESOURCE_ID,
        ico_path_for_rc,
        NEXT_BACKGROUND_ICON_RESOURCE_ID,
        next_background_bmp_path_for_rc,
        REFRESH_ICON_RESOURCE_ID,
        refresh_bmp_path_for_rc,
        RELOAD_SETTINGS_ICON_RESOURCE_ID,
        reload_settings_bmp_path_for_rc,
        SETTINGS_ICON_RESOURCE_ID,
        settings_bmp_path_for_rc,
        EXIT_ICON_RESOURCE_ID,
        exit_bmp_path_for_rc,
        NEXT_BACKGROUND_ICON_FALLBACK_RESOURCE_ID,
        next_background_ico_path_for_rc,
        REFRESH_ICON_FALLBACK_RESOURCE_ID,
        refresh_ico_path_for_rc,
        RELOAD_SETTINGS_ICON_FALLBACK_RESOURCE_ID,
        reload_settings_ico_path_for_rc,
        SETTINGS_ICON_FALLBACK_RESOURCE_ID,
        settings_ico_path_for_rc,
        EXIT_ICON_FALLBACK_RESOURCE_ID,
        exit_ico_path_for_rc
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

fn generate_menu_bitmap(source_png: &Path, output_bmp: &Path) {
    let source = image::open(source_png)
        .unwrap_or_else(|e| panic!("failed to load {}: {}", source_png.display(), e))
        .to_rgba8();
    let resized = image::imageops::resize(&source, 16, 16, image::imageops::FilterType::Lanczos3);
    image::DynamicImage::ImageRgba8(resized)
        .save_with_format(output_bmp, image::ImageFormat::Bmp)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", output_bmp.display(), e));
}

fn generate_menu_icon(source_png: &Path, output_ico: &Path) {
    let source = image::open(source_png)
        .unwrap_or_else(|e| panic!("failed to load {}: {}", source_png.display(), e))
        .to_rgba8();
    let resized = image::imageops::resize(&source, 16, 16, image::imageops::FilterType::Lanczos3);

    let mut icon_dir = ico::IconDir::new(ico::ResourceType::Icon);
    let icon_image = ico::IconImage::from_rgba_data(16, 16, resized.into_raw());
    let entry = ico::IconDirEntry::encode(&icon_image)
        .unwrap_or_else(|e| panic!("failed to encode 16x16 icon entry: {}", e));
    icon_dir.add_entry(entry);

    let mut file = fs::File::create(output_ico)
        .unwrap_or_else(|e| panic!("failed to create {}: {}", output_ico.display(), e));
    icon_dir
        .write(&mut file)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", output_ico.display(), e));
}

