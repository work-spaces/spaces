use crate::features::{Feature, Features};
use crate::lock;
use crate::logger;
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use strum::Display;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LocalClone {
    #[default]
    No,
    Yes,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IgnoreSubmodules {
    No,
    Yes,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IsRecurseSubmodules {
    No,
    Yes,
}

/// Reported by [`Repository::ensure_lfs_filter_config`]. `Yes` means the
/// repository had no LFS filter before, so LFS files already in its working
/// tree are still pointers (see [`Repository::materialize_lfs_files`]).
#[derive(Debug, Clone, Copy, PartialEq)]
#[must_use]
pub enum IsLfsFilterNewlyEnabled {
    No,
    Yes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckoutOption {
    Revision,
    NewBranch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Checkout {
    Revision(Arc<str>),
    NewBranch(Arc<str>),
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy, PartialEq, Display, clap::ValueEnum)]
pub enum Clone {
    Default,
    Worktree,
    Shallow,
    Blobless,
}

impl Clone {
    pub fn validate_feature_flags(self, features: &Features) -> anyhow::Result<()> {
        if self == Clone::Worktree && !features.is_enabled(Feature::EnableWorktreeClone) {
            return Err(format_error!(
                "Worktree clone is disabled. Enable feature 'enable-worktree-clone' to use clone='Worktree'.",
            ));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy, Default, Display, clap::ValueEnum)]
pub enum SparseCheckoutMode {
    #[default]
    Cone,
    NoCone,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SparseCheckout {
    pub mode: SparseCheckoutMode,
    pub list: Vec<Arc<str>>,
}

impl SparseCheckout {
    pub fn get_hash_string(&self) -> Arc<str> {
        let mut sparse_string = self.mode.to_string();
        for item in self.list.iter() {
            sparse_string.push_str(item);
        }
        // do a blake3 hash of sparse_string for the suffix
        let hash = blake3::hash(sparse_string.as_bytes());
        hash.to_string().into()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub url: Arc<str>,
    pub checkout: CheckoutOption,
    pub rev: Arc<str>,
    pub clone: Option<Clone>,
    pub is_evaluate_spaces_modules: Option<bool>,
    pub sparse_checkout: Option<SparseCheckout>,
    pub working_directory: Option<Arc<str>>,
}

impl Repo {
    pub fn get_checkout(&self) -> Checkout {
        match &self.checkout {
            CheckoutOption::Revision => Checkout::Revision(self.rev.clone()),
            CheckoutOption::NewBranch => Checkout::NewBranch(self.rev.clone()),
        }
    }

    pub fn uses_bare_repository(&self) -> bool {
        matches!(
            &self.clone,
            None | Some(Clone::Default) | Some(Clone::Blobless)
        )
    }

    pub fn validate_clone_feature_flags(&self, features: &Features) -> anyhow::Result<()> {
        self.clone
            .unwrap_or(Clone::Default)
            .validate_feature_flags(features)
    }
}

pub struct LogEntry {
    pub commit: Arc<str>,
    pub tag: Option<Arc<str>>,
    pub description: Arc<str>,
}

pub struct ResolveRevision {
    pub latest_semver_tag: Option<Arc<str>>,
    pub commit: Arc<str>,
}

struct State {
    active_repos: HashSet<Arc<str>>,
    log_directory: Option<Arc<str>>,
}

/// Maximum number of retry attempts for transient git network errors.
const GIT_MAX_RETRIES: u32 = 3;
/// Initial backoff duration in milliseconds before the first retry.
const GIT_INITIAL_BACKOFF_MS: u64 = 1000;
/// Multiplier applied to the backoff duration after each retry.
const GIT_BACKOFF_MULTIPLIER: u64 = 2;

/// Computes the backoff duration for a given retry attempt, with deterministic jitter.
fn git_backoff_duration(attempt: u32) -> std::time::Duration {
    let base_ms = GIT_INITIAL_BACKOFF_MS * GIT_BACKOFF_MULTIPLIER.saturating_pow(attempt);
    let jitter_ms = base_ms / 4;
    let effective_ms = if attempt.is_multiple_of(2) {
        base_ms.saturating_sub(jitter_ms)
    } else {
        base_ms.saturating_add(jitter_ms)
    };
    std::time::Duration::from_millis(effective_ms)
}

/// Returns true if the git error is a transient network error worth retrying.
///
/// Checks for:
/// - Exit code 74 (EX_IOERR from sysexits.h — I/O error, commonly network)
/// - Exit code 128 with network-related stderr messages
/// - Common network/transport error patterns in the error message
fn is_retryable_git_error(error: &anyhow::Error) -> bool {
    let error_string = format!("{error:#}");
    let lower_error = error_string.to_lowercase();

    // Check for exit code 74 (EX_IOERR) — commonly a network I/O error
    if error_string.contains("exit code: 74") {
        return true;
    }

    // Exit code 128 is git's generic fatal error — retry only if the message
    // indicates a network/transport issue.
    let is_exit_128 = error_string.contains("exit code: 128");

    // Network-related patterns found in git stderr output
    let network_patterns = [
        "could not resolve host",
        "unable to access",
        "connection refused",
        "connection timed out",
        "connection reset by peer",
        "ssl_error",
        "ssl_connect",
        "openssl",
        "gnutls",
        "failed to connect",
        "couldn't connect to server",
        "the requested url returned error: 5", // 5xx server errors
        "the requested url returned error: 429", // rate limiting
        "couldn't connect to host",
        "failed to connect to",
        "network is unreachable",
        "no route to host",
        "operation timed out",
        "name or service not known",
        "temporary failure in name resolution",
        "early eof",
        "index-pack failed",
        "rpc failed",
        "unexpected disconnect",
        "transfer closed",
        "the remote end hung up unexpectedly",
    ];

    if is_exit_128 {
        for pattern in &network_patterns {
            if lower_error.contains(pattern) {
                return true;
            }
        }
    }

    // Also check for network patterns regardless of exit code (e.g. exit code 56, etc.)
    for pattern in &[
        "the remote end hung up unexpectedly",
        "early eof",
        "rpc failed",
        "unexpected disconnect",
        "transfer closed",
    ] {
        if lower_error.contains(pattern) {
            return true;
        }
    }

    false
}

static STATE: state::InitCell<RwLock<State>> = state::InitCell::new();

fn get_state() -> &'static RwLock<State> {
    if let Some(state) = STATE.try_get() {
        return state;
    }
    STATE.set(RwLock::new(State {
        active_repos: HashSet::new(),
        log_directory: None,
    }));
    STATE.get()
}

fn url_logger(console: console::Console, url: &str) -> logger::Logger {
    logger::Logger::new(console, url.into())
}

const GIT_LFS_FILTER_CONFIG_REGEX: &str = r"^filter\.lfs\.";

/// The config written by `git lfs install`. `git-lfs` is resolved through the
/// user's `PATH` (see `spaces tools install --use-spaces-path`).
const GIT_LFS_FILTER_CONFIG: &[(&str, &str)] = &[
    ("filter.lfs.clean", "git-lfs clean -- %f"),
    ("filter.lfs.smudge", "git-lfs smudge -- %f"),
    ("filter.lfs.process", "git-lfs filter-process"),
    ("filter.lfs.required", "true"),
];

fn get_git_lfs_executable_name() -> &'static str {
    if cfg!(windows) {
        "git-lfs.exe"
    } else {
        "git-lfs"
    }
}

/// Returns `true` if `git-lfs` is in one of the directories of the
/// `PATH`-style list `path`.
fn is_git_lfs_in_path_list(path: &std::ffi::OsStr) -> bool {
    std::env::split_paths(path)
        .filter(|directory| !directory.as_os_str().is_empty())
        .any(|directory| directory.join(get_git_lfs_executable_name()).is_file())
}

fn is_git_lfs_on_path() -> bool {
    std::env::var_os("PATH").is_some_and(|path| is_git_lfs_in_path_list(&path))
}

/// Returns `true` if the `GIT_LFS_SKIP_SMUDGE` value `value` asks git-lfs to
/// skip downloads (parsed like git-lfs does).
fn is_lfs_skip_smudge_value(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "1" | "on" | "yes" | "t"
    )
}

/// Returns `true` if any LFS filter config (from any scope, e.g. a global
/// `git lfs install` or the repository's local config) applies when git runs
/// in `directory`. Such config belongs to the user and is left untouched.
fn is_lfs_filter_configured(progress: &mut console::Progress, url: &str, directory: &str) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "config".into(),
            "--get-regexp".into(),
            GIT_LFS_FILTER_CONFIG_REGEX.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    // `git config --get-regexp` exits with 1 when nothing matches.
    execute_git_command(progress, url, options)
        .ok()
        .flatten()
        .is_some_and(|stdout| !stdout.trim().is_empty())
}

/// Returns `-c key=value` arguments to pass after `git clone` when cloning
/// `url` from `working_directory`.
///
/// They are only returned when `git-lfs` is on `PATH` and no LFS filter is
/// configured yet. `git clone -c` applies the config before the initial
/// checkout (so LFS files are smudged) and persists it to the new
/// repository's local config.
pub fn get_lfs_clone_arguments(
    progress: &mut console::Progress,
    url: &str,
    working_directory: &str,
) -> Vec<Arc<str>> {
    if !is_git_lfs_on_path() || is_lfs_filter_configured(progress, url, working_directory) {
        return Vec::new();
    }
    GIT_LFS_FILTER_CONFIG
        .iter()
        .flat_map(|(key, value)| ["-c".into(), format!("{key}={value}").into()])
        .collect()
}

pub fn execute_git_command(
    progress: &mut console::Progress,
    url: &str,
    options: console::ExecuteOptions,
) -> anyhow::Result<Option<String>> {
    use std::ops::DerefMut;
    let full_command = format!("git {}", options.arguments.join(" "));
    let mut last_error = None;
    for attempt in 0..=GIT_MAX_RETRIES {
        if attempt > 0 {
            let wait = git_backoff_duration(attempt - 1);
            url_logger(progress.console.clone(), url).debug(
                format!("Retry attempt {attempt}/{GIT_MAX_RETRIES} after {wait:?}").as_str(),
            );
            std::thread::sleep(wait);
        }

        let mut is_ready = false;

        let log_file_name = format!(
            "git_{}.log",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );

        let mut log_file_path = None;

        url_logger(progress.console.clone(), url).debug("Waiting for lock");

        while !is_ready {
            {
                let mut state_lock = get_state().write().unwrap();
                let state = state_lock.deref_mut();

                if state.active_repos.contains(url) {
                    is_ready = false;
                } else {
                    state.active_repos.insert(url.into());
                    is_ready = true;
                }
                log_file_path = state
                    .log_directory
                    .as_ref()
                    .map(|e| format!("{e}/{log_file_name}").into());
            }

            if !is_ready {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }

        let mut attempt_options = options.clone();

        attempt_options.log_file_path = log_file_path;
        attempt_options
            .environment
            .push(("GIT_TERMINAL_PROMPT".into(), "0".into()));

        if let Some(directory) = attempt_options.working_directory.as_ref() {
            url_logger(progress.console.clone(), url).debug(format!("cwd: {directory}").as_str());
        }

        url_logger(progress.console.clone(), url).debug(full_command.as_str());
        let result = progress.execute_process("git", attempt_options);

        {
            let mut state_lock = get_state().write().unwrap();
            let state = state_lock.deref_mut();
            state.active_repos.remove(url);
        }
        url_logger(progress.console.clone(), url).trace("Released");

        match result {
            Ok(value) => {
                if attempt > 0 {
                    url_logger(progress.console.clone(), url)
                        .info(format!("Succeeded after {attempt} retry(ies)").as_str());
                }
                return Ok(value.stdout);
            }
            Err(err) => {
                if attempt < GIT_MAX_RETRIES && is_retryable_git_error(&err) {
                    last_error = Some(format!("{err:?}"));
                    url_logger(progress.console.clone(), url).debug(
                        format!(
                            "Transient network error (attempt {}/{}): {err:?}",
                            attempt + 1,
                            GIT_MAX_RETRIES + 1
                        )
                        .as_str(),
                    );
                    continue;
                }
                return Err(format_error!("url: {url}\ncmd: {full_command}\n{err:?}"));
            }
        }
    }

    if let Some(last_error) = last_error {
        return Err(format_error!(
            "url: {url}\ncmd: {full_command}\nretries: {GIT_MAX_RETRIES}\n{last_error}"
        ));
    }

    Err(format_error!(
        "url: {url}\ncmd: {full_command}\nretries: {GIT_MAX_RETRIES}"
    ))
}

pub fn get_commit_hash(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<Option<Arc<str>>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["rev-parse".into(), "HEAD".into()],
        is_return_stdout: true,
        ..Default::default()
    };

    let commit_hash = execute_git_command(progress_bar, url, options).context(format_context!(
        "Failed to get commit hash from {directory}"
    ))?;

    let commit_hash = commit_hash.map(|e| e.trim().into());
    Ok(commit_hash)
}

pub fn get_commit_timestamp(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    rev: &str,
) -> anyhow::Result<i64> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "show".into(),
            "-s".into(),
            "--format=%ct".into(),
            format!("{rev}^{{commit}}").into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    let output = execute_git_command(progress_bar, url, options)
        .context(format_context!(
            "Failed to get commit timestamp for `{rev}` from {directory}"
        ))?
        .ok_or_else(|| {
            format_error!("Git returned no output when getting commit timestamp for `{rev}`")
        })?;

    output.trim().parse::<i64>().context(format_context!(
        "Failed to parse commit timestamp `{}` for `{rev}` from {directory}",
        output.trim()
    ))
}

pub fn get_commit_at_timestamp(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    rev: &str,
    timestamp: i64,
) -> anyhow::Result<Option<Arc<str>>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "rev-list".into(),
            "-1".into(),
            format!("--before=@{timestamp}").into(),
            rev.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    let output = execute_git_command(progress_bar, url, options).context(format_context!(
        "Failed to find commit on `{rev}` at or before timestamp {timestamp} in {directory}"
    ))?;

    let commit_hash = output.and_then(|e| {
        let trimmed = e.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.into())
        }
    });
    Ok(commit_hash)
}

