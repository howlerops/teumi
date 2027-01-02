//! Names the hosts of the app for `#[cfg]`: `terminal` (the program in a
//! terminal), `phone` (the iPhone app), and neither for the web page, which is
//! `target_arch = "wasm32"`. The page and the phone draw the same views
//! (`not(terminal)`). On a computer the feature `phone` builds the phone's host,
//! for its tests: everything but what only iOS has.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(terminal)");
    println!("cargo::rustc-check-cfg=cfg(phone)");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_ARCH") == "wasm32" {
        return;
    }
    let phone = var("CARGO_CFG_TARGET_OS") == "ios" || !var("CARGO_FEATURE_PHONE").is_empty();
    println!("cargo::rustc-cfg={}", if phone { "phone" } else { "terminal" });
}
