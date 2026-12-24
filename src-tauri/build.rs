fn main() {
    tauri_build::build();

    #[cfg(target_os = "macos")]
    {
        use std::env;
        use std::path::Path;
        // TODO: https://github.com/media-kit/libmpv-darwin-build supports x86_64 and aarch64 (when will x86_64 be dropped?)
        let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
        println!(
            "cargo:rustc-link-search=native={}",
            Path::new(&dir)
                .join("mpv")
                .join("macos")
                .join("lib")
                .display()
        );
        // Ensures the app searches for libmpv in its own resources folder ($ORIGIN on other platforms?)
        #[cfg(not(debug_assertions))]
        println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path/../Resources/mpv/macos/lib");
        #[cfg(debug_assertions)]
        println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path/mpv/macos/lib");
        // TODO: for the debug build the contents of libmpv should be next to the anmutunes binary
    }

    #[cfg(target_os = "windows")]
    {
        use std::env;
        use std::path::Path;
        // The official mpv Windows release ships libmpv-2.dll.
        // prepare_libmpv.bat extracts mpv.def and generates mpv.lib in mpv/windows/unpack directory.
        let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
        println!(
            "cargo:rustc-link-search=native={}",
            Path::new(&dir)
                .join("mpv")
                .join("windows")
                .join("unpack")
                .display()
        );
    }
}
