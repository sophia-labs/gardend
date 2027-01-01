//! The model keys a person gives this Sophia: one store, whoever asks.
//!
//! **Written** in one place: `<profile>/services.env` (owner-only), as `OPENROUTER_API_KEY` and its like. That is the
//! file `gardend chat key set` and the owner's Settings write, and gardend hands it to the services it runs, chat first.
//!
//! **Read** in this order, so that what an earlier version stored goes on working (Vera's rulings, 2026-09-22 and
//! 2026-12-31):
//!
//! 1. `SOPHIA_{PROVIDER}_API_KEY` in gardend's environment (a hosted cell gets its key so);
//! 2. `<profile>/services.env`;
//! 3. the macOS Keychain, service [`KEYCHAIN_SERVICE`], account = provider;
//! 4. `<profile>/provider-keys.json`, which the old desktop app wrote. Nothing is added to it any more; a key leaves it
//!    when the owner replaces or removes that provider's key.
//!
//! A service gardend runs gets the same key by the same order, but for the Keychain: asking that may put a question on
//! the screen, and a service starts with nobody there to answer.
//!
//! No function here that answers a page returns a key: a page learns whether one is set, and where from.

use crate::app_runtime::AppHandle;
use crate::local_service_host::{
    read_service_env_file, shared_service_env_file, write_service_env_file,
};
use crate::{
    profile_paths,
    storage::{read_json, write_secret_json},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const PROVIDER_KEYS_FILE: &str = "provider-keys.json";
const SCHEMA_VERSION: u32 = 1;
const MAX_KEY_BYTES: usize = 4096;

/// The providers a key can be kept for. An allowlist: a caller can neither store an arbitrary setting here nor ask the
/// Keychain for an arbitrary account.
pub const KNOWN_PROVIDERS: [&str; 3] = ["openrouter", "anthropic", "openai"];

/// On-disk shape of the old app's `provider-keys.json`, mode 0o600 via `write_secret_json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ProviderKeyFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    keys: HashMap<String, String>,
}

pub fn is_known_provider(provider: &str) -> bool {
    KNOWN_PROVIDERS.contains(&provider)
}

/// The macOS Keychain service a key may be kept under (generic password; the account is the provider's name). Add one
/// with `security add-generic-password -s dev.sophia.garden -a openrouter -w`.
pub const KEYCHAIN_SERVICE: &str = "dev.sophia.garden";

/// Names another Keychain service, or `off`: this gardend never asks the Keychain.
pub const KEYCHAIN_SERVICE_ENV: &str = "GARDEN_KEYCHAIN_SERVICE";

/// The Keychain service to ask, if any. Tests ask none unless one is named: a question nobody sees would hang them.
fn keychain_service() -> Option<String> {
    match std::env::var(KEYCHAIN_SERVICE_ENV) {
        Ok(name) if matches!(name.trim(), "" | "off") => None,
        Ok(name) => Some(name.trim().to_string()),
        Err(_) if cfg!(test) => None,
        Err(_) => Some(KEYCHAIN_SERVICE.to_string()),
    }
}

/// Where a key was found. Never carries the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKeySource {
    /// `SOPHIA_{PROVIDER}_API_KEY` in gardend's environment.
    Environment,
    /// `<profile>/services.env`: Settings, or `gardend chat key set`.
    Settings,
    /// The macOS Keychain.
    Keychain,
    /// The old desktop app's `<profile>/provider-keys.json`.
    OldFile,
}

/// `SOPHIA_OPENROUTER_API_KEY` for `openrouter`, etc.
pub fn provider_key_env_var(provider: &str) -> String {
    format!("SOPHIA_{}_API_KEY", provider.to_ascii_uppercase())
}

/// The name the key has in `services.env`, and in a service's environment: `OPENROUTER_API_KEY`.
pub fn provider_setting(provider: &str) -> String {
    format!("{}_API_KEY", provider.to_ascii_uppercase())
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(target_os = "macos")]
pub fn keychain_provider_key(service: &str, provider: &str) -> Option<String> {
    security_framework::passwords::get_generic_password(service, provider)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(non_empty)
}

#[cfg(not(target_os = "macos"))]
pub fn keychain_provider_key(_service: &str, _provider: &str) -> Option<String> {
    None
}

/// Whether the Keychain has an item for `provider`. Asks for its attributes alone, which puts no question on the screen.
#[cfg(target_os = "macos")]
fn keychain_has(service: &str, provider: &str) -> bool {
    use security_framework::item::{ItemClass, ItemSearchOptions};
    ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .account(provider)
        .load_attributes(true)
        .search()
        .is_ok_and(|found| !found.is_empty())
}

