//! The executor ids of the retired local-composition driver markers.
//!
//! Version 0.0.5 registered a composition's outer tools as driver-mediated
//! markers under these executor ids, so a descriptor saved then may still
//! carry them. They stay so such a descriptor is recognised and refused:
//! no build registers a marker, dispatches one, or reopens a session that
//! holds one.

/// The retired Codex Code Mode (`exec`/`wait`) marker executor.
pub const CODEX_NATIVE_CODE_MODE_DRIVER_MARKER_EXECUTOR_ID_V1: &str =
    "plakous.codex-code-mode.driver-marker.v1";
/// The retired product JavaScript (`exec_js`/`wait_js`) marker executor.
pub const PRODUCT_JAVASCRIPT_DRIVER_MARKER_EXECUTOR_ID_V1: &str =
    "plakous.product-javascript-composition.driver-marker.v1";
/// The retired Python cell (`exec_py`/`wait_py`) marker executor.
pub const PYTHON_PTC_DRIVER_MARKER_EXECUTOR_ID_V1: &str = "plakous.python-ptc.driver-marker.v1";
/// The retired typed Python SDK (`run_py`) marker executor.
pub const PYTHON_SDK_DRIVER_MARKER_EXECUTOR_ID_V1: &str = "plakous.python-sdk.driver-marker.v1";

/// Reports whether one executor id is a retired composition marker.
#[must_use]
pub fn is_composition_marker_executor(executor_id: &str) -> bool {
    matches!(
        executor_id,
        CODEX_NATIVE_CODE_MODE_DRIVER_MARKER_EXECUTOR_ID_V1
            | PRODUCT_JAVASCRIPT_DRIVER_MARKER_EXECUTOR_ID_V1
            | PYTHON_PTC_DRIVER_MARKER_EXECUTOR_ID_V1
            | PYTHON_SDK_DRIVER_MARKER_EXECUTOR_ID_V1
    )
}
