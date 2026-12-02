fn main() {
    // Load DLLs such as dbghelp.dll only from System32, never from the
    // folder pdbtop.exe happens to be started from.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
}