#[cfg(not(target_os = "macos"))]
fn keychain_has(_service: &str, _provider: &str) -> bool {
    false
}

fn settings_key(profile_dir: &Path, provider: &str) -> Result<Option<String>, String> {
    let name = provider_setting(provider);
    Ok(
        read_service_env_file(&shared_service_env_file(profile_dir))?
            .into_iter()
            .rev()
            .find(|(entry, _)| *entry == name)
            .and_then(|(_, value)| non_empty(value)),
    )
}

fn read_old_file(profile_dir: &Path) -> Result<ProviderKeyFile, String> {
    let path = profile_dir.join(PROVIDER_KEYS_FILE);
    if !path.exists() {
        return Ok(ProviderKeyFile::default());
    }
    read_json(&path).map_err(Into::into)
}

fn old_file_key(profile_dir: &Path, provider: &str) -> Option<String> {
    read_old_file(profile_dir)
        .ok()
        .and_then(|mut file| file.keys.remove(provider))
        .and_then(non_empty)
}

/// Take `provider` out of the old file. Answers whether it was there.
fn forget_old_file_key(profile_dir: &Path, provider: &str) -> Result<bool, String> {
    let mut file = read_old_file(profile_dir)?;
    if file.keys.remove(provider).is_none() {
        return Ok(false);
    }
    file.schema_version = SCHEMA_VERSION;
    write_secret_json(&profile_dir.join(PROVIDER_KEYS_FILE), &file)
        .map_err(|error| error.to_string())?;
    Ok(true)
}

/// The key for `provider`, and where it was found. `keychain` is the Keychain service to ask, or none.
pub fn resolve_provider_key(
    profile_dir: &Path,
    provider: &str,
    keychain: Option<&str>,
) -> Option<(String, ProviderKeySource)> {
    if !is_known_provider(provider) {
        return None;
    }
    if let Some(key) = std::env::var(provider_key_env_var(provider))
        .ok()
        .and_then(non_empty)
    {
        return Some((key, ProviderKeySource::Environment));
    }
    if let Some(key) = settings_key(profile_dir, provider).unwrap_or_else(|error| {
        log::warn!("model keys: {error}");
        None
    }) {
        return Some((key, ProviderKeySource::Settings));
    }
    if let Some(key) = keychain.and_then(|service| keychain_provider_key(service, provider)) {
        return Some((key, ProviderKeySource::Keychain));
    }
    old_file_key(profile_dir, provider).map(|key| (key, ProviderKeySource::OldFile))
}

/// A provider's key for the engine's own calls (the picture tools).
pub fn provider_key(app: &AppHandle, provider: &str) -> Option<String> {
    let profile = profile_paths::profile_dir(app).ok()?;
    resolve_provider_key(&profile, provider, keychain_service().as_deref()).map(|(key, _)| key)
}

/// What a person is told when a call needs a key and there is none.
pub const NO_OPENROUTER_KEY: &str =
    "There is no OpenRouter key yet. Add one in Settings, Model keys (or with `gardend chat key set`).";

/// The model keys for a service gardend is about to start, over the shared settings it already has (`shared`, from
/// `services.env`): what resolves by the order above without asking the Keychain. A key from the old file yields to one
/// the service's manifest or gardend's environment already gives it.
pub fn add_keys_for_service(
    profile_dir: &Path,
    shared: &mut Vec<(String, String)>,
    given: impl Fn(&str) -> bool,
) {
    for provider in KNOWN_PROVIDERS {
        let name = provider_setting(provider);
        match resolve_provider_key(profile_dir, provider, None) {
            Some((_, ProviderKeySource::OldFile)) if given(&name) => {}
            Some((key, _)) => {
                shared.retain(|(entry, _)| *entry != name);
                shared.push((name, key));
            }
            None => {}
        }
    }
}

/// What a page may know of one provider's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderKeyState {
    pub provider: &'static str,
    pub set: bool,
    pub source: Option<ProviderKeySource>,
    /// The old desktop app has a key for this provider in its own folder, to be brought over if the owner asks.
    pub in_old_app: bool,
}

