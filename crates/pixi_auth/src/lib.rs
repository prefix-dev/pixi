//! Authentication utilities for pixi.
//!
//! This crate provides a centralized way to create and configure authentication
//! storage that respects pixi's configuration settings.

use std::{any::Any, path::PathBuf, sync::Arc};

use pixi_config::Config;
use rattler_networking::{
    AuthenticationMiddleware, AuthenticationStorage,
    authentication_storage::{self, AuthenticationStorageError},
};

/// The key pixi stores its credentials under in the system keyring.
///
/// Debug builds use their own key. On macOS, a rebuilt pixi binary is a new
/// program to the keychain, which asks for the login password before it hands
/// out an item another build created. With their own key, debug builds never
/// touch the credentials a release build stored, so working on pixi doesn't
/// trigger that prompt after every rebuild.
const KEYRING_KEY: &str = if cfg!(debug_assertions) {
    "rattler-dev"
} else {
    "rattler"
};

/// Creates the default [`AuthenticationStorage`], with pixi's keyring key.
///
/// Unlike [`get_auth_store`], this ignores pixi's configuration. `pixi auth`
/// uses it to manage the credentials pixi stores.
pub fn get_default_auth_store() -> Result<AuthenticationStorage, AuthenticationStorageError> {
    AuthenticationStorage::from_env_and_defaults_with_keyring_key(KEYRING_KEY)
}

/// Creates an [`AuthenticationStorage`] configured according to pixi's settings.
///
/// This respects:
/// - Environment variables (`RATTLER_AUTH_FILE`)
/// - Pixi config's `authentication_override_file` setting
/// - Default system keyring/credential storage
///
/// # Example
///
/// ```no_run
/// use pixi_auth::get_auth_store;
/// use pixi_config::Config;
///
/// let config = Config::load_global();
/// let auth_storage = get_auth_store(&config).expect("Failed to create auth storage");
/// ```
pub fn get_auth_store(
    config: &Config,
) -> Result<AuthenticationStorage, AuthenticationStorageError> {
    let mut store = get_default_auth_store()?;
    if let Some(auth_file) = config.authentication_override_file() {
        tracing::info!("Loading authentication from file: {:?}", auth_file);

        if !auth_file.exists() {
            tracing::warn!("Authentication file does not exist: {:?}", auth_file);
        }

        // This should be the first place before the keyring authentication
        // i.e. either index 0 if RATTLER_AUTH_FILE is not set or index 1 if it is
        let first_storage = store.backends.first().unwrap();
        let index = if first_storage.type_id()
            == std::any::TypeId::of::<authentication_storage::backends::file::FileStorage>()
        {
            1
        } else {
            0
        };
        store.backends.insert(
            index,
            Arc::from(
                authentication_storage::backends::file::FileStorage::from_path(PathBuf::from(
                    auth_file,
                ))?,
            ),
        );
    }
    Ok(store)
}

/// Creates an [`AuthenticationMiddleware`] configured according to pixi's settings.
///
/// This is a convenience function that creates an auth store and wraps it in middleware.
pub fn get_auth_middleware(
    config: &Config,
) -> Result<AuthenticationMiddleware, AuthenticationStorageError> {
    Ok(AuthenticationMiddleware::from_auth_storage(get_auth_store(
        config,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests are debug builds, so the keyring backend uses the debug key.
    #[test]
    fn debug_builds_use_their_own_keyring_key() {
        let store = get_default_auth_store().unwrap();
        let keyring_backends: Vec<String> = store
            .backends
            .iter()
            .map(|backend| format!("{backend:?}"))
            .filter(|backend| backend.starts_with("KeyringAuthenticationStorage"))
            .collect();
        insta::assert_debug_snapshot!(keyring_backends, @r#"
        [
            "KeyringAuthenticationStorage { store_key: \"rattler-dev\" }",
        ]
        "#);
    }
}