pub fn base_ref_exists(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    base_ref: &str,
) -> anyhow::Result<bool> {
    let result = execute_git_command(
        progress_bar,
        url,
        console::ExecuteOptions {
            working_directory: Some(directory.into()),
            arguments: vec!["rev-parse".into(), "--verify".into(), base_ref.into()],
            ..Default::default()
        },
    );

    Ok(result.is_ok())
}

pub fn resolve_ref_to_commit(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ref_name: &str,
) -> anyhow::Result<Option<Arc<str>>> {
    let ref_name_with_commit = format!("{ref_name}^{{commit}}");
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "rev-parse".into(),
            "--verify".into(),
            ref_name_with_commit.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    let result = execute_git_command(progress_bar, url, options);

    match result {
        Ok(Some(output)) => {
            let output = output.trim();
            if output.is_empty() {
                Ok(None)
            } else {
                Ok(Some(output.into()))
            }
        }
        Ok(None) | Err(_) => Ok(None),
    }
}

pub fn local_branch_exists(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    branch_name: &str,
) -> anyhow::Result<bool> {
    base_ref_exists(
        progress_bar,
        url,
        directory,
        format!("refs/heads/{branch_name}").as_str(),
    )
}

pub fn is_head_branch(progress_bar: &mut console::Progress, url: &str, directory: &str) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["symbolic-ref".into(), "--quiet".into(), "HEAD".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options).is_ok()
}

pub fn is_branch(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ref_name: &str,
) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "show-ref".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("refs/heads/{ref_name}").into(),
        ],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options).is_ok()
}

pub fn is_branch_ref(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ref_name: &str,
) -> bool {
    if is_head_branch(progress_bar, url, directory) {
        return true;
    }
    if ref_name.starts_with("refs/heads/") || ref_name.starts_with("refs/remotes/") {
        return true;
    }
    if is_branch(progress_bar, url, directory, ref_name) {
        return true;
    }
    base_ref_exists(
        progress_bar,
        url,
        directory,
        &format!("refs/remotes/{ref_name}"),
    )
    .unwrap_or(false)
}

fn get_upstream_ref(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    branch_name: &str,
) -> Option<Arc<str>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "rev-parse".into(),
            "--verify".into(),
            "--symbolic-full-name".into(),
            format!("{branch_name}@{{upstream}}").into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)
        .ok()
        .flatten()
        .and_then(|output| {
            let trimmed = output.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.into())
            }
        })
        .filter(|upstream_ref: &Arc<str>| {
            base_ref_exists(progress_bar, url, directory, upstream_ref).unwrap_or(false)
        })
}

pub fn resolve_branch_search_ref(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ref_name: &str,
) -> Arc<str> {
    if ref_name.starts_with("refs/remotes/") {
        if base_ref_exists(progress_bar, url, directory, ref_name).unwrap_or(false) {
            return ref_name.into();
        }
        return "HEAD".into();
    }

    if !ref_name.starts_with("refs/") {
        let remote_ref = format!("refs/remotes/{ref_name}");
        if base_ref_exists(progress_bar, url, directory, &remote_ref).unwrap_or(false) {
            return remote_ref.into();
        }
    }

    let local_branch: Option<Arc<str>> = if let Some(branch) = ref_name.strip_prefix("refs/heads/")
    {
        Some(branch.into())
    } else if !ref_name.starts_with("refs/") && is_branch(progress_bar, url, directory, ref_name) {
        Some(ref_name.into())
    } else {
        get_current_branch(progress_bar, url, directory)
            .ok()
            .flatten()
    };

    if let Some(branch) = local_branch {
        if let Some(upstream_ref) = get_upstream_ref(progress_bar, url, directory, &branch) {
            return upstream_ref;
        }
        let origin_ref = format!("refs/remotes/origin/{branch}");
        if base_ref_exists(progress_bar, url, directory, &origin_ref).unwrap_or(false) {
            return origin_ref.into();
        }
    }

    "HEAD".into()
}

