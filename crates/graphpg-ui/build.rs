//! Looks after the one thing `rust-embed` cannot: telling a build without the UIs from a build
//! with them. The assets are produced by `moon run graphiql-ui:build` and `moon run
//! worker-ui:build` and are not in git; a build that lacks them still compiles, and the page
//! explains what is missing. What a missing build means is up to `GRAPHPG_REQUIRE_UI`:
//!
//! - `1`: an error, set by release builds so that an image can never ship without its UI
//! - `0`: expected and silent, set by checks and tests that never serve it
//! - unset: a warning, for whoever is developing
use std::env;
use std::path::Path;

/// The feature, the package that builds the UI, and the file written last by that build: its
/// presence means the assets are complete.
const UIS: [(&str, &str, &str); 2] = [
    (
        "CARGO_FEATURE_GRAPHIQL",
        "graphiql-ui",
        "assets/graphiql/manifest.json.gz",
    ),
    (
        "CARGO_FEATURE_WORKER",
        "worker-ui",
        "assets/worker/manifest.json.gz",
    ),
];

fn main() {
    println!("cargo:rerun-if-env-changed=GRAPHPG_REQUIRE_UI");
    println!("cargo:rerun-if-changed=assets");

    for (feature, package, manifest) in UIS {
        if env::var_os(feature).is_none() || Path::new(manifest).exists() {
            continue;
        }
        match env::var("GRAPHPG_REQUIRE_UI").as_deref() {
            Ok("1") => panic!(
                "GRAPHPG_REQUIRE_UI=1, but the UI assets are missing ({manifest}). \
                 Run `moon run {package}:build` first."
            ),
            Ok("0") => {}
            _ => println!(
                "cargo:warning=graphpg-ui: {manifest} is missing, so the page will explain that. \
                 Run `moon run {package}:build` to build it."
            ),
        }
    }
}
