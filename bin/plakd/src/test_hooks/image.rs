use std::ffi::OsStr;
use std::path::Path;

/// Whether `image` names this executable. Both sides are canonical: a
/// symlinked build directory must not hide the match.
pub(super) fn running_image(image: &OsStr) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    std::env::current_exe()
        .ok()
        .and_then(|current| canonical(&current))
        .is_some_and(|current| canonical(Path::new(image)).is_some_and(|image| image == current))
}
