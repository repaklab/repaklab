fn main() {
    slint_build::compile("ui/app.slint").expect("compile ui/app.slint");

    // Windows: the exe's icon and version information (Explorer, the installer, the task bar
    // before the window opens). `CARGO_CFG_TARGET_OS` is the target, not the build host.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../packaging/icons/repak-lab.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../packaging/icons/repak-lab.ico")
            .set("ProductName", "Repak Lab")
            .set("FileDescription", "Repak Lab")
            .set("LegalCopyright", "The Repak Lab contributors. MIT OR Apache-2.0.");
        res.compile().expect("compile the Windows resources (icon, version info)");
    }
}