pub fn is_shallow_repository(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<bool> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["rev-parse".into(), "--is-shallow-repository".into()],
        is_return_stdout: true,
        ..Default::default()
    };
    let output = execute_git_command(progress_bar, url, options).context(format_context!(
        "Failed to check if {directory} is a shallow repository"
    ))?;
    Ok(output.map(|s| s.trim() == "true").unwrap_or(false))
}

pub fn fetch_shallow_since(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    remote: &str,
    branch: &str,
    timestamp: i64,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "fetch".into(),
            format!("--shallow-since=@{timestamp}").into(),
            remote.into(),
            branch.into(),
        ],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options).context(format_context!(
        "Failed to fetch --shallow-since=@{timestamp} {remote} {branch} in {directory}"
    ))?;
    Ok(())
}

pub fn fetch_unshallow(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    remote: &str,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["fetch".into(), "--unshallow".into(), remote.into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options).context(format_context!(
        "Failed to unshallow repository from {remote} in {directory}"
    ))?;
    Ok(())
}

pub fn is_current_branch(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ref_name: &str,
) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["branch".into(), "--show-current".into()],
        is_return_stdout: true,
        ..Default::default()
    };
    let branch = execute_git_command(progress_bar, url, options)
        .unwrap_or(None)
        .map(|s| s.trim().to_string());

    if let Some(branch) = branch {
        branch == ref_name
    } else {
        false
    }
}

pub fn is_currently_on_a_branch(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "symbolic-ref".into(),
            "--short".into(),
            "-q".into(),
            "HEAD".into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options).is_ok()
}

pub fn is_dirty(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ignore_submodules: IgnoreSubmodules,
) -> bool {
    let mut arguments = vec!["status".into(), "--porcelain".into()];
    if matches!(ignore_submodules, IgnoreSubmodules::Yes) {
        arguments.push("--ignore-submodules".into());
    }
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments,
        is_return_stdout: true,
        ..Default::default()
    };
    let output = execute_git_command(progress_bar, url, options).unwrap_or(None);
    if let Some(output) = output {
        !output.is_empty()
    } else {
        false
    }
}

pub fn has_local_commits_not_on_remotes(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<bool> {
    let output = execute_git_command(
        progress_bar,
        url,
        console::ExecuteOptions {
            working_directory: Some(directory.into()),
            arguments: vec![
                "rev-list".into(),
                "--count".into(),
                "HEAD".into(),
                "--not".into(),
                "--remotes".into(),
            ],
            is_return_stdout: true,
            ..Default::default()
        },
    )
    .context(format_context!(
        "Failed to check for local commits not present on remotes in {directory}"
    ))?;

    let output = output.ok_or_else(|| {
        format_error!(
            "Git command returned no output while checking for local commits not present on remotes in {directory}"
        )
    })?;

    let trimmed = output.trim();
    let count = trimmed.parse::<usize>().context(format_context!(
        "Failed to parse local commit count '{trimmed}' from git output in {directory}"
    ))?;

    Ok(count > 0)
}

pub fn get_latest_tag(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<Option<Arc<str>>> {
    if !is_head_branch(progress_bar, url, directory) {
        return Ok(get_commit_tag(progress_bar, url, directory));
    }

    let logs = get_branch_log(progress_bar, url, directory, "HEAD")
        .context(format_context!("Failed to read git logs for {}", directory))?;

    for log in logs.iter().rev() {
        if let Some(tag) = log.tag.as_ref() {
            return Ok(Some(tag.clone()));
        }
    }

    Ok(None)
}

pub fn get_commit_tag(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> Option<Arc<str>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["tag".into(), "--points-at".into(), "HEAD".into()],
        is_return_stdout: true,
        ..Default::default()
    };

    if let Ok(Some(stdout)) = execute_git_command(progress_bar, url, options) {
        stdout
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(Arc::<str>::from)
    } else {
        None
    }
}

/// Lightweight check if a bare repository appears valid (does not run fsck).
/// This uses `git rev-parse --git-dir` which is fast and just checks if the
/// repository directory structure is valid.
pub fn is_bare_repo_valid(progress_bar: &mut console::Progress, path: &str) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(path.into()),
        arguments: vec!["rev-parse".into(), "--git-dir".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, path, options).is_ok()
}

/// Thorough check if a bare repository is healthy using git fsck.
/// This is more expensive and should only be used when attempting to fix issues.
pub fn is_bare_repo_healthy(progress_bar: &mut console::Progress, path: &str) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(path.into()),
        arguments: vec!["fsck".into(), "--no-progress".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, path, options).is_ok()
}

pub fn run_bare_repo_maintenance(progress_bar: &mut console::Progress, path: &str) -> bool {
    let options = console::ExecuteOptions {
        working_directory: Some(path.into()),
        arguments: vec!["gc".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, path, options).is_ok()
}

/// Returns the cross-process lock that serializes clone/fetch operations on the
/// bare repository at `bare_repo_path` (the lock file is `<repo>.spaces.lock`).
/// Checkouts and store operations must use this so they don't run Git
/// concurrently on the same bare repository.
pub fn new_bare_repo_lock(bare_repo_path: &str) -> lock::FileLock {
    let lock_file_path = format!("{bare_repo_path}.{}", lock::LOCK_FILE_SUFFIX);
    lock::FileLock::new(std::path::Path::new(&lock_file_path).into())
}

/// Refspec used when fetching bare repositories in the store. Remote branches
/// are fetched into remote-tracking refs rather than `refs/heads/*`, so local
/// branches (which may be checked out by worktrees) are never overwritten.
///
/// Pass it explicitly: bare repos created with `git clone --bare` have no
/// `remote.origin.fetch` configured, so a plain `git fetch` only fetches the
/// remote HEAD into `FETCH_HEAD`.
pub const BARE_REPO_FETCH_REFSPEC: &str = "+refs/heads/*:refs/remotes/origin/*";

/// Fetches all remote branches of a bare repository into
/// `refs/remotes/origin/*` (see [`BARE_REPO_FETCH_REFSPEC`]), pruning
/// remote-tracking refs that no longer exist. Also fetches all tags, forcing
/// updates to tags that have moved on the remote.
pub fn fetch_bare_repo(progress_bar: &mut console::Progress, path: &str) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(path.into()),
        arguments: vec![
            "fetch".into(),
            "--tags".into(),
            "--force".into(),
            "--prune".into(),
            "origin".into(),
            BARE_REPO_FETCH_REFSPEC.into(),
        ],
        ..Default::default()
    };
    execute_git_command(progress_bar, path, options).map(|_| ())
}

/// Get the current branch name for a repository
pub fn get_current_branch(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<Option<Arc<str>>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["branch".into(), "--show-current".into()],
        is_return_stdout: true,
        ..Default::default()
    };
    if let Some(output) = execute_git_command(progress_bar, url, options)? {
        let branch = output.trim();
        if branch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(branch.into()))
        }
    } else {
        Ok(None)
    }
}

/// Check if a rebase would have conflicts without actually performing it.
/// Returns Ok(true) if rebase would succeed, Ok(false) if there would be conflicts.
pub fn can_rebase_without_conflicts(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    upstream_branch: &str,
) -> anyhow::Result<bool> {
    // First check if the upstream branch exists
    let check_branch_options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "rev-parse".into(),
            "--verify".into(),
            upstream_branch.into(),
        ],
        ..Default::default()
    };

    if execute_git_command(progress_bar, url, check_branch_options).is_err() {
        // Upstream branch doesn't exist - this means we can't rebase
        // Return true since there's nothing to rebase onto (branch hasn't been pushed)
        return Ok(true);
    }

    // Now do a merge-tree dry-run to check for conflicts
    // This is the safest way to check without modifying the working tree
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "merge-tree".into(),
            "--write-tree".into(),
            "HEAD".into(),
            upstream_branch.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    match execute_git_command(progress_bar, url, options) {
        Ok(Some(output)) => {
            // If merge-tree succeeds, there are no conflicts
            // The output will be a tree hash if successful
            Ok(!output.trim().is_empty())
        }
        Ok(None) => Ok(false),
        Err(_) => {
            // If merge-tree fails, there are conflicts
            Ok(false)
        }
    }
}

