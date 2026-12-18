use std::env;
use std::fs::File;
use std::path::Path;
use std::process::Command;

use gl_generator::{Api, Fallbacks, GlobalGenerator, Profile, Registry};

fn main() {
    let mut version = String::from(env!("CARGO_PKG_VERSION"));
    if let Some(commit_hash) = commit_hash() {
        version = format!("{version} ({commit_hash})");
    }
    println!("cargo:rustc-env=VERSION={version}");

    let dest = env::var("OUT_DIR").unwrap();
    let mut file = File::create(Path::new(&dest).join("gl_bindings.rs")).unwrap();

    Registry::new(Api::Gl, (3, 3), Profile::Core, Fallbacks::All, [
        "GL_ARB_blend_func_extended",
        "GL_KHR_robustness",
        "GL_KHR_debug",
    ])
    .write_bindings(GlobalGenerator, &mut file)
    .unwrap();

    println!("cargo:rustc-check-cfg=cfg(plasma)");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux" {
        plasma_tabs();
    }

    #[cfg(windows)]
    embed_resource::compile("./windows/alacritty.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}

fn plasma_tabs() {
    println!("cargo:rerun-if-env-changed=ALACRITTY_PLASMA_TABS");
    let required = match env::var("ALACRITTY_PLASMA_TABS").as_deref() {
        Ok("0") => return,
        Ok("1") => true,
        Err(env::VarError::NotPresent) => false,
        _ => panic!("ALACRITTY_PLASMA_TABS must be 0 or 1"),
    };

    // Emit the Qt libraries after our static bridge for linkers using --as-needed.
    let qt = match pkg_config::Config::new()
        .statik(false)
        .cargo_metadata(false)
        .probe("Qt6Widgets")
    {
        Ok(qt) => qt,
        Err(err) if required => panic!("Qt6Widgets is required for Plasma tabs: {err}"),
        Err(_) => return,
    };

    let mut build = cc::Build::new();
    for (name, value) in &qt.defines {
        build.define(name, value.as_deref());
    }

    println!("cargo:rerun-if-changed=src/display/tab_bar.cpp");
    build
        .cpp(true)
        .std("c++17")
        .includes(qt.include_paths)
        .file("src/display/tab_bar.cpp")
        .compile("tab_bar");

    for path in qt.link_paths {
        println!("cargo:rustc-link-search=native={}", path.display());
    }
    for lib in qt.libs {
        println!("cargo:rustc-link-lib={lib}");
    }
    println!("cargo:rustc-cfg=plasma");
}

fn commit_hash() -> Option<String> {
    Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|hash| hash.trim().into())
}
