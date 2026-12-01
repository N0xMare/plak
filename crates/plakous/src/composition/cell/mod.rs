//! Cell presentations, their single compiler, and host API text generators.

#[cfg(any(test, feature = "composition"))]
pub mod codex_exec;
mod compile;
mod descriptor;
mod host_api;
mod identity;
mod presentation;
mod render_py;
mod render_ts;
mod sdk;
mod sdk_api;

pub use descriptor::CellDescriptor;
#[cfg(feature = "composition")]
pub use host_api::HostApi;
pub use presentation::*;
#[cfg(feature = "composition")]
pub use render_py::PythonBootstrap;
#[cfg(any(test, feature = "composition"))]
pub use render_py::{PythonInput, python_bootstrap};
#[cfg(feature = "composition")]
pub use render_ts::javascript_globals;
pub use sdk::{PythonHarnessSdkDescriptorV1, PythonHarnessSdkV1};
