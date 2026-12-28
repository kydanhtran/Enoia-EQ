fn main() {
    println!("cargo:rerun-if-changed=macos/shim.h");
    println!("cargo:rerun-if-changed=macos/shim.m");

    cc::Build::new()
        .file("macos/shim.m")
        .include("macos")
        .flag("-fobjc-arc")
        .flag("-mmacosx-version-min=14.2")
        .flag("-Wall")
        .flag("-Wextra")
        .compile("enoia_macos_shim");

    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=WebKit");
    println!("cargo:rustc-link-lib=framework=CoreAudio");
    println!("cargo:rustc-link-lib=framework=AudioToolbox");
    println!("cargo:rustc-link-lib=framework=CoreAudioKit");
    println!("cargo:rustc-link-lib=framework=ServiceManagement");
}