/// Check if a merge would have conflicts without actually performing it.
/// Returns Ok(true) if merge would succeed, Ok(false) if there would be conflicts.
pub fn can_merge_without_conflicts(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    upstream_branch: &str,
) -> anyhow::Result<bool> {
    // First check if the upstream branch exists
    let check_branch_options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "rev-parse".into(),
            "--verify".into(),
            upstream_branch.into(),
        ],
        ..Default::default()
    };

    if execute_git_command(progress_bar, url, check_branch_options).is_err() {
        // Upstream branch doesn't exist.
        return Ok(true);
    }

    // Use merge-tree dry-run to check for conflicts without modifying working tree.
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "merge-tree".into(),
            "--write-tree".into(),
            "HEAD".into(),
            upstream_branch.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    match execute_git_command(progress_bar, url, options) {
        Ok(Some(output)) => Ok(!output.trim().is_empty()),
        Ok(None) => Ok(false),
        Err(_) => Ok(false),
    }
}

/// Perform a fetch with prune on a repository
pub fn fetch_with_prune(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    ignore_submodules: IgnoreSubmodules,
) -> anyhow::Result<()> {
    let mut arguments = vec!["fetch".into(), "--prune".into()];
    if matches!(ignore_submodules, IgnoreSubmodules::Yes) {
        arguments.push("--recurse-submodules=no".into());
    }
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments,
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)?;
    Ok(())
}

/// Rebase the current branch onto the specified upstream branch
pub fn rebase_onto(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    upstream_branch: &str,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["rebase".into(), upstream_branch.into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)
        .context(format_context!("Failed to rebase onto {}", upstream_branch))?;
    Ok(())
}

/// Merge the specified upstream branch into the current branch.
pub fn merge_from(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    upstream_branch: &str,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["merge".into(), "--no-edit".into(), upstream_branch.into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)
        .context(format_context!("Failed to merge from {}", upstream_branch))?;
    Ok(())
}

pub fn stash(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["stash".into(), "push".into(), "-u".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)
        .context(format_context!("Failed to stash changes"))?;
    Ok(())
}

pub fn stash_pop(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
) -> anyhow::Result<()> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec!["stash".into(), "pop".into()],
        ..Default::default()
    };
    execute_git_command(progress_bar, url, options)
        .context(format_context!("Failed to pop stash"))?;
    Ok(())
}

fn get_branch_log(
    progress_bar: &mut console::Progress,
    url: &str,
    directory: &str,
    branch: &str,
) -> anyhow::Result<Vec<LogEntry>> {
    let options = console::ExecuteOptions {
        working_directory: Some(directory.into()),
        arguments: vec![
            "log".into(),
            "--oneline".into(),
            "--decorate=short".into(),
            "--no-color".into(),
            "--reverse".into(),
            "--pretty=format:\"%H;%D;%s\"".into(),
            branch.into(),
        ],
        is_return_stdout: true,
        ..Default::default()
    };

    let stdout_option = execute_git_command(progress_bar, url, options)
        .context(format_context!("Failed to get branch log from {directory}"))?;

    if let Some(stdout) = stdout_option {
        let mut log_entries = Vec::new();
        for line in stdout.lines() {
            let line = line.trim_matches('"');
            let parts: Vec<&str> = line.split(';').collect();
            if parts.len() == 3 {
                let sections = parts[1].split(", ").collect::<Vec<&str>>();
                for section in sections {
                    if section.starts_with("tag: ") {
                        let tag = section.strip_prefix("tag: ").map(|tag| tag.into());
                        log_entries.push(LogEntry {
                            commit: parts[0].into(),
                            tag,
                            description: parts[2].into(),
                        });
                    }
                }
            }
        }
        Ok(log_entries)
    } else {
        Ok(Vec::new())
    }
}

#[derive(Clone, Debug)]
pub struct BareRepository {
    pub url: Arc<str>,
    pub full_path: Arc<str>,
    pub spaces_key: Arc<str>,
    pub name_dot_git: Arc<str>,
}

impl BareRepository {
    pub fn new(
        progress_bar: &mut console::Progress,
        bare_store_path: &str,
        spaces_key: &str,
        url: &str,
    ) -> anyhow::Result<Self> {
        let mut options = console::ExecuteOptions::default();

        let (relative_bare_store_path, name_dot_git) = Self::url_to_relative_path_and_name(url)
            .context(format_context!("Failed to parse {spaces_key} url: {url}"))?;

        let bare_store_path: Arc<str> =
            format!("{bare_store_path}/{relative_bare_store_path}").into();

        std::fs::create_dir_all(bare_store_path.as_ref())
            .context(format_context!("failed to creat dir {bare_store_path}"))?;

        let full_path: Arc<str> = format!("{bare_store_path}{name_dot_git}").into();

        if !std::path::Path::new(full_path.as_ref()).exists() {
            options.working_directory = Some(bare_store_path);

            options.arguments = vec!["clone".into(), "--bare".into(), url.into()];

            execute_git_command(progress_bar, url, options)
                .context(format_context!("while creating bare repo"))?;

            let options_git_config_auto_push = console::ExecuteOptions {
                working_directory: Some(full_path.clone()),
                arguments: vec![
                    "config".into(),
                    "--add".into(),
                    "--bool".into(),
                    "push.autoSetupRemote".into(),
                    "true".into(),
                ],
                ..Default::default()
            };

            execute_git_command(progress_bar, url, options_git_config_auto_push)
                .context(format_context!("while configuring auto-push"))?;

            let options_git_config = console::ExecuteOptions {
                working_directory: Some(full_path.clone()),
                arguments: vec![
                    "config".into(),
                    "remote.origin.fetch".into(),
                    "refs/heads/*:refs/remotes/origin/*".into(),
                ],
                ..Default::default()
            };

            execute_git_command(progress_bar, url, options_git_config)
                .context(format_context!("while setting git options"))?;
        }

        Ok(Self {
            url: url.into(),
            full_path,
            spaces_key: spaces_key.into(),
            name_dot_git,
        })
    }

    pub fn add_worktree(
        &self,
        progress_bar: &mut console::Progress,
        path: &str,
    ) -> anyhow::Result<Worktree> {
        let result = Worktree::new(progress_bar, self, path)
            .context(format_context!("Adding worktree to {} at {path}", self.url))?;
        Ok(result)
    }

    pub fn add_worktree_on_branch(
        &self,
        progress_bar: &mut console::Progress,
        path: &str,
        branch: &str,
    ) -> anyhow::Result<Worktree> {
        let result =
            Worktree::new_on_branch(progress_bar, self, path, branch).context(format_context!(
                "Adding worktree on branch {branch} to {} at {path}",
                self.url
            ))?;
        Ok(result)
    }

    pub fn url_to_relative_path_and_name(url: &str) -> anyhow::Result<(Arc<str>, Arc<str>)> {
        let repo_url = url::Url::parse(url)
            .context(format_context!("Failed to parse bare store url {url}"))?;

        let host = repo_url
            .host_str()
            .ok_or(format_error!("No host found in url {}", url))?;
        let scheme = repo_url.scheme();
        let path_segments = repo_url
            .path_segments()
            .ok_or(format_error!("No path found in url {}", url))?;

        let mut path = String::new();
        let mut repo_name = String::new();
        let count = path_segments.clone().count();
        if count > 1 {
            path.push('/');
            for (index, segment) in path_segments.enumerate() {
                if index == count - 1 {
                    repo_name = segment.to_string();
                    break;
                }
                path.push_str(segment);
                path.push('/');
            }
        } else {
            path.push('/');
        }

        let bare_store = format!("{scheme}/{host}{path}");
        if !repo_name.ends_with(".git") {
            repo_name.push_str(".git");
        }

        Ok((bare_store.into(), repo_name.into()))
    }
}

pub struct Worktree {
    pub full_path: Arc<str>,
    pub url: Arc<str>,
}

impl Worktree {
    fn new(
        progress_bar: &mut console::Progress,
        repository: &BareRepository,
        path: &str,
    ) -> anyhow::Result<Self> {
        let mut options = console::ExecuteOptions::default();

        if !std::path::Path::new(&path).is_absolute() {
            return Err(format_error!(
                "Path to worktree must be an absolute path: {}",
                path
            ));
        }

        std::fs::create_dir_all(path).context(format_context!("failed to create dir {path}"))?;

        options.working_directory = Some(repository.full_path.clone());
        options.arguments = vec!["worktree".into(), "prune".into()];

        execute_git_command(progress_bar, &repository.url, options.clone())
            .context(format_context!("while pruning worktree"))?;

        let full_path: Arc<str> = format!("{}/{}", path, repository.spaces_key).into();
        if !std::path::Path::new(full_path.as_ref()).exists() {
            options.arguments = vec![
                "worktree".into(),
                "add".into(),
                "--detach".into(),
                full_path.clone(),
            ];

            execute_git_command(progress_bar, &repository.url, options)
                .context(format_context!("while adding detached worktree"))?;
        }

        Ok(Self {
            full_path,
            url: repository.url.clone(),
        })
    }

