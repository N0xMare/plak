//! The panic hook and the admission reply objects share.

use wasm_bindgen::prelude::wasm_bindgen;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report_panic(message: &str);
}

/// Reports a panic before the isolate aborts.
pub(crate) fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| report_panic(&info.to_string())));
}

/// Result of the core admission transaction. JavaScript maps it to an RPC reply.
#[wasm_bindgen]
pub struct AdmissionReply {
    #[wasm_bindgen(readonly)]
    pub revision: u64,
    #[wasm_bindgen(readonly)]
    pub generation: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
}
