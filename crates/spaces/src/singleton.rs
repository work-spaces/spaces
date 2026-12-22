use crate::task;
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use std::collections::HashMap;
use std::sync::Arc;
use utils::git::NoDissociate;
use utils::inspect;
use utils::lock;
use utils::query;

#[derive(Clone, Debug, PartialEq, Copy)]
pub enum ErrorReport {
    None,
    One,
    Full,
}

#[derive(Clone, Debug, Default)]
pub struct SyncOptions {
    pub stash: bool,
    pub force: bool,
    pub merge_repos: Vec<Arc<str>>,
    pub no_rebase_repos: Vec<Arc<str>>,
    pub no_rebase: bool,
    pub no_update_branches: bool,
    pub dev_branch_bases: Vec<Arc<str>>,
    pub no_dev_branch_bases: Vec<Arc<str>>,
    pub dev_branch_repos: Vec<Arc<str>>,
    pub new_branch_repos: Vec<Arc<str>>,
    pub dry_run: bool,
    pub skip_evaluation: bool,
    pub no_locks: Vec<Arc<str>>,
}

#[derive(Debug)]
struct State {
    is_sync: bool,
    sync: SyncOptions,
    is_ci: bool,
    is_checkout: bool,
    no_dissociate: NoDissociate,
    is_logging_disabled: bool,
    is_rescan: bool,
    is_lsp: bool,
    is_use_locks: bool,
    is_locked_by_rev_timestamp: bool,
    rev_timestamp_lock: Option<i64>,
    is_skip_deps: bool,
    is_create_digest_reports: bool,
    error_report: ErrorReport,
    error_chain: Vec<String>,
    args_env: HashMap<Arc<str>, Arc<str>>,
    args_store: HashMap<Arc<str>, serde_json::Value>,
    args_store_removals: Vec<Arc<str>>,
    args_locks: HashMap<Arc<str>, Arc<str>>,
    new_branches: Vec<Arc<str>>,
    removed_branches: Vec<Arc<str>>,
    inspect: inspect::Options,
    execution_phase: task::Phase,
    query_command: Option<query::QueryCommand>,
    query_context: Option<query::QueryContext>,
}

static STATE: state::InitCell<lock::StateLock<State>> = state::InitCell::new();

pub fn get_spaces_version() -> anyhow::Result<semver::Version> {
    let current_version = env!("CARGO_PKG_VERSION");
    let version = current_version
        .parse::<semver::Version>()
        .context(format_context!("Internal error: bad version for spaces"))?;
    Ok(version)
}

fn get_state() -> &'static lock::StateLock<State> {
    if let Some(state) = STATE.try_get() {
        return state;
    }

    STATE.set(lock::StateLock::new(State {
        is_ci: false,
        is_checkout: false,
        no_dissociate: NoDissociate::No,
        is_logging_disabled: false,
        is_sync: false,
        sync: SyncOptions::default(),
        is_rescan: false,
        is_lsp: false,
        is_skip_deps: false,
        is_use_locks: false,
        is_locked_by_rev_timestamp: false,
        rev_timestamp_lock: None,
        is_create_digest_reports: false,
        error_report: ErrorReport::One,
        error_chain: Vec::new(),
        new_branches: Vec::new(),
        removed_branches: Vec::new(),
        inspect: inspect::Options::default(),
        query_command: None,
        query_context: None,
        args_env: HashMap::new(),
        args_store: HashMap::new(),
        args_store_removals: Vec::new(),
        args_locks: HashMap::new(),
        execution_phase: task::Phase::Complete,
    }));

    STATE.get()
}

pub fn process_anyhow_error(error: anyhow::Error) {
    let mut state = get_state().write();
    for cause in error.chain().rev() {
        state.error_chain.push(cause.to_string());
    }
}

pub fn get_error_chain() -> Vec<String> {
    get_state().read().error_chain.clone()
}

pub fn process_error(error: String) {
    let mut state = get_state().write();
    state.error_chain.push(error);
}

pub fn get_report_error_mode() -> ErrorReport {
    get_state().read().error_report
}

