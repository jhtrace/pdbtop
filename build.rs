fn main() {
    // Load DLLs such as dbghelp.dll only from System32, never from the
    // folder pdbtop.exe happens to be started from.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }

    // The icon and the details Windows shows under Properties > Details.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/icon.ico");
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("assets/icon.ico")
            .set("FileDescription", "pdbtop profiler")
            .set("Comments", env!("CARGO_PKG_DESCRIPTION"))
            .set("CompanyName", "jhtrace")
            .set("LegalCopyright", "Copyright (c) 2026 jhtrace, MIT License")
            .set("OriginalFilename", "pdbtop.exe")
            .set("InternalName", "pdbtop");
        if let Err(error) = resource.compile() {
            panic!("could not embed the icon and version info: {error}");
        }
    }
}
