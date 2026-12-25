#[cfg(target_os = "android")]
fn main() -> anyhow::Result<()> {
    openuuyc::android_daemon::main()
}

#[cfg(not(target_os = "android"))]
fn main() {
    eprintln!("openuuyc-android 仅用于 target_os = \"android\"");
    std::process::exit(1);
}