    fn new_on_branch(
        progress_bar: &mut console::Progress,
        repository: &BareRepository,
        path: &str,
        branch: &str,
    ) -> anyhow::Result<Self> {
        let mut options = console::ExecuteOptions::default();

        if !std::path::Path::new(&path).is_absolute() {
            return Err(format_error!(
                "Path to worktree must be an absolute path: {}",
                path
            ));
        }

        std::fs::create_dir_all(path).context(format_context!("failed to create dir {path}"))?;

        options.working_directory = Some(repository.full_path.clone());
        options.arguments = vec!["worktree".into(), "prune".into()];

        execute_git_command(progress_bar, &repository.url, options.clone())
            .context(format_context!("while pruning worktree"))?;

        let full_path: Arc<str> = format!("{}/{}", path, repository.spaces_key).into();
        if !std::path::Path::new(full_path.as_ref()).exists() {
            // Create worktree on the existing branch
            // In a bare repository, branches are stored as refs/heads/branch
            options.arguments = vec![
                "worktree".into(),
                "add".into(),
                full_path.clone(),
                branch.into(),
            ];

            execute_git_command(progress_bar, &repository.url, options)
                .context(format_context!("while adding worktree on branch {branch}"))?;
        }

        Ok(Self {
            full_path,
            url: repository.url.clone(),
        })
    }

    pub fn to_repository(&self) -> Repository {
        Repository::new(self.url.clone(), self.full_path.clone())
    }

    pub fn get_spaces_star(&self) -> anyhow::Result<Option<Arc<str>>> {
        //check for spaces.star in full_path and return Some string if the file exists
        let star_file = format!("{}/spaces.star", self.full_path);
        if std::path::Path::new(&star_file).exists() {
            Ok(Some(star_file.into()))
        } else {
            Ok(None)
        }
    }

    pub fn checkout(
        &self,
        progress_bar: &mut console::Progress,
        revision: &str,
    ) -> anyhow::Result<()> {
        let repo = self.to_repository();
        let arguments = vec!["fetch".into(), "origin".into(), revision.into()];
        repo.execute(progress_bar, arguments)
            .context(format_context!("while fetching existing bare repository"))?;
        let arguments = vec!["checkout".into(), "--detach".into(), revision.into()];
        repo.execute(progress_bar, arguments)
            .context(format_context!("checkout {revision:?}"))?;

        Ok(())
    }

    pub fn checkout_detached_head(
        &self,
        progress_bar: &mut console::Progress,
    ) -> anyhow::Result<()> {
        let repo = self.to_repository();
        let arguments = vec!["checkout".into(), "--detach".into(), "HEAD".into()];
        repo.execute(progress_bar, arguments)
            .context(format_context!("detech head"))?;

        Ok(())
    }

    pub fn switch_new_branch(
        &self,
        progress_bar: &mut console::Progress,
        dev_branch: &str,
        revision: &str,
    ) -> anyhow::Result<()> {
        self.checkout(progress_bar, revision)
            .context(format_context!("switch new branch {:?}", revision))?;

        let repo = self.to_repository();
        let arguments = vec!["switch".into(), "-c".into(), dev_branch.into()];

        repo.execute(progress_bar, arguments)
            .context(format_context!("switch new branch"))?;

        Ok(())
    }

    pub fn switch_to_branch(
        &self,
        progress_bar: &mut console::Progress,
        branch: &str,
    ) -> anyhow::Result<()> {
        let repo = self.to_repository();

        // Fetch all refs from origin
        let arguments = vec!["fetch".into(), "origin".into()];
        repo.execute(progress_bar, arguments)
            .context(format_context!("while fetching from origin"))?;

        // Checkout the branch with --track to set up tracking
        let arguments = vec![
            "checkout".into(),
            "--track".into(),
            "-B".into(),
            branch.into(),
            format!("origin/{branch}").into(),
        ];
        repo.execute(progress_bar, arguments)
            .context(format_context!("while switching to branch {branch}"))?;

        Ok(())
    }
}

pub struct Repository {
    pub full_path: Arc<str>,
    pub url: Arc<str>,
}

impl Repository {
    pub fn new(url: Arc<str>, full_path: Arc<str>) -> Self {
        Self { url, full_path }
    }

    pub fn new_clone(
        progress: &mut console::Progress,
        url: Arc<str>,
        working_directory: Arc<str>,
        clone_name: Arc<str>,
        arguments: Vec<Arc<str>>,
    ) -> anyhow::Result<Self> {
        url_logger(progress.console.clone(), url.as_ref())
            .message(format!("git {}", arguments.join(" ")).as_str());

        let clone_options = console::ExecuteOptions {
            arguments,
            working_directory: Some(working_directory.clone()),
            ..Default::default()
        };

        progress
            .execute_process("git", clone_options)
            .context(format_context!("Failed to clone repository {}", clone_name))?;

        let full_path: Arc<str> = format!("{working_directory}/{clone_name}").into();

        Ok(Self::new(url, full_path))
    }

    pub fn resolve_revision(
        &self,
        progress: &mut console::Progress,
        revision: &str,
    ) -> anyhow::Result<ResolveRevision> {
        let mut result = ResolveRevision {
            commit: revision.into(),
            latest_semver_tag: None,
        };
        let parts = revision.split(':').collect::<Vec<&str>>();
        if parts.len() == 2 {
            let branch = parts[0];
            let semver = parts[1];
            let logs =
                get_branch_log(progress, &self.url, self.full_path.as_ref(), branch).context(
                    format_context!("Failed to get branch log for {}", self.full_path),
                )?;

            let required = semver::VersionReq::parse(semver)
                .context(format_context!("Failed to parse semver {}", semver,))?;

            // logs has tags in reverse chronological order
            // uses the newest commit that does not violate the semver requirement
            let mut commit = None;
            let mut is_semver_satisfied = false;
            for log in logs {
                let current_commit = log.commit.clone();
                if let Some(tag) = log.tag.as_ref() {
                    url_logger(progress.console.clone(), self.url.as_ref())
                        .debug(format!("Found tag:{tag}").as_str());
                    let stripped_tag = tag.trim_matches('v');
                    if let Ok(version) = semver::Version::parse(stripped_tag) {
                        if required.matches(&version) {
                            url_logger(progress.console.clone(), self.url.as_ref()).debug(
                                format!(
                                    "Found tag {stripped_tag} for branch {branch} that satisfies semver requirement"
                                )
                                .as_str(),
                            );
                            is_semver_satisfied = true;
                            result.latest_semver_tag = Some(tag.clone());
                        } else if is_semver_satisfied {
                            url_logger(progress.console.clone(), self.url.as_ref()).debug(
                            format!("Using commit {commit:?} for branch {branch} as it is the newest commit that satisfies semver requirement").as_str());
                            break;
                        }
                    } else {
                        commit = Some(current_commit);
                    }
                } else {
                    commit = Some(current_commit);
                }
            }

            if let Some(commit) = commit {
                result.commit = commit;
            }
        } else if parts.len() != 1 {
            return Err(format_error!(
                "Invalid revision format. Use `<branch>:<semver requirement>`"
            ));
        }
        url_logger(progress.console.clone(), self.url.as_ref()).message(
            format!(
                "Resolved revision {} to latest tag:{:?}, commit:{}",
                revision, result.latest_semver_tag, result.commit
            )
            .as_str(),
        );
        Ok(result)
    }

    pub fn execute(
        &self,
        progress: &mut console::Progress,
        args: Vec<Arc<str>>,
    ) -> anyhow::Result<()> {
        let options = console::ExecuteOptions {
            working_directory: Some(self.full_path.clone()),
            arguments: args,
            ..Default::default()
        };

        url_logger(progress.console.clone(), self.url.as_ref())
            .debug(format!("git {}", options.arguments.join(" ")).as_str());

        execute_git_command(progress, &self.url, options)
            .context(format_context!("while executing git command"))?;
        Ok(())
    }

    /// Enables the LFS filter in this repository, like
    /// `git lfs install --local`, when `git-lfs` is on `PATH` and no LFS
    /// filter config applies to the repository yet. Use this for repositories
    /// that were not cloned with [`get_lfs_clone_arguments`] (e.g. existing
    /// clones or bare repositories that worktrees are added to), and after
    /// cloning with it.
    ///
    /// Existing LFS filter config from any scope (e.g. a global
    /// `git lfs install`) is evaluated in the context of this repository (so
    /// `includeIf` conditions apply) and is never modified.
    ///
    /// Returns [`IsLfsFilterNewlyEnabled::Yes`] if the config was written.
    /// Callers with a working tree should then call
    /// [`Self::materialize_lfs_files`] once the desired revision is checked
    /// out.
    pub fn ensure_lfs_filter_config(
        &self,
        progress: &mut console::Progress,
    ) -> anyhow::Result<IsLfsFilterNewlyEnabled> {
        if !is_git_lfs_on_path() {
            return Ok(IsLfsFilterNewlyEnabled::No);
        }
        self.enable_lfs_filter_if_not_configured(progress)
    }

