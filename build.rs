//! When built with `--features embed-web`, compile the React app so rust-embed
//! has `web/dist/` to embed. Pure builds (no feature) skip this — no Node needed.
fn main() {
    println!("cargo:rerun-if-changed=web/src");
    println!("cargo:rerun-if-changed=web/package.json");
    if std::env::var("CARGO_FEATURE_EMBED_WEB").is_err() {
        return; // feature off → nothing to build
    }
    let status = std::process::Command::new("pnpm")
        .args(["-C", "web", "build"])
        .status()
        .expect("run `pnpm -C web build` (is pnpm installed?)");
    assert!(status.success(), "web build failed");
}
