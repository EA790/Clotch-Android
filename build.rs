//زومبر كومبر 12/11/2026

fn main() {
    // The Android UI is Slint markup. Compiling it here turns a markup mistake
    // into a build error with a line number instead of a panic at launch.
    // Cargo sets this for every build, so the desktop build stays a no-op.
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "android" {
        slint_build::compile("ui/app.slint").expect("Slint markup failed to compile");
    }
}