    fn enable_lfs_filter_if_not_configured(
        &self,
        progress: &mut console::Progress,
    ) -> anyhow::Result<IsLfsFilterNewlyEnabled> {
        if is_lfs_filter_configured(progress, &self.url, &self.full_path) {
            return Ok(IsLfsFilterNewlyEnabled::No);
        }

        for (key, value) in GIT_LFS_FILTER_CONFIG {
            self.execute(
                progress,
                vec![
                    "config".into(),
                    "--local".into(),
                    (*key).into(),
                    (*value).into(),
                ],
            )
            .context(format_context!("while setting {key} in {}", self.full_path))?;
        }

        Ok(IsLfsFilterNewlyEnabled::Yes)
    }

    /// Fetches and checks out the LFS files of the current checkout that are
    /// still pointers, e.g. after [`Self::ensure_lfs_filter_config`] returns
    /// [`IsLfsFilterNewlyEnabled::Yes`]. Call this after the desired revision
    /// is checked out. Requires a working tree.
    ///
    /// `git lfs pull` leaves files with local changes untouched and honors
    /// `lfs.fetchinclude`/`lfs.fetchexclude`. It ignores `GIT_LFS_SKIP_SMUDGE`,
    /// so that is checked here to respect intentionally skipped downloads.
    pub fn materialize_lfs_files(&self, progress: &mut console::Progress) -> anyhow::Result<()> {
        let logger = url_logger(progress.console.clone(), self.url.as_ref());

        if std::env::var("GIT_LFS_SKIP_SMUDGE").is_ok_and(|value| is_lfs_skip_smudge_value(&value))
        {
            logger.message(
                format!(
                    "GIT_LFS_SKIP_SMUDGE is set - not downloading LFS files in {}",
                    self.full_path
                )
                .as_str(),
            );
            return Ok(());
        }

        // `git lfs pull` fails without a commit, which has no LFS files anyway.
        if self.get_commit_hash(progress).is_err() {
            return Ok(());
        }

        logger.message(format!("Downloading LFS files in {}", self.full_path).as_str());
        self.execute(progress, vec!["lfs".into(), "pull".into()])
            .context(format_context!(
                "while downloading LFS files in {}. Run `git lfs pull` there to retry",
                self.full_path
            ))?;

        // Without a sparse index, `git lfs pull` also writes LFS files outside
        // the sparse checkout. Reapplying the patterns removes them again.
        if self.is_sparse_checkout(progress) {
            self.execute(progress, vec!["sparse-checkout".into(), "reapply".into()])
                .context(format_context!(
                    "while reapplying sparse checkout in {}",
                    self.full_path
                ))?;
        }

        Ok(())
    }

    fn is_sparse_checkout(&self, progress: &mut console::Progress) -> bool {
        let options = console::ExecuteOptions {
            working_directory: Some(self.full_path.clone()),
            arguments: vec![
                "config".into(),
                "--bool".into(),
                "core.sparseCheckout".into(),
            ],
            is_return_stdout: true,
            ..Default::default()
        };
        // `git config` exits with 1 when the key is not set.
        execute_git_command(progress, &self.url, options)
            .ok()
            .flatten()
            .is_some_and(|stdout| stdout.trim() == "true")
    }

    pub fn setup_sparse_checkout(
        &self,
        progress_bar: &mut console::Progress,
        sparse_checkout: &SparseCheckout,
    ) -> anyhow::Result<()> {
        let mode_arg = match sparse_checkout.mode {
            SparseCheckoutMode::Cone => "--cone",
            SparseCheckoutMode::NoCone => "--no-cone",
        };

        self.execute(
            progress_bar,
            vec!["sparse-checkout".into(), "init".into(), mode_arg.into()],
        )
        .context(format_context!(
            "Failed to init sparse checkout in {}",
            self.full_path
        ))?;

        let mut arguments = vec!["sparse-checkout".into(), "set".into()];

        arguments.extend(sparse_checkout.list.iter().cloned());

        self.execute(progress_bar, arguments)
            .context(format_context!(
                "Failed to set sparse checkout in {}",
                self.full_path
            ))?;

        Ok(())
    }

    pub fn is_remote_branch_tracked(&self, progress_bar: &mut console::Progress) -> bool {
        self.execute(
            progress_bar,
            vec![
                "rev-parse".into(),
                "--abbrev-ref".into(),
                "--symbolic-full-name".into(),
                "@{u}".into(),
            ],
        )
        .is_ok()
    }

    pub fn pull(
        &self,
        progress_bar: &mut console::Progress,
        is_recurse_submodules: IsRecurseSubmodules,
    ) -> anyhow::Result<()> {
        let recurse_submodules = match is_recurse_submodules {
            IsRecurseSubmodules::No => "--recurse-submodules=no",
            IsRecurseSubmodules::Yes => "--recurse-submodules=yes",
        };

        self.execute(progress_bar, vec!["pull".into(), recurse_submodules.into()])
            .context(format_context!("while pulling from {}", self.full_path))?;
        Ok(())
    }

    pub fn reset_hard_origin_branch(
        &self,
        progress_bar: &mut console::Progress,
        branch: &str,
    ) -> anyhow::Result<()> {
        self.execute(
            progress_bar,
            vec![
                "reset".into(),
                "--hard".into(),
                format!("origin/{branch}").into(),
            ],
        )
        .context(format_context!(
            "while resetting to origin from {}",
            self.full_path
        ))?;
        Ok(())
    }

    pub fn fetch(&self, progress_bar: &mut console::Progress) -> anyhow::Result<()> {
        self.fetch_with_tags(progress_bar, false, IgnoreSubmodules::Yes)
    }

    pub fn fetch_with_tags(
        &self,
        progress_bar: &mut console::Progress,
        force_tags: bool,
        ignore_submodules: IgnoreSubmodules,
    ) -> anyhow::Result<()> {
        let mut args = vec!["fetch".into()];
        if force_tags {
            args.push("--tags".into());
            args.push("--force".into());
        }
        if ignore_submodules == IgnoreSubmodules::Yes {
            args.push("--recurse-submodules=no".into());
        }
        self.execute(progress_bar, args)
            .context(format_context!("while fetching from {}", self.full_path))?;
        Ok(())
    }

    pub fn is_branch(&self, progress_bar: &mut console::Progress, ref_name: &str) -> bool {
        is_branch(progress_bar, &self.url, &self.full_path, ref_name)
    }

    pub fn is_branch_ref(&self, progress_bar: &mut console::Progress, ref_name: &str) -> bool {
        is_branch_ref(progress_bar, &self.url, &self.full_path, ref_name)
    }

    pub fn resolve_branch_search_ref(
        &self,
        progress_bar: &mut console::Progress,
        ref_name: &str,
    ) -> Arc<str> {
        resolve_branch_search_ref(progress_bar, &self.url, &self.full_path, ref_name)
    }

    pub fn is_shallow_repository(
        &self,
        progress_bar: &mut console::Progress,
    ) -> anyhow::Result<bool> {
        is_shallow_repository(progress_bar, &self.url, &self.full_path)
    }

    pub fn is_current_branch(&self, progress_bar: &mut console::Progress, ref_name: &str) -> bool {
        is_current_branch(progress_bar, &self.url, &self.full_path, ref_name)
    }

    pub fn is_currently_on_a_branch(&self, progress_bar: &mut console::Progress) -> bool {
        is_currently_on_a_branch(progress_bar, &self.url, &self.full_path)
    }

    pub fn is_dirty(
        &self,
        progress_bar: &mut console::Progress,
        ignore_submodules: IgnoreSubmodules,
    ) -> bool {
        is_dirty(progress_bar, &self.url, &self.full_path, ignore_submodules)
    }

    pub fn has_local_commits_not_on_remotes(
        &self,
        progress_bar: &mut console::Progress,
    ) -> anyhow::Result<bool> {
        has_local_commits_not_on_remotes(progress_bar, &self.url, &self.full_path)
    }

    pub fn get_commit_tag(&self, progress_bar: &mut console::Progress) -> Option<Arc<str>> {
        get_commit_tag(progress_bar, &self.url, &self.full_path)
    }

    pub fn get_commit_hash(
        &self,
        progress_bar: &mut console::Progress,
    ) -> anyhow::Result<Option<Arc<str>>> {
        get_commit_hash(progress_bar, &self.url, &self.full_path)
    }

    pub fn base_ref_exists(
        &self,
        progress_bar: &mut console::Progress,
        base_ref: &str,
    ) -> anyhow::Result<bool> {
        base_ref_exists(progress_bar, &self.url, &self.full_path, base_ref)
    }

    pub fn resolve_ref_to_commit(
        &self,
        progress_bar: &mut console::Progress,
        ref_name: &str,
    ) -> anyhow::Result<Option<Arc<str>>> {
        resolve_ref_to_commit(progress_bar, &self.url, &self.full_path, ref_name)
    }

