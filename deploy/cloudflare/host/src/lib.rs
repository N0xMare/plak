//! Cloudflare platform bindings for the preview hosted host. Only the
//! runner carrier and relay leg also build natively, for their tests.

// Reserve space for the serialization envelope below the 32 MiB RPC cap.
#[cfg(target_arch = "wasm32")]
const HISTORY_RPC_BYTES: usize = 32 * 1024 * 1024 - 1024;

#[cfg(any(target_arch = "wasm32", test))]
fn same_principals(stored: &[String], proposed: &[String]) -> bool {
    use std::collections::BTreeSet;
    let principals = proposed.iter().collect::<BTreeSet<_>>();
    principals.len() == proposed.len() && principals == stored.iter().collect()
}

#[test]
fn browser_may_reorder_but_not_duplicate_or_change_principals() {
    let stored = ["a".to_owned(), "b".to_owned()];
    assert!(same_principals(&stored, &["b".into(), "a".into()]));
    assert!(!same_principals(
        &stored,
        &["a".into(), "b".into(), "b".into()]
    ));
    assert!(!same_principals(&stored, &["a".into(), "c".into()]));
}

#[cfg(target_arch = "wasm32")]
mod database;
#[cfg(all(target_arch = "wasm32", feature = "runner-fixture"))]
mod fixture;
#[cfg(target_arch = "wasm32")]
#[path = "../gateway.rs"]
mod gateway;
#[cfg(target_arch = "wasm32")]
mod home;
#[cfg(target_arch = "wasm32")]
mod line;
#[cfg(target_arch = "wasm32")]
mod pairing;
pub mod runner;
#[cfg(target_arch = "wasm32")]
mod tree;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report_panic(message: &str);
}

/// Reports a panic before the isolate aborts.
#[cfg(target_arch = "wasm32")]
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| report_panic(&info.to_string())));
}

/// Names the isolate Plak to the providers before any object builds a
/// request: `plak/<version>`, the user agent the gateway's logins carry.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
fn name_client_identity() {
    install_panic_hook();
    // The module starts once per isolate, before any other identity can be
    // in effect, so the install cannot be refused.
    if let Ok(identity) = plakous::identity::ClientIdentity::at_library_version("plak") {
        let _ = plakous::identity::install_client_identity(identity);
    }
}
