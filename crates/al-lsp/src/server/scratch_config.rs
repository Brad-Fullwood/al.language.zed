/// Points `XDG_CONFIG_HOME` at a scratch directory, so trust is decided and
/// recorded in an empty store and not in the user's own. The variable is
/// process-wide, so every test that uses this is `serial`.
pub(crate) struct ScratchConfig {
    _dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl ScratchConfig {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        Self {
            _dir: dir,
            previous,
        }
    }
}

impl Drop for ScratchConfig {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}