pub fn set_is_error_already_reported() {
    let mut state = get_state().write();
    state.error_report = ErrorReport::None;
}

pub fn set_is_show_latest_error() {
    let mut state = get_state().write();
    state.error_report = ErrorReport::One;
}

pub fn enable_lsp_mode() {
    let mut state = get_state().write();
    state.is_lsp = true;
}

pub fn is_lsp_mode() -> bool {
    let state = get_state().read();
    state.is_lsp
}

pub fn enable_skip_deps_mode() {
    let mut state = get_state().write();
    state.is_skip_deps = true;
}

pub fn is_skip_deps_mode() -> bool {
    let state = get_state().read();
    state.is_skip_deps
}

pub fn set_is_create_digest_reports(is_create_digest_reports: bool) {
    let mut state = get_state().write();
    state.is_create_digest_reports = is_create_digest_reports;
}

pub fn get_is_create_digest_reports() -> bool {
    let state = get_state().read();
    state.is_create_digest_reports
}

pub fn set_execution_phase(phase: task::Phase) {
    let mut state = get_state().write();
    state.execution_phase = phase;
}

pub fn get_execution_phase() -> task::Phase {
    let state = get_state().read();
    state.execution_phase
}

pub fn get_args_env() -> HashMap<Arc<str>, Arc<str>> {
    let state = get_state().read();
    state.args_env.clone()
}

pub fn set_args_env(args: Vec<Arc<str>>) -> anyhow::Result<()> {
    let mut state = get_state().write();
    for env in args.iter() {
        let parts = env.split_once('=');
        if let Some((key, value)) = parts {
            state.args_env.insert(key.into(), value.into());
        } else {
            return Err(format_error!(
                "Bad env argument: `{env}` use `<key>=<value>`"
            ));
        }
    }
    Ok(())
}

pub fn get_args_store() -> HashMap<Arc<str>, serde_json::Value> {
    let state = get_state().read();
    state.args_store.clone()
}

pub fn set_args_store(args: Vec<Arc<str>>) -> anyhow::Result<()> {
    let mut state = get_state().write();
    for arg in args.iter() {
        let parts = arg.split_once('=');
        if let Some((key, value)) = parts {
            state
                .args_store
                .insert(key.into(), serde_json::Value::String(value.to_string()));
        } else {
            return Err(format_error!(
                "Bad store argument: `{arg}` use `<key>=<value>`"
            ));
        }
    }
    Ok(())
}

pub fn get_args_store_removals() -> Vec<Arc<str>> {
    let state = get_state().read();
    state.args_store_removals.clone()
}

pub fn set_args_store_removals(args: Vec<Arc<str>>) {
    let mut state = get_state().write();
    state.args_store_removals = args;
}

pub fn set_args_store_from_toml(store: HashMap<Arc<str>, toml::Value>) -> anyhow::Result<()> {
    let mut state = get_state().write();
    for (key, toml_value) in store {
        let json_value = toml_value_to_json(toml_value);
        state.args_store.insert(key, json_value);
    }
    Ok(())
}

fn toml_value_to_json(value: toml::Value) -> serde_json::Value {
    match value {
        toml::Value::String(s) => serde_json::Value::String(s),
        toml::Value::Integer(i) => serde_json::json!(i),
        toml::Value::Float(f) => serde_json::json!(f),
        toml::Value::Boolean(b) => serde_json::Value::Bool(b),
        toml::Value::Datetime(dt) => serde_json::Value::String(dt.to_string()),
        toml::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(toml_value_to_json).collect())
        }
        toml::Value::Table(table) => {
            let map = table
                .into_iter()
                .map(|(k, v)| (k, toml_value_to_json(v)))
                .collect();
            serde_json::Value::Object(map)
        }
    }
}

pub fn get_new_branches() -> Vec<Arc<str>> {
    let state = get_state().read();
    state.new_branches.clone()
}

pub fn set_new_branches(new_branches: Vec<Arc<str>>) {
    let mut state = get_state().write();
    state.new_branches = new_branches;
}

