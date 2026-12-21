use crate::{changes, fs_mutex, graph, inputs, labels, logger, sandbox, store};
use anyhow::Context;
use anyhow_source_location::format_context;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

// Re-exports from bin_detail module for backward compatibility
pub use crate::bin_detail::{BinDetail, Blake3Hash};

pub const SPACES_HOME_NAME: &str = ".spaces/home";
pub const SPACES_LOGS_NAME: &str = ".spaces/logs";
pub const METRICS_DIR_NAME: &str = ".spaces/metrics";
pub const PERF_METRICS_FILE_NAME: &str = "spaces.perf.jsonl";
pub const SETTINGS_FILE_NAME: &str = ".spaces/settings.spaces.json";
pub const SEARCH_DIR_NAME: &str = ".spaces/search";
pub const RULES_SEARCH_INDEX_DIR: &str = ".spaces/search/rules";
const CHECKOUT_FILE_NAME: &str = ".spaces/checkout.spaces.json";
pub const CHECKOUT_STORE_FILE_NAME: &str = ".spaces/store.spaces.json";
pub const BIN_SETTINGS_FILE_NAME: &str = "build/workspace.settings.10.spaces";
pub const SPACES_WORKSPACE_ENV_VAR: &str = "SPACES_WORKSPACE";
const SPACES_HOME_ENV_VAR: &str = "SPACES_ENV_HOME";
const SPACES_HOME_LEGACY_ENV_VAR: &str = "SPACES_HOME";
const SPACES_RCACHE_PATH_ENV_VAR: &str = "SPACES_ENV_RCACHE_PATH";

fn logger(console: console::Console) -> logger::Logger {
    logger::Logger::new(console, "ws".into())
}

pub fn normalize_repo_selector(selector: &str) -> Arc<str> {
    selector.strip_prefix("//").unwrap_or(selector).into()
}

pub fn normalize_repo_selector_for_storage(selector: &str) -> Arc<str> {
    format!("//{}", normalize_repo_selector(selector)).into()
}

pub fn normalized_selector_matches_member_path(
    normalized_member_path: &str,
    normalized_selector: &str,
) -> bool {
    if normalized_member_path == normalized_selector {
        return true;
    }

    normalized_member_path
        .strip_suffix(normalized_selector)
        .is_some_and(|prefix| prefix.ends_with('/'))
}

pub fn normalize_repo_selectors_for_storage(selectors: Vec<Arc<str>>) -> Vec<Arc<str>> {
    let mut seen: HashSet<Arc<str>> = HashSet::new();
    let mut normalized = Vec::new();

    for selector in selectors {
        let normalized_selector = normalize_repo_selector_for_storage(selector.as_ref());
        if seen.insert(normalized_selector.clone()) {
            normalized.push(normalized_selector);
        }
    }

    normalized
}

pub fn repo_selector_matches(candidate: &str, selector: &str) -> bool {
    let normalized_candidate = normalize_repo_selector(candidate);
    let normalized_selector = normalize_repo_selector(selector);

    if normalized_candidate == normalized_selector {
        return true;
    }

    labels::get_rule_name_from_label(normalized_candidate.as_ref())
        == labels::get_rule_name_from_label(normalized_selector.as_ref())
}

pub fn get_checkout_store_path() -> Arc<str> {
    if let Ok(spaces_home) = std::env::var(SPACES_HOME_ENV_VAR) {
        if std::env::var(SPACES_HOME_LEGACY_ENV_VAR).is_ok() {
            logger::push_deprecation_warning(
                None,
                "SPACES_HOME is deprecated and will be removed in v0.16. Use SPACES_ENV_HOME instead. SPACES_ENV_HOME takes precedence.",
            );
        }
        return format!("{spaces_home}/{}", store::SPACES_STORE).into();
    }
    if let Ok(spaces_home) = std::env::var(SPACES_HOME_LEGACY_ENV_VAR) {
        logger::push_deprecation_warning(
            None,
            "SPACES_HOME is deprecated and will be removed in v0.16. Use SPACES_ENV_HOME instead.",
        );
        return format!("{spaces_home}/{}", store::SPACES_STORE).into();
    }
    if let Ok(Some(home_path)) = homedir::my_home() {
        return format!("{}/{}", home_path.to_string_lossy(), store::SPACES_STORE).into();
    }
    panic!("Failed to get home directory");
}

