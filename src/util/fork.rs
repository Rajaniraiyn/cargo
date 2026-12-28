//! Switches for what this fork does differently from upstream.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use cargo_util::paths;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::debug;

use crate::util::GlobalContext;

/// Whether the fork's feature `name` is on, which is the default.
///
/// `fork.<name> = false` in Cargo's configuration or `CARGO_FORK_<NAME>=false` turns it off.
pub fn enabled(gctx: &GlobalContext, name: &str) -> bool {
    match gctx.get::<Option<bool>>(["fork", name]) {
        Ok(Some(enabled)) => enabled,
        // Upstream's tests compare the exact compiler invocations.
        _ => gctx.get_env_os("__CARGO_TEST_NO_FORK_DEFAULTS").is_none(),
    }
}

/// Reads a file that only makes things faster, so an error is the same as a missing file.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Writes a file for [`read_json`].
pub fn write_json(path: &Path, value: &impl Serialize) {
    let result = paths::create_dir_all(path.parent().unwrap())
        .and_then(|()| paths::write_atomic(path, serde_json::to_vec(value)?));
    if let Err(e) = result {
        debug!("failed to write `{}`: {e:#}", path.display());
    }
}

/// Whether the file exists and was modified in the last `max_age`.
pub fn is_recent(path: &Path, max_age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|time| {
            SystemTime::now()
                .duration_since(time)
                .is_ok_and(|age| age < max_age)
        })
}