pub fn get_removed_branches() -> Vec<Arc<str>> {
    let state = get_state().read();
    state.removed_branches.clone()
}

pub fn set_removed_branches(removed_branches: Vec<Arc<str>>) {
    let mut state = get_state().write();
    state.removed_branches = removed_branches;
}

pub fn get_is_sync() -> bool {
    let state = get_state().read();
    state.is_sync
}

pub fn set_is_sync() {
    let mut state = get_state().write();
    state.is_sync = true;
}

pub fn set_inspect_options(options: inspect::Options) {
    let mut state = get_state().write();
    state.inspect = options;
}

pub fn get_inspect_options() -> inspect::Options {
    let state = get_state().read();
    state.inspect.clone()
}

pub fn get_is_use_locks() -> bool {
    let state = get_state().read();
    state.is_use_locks
}

pub fn set_use_locks() {
    let mut state = get_state().write();
    state.is_use_locks = true;
}

pub fn get_is_locked_by_rev_timestamp() -> bool {
    let state = get_state().read();
    state.is_locked_by_rev_timestamp
}

pub fn set_locked_by_rev_timestamp() {
    let mut state = get_state().write();
    state.is_locked_by_rev_timestamp = true;
}

pub fn get_rev_timestamp_lock() -> Option<i64> {
    let state = get_state().read();
    state.rev_timestamp_lock
}

pub fn set_rev_timestamp_lock(timestamp: i64) {
    let mut state = get_state().write();
    state.rev_timestamp_lock = Some(timestamp);
}

pub fn get_args_locks() -> HashMap<Arc<str>, Arc<str>> {
    let state = get_state().read();
    state.args_locks.clone()
}

pub fn set_args_locks(args: Vec<Arc<str>>) -> anyhow::Result<()> {
    let mut state = get_state().write();
    for lock in args.iter() {
        let parts = lock.split_once('=');
        if let Some((key, value)) = parts {
            state.args_locks.insert(key.into(), value.into());
        } else {
            return Err(format_error!(
                "Bad lock argument: `{lock}` use `--lock=<REPO>=<REV>`"
            ));
        }
    }
    Ok(())
}

pub fn get_is_rescan() -> bool {
    let state = get_state().read();
    state.is_rescan
}

pub fn set_logging_disabled(disable_logs: bool) {
    let mut state = get_state().write();
    state.is_logging_disabled = disable_logs;
}

pub fn get_is_logging_disabled() -> bool {
    let state = get_state().read();
    state.is_logging_disabled
}

pub fn set_rescan(is_rescan: bool) {
    let mut state = get_state().write();
    state.is_rescan = is_rescan;
}

pub fn get_is_ci() -> bool {
    let state = get_state().read();
    state.is_ci
}

pub fn set_ci(is_ci: bool) {
    let mut state = get_state().write();
    state.is_ci = is_ci;
}

pub fn get_is_checkout() -> bool {
    let state = get_state().read();
    state.is_checkout
}

pub fn set_is_checkout() {
    let mut state = get_state().write();
    state.is_checkout = true;
}

pub fn get_no_dissociate() -> NoDissociate {
    let state = get_state().read();
    state.no_dissociate
}

pub fn set_no_dissociate(no_dissociate: NoDissociate) {
    let mut state = get_state().write();
    state.no_dissociate = no_dissociate;
}

pub fn set_query_command(command: query::QueryCommand) {
    let mut state = get_state().write();
    state.query_command = Some(command);
}

pub fn get_query_command() -> Option<query::QueryCommand> {
    let state = get_state().read();
    state.query_command.clone()
}

pub fn set_query_context(ctx: query::QueryContext) {
    let mut state = get_state().write();
    state.query_context = Some(ctx);
}

pub fn take_query_context() -> Option<query::QueryContext> {
    let mut state = get_state().write();
    state.query_context.take()
}

pub fn get_sync_options() -> SyncOptions {
    let state = get_state().read();
    state.sync.clone()
}

pub fn set_sync_options(options: SyncOptions) {
    let mut state = get_state().write();
    state.sync = options;
}