pub fn get_checkout_store_path_as_path() -> Arc<std::path::Path> {
    std::path::Path::new(get_checkout_store_path().as_ref()).into()
}

pub fn get_rules_search_index_path() -> std::path::PathBuf {
    std::path::PathBuf::from(RULES_SEARCH_INDEX_DIR)
}

pub fn get_workflows_search_index_dir(store_path: &std::path::Path) -> std::path::PathBuf {
    store_path.join("search").join("workflows")
}

pub fn get_spaces_tools_path(store_path: &str) -> Arc<str> {
    format!("{store_path}/spaces_tools").into()
}

pub fn get_rcache_path(store_path: &std::path::Path) -> Arc<std::path::Path> {
    if let Ok(rcache_path) = std::env::var(SPACES_RCACHE_PATH_ENV_VAR) {
        let trimmed = rcache_path.trim();
        if !trimmed.is_empty() {
            return std::path::Path::new(trimmed).into();
        }
    }
    store_path.join(store::SPACES_STORE_RCACHE).into()
}

pub fn get_spaces_tools_path_as_path(store_path: &std::path::Path) -> Arc<std::path::Path> {
    store_path.join("spaces_tools").into()
}

pub fn get_spaces_tools_path_to_sysroot_bin(store_path: &std::path::Path) -> Arc<std::path::Path> {
    get_spaces_tools_path_as_path(store_path)
        .join("sysroot")
        .join("bin")
        .into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RequiredType {
    Revision(Arc<str>),
    SemVer(Arc<str>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberRequirement {
    pub url: Arc<str>,                  // Full url used to reference the member
    pub required: Option<RequiredType>, // git rev, tag, or branch, if provided, it is used
}

impl MemberRequirement {
    fn get_hash_key(&self) -> Arc<str> {
        self.url.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub path: Arc<str>,            // relative workspace path to the member
    pub url: Arc<str>,             // Full url used to reference the member
    pub rev: Arc<str>,             // git tag or rev or sha256
    pub version: Option<Arc<str>>, // version e.g. 1.0.0
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_path: Option<Arc<str>>, // extracted path in the spaces store
}

impl Member {
    fn get_hash_key(&self) -> Arc<str> {
        self.url.clone()
    }

    fn is_semver_match(&self, semver_required: &str) -> bool {
        self.version.as_ref().is_some_and(|version| {
            let semver_member_version = semver::Version::parse(version.as_ref()).ok();
            let semver_required_version = semver::VersionReq::parse(semver_required).ok();
            if let (Some(semver_member_version), Some(semver_required_version)) =
                (semver_member_version, semver_required_version)
            {
                semver_required_version.matches(&semver_member_version)
            } else {
                false
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub hash: Arc<str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutStoreEntry {
    pub url: Arc<str>,
    pub values: HashMap<Arc<str>, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CheckoutStore {
    pub entries: HashMap<Arc<str>, CheckoutStoreEntry>,
    #[serde(skip)]
    pub modified: Option<std::time::SystemTime>,
}

impl CheckoutStore {
    pub fn load() -> Self {
        Self::load_from_path(std::path::Path::new(CHECKOUT_STORE_FILE_NAME))
    }

    pub fn load_from_path(path: &std::path::Path) -> Self {
        let modified = changes::get_modified_time(std::fs::metadata(path));
        match std::fs::read_to_string(path) {
            Ok(content) => {
                let mut store: Self = serde_json::from_str(&content).unwrap_or_default();
                store.modified = modified;
                store
            }
            Err(_) => Self {
                entries: HashMap::new(),
                modified,
            },
        }
    }

    pub fn is_modified(&self) -> bool {
        self.is_modified_at_path(std::path::Path::new(CHECKOUT_STORE_FILE_NAME))
    }

    pub fn is_modified_at_path(&self, path: &std::path::Path) -> bool {
        changes::get_modified_time(std::fs::metadata(path)) != self.modified
    }

    pub fn reload_if_modified(&mut self) -> bool {
        self.reload_if_modified_at_path(std::path::Path::new(CHECKOUT_STORE_FILE_NAME))
    }

    pub fn reload_if_modified_at_path(&mut self, path: &std::path::Path) -> bool {
        let current_modified = changes::get_modified_time(std::fs::metadata(path));
        if current_modified == self.modified {
            return false;
        }

        match std::fs::read_to_string(path) {
            Ok(content) => match serde_json::from_str::<Self>(&content) {
                Ok(store) => {
                    self.entries = store.entries;
                    self.modified = current_modified;
                    true
                }
                Err(_) => false,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.entries.clear();
                self.modified = None;
                true
            }
            Err(_) => false,
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let content = serde_json::to_string_pretty(self)
            .context(format_context!("Failed to serialize checkout store"))?;
        let path: Arc<std::path::Path> = std::path::Path::new(CHECKOUT_STORE_FILE_NAME).into();
        let mut mutex = fs_mutex::FsMutex::new(path);
        mutex.write_str(content.as_str()).context(format_context!(
            "Failed to save checkout store file {CHECKOUT_STORE_FILE_NAME}"
        ))?;
        Ok(())
    }

    /// Clears all store entries written by checkout.store_value() in scripts.
    /// The "//" entry (command-line --store=KEY=VALUE values) is removed here
    /// but will be re-applied from args immediately after this call.
    pub fn clear_script_values(&mut self) {
        self.entries.retain(|key, _| key.as_ref() == "//");
    }
}

impl Asset {
    pub fn new_contents(contents: &str) -> Self {
        let hash = blake3::hash(contents.as_bytes()).to_hex();
        Self {
            hash: hash.to_string().into(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, strum::Display)]
pub enum IsDirty {
    No,
    YesModuleChange,
    YesModuleRemoved,
    YesEnvJsonMissing,
    YesTasksJsonMissing,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct BinSettings {
    pub tasks_json: Arc<str>,
    pub env_json: Arc<str>,
    pub run_all: HashSet<Arc<str>>,
    pub star_files: HashMap<Arc<str>, BinDetail>, // modules and hashes to detect changes
    pub changes: changes::Changes,
    pub inputs: inputs::Inputs,
    pub graph: graph::Graph,
    pub is_always_evaluate: bool,
    pub exit_codes: HashMap<Arc<str>, i32>, // persisted exit codes for rules that have run
    pub trailing_args_rule_map: HashMap<Arc<str>, Arc<str>>,
}

impl BinSettings {
    fn new(path: &str) -> Self {
        Self::load(path).unwrap_or_default()
    }

    fn save(&self, path: &str) -> anyhow::Result<()> {
        let encoded =
            postcard::to_stdvec(self).context(format_context!("Failed to encode bin settings"))?;
        let path: Arc<std::path::Path> = std::path::Path::new(path).into();
        let mut mutex = fs_mutex::FsMutex::new(path);
        mutex
            .write_bytes(&encoded)
            .context(format_context!("Failed to write bin settings"))?;
        Ok(())
    }

    pub fn load(path: &str) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).context(format_context!("Failed to read {path:?}"))?;
        let bin_settings = postcard::from_bytes(&bytes)
            .context(format_context!("Failed to deserialize {path:?}"))?;
        Ok(bin_settings)
    }

    pub fn update_hashes(
        &mut self,
        progress: &mut console::Progress,
    ) -> anyhow::Result<(Vec<Arc<str>>, IsDirty)> {
        let mut result = IsDirty::No;
        let mut updated_modules = Vec::new();
        logger(progress.console.clone())
            .debug(format!("Checking {:?} star files", self.star_files.len()).as_str());
        let mut remove_list = Vec::new();
        for (module_path, bin_detail) in self.star_files.iter_mut() {
            progress.increment_progress();
            let mod_path = std::path::Path::new(module_path.as_ref());
            logger(progress.console.clone())
                .debug(format!("Checking {mod_path:?} for changes").as_str());
            let modified = changes::get_modified_time(mod_path.metadata());
            if changes::is_modified(modified, bin_detail.modified) {
                if mod_path.exists() {
                    let content: Arc<str> = std::fs::read_to_string(module_path.as_ref())
                        .context(format_context!("Failed to read file {module_path}"))?
                        .into();
                    let content_hash = blake3::hash(content.as_bytes());
                    if content_hash.as_bytes() != &bin_detail.hash {
                        bin_detail.hash = content_hash.into();
                        bin_detail.modified = modified;
                        if result == IsDirty::No {
                            logger(progress.console.clone())
                                .debug(format!("`{module_path}` is dirty").as_str());
                        }
                        result = IsDirty::YesModuleChange;
                        updated_modules.push(module_path.clone());
                    }
                } else {
                    remove_list.push(module_path.clone());
                    logger(progress.console.clone())
                        .warning(format!("{mod_path:?} has been removed").as_str());
                }
            }
        }

        for module_path in remove_list {
            self.star_files.remove(&module_path);
            result = IsDirty::YesModuleRemoved;
        }

        if self.env_json.is_empty() {
            result = IsDirty::YesEnvJsonMissing;
        }
        if self.tasks_json.is_empty() {
            result = IsDirty::YesTasksJsonMissing;
        }

        Ok((updated_modules, result))
    }
}

fn get_unknown_version() -> Arc<str> {
    "unknown".into()
}

fn default_max_queue() -> i64 {
    8
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JsonSettings {
    pub store_path: Arc<str>,
    #[serde(default = "get_unknown_version")]
    pub spaces_version: Arc<str>,
    pub digest: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_digest: Option<Arc<str>>,
    #[serde(default)]
    pub scanned_modules: HashSet<Arc<str>>,
    pub order: Vec<Arc<str>>,
    pub is_scanned: Option<bool>,
    pub is_use_locks: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_locked_by_rev_timestamp: Option<bool>,
    pub minimum_version: Option<Arc<str>>,
    #[serde(default = "HashMap::new")]
    pub locks: HashMap<Arc<str>, Arc<str>>,
    #[serde(default = "HashMap::new")]
    pub members: HashMap<Arc<str>, Vec<Member>>,
    #[serde(default = "HashMap::new")]
    pub assets: HashMap<Arc<str>, Asset>,
    #[serde(default = "Vec::new")]
    pub dev_branches: Vec<Arc<str>>,
    #[serde(default = "HashMap::new")]
    pub dev_branch_bases: HashMap<Arc<str>, Arc<str>>,
    #[serde(default = "default_max_queue")]
    pub max_run_queue: i64,
    #[serde(default = "default_max_queue")]
    pub max_checkout_queue: i64,
    #[serde(skip)]
    pub bin_settings: BinSettings,
    #[serde(default)]
    pub sandbox: sandbox::Sandbox,
}

impl Default for JsonSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonSettings {
    fn new() -> Self {
        let store_path = get_checkout_store_path();
        Self {
            store_path,
            order: Vec::new(),
            spaces_version: env!("CARGO_PKG_VERSION").into(),
            is_scanned: None,
            is_use_locks: None,
            is_locked_by_rev_timestamp: None,
            digest: None,
            rules_digest: None,
            scanned_modules: HashSet::new(),
            members: HashMap::new(),
            assets: HashMap::new(),
            minimum_version: None,
            locks: HashMap::new(),
            dev_branches: Vec::new(),
            dev_branch_bases: HashMap::new(),
            max_run_queue: 8,
            max_checkout_queue: 8,
            bin_settings: Default::default(),
            sandbox: Default::default(),
        }
    }

    pub fn load(path: &str) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .context(format_context!("Failed to read load order file {path}"))?;
        let settings: JsonSettings = serde_json::from_str(content.as_str())
            .context(format_context!("Failed to parse load order file {path}"))?;
        Ok(settings)
    }

    pub fn push_module(&mut self, module: Arc<str>) {
        self.order.push(module);
    }

    pub fn push_member(&mut self, member: Member) {
        let entry = self
            .members
            .entry(member.get_hash_key().clone())
            .or_default();
        entry.push(member);
    }

    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        let content = serde_json::to_string_pretty(&self)
            .context(format_context!("Failed to serialize load order"))?;
        let arc_path: Arc<std::path::Path> = std::path::Path::new(path).into();
        let mut mutex = fs_mutex::FsMutex::new(arc_path);
        mutex
            .write_str(content.as_str())
            .context(format_context!("Failed to save settings file {path}"))?;
        Ok(())
    }

    fn find_member(&self, member_requirement: &MemberRequirement) -> Option<&Member> {
        let member_entries = self.members.get(&member_requirement.get_hash_key())?;
        for member in member_entries {
            match &member_requirement.required {
                Some(RequiredType::Revision(rev)) => {
                    if member.rev == *rev {
                        return Some(member);
                    }
                }
                Some(RequiredType::SemVer(semver)) => {
                    if member.is_semver_match(semver.as_ref()) {
                        return Some(member);
                    }
                }
                None => {
                    return Some(member);
                }
            }
        }
        None
    }

    pub fn get_path_to_member(&self, member_requirement: &MemberRequirement) -> Option<Arc<str>> {
        self.find_member(member_requirement)
            .map(|member| member.path.clone())
    }

    pub fn get_store_path_to_member(
        &self,
        member_requirement: &MemberRequirement,
    ) -> Option<Arc<str>> {
        self.find_member(member_requirement)
            .and_then(|member| member.store_path.clone())
    }

    pub fn get_member_from_module_path(&self, module_path: Arc<str>) -> Option<&Member> {
        let mut best_match: Option<&Member> = None;
        let mut best_len: usize = 0;

        for members in self.members.values() {
            for member in members {
                let path = member.path.as_ref();
                if (module_path.starts_with(path)
                    && (module_path.len() == path.len()
                        || module_path.as_bytes().get(path.len()) == Some(&b'/')))
                    && path.len() > best_len
                {
                    best_len = path.len();
                    best_match = Some(member);
                }
            }
        }

        best_match
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutRepo {
    pub url: Arc<str>,
    #[serde(default)]
    pub is_dev_branch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CheckoutSettings {
    pub links: HashSet<Arc<str>>,
    pub assets: HashMap<Arc<str>, Arc<str>>,
    pub updated_assets: HashSet<Arc<str>>,
    #[serde(default = "HashMap::new")]
    pub repos: HashMap<Arc<str>, CheckoutRepo>,
}

impl CheckoutSettings {
    pub fn load() -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(CHECKOUT_FILE_NAME).context(format_context!(
            "Failed to read checkout settings file {CHECKOUT_FILE_NAME}"
        ))?;
        let settings: Self = serde_json::from_str(content.as_str()).context(format_context!(
            "Failed to parse checkout settings file {CHECKOUT_FILE_NAME}"
        ))?;
        Ok(settings)
    }

    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        let content = serde_json::to_string_pretty(&self)
            .context(format_context!("Failed to serialize checkout settings"))?;
        let arc_path: Arc<std::path::Path> = std::path::Path::new(path).into();
        let mut mutex = fs_mutex::FsMutex::new(arc_path);
        mutex
            .write_str(content.as_str())
            .context(format_context!("Failed to save settings file {path}"))?;
        Ok(())
    }

    pub fn is_asset_modified(&self, path: Arc<str>) -> bool {
        if let Some(entry) = self.assets.get(path.as_ref()) {
            match std::fs::read_to_string(path.as_ref()) {
                Ok(contents) => {
                    let file_hash = blake3::hash(contents.as_bytes());
                    file_hash.to_string() != entry.as_ref()
                }
                _ => false,
            }
        } else {
            false
        }
    }

    pub fn insert_asset(&mut self, path: Arc<str>, contents: Arc<str>) {
        let content_hash = blake3::hash(contents.as_bytes());
        let _ = self.assets.insert(path, content_hash.to_string().into());
    }

    pub fn insert_repo(&mut self, path: Arc<str>, url: Arc<str>, is_dev_branch: bool) {
        let _ = self.repos.insert(path, CheckoutRepo { url, is_dev_branch });
    }
}

#[derive(Debug, PartialEq)]
pub enum IsJsonAvailable {
    No,
    Yes,
}

#[derive(Debug)]
pub struct Settings {
    pub json: JsonSettings,
    pub bin: BinSettings,
    pub checkout: CheckoutSettings,
    pub checkout_store: CheckoutStore,
    pub existing_checkout: Option<CheckoutSettings>,
}

impl Settings {
    pub fn load() -> (Self, IsJsonAvailable) {
        let mut is_json_available = IsJsonAvailable::No;
        let json_settings = {
            match JsonSettings::load(SETTINGS_FILE_NAME) {
                Ok(settings) => {
                    is_json_available = IsJsonAvailable::Yes;
                    settings
                }
                Err(_) => JsonSettings::default(),
            }
        };

        let checkout_settings = CheckoutSettings::default();

        let mut bin_settings = BinSettings::new(BIN_SETTINGS_FILE_NAME);
        if bin_settings.changes.skip_folders.is_empty() {
            bin_settings.changes.skip_folders = vec![SPACES_LOGS_NAME.into()];
        }

        let checkout_store = CheckoutStore::load();

        (
            Self {
                json: json_settings,
                bin: bin_settings,
                checkout: checkout_settings,
                checkout_store,
                existing_checkout: None,
            },
            is_json_available,
        )
    }

    pub fn save_bin(&self) -> anyhow::Result<()> {
        self.bin
            .save(BIN_SETTINGS_FILE_NAME)
            .context(format_context!("Bin settings: {BIN_SETTINGS_FILE_NAME}"))?;
        Ok(())
    }

    pub fn save_json(&self) -> anyhow::Result<()> {
        self.json
            .save(SETTINGS_FILE_NAME)
            .context(format_context!("JSON settings: {SETTINGS_FILE_NAME}"))?;
        Ok(())
    }

    pub fn save_checkout(&self) -> anyhow::Result<()> {
        self.checkout
            .save(CHECKOUT_FILE_NAME)
            .context(format_context!("Checkout settings: {CHECKOUT_FILE_NAME}"))?;
        Ok(())
    }

    pub fn save_checkout_store(&self) -> anyhow::Result<()> {
        self.checkout_store.save().context(format_context!(
            "Checkout store: {CHECKOUT_STORE_FILE_NAME}"
        ))?;
        Ok(())
    }

    pub fn is_use_locks(&self) -> bool {
        self.json.is_use_locks.unwrap_or(false)
    }

    pub fn is_locked_by_rev_timestamp(&self) -> bool {
        self.json.is_locked_by_rev_timestamp.unwrap_or(false)
    }

    pub fn clear_inputs(&mut self) -> anyhow::Result<()> {
        self.bin.inputs.clear();
        Ok(())
    }

    pub fn clone_existing_checkout(&mut self) -> CheckoutSettings {
        if self.existing_checkout.is_none() {
            self.existing_checkout = Some(CheckoutSettings::load().unwrap_or_default());
        }
        self.existing_checkout.as_ref().unwrap().clone()
    }

    pub fn get_extraneous_files(&mut self) -> Vec<Arc<str>> {
        // which files exist in previous but not self
        let previous = self.clone_existing_checkout();
        let mut result = Vec::new();
        for key in previous.assets.keys() {
            if !self.checkout.assets.contains_key(key) && !previous.is_asset_modified(key.clone()) {
                result.push(key.clone());
            }
        }

        for value in previous.links.iter() {
            if !self.checkout.links.contains(value) {
                result.push(value.clone());
            }
        }

        for value in previous.updated_assets.iter() {
            if !self.checkout.updated_assets.contains(value) {
                result.push(value.clone());
            }
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_store_path(test_name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "spaces_checkout_store_{test_name}_{}_{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn checkout_store_reload_if_modified_handles_lifecycle() {
        let path = unique_temp_store_path("lifecycle");
        let _ = std::fs::remove_file(&path);

        // Missing file initially
        let mut store = CheckoutStore::load_from_path(&path);
        assert!(store.entries.is_empty());
        assert_eq!(store.modified, None);
        assert!(!store.is_modified_at_path(&path));
        assert!(!store.reload_if_modified_at_path(&path));

        // Create file
        std::fs::write(
            &path,
            r#"{"entries":{"//":{"url":"<command line>","values":{"KEY":"v1"}}}}"#,
        )
        .unwrap();
        assert!(store.is_modified_at_path(&path));
        assert!(store.reload_if_modified_at_path(&path));
        assert_eq!(
            store
                .entries
                .get("//")
                .and_then(|e| e.values.get("KEY"))
                .and_then(|v| v.as_str()),
            Some("v1")
        );
        assert!(!store.is_modified_at_path(&path));
        assert!(!store.reload_if_modified_at_path(&path));

        // Ensure mtime advances on update
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &path,
            r#"{"entries":{"//":{"url":"<command line>","values":{"KEY":"v2"}}}}"#,
        )
        .unwrap();
        assert!(store.is_modified_at_path(&path));
        assert!(store.reload_if_modified_at_path(&path));
        assert_eq!(
            store
                .entries
                .get("//")
                .and_then(|e| e.values.get("KEY"))
                .and_then(|v| v.as_str()),
            Some("v2")
        );

        // Invalid JSON keeps existing entries and does not advance modified
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "{ invalid json").unwrap();
        assert!(store.is_modified_at_path(&path));
        assert!(!store.reload_if_modified_at_path(&path));
        assert_eq!(
            store
                .entries
                .get("//")
                .and_then(|e| e.values.get("KEY"))
                .and_then(|v| v.as_str()),
            Some("v2")
        );
        assert!(store.is_modified_at_path(&path));

        // Removing the file clears entries and resets modified
        std::fs::remove_file(&path).unwrap();
        assert!(store.is_modified_at_path(&path));
        assert!(store.reload_if_modified_at_path(&path));
        assert!(store.entries.is_empty());
        assert_eq!(store.modified, None);
    }

    #[test]
    fn json_settings_is_locked_by_rev_timestamp_is_backwards_compatible() {
        let legacy_json = r#"{
            "store_path": "/tmp/store",
            "order": [],
            "is_scanned": null,
            "is_use_locks": null,
            "digest": null,
            "minimum_version": null
        }"#;
        let parsed: JsonSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.is_locked_by_rev_timestamp, None);

        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(!serialized.contains("is_locked_by_rev_timestamp"));

        let mut enabled = parsed;
        enabled.is_locked_by_rev_timestamp = Some(true);
        let serialized_enabled = serde_json::to_string(&enabled).unwrap();
        assert!(serialized_enabled.contains("\"is_locked_by_rev_timestamp\":true"));

        let reparsed: JsonSettings = serde_json::from_str(&serialized_enabled).unwrap();
        assert_eq!(reparsed.is_locked_by_rev_timestamp, Some(true));
    }

    #[test]
    fn get_store_path_to_member_matches_url_semver_and_revision() {
        let mut settings = JsonSettings::default();
        let url: Arc<str> = "https://example.com/tool-3.31.0.tar.gz".into();
        settings.members.insert(
            url.clone(),
            vec![
                Member {
                    path: "tool_v3_30".into(),
                    url: url.clone(),
                    rev: "sha_330".into(),
                    version: Some("3.30.0".into()),
                    store_path: Some("/store/tool-3.30.0_files".into()),
                },
                Member {
                    path: "tool_v3_31".into(),
                    url: url.clone(),
                    rev: "sha_331".into(),
                    version: Some("3.31.0".into()),
                    store_path: Some("/store/tool-3.31.0_files".into()),
                },
            ],
        );

        let no_store_url: Arc<str> = "https://github.com/example/repo.git".into();
        settings.members.insert(
            no_store_url.clone(),
            vec![Member {
                path: "repo".into(),
                url: no_store_url.clone(),
                rev: "main".into(),
                version: None,
                store_path: None,
            }],
        );

        // Match by URL alone returns the first entry
        assert_eq!(
            settings
                .get_store_path_to_member(&MemberRequirement {
                    url: url.clone(),
                    required: None,
                })
                .as_deref(),
            Some("/store/tool-3.30.0_files")
        );

        // Match by SemVer
        assert_eq!(
            settings
                .get_store_path_to_member(&MemberRequirement {
                    url: url.clone(),
                    required: Some(RequiredType::SemVer("^3.31.0".into())),
                })
                .as_deref(),
            Some("/store/tool-3.31.0_files")
        );

        // Match by Revision
        assert_eq!(
            settings
                .get_store_path_to_member(&MemberRequirement {
                    url: url.clone(),
                    required: Some(RequiredType::Revision("sha_331".into())),
                })
                .as_deref(),
            Some("/store/tool-3.31.0_files")
        );

        // No matching version returns None
        assert_eq!(
            settings.get_store_path_to_member(&MemberRequirement {
                url,
                required: Some(RequiredType::SemVer("^4.0.0".into())),
            }),
            None
        );

        // Unknown URL returns None
        assert_eq!(
            settings.get_store_path_to_member(&MemberRequirement {
                url: "https://example.com/missing.tar.gz".into(),
                required: None,
            }),
            None
        );

        // Member with store_path: None returns None for store path lookup, Some for workspace path
        let git_req = MemberRequirement {
            url: no_store_url,
            required: None,
        };
        assert_eq!(
            settings.get_path_to_member(&git_req).as_deref(),
            Some("repo")
        );
        assert_eq!(settings.get_store_path_to_member(&git_req), None);
    }

    #[test]
    fn member_store_path_is_backwards_compatible() {
        let legacy_member_json = r#"{
            "path": "my_tool",
            "url": "https://example.com/tool.tar.gz",
            "rev": "abc123",
            "version": "1.0.0"
        }"#;
        let parsed: Member = serde_json::from_str(legacy_member_json).unwrap();
        assert_eq!(parsed.store_path, None);

        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(!serialized.contains("store_path"));

        let mut with_store_path = parsed;
        with_store_path.store_path = Some("/tmp/store/tool_files".into());
        let serialized_with = serde_json::to_string(&with_store_path).unwrap();
        assert!(serialized_with.contains("\"store_path\":\"/tmp/store/tool_files\""));

        let reparsed: Member = serde_json::from_str(&serialized_with).unwrap();
        assert_eq!(
            reparsed.store_path.as_deref(),
            Some("/tmp/store/tool_files")
        );
    }
}
