//! Package source files that go to definition writes under the virtual file
//! cache and the editor opens read only.

use std::path::Path;

/// Whether `path` is under the virtual file cache. Such a file is a package
/// object's source, so it is not added to the workspace file index: an open
/// one is served from the document store and its package.
#[must_use]
pub fn is_virtual_package_file(path: &Path) -> bool {
    path.starts_with(al_symbols::virtual_file::cache_dir())
}