pub fn provider_key_states(profile_dir: &Path) -> Vec<ProviderKeyState> {
    let keychain = keychain_service();
    let old_app = crate::old_app::profile_dir(profile_dir);
    KNOWN_PROVIDERS
        .into_iter()
        .map(|provider| {
            // The Keychain is asked whether it has an item, never for the item.
            let source = match resolve_provider_key(profile_dir, provider, None) {
                Some((_, ProviderKeySource::OldFile)) | None
                    if keychain
                        .as_deref()
                        .is_some_and(|service| keychain_has(service, provider)) =>
                {
                    Some(ProviderKeySource::Keychain)
                }
                found => found.map(|(_, source)| source),
            };
            ProviderKeyState {
                provider,
                set: source.is_some(),
                source,
                in_old_app: old_app
                    .as_deref()
                    .is_some_and(|dir| old_file_key(dir, provider).is_some()),
            }
        })
        .collect()
}

/// Keep `key` for `provider` in the one store; the old file's entry for it goes.
pub fn store_provider_key(profile_dir: &Path, provider: &str, key: &str) -> Result<(), String> {
    if !is_known_provider(provider) {
        return Err(format!("unknown provider: {provider}"));
    }
    let key = key.trim();
    if key.is_empty() {
        return Err("the key is empty".to_string());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err("that is too long to be a key".to_string());
    }
    if key.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("a key is one word with no spaces; paste just the key".to_string());
    }
    require_profile(profile_dir)?;
    let name = provider_setting(provider);
    let path = shared_service_env_file(profile_dir);
    let mut entries = read_service_env_file(&path)?;
    entries.retain(|(entry, _)| *entry != name);
    entries.push((name, key.to_string()));
    write_service_env_file(&path, EVERY_SERVICE, &entries)?;
    forget_old_file_key(profile_dir, provider)?;
    Ok(())
}

/// Bring the key the old desktop app keeps in its own folder into this profile's store. Its file stays as it is.
pub fn store_provider_key_from_old_app(profile_dir: &Path, provider: &str) -> Result<(), String> {
    let key = is_known_provider(provider)
        .then(|| crate::old_app::profile_dir(profile_dir))
        .flatten()
        .and_then(|dir| old_file_key(&dir, provider))
        .ok_or_else(|| format!("the older app has no {provider} key"))?;
    store_provider_key(profile_dir, provider, &key)
}

/// Remove `provider`'s key from this profile. Answers whether one was there. A key in the environment or the Keychain is
/// not this profile's: it stays, and the state says so.
pub fn remove_provider_key(profile_dir: &Path, provider: &str) -> Result<bool, String> {
    if !is_known_provider(provider) {
        return Err(format!("unknown provider: {provider}"));
    }
    require_profile(profile_dir)?;
    let name = provider_setting(provider);
    let path = shared_service_env_file(profile_dir);
    let mut entries = read_service_env_file(&path)?;
    let before = entries.len();
    entries.retain(|(entry, _)| *entry != name);
    let in_settings = entries.len() != before;
    if in_settings {
        write_service_env_file(&path, EVERY_SERVICE, &entries)?;
    }
    Ok(forget_old_file_key(profile_dir, provider)? || in_settings)
}

const EVERY_SERVICE: &str = "every service gardend supervises";

fn require_profile(profile_dir: &Path) -> Result<(), String> {
    if profile_dir.is_dir() {
        Ok(())
    } else {
        Err(format!("there is no profile at {}", profile_dir.display()))
    }
}

/// `<profile>/provider-keys.json`, for a caller that names the file to a person.
pub fn old_file_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(PROVIDER_KEYS_FILE)
}

/// The old app's own commands, over the one store. Nothing answers a key any more.
#[cfg(feature = "desktop")]
pub mod desktop_commands {
    use super::{profile_paths::profile_dir, AppHandle, HashMap};

    #[tauri::command]
    pub fn store_provider_key(
        app: AppHandle,
        provider: String,
        api_key: String,
    ) -> Result<(), String> {
        super::store_provider_key(&profile_dir(&app)?, &provider, &api_key)
    }

    #[tauri::command]
    pub fn delete_provider_key(app: AppHandle, provider: String) -> Result<(), String> {
        super::remove_provider_key(&profile_dir(&app)?, &provider).map(|_| ())
    }

