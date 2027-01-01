//! Where the old desktop app ("Garden", bundle id `dev.sophia.garden`) kept its profile on this Mac. Sophia reads two
//! things there and changes neither: the chats (`old_chats`) and, when the owner asks for it, a model key
//! (`local_provider_keys`). The graphs in it are an ordinary profile's.

use std::path::{Path, PathBuf};

/// Names another folder, or `off`: this gardend looks at no old app's folder.
pub const OLD_APP_PROFILE_ENV: &str = "GARDEN_OLD_APP_PROFILE";

/// The old app's profile, when this Mac has one and it is not `current` itself. Tests look at none unless one is named.
pub fn profile_dir(current: &Path) -> Option<PathBuf> {
    let dir = match std::env::var(OLD_APP_PROFILE_ENV) {
        Ok(named) if matches!(named.trim(), "" | "off") => return None,
        Ok(named) => PathBuf::from(named.trim()),
        Err(_) if cfg!(test) || !cfg!(target_os = "macos") => return None,
        Err(_) => PathBuf::from(std::env::var_os("HOME")?)
            .join("Library/Application Support/dev.sophia.garden/profiles/default"),
    };
    let same = match (dir.canonicalize(), current.canonicalize()) {
        (Ok(dir), Ok(current)) => dir == current,
        _ => false,
    };
    (dir.is_dir() && !same).then_some(dir)
}