    pub fn local_branch_exists(
        &self,
        progress_bar: &mut console::Progress,
        branch_name: &str,
    ) -> anyhow::Result<bool> {
        local_branch_exists(progress_bar, &self.url, &self.full_path, branch_name)
    }

    pub fn is_head_branch(&self, progress_bar: &mut console::Progress) -> bool {
        is_head_branch(progress_bar, &self.url, &self.full_path)
    }

    pub fn get_current_branch(
        &self,
        progress_bar: &mut console::Progress,
    ) -> anyhow::Result<Option<Arc<str>>> {
        get_current_branch(progress_bar, &self.url, &self.full_path)
    }

    pub fn fetch_with_prune(
        &self,
        progress_bar: &mut console::Progress,
        ignore_submodules: IgnoreSubmodules,
    ) -> anyhow::Result<()> {
        fetch_with_prune(progress_bar, &self.url, &self.full_path, ignore_submodules)
    }

    pub fn can_rebase_without_conflicts(
        &self,
        progress_bar: &mut console::Progress,
        upstream_branch: &str,
    ) -> anyhow::Result<bool> {
        can_rebase_without_conflicts(progress_bar, &self.url, &self.full_path, upstream_branch)
    }

    pub fn can_merge_without_conflicts(
        &self,
        progress_bar: &mut console::Progress,
        upstream_branch: &str,
    ) -> anyhow::Result<bool> {
        can_merge_without_conflicts(progress_bar, &self.url, &self.full_path, upstream_branch)
    }

    pub fn rebase_onto(
        &self,
        progress_bar: &mut console::Progress,
        upstream_branch: &str,
    ) -> anyhow::Result<()> {
        rebase_onto(progress_bar, &self.url, &self.full_path, upstream_branch)
    }

    pub fn merge_from(
        &self,
        progress_bar: &mut console::Progress,
        upstream_branch: &str,
    ) -> anyhow::Result<()> {
        merge_from(progress_bar, &self.url, &self.full_path, upstream_branch)
    }

    pub fn stash(&self, progress_bar: &mut console::Progress) -> anyhow::Result<()> {
        stash(progress_bar, &self.url, &self.full_path)
    }

    pub fn stash_pop(&self, progress_bar: &mut console::Progress) -> anyhow::Result<()> {
        stash_pop(progress_bar, &self.url, &self.full_path)
    }

    pub fn set_remote_url(
        &self,
        progress_bar: &mut console::Progress,
        remote: &str,
        url: &str,
    ) -> anyhow::Result<()> {
        self.execute(
            progress_bar,
            vec!["remote".into(), "set-url".into(), remote.into(), url.into()],
        )
        .context(format_context!(
            "while setting remote {remote} URL to {url} in {}",
            self.full_path
        ))?;
        Ok(())
    }

    pub fn checkout(
        &self,
        progress_bar: &mut console::Progress,
        checkout: &Checkout,
    ) -> anyhow::Result<ResolveRevision> {
        let mut checkout_args = Vec::new();
        let revision = match checkout {
            Checkout::NewBranch(branch_name) => {
                checkout_args.push("switch".into());
                checkout_args.push("-c".into());
                checkout_args.push(branch_name.clone());
                // TODO: switch to a new branch
                ResolveRevision {
                    commit: branch_name.clone(),
                    latest_semver_tag: None,
                }
            }
            Checkout::Revision(revision) => {
                // if revision of the format "branch:semver" then get the tags on the branch
                let revision = self
                    .resolve_revision(progress_bar, revision)
                    .context(format_context!("failed to resolve revision"))?;

                checkout_args.push("checkout".into());
                checkout_args.push(revision.commit.clone());
                revision
            }
        };

        self.execute(progress_bar, checkout_args)
            .context(format_context!("while checking out {}", self.full_path))?;

        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_executable(path: &std::path::Path) {
        std::fs::write(path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn git_lfs_is_found_in_path_list() {
        let temp_dir = tempfile::tempdir().unwrap();
        let with_git_lfs = temp_dir.path().join("with");
        let without_git_lfs = temp_dir.path().join("without");
        std::fs::create_dir_all(&with_git_lfs).unwrap();
        std::fs::create_dir_all(without_git_lfs.join(get_git_lfs_executable_name())).unwrap();
        write_executable(&with_git_lfs.join(get_git_lfs_executable_name()));

        let path_list = |entries: &[&std::path::Path]| std::env::join_paths(entries).unwrap();

        assert!(is_git_lfs_in_path_list(&path_list(&[
            &without_git_lfs,
            &with_git_lfs
        ])));
        // A directory named `git-lfs` is not the executable.
        assert!(!is_git_lfs_in_path_list(&path_list(&[&without_git_lfs])));
        assert!(!is_git_lfs_in_path_list(std::ffi::OsStr::new("")));
    }

    #[test]
    fn lfs_skip_smudge_value_matches_git_lfs_parsing() {
        for value in ["1", "true", "TRUE", "on", "yes", "t"] {
            assert!(is_lfs_skip_smudge_value(value), "{value}");
        }
        for value in ["", "0", "false", "off", "no", "f", "other"] {
            assert!(!is_lfs_skip_smudge_value(value), "{value}");
        }
    }

    fn get_lfs_filter_config(directory: &std::path::Path) -> String {
        let output = std::process::Command::new("git")
            .current_dir(directory)
            .args(["config", "--get-regexp", GIT_LFS_FILTER_CONFIG_REGEX])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn lfs_filter_is_enabled_only_without_existing_config() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);

        // Config the user already has (here local, e.g. from
        // `git lfs install --local --skip-smudge`) is left untouched.
        let user_configured = temp_dir.path().join("user_configured");
        run_git(
            temp_dir.path(),
            &["init", "--quiet", user_configured.to_str().unwrap()],
        );
        run_git(
            &user_configured,
            &[
                "config",
                "--local",
                "filter.lfs.smudge",
                "git-lfs smudge --skip -- %f",
            ],
        );
        let repository = Repository::new("test".into(), user_configured.to_str().unwrap().into());
        assert_eq!(
            repository
                .enable_lfs_filter_if_not_configured(&mut progress)
                .unwrap(),
            IsLfsFilterNewlyEnabled::No
        );
        assert_eq!(
            run_git(
                &user_configured,
                &[
                    "config",
                    "--local",
                    "--get-regexp",
                    GIT_LFS_FILTER_CONFIG_REGEX
                ]
            ),
            "filter.lfs.smudge git-lfs smudge --skip -- %f"
        );

        let unconfigured = temp_dir.path().join("unconfigured");
        run_git(
            temp_dir.path(),
            &["init", "--quiet", unconfigured.to_str().unwrap()],
        );
        // The machine running the test may have a global `git lfs install`.
        let is_globally_configured = !get_lfs_filter_config(&unconfigured).is_empty();
        let repository = Repository::new("test".into(), unconfigured.to_str().unwrap().into());
        let result = repository
            .enable_lfs_filter_if_not_configured(&mut progress)
            .unwrap();

        if is_globally_configured {
            assert_eq!(result, IsLfsFilterNewlyEnabled::No);
            return;
        }

        assert_eq!(result, IsLfsFilterNewlyEnabled::Yes);
        let expected: Vec<String> = GIT_LFS_FILTER_CONFIG
            .iter()
            .map(|(key, value)| format!("{key} {value}"))
            .collect();
        assert_eq!(
            run_git(
                &unconfigured,
                &[
                    "config",
                    "--local",
                    "--get-regexp",
                    GIT_LFS_FILTER_CONFIG_REGEX
                ]
            ),
            expected.join("\n")
        );

        // Once configured, the filter is not reported as newly enabled again.
        assert_eq!(
            repository
                .enable_lfs_filter_if_not_configured(&mut progress)
                .unwrap(),
            IsLfsFilterNewlyEnabled::No
        );
    }

    fn run_git(directory: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(directory)
            .args([
                "-c",
                "user.name=Spaces Test",
                "-c",
                "user.email=spaces@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(directory: &std::path::Path, message: &str) -> String {
        run_git(directory, &["commit", "--allow-empty", "-m", message]);
        run_git(directory, &["rev-parse", "HEAD"])
    }

    fn commit_at_timestamp(directory: &std::path::Path, message: &str, timestamp: i64) -> String {
        let date = format!("@{timestamp} +0000");
        let output = std::process::Command::new("git")
            .current_dir(directory)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .args([
                "-c",
                "user.name=Spaces Test",
                "-c",
                "user.email=spaces@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        run_git(directory, &["rev-parse", "HEAD"])
    }

    #[test]
    fn commit_timestamp_and_lookup_at_timestamp() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo_dir = temp_dir.path();
        run_git(repo_dir, &["init", "--quiet"]);

        let c1 = commit_at_timestamp(repo_dir, "first", 1_700_000_000);
        let c2 = commit_at_timestamp(repo_dir, "second", 1_700_001_000);
        run_git(repo_dir, &["tag", "-a", "v1.0.0", "-m", "release v1.0.0"]);
        let _c3 = commit_at_timestamp(repo_dir, "third", 1_700_002_000);

        let console = console::Console::new_null();
        let mut progress = console::Progress::new(console, "test", None, None);
        let dir_str = repo_dir.to_str().unwrap();

        assert_eq!(
            get_commit_timestamp(&mut progress, "test", dir_str, &c1).unwrap(),
            1_700_000_000
        );
        assert_eq!(
            get_commit_timestamp(&mut progress, "test", dir_str, "v1.0.0").unwrap(),
            1_700_001_000
        );
        assert_eq!(
            get_commit_at_timestamp(&mut progress, "test", dir_str, "HEAD", 1_700_001_500)
                .unwrap()
                .as_deref(),
            Some(c2.as_str())
        );
        assert_eq!(
            get_commit_at_timestamp(&mut progress, "test", dir_str, "HEAD", 1_700_000_000)
                .unwrap()
                .as_deref(),
            Some(c1.as_str())
        );
        assert_eq!(
            get_commit_at_timestamp(&mut progress, "test", dir_str, "HEAD", 1_699_999_999).unwrap(),
            None
        );
    }

    #[test]
    fn is_branch_ref_recognizes_branches_and_rejects_tags_and_shas() {
        let temp_dir = tempfile::tempdir().unwrap();
        let remote_dir = temp_dir.path().join("remote");
        let clone_dir = temp_dir.path().join("clone");
        std::fs::create_dir_all(&remote_dir).unwrap();
        run_git(&remote_dir, &["init", "--quiet", "-b", "main"]);
        let c1 = commit(&remote_dir, "first");
        run_git(
            &remote_dir,
            &["tag", "-a", "v1.0.0", "-m", "release v1.0.0"],
        );

        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--quiet",
                remote_dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        );

        let console = console::Console::new_null();
        let mut progress = console::Progress::new(console, "test", None, None);
        let dir_str = clone_dir.to_str().unwrap();

        // While HEAD is on branch `main`, is_branch_ref is true.
        assert!(is_branch_ref(&mut progress, "test", dir_str, "main"));

        // Detach HEAD to the commit SHA to verify ref_name-based checks.
        run_git(&clone_dir, &["checkout", "--quiet", "--detach", &c1]);
        assert!(is_branch_ref(&mut progress, "test", dir_str, "main"));
        assert!(is_branch_ref(
            &mut progress,
            "test",
            dir_str,
            "refs/heads/main"
        ));
        assert!(is_branch_ref(
            &mut progress,
            "test",
            dir_str,
            "refs/remotes/origin/main"
        ));
        assert!(is_branch_ref(&mut progress, "test", dir_str, "origin/main"));

        // Tags and raw commit SHAs must not be classified as branches.
        assert!(!is_branch_ref(&mut progress, "test", dir_str, "v1.0.0"));
        assert!(!is_branch_ref(
            &mut progress,
            "test",
            dir_str,
            "refs/tags/v1.0.0"
        ));
        assert!(!is_branch_ref(&mut progress, "test", dir_str, &c1));
        assert!(!is_branch_ref(&mut progress, "test", dir_str, "HEAD"));
    }

    #[test]
    fn resolve_branch_search_ref_prefers_remote_refs_and_falls_back_to_head() {
        let temp_dir = tempfile::tempdir().unwrap();
        let origin_dir = temp_dir.path().join("origin");
        let upstream_dir = temp_dir.path().join("upstream");
        let clone_dir = temp_dir.path().join("clone");
        let local_only_dir = temp_dir.path().join("local_only");
        std::fs::create_dir_all(&origin_dir).unwrap();
        std::fs::create_dir_all(&upstream_dir).unwrap();
        std::fs::create_dir_all(&local_only_dir).unwrap();

        run_git(&origin_dir, &["init", "--quiet", "-b", "main"]);
        commit(&origin_dir, "origin first");
        run_git(&origin_dir, &["checkout", "--quiet", "-b", "feature"]);
        commit(&origin_dir, "origin feature");
        run_git(&origin_dir, &["checkout", "--quiet", "main"]);

        run_git(&upstream_dir, &["init", "--quiet", "-b", "custom"]);
        commit(&upstream_dir, "upstream custom");

        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--quiet",
                origin_dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        );
        run_git(
            &clone_dir,
            &["remote", "add", "upstream", upstream_dir.to_str().unwrap()],
        );
        run_git(&clone_dir, &["fetch", "--quiet", "upstream"]);
        run_git(
            &clone_dir,
            &[
                "checkout",
                "--quiet",
                "-b",
                "custom",
                "--track",
                "upstream/custom",
            ],
        );
        // Local branch without upstream config matching refs/remotes/origin/feature.
        run_git(&clone_dir, &["branch", "feature", "origin/feature"]);
        run_git(&clone_dir, &["branch", "--unset-upstream", "main"]);
        run_git(&clone_dir, &["checkout", "--quiet", "main"]);

        run_git(&local_only_dir, &["init", "--quiet", "-b", "main"]);
        commit(&local_only_dir, "local only");

        let console = console::Console::new_null();
        let mut progress = console::Progress::new(console, "test", None, None);
        let clone_str = clone_dir.to_str().unwrap();
        let local_only_str = local_only_dir.to_str().unwrap();

        // Explicit remote-tracking refs (qualified and shorthand).
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "refs/remotes/origin/main")
                .as_ref(),
            "refs/remotes/origin/main"
        );
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "origin/main").as_ref(),
            "refs/remotes/origin/main"
        );
        assert_eq!(
            resolve_branch_search_ref(
                &mut progress,
                "test",
                clone_str,
                "refs/remotes/origin/does-not-exist"
            )
            .as_ref(),
            "HEAD"
        );