    #[tauri::command]
    pub fn provider_key_status(app: AppHandle) -> Result<HashMap<String, bool>, String> {
        Ok(super::provider_key_states(&profile_dir(&app)?)
            .into_iter()
            .map(|state| (state.provider.to_string(), state.set))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FAKE: &str = "sk-fake-not-a-key";

    /// A temporary profile, holding the crate's lock for the environment: these tests read and set its variables.
    struct Profile(
        PathBuf,
        #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
    );
    impl Profile {
        fn new(name: &str) -> Self {
            let serial = crate::test_support::profile_env_serial()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = std::env::temp_dir().join(format!(
                "model-keys-{name}-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir, serial)
        }
        fn old_file(&self, provider: &str, key: &str) {
            write_secret_json(
                &self.0.join(PROVIDER_KEYS_FILE),
                &ProviderKeyFile {
                    schema_version: SCHEMA_VERSION,
                    keys: HashMap::from([(provider.to_string(), key.to_string())]),
                },
            )
            .unwrap();
        }
    }
    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// `name` at `value` (or unset) while `run` runs. The caller holds a [`Profile`], and with it the lock.
    fn with_env<T>(name: &str, value: Option<&str>, run: impl FnOnce() -> T) -> T {
        let previous = std::env::var_os(name);
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        match previous {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
        out.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    #[test]
    fn what_gardend_chat_key_set_saved_is_the_key_the_engine_uses() {
        let profile = Profile::new("one-store");
        fs::write(
            profile.0.join("services.env"),
            format!("# a comment\nOTHER=1\nANTHROPIC_API_KEY={FAKE}\n"),
        )
        .unwrap();
        with_env("SOPHIA_ANTHROPIC_API_KEY", None, || {
            assert_eq!(
                resolve_provider_key(&profile.0, "anthropic", None),
                Some((FAKE.to_string(), ProviderKeySource::Settings))
            );
        });
    }

    #[test]
    fn storing_replaces_wherever_the_key_was_and_removing_leaves_none() {
        let profile = Profile::new("replace");
        profile.old_file("openai", "sk-fake-old");
        with_env("SOPHIA_OPENAI_API_KEY", None, || {
            assert_eq!(
                resolve_provider_key(&profile.0, "openai", None),
                Some(("sk-fake-old".into(), ProviderKeySource::OldFile)),
                "a key the old app stored goes on working"
            );
            store_provider_key(&profile.0, "openai", &format!("  {FAKE}\n")).unwrap();
            assert_eq!(
                resolve_provider_key(&profile.0, "openai", None),
                Some((FAKE.into(), ProviderKeySource::Settings))
            );
            assert!(
                !fs::read_to_string(old_file_path(&profile.0))
                    .unwrap()
                    .contains("sk-fake-old"),
                "one store: the old entry is gone"
            );
            assert!(remove_provider_key(&profile.0, "openai").unwrap());
            assert_eq!(resolve_provider_key(&profile.0, "openai", None), None);
            assert!(!remove_provider_key(&profile.0, "openai").unwrap());

            profile.old_file("openai", "sk-fake-old");
            assert!(remove_provider_key(&profile.0, "openai").unwrap());
            assert_eq!(
                resolve_provider_key(&profile.0, "openai", None),
                None,
                "removing reaches the old file too"
            );
        });
    }

    #[test]
    fn storing_keeps_the_other_settings_and_refuses_what_is_not_a_key() {
        let profile = Profile::new("others");
        fs::write(profile.0.join("services.env"), "OTHER=1\n").unwrap();
        store_provider_key(&profile.0, "anthropic", FAKE).unwrap();
        let entries = read_service_env_file(&shared_service_env_file(&profile.0)).unwrap();
        assert_eq!(
            entries,
            vec![
                ("OTHER".to_string(), "1".to_string()),
                ("ANTHROPIC_API_KEY".to_string(), FAKE.to_string())
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(profile.0.join("services.env"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for refused in ["", "   ", "two words", "a\nB=1"] {
            assert!(
                store_provider_key(&profile.0, "anthropic", refused).is_err(),
                "{refused:?}"
            );
        }
        assert!(store_provider_key(&profile.0, "evil", FAKE).is_err());
        assert!(remove_provider_key(&profile.0, "../../etc").is_err());
    }

    #[test]
    fn a_state_says_whether_and_where_and_never_the_key() {
        let profile = Profile::new("state");
        profile.old_file("anthropic", "sk-fake-old");
        store_provider_key(&profile.0, "openai", FAKE).unwrap();
        with_env("SOPHIA_OPENAI_API_KEY", None, || {
            with_env("SOPHIA_ANTHROPIC_API_KEY", None, || {
                let states = provider_key_states(&profile.0);
                let of = |provider: &str| {
                    states
                        .iter()
                        .find(|state| state.provider == provider)
                        .unwrap()
                        .source
                };
                assert_eq!(of("openai"), Some(ProviderKeySource::Settings));
                assert_eq!(of("anthropic"), Some(ProviderKeySource::OldFile));
                let said = serde_json::to_string(&states).unwrap();
                assert!(!said.contains("sk-fake"), "{said}");
            });
        });
    }

    #[test]
    fn a_service_gets_the_key_the_old_app_stored_unless_it_has_one() {
        let profile = Profile::new("service");
        profile.old_file("anthropic", "sk-fake-old");
        with_env("SOPHIA_ANTHROPIC_API_KEY", None, || {
            let named = |shared: &[(String, String)]| {
                shared
                    .iter()
                    .filter(|(name, _)| name == "ANTHROPIC_API_KEY")
                    .map(|(_, value)| value.clone())
                    .collect::<Vec<_>>()
            };
            let mut shared = Vec::new();
            add_keys_for_service(&profile.0, &mut shared, |_| false);
            assert_eq!(named(&shared), vec!["sk-fake-old".to_string()]);
            let mut shared = Vec::new();
            add_keys_for_service(&profile.0, &mut shared, |name| name == "ANTHROPIC_API_KEY");
            assert_eq!(named(&shared), Vec::<String>::new());
            store_provider_key(&profile.0, "anthropic", FAKE).unwrap();
            let mut shared = read_service_env_file(&shared_service_env_file(&profile.0)).unwrap();
            add_keys_for_service(&profile.0, &mut shared, |_| true);
            assert_eq!(named(&shared), vec![FAKE.to_string()]);
        });
    }

    #[test]
    fn the_environment_wins_and_a_blank_one_does_not() {
        let profile = Profile::new("order");
        store_provider_key(&profile.0, "anthropic", FAKE).unwrap();
        with_env("SOPHIA_ANTHROPIC_API_KEY", Some("  from-env  "), || {
            assert_eq!(
                resolve_provider_key(&profile.0, "anthropic", None),
                Some(("from-env".into(), ProviderKeySource::Environment))
            );
        });
        with_env("SOPHIA_ANTHROPIC_API_KEY", Some("   "), || {
            assert_eq!(
                resolve_provider_key(&profile.0, "anthropic", None),
                Some((FAKE.into(), ProviderKeySource::Settings))
            );
        });
        assert_eq!(
            resolve_provider_key(&profile.0, "not-a-provider", None),
            None
        );
    }

    #[test]
    fn a_test_never_asks_the_keychain_unless_it_names_one() {
        let _profile = Profile::new("keychain-service");
        with_env(KEYCHAIN_SERVICE_ENV, None, || {
            assert_eq!(keychain_service(), None)
        });
        with_env(KEYCHAIN_SERVICE_ENV, Some("off"), || {
            assert_eq!(keychain_service(), None)
        });
        with_env(KEYCHAIN_SERVICE_ENV, Some("a.test.service"), || {
            assert_eq!(keychain_service().as_deref(), Some("a.test.service"))
        });
    }

    /// The REAL macOS Keychain: write a throwaway generic password under a
    /// unique service, resolve it (the Keychain beats the old file, Settings beats
    /// the Keychain), delete it, and prove it is gone.
    #[cfg(target_os = "macos")]
    #[test]
    fn resolution_order_reads_the_real_macos_keychain() {
        use security_framework::passwords::{delete_generic_password, set_generic_password};
        let profile = Profile::new("keychain");
        let var = provider_key_env_var("openai");
        let previous = std::env::var_os(&var);
        std::env::remove_var(&var);
        let service = format!("dev.sophia.garden.test-{}", uuid::Uuid::new_v4().simple());
        set_generic_password(&service, "openai", b"from-keychain")
            .expect("write throwaway keychain item");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_eq!(
                keychain_provider_key(&service, "openai").as_deref(),
                Some("from-keychain")
            );
            assert!(keychain_has(&service, "openai"));
            assert!(!keychain_has(&service, "anthropic"));
            profile.old_file("openai", "from-file");
            assert_eq!(
                resolve_provider_key(&profile.0, "openai", Some(&service)),
                Some(("from-keychain".into(), ProviderKeySource::Keychain))
            );
            store_provider_key(&profile.0, "openai", FAKE).unwrap();
            assert_eq!(
                resolve_provider_key(&profile.0, "openai", Some(&service)),
                Some((FAKE.into(), ProviderKeySource::Settings))
            );
        }));
        delete_generic_password(&service, "openai").expect("delete throwaway keychain item");
        assert_eq!(
            keychain_provider_key(&service, "openai"),
            None,
            "throwaway item is gone"
        );
        if let Some(value) = previous {
            std::env::set_var(&var, value);
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}