        // Local branch with configured upstream on a non-origin remote.
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "custom").as_ref(),
            "refs/remotes/upstream/custom"
        );
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "refs/heads/custom")
                .as_ref(),
            "refs/remotes/upstream/custom"
        );

        // Local branch without configured upstream falls back to refs/remotes/origin/<branch>.
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "main").as_ref(),
            "refs/remotes/origin/main"
        );
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", clone_str, "refs/heads/feature")
                .as_ref(),
            "refs/remotes/origin/feature"
        );

        // Local-only branch with no remote-tracking ref falls back to HEAD.
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", local_only_str, "main").as_ref(),
            "HEAD"
        );
        assert_eq!(
            resolve_branch_search_ref(&mut progress, "test", local_only_str, "refs/heads/main")
                .as_ref(),
            "HEAD"
        );
    }

    #[test]
    fn fetch_bare_repo_force_fetches_all_tags() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("cache.git");

        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "--initial-branch=main"]);
        let initial = commit(&source, "initial");
        run_git(&source, &["tag", "release"]);
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        let updated = commit(&source, "update");
        run_git(&source, &["tag", "--force", "release"]);

        // This tag is not reachable from any branch, so auto-follow is insufficient.
        run_git(&source, &["checkout", "--detach", &initial]);
        let tag_only = commit(&source, "tag only");
        run_git(&source, &["tag", "tag-only"]);
        run_git(&source, &["checkout", "main"]);

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        fetch_bare_repo(&mut progress, bare.to_str().unwrap()).unwrap();

        assert_eq!(run_git(&bare, &["rev-parse", "refs/tags/release"]), updated);
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/tags/tag-only"]),
            tag_only
        );
    }

    #[test]
    fn fetch_bare_repo_fetches_all_branches_without_touching_worktree_branches() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("cache.git");
        let worktree = temp_dir.path().join("worktree");

        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "--initial-branch=main"]);
        let main_initial = commit(&source, "main initial");
        run_git(&source, &["branch", "feature"]);

        // Mirrors ensure_bare_repository: no remote.origin.fetch configured.
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        run_git(
            &bare,
            &["worktree", "add", worktree.to_str().unwrap(), "main"],
        );

        let main_updated = commit(&source, "main update");
        run_git(&source, &["checkout", "feature"]);
        let feature_updated = commit(&source, "feature update");

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        fetch_bare_repo(&mut progress, bare.to_str().unwrap()).unwrap();

        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/remotes/origin/main"]),
            main_updated
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/remotes/origin/feature"]),
            feature_updated
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"]),
            main_initial,
            "branch checked out by a worktree must not be overwritten"
        );

        run_git(&source, &["branch", "-D", "main"]);
        fetch_bare_repo(&mut progress, bare.to_str().unwrap()).unwrap();
        assert!(
            run_git(
                &bare,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/remotes/origin/main"
                ]
            )
            .is_empty(),
            "remote-tracking refs for deleted branches should be pruned"
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"]),
            main_initial,
            "pruning must not delete local branches"
        );
    }
}
