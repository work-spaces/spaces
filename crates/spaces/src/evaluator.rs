use crate::builtins::eval_context::EvalContext;
use crate::workspace::WorkspaceArc;
use crate::{
    builtins, evaluation_profile, executor, prelude, rules, singleton, task, telemetry, workspace,
};
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use starlark::environment::{FrozenModule, GlobalsBuilder, Module};
use starlark::eval::{Evaluator, ReturnFileLoader};
use starlark::syntax::{AstModule, Dialect};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use utils::{
    environment, features, inspect, labels, lock, logger, mtarget, query, rcache, rule, targets, ws,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GlobalsConfig {
    All,
    Rules,
    StarStd,
    RulesLegacy,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IsExecuteTasks {
    No,
    Yes,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum IsSaveBin {
    No,
    Yes,
}

/// Result of module evaluation
pub struct EvaluateModuleResult {
    pub frozen_module: FrozenModule,
    pub module_deps: Option<mtarget::ModuleDeps>,
}

/// Parameters for module evaluation
#[derive(Clone)]
pub struct ModuleEvalParams {
    pub globals_config: GlobalsConfig,
    pub name: Arc<str>,
    pub content: Arc<str>,
    pub checkout_state_digest: Arc<str>,
}

#[derive(Clone)]
pub struct EvalConfig {
    pub workspace: Option<WorkspaceArc>,
    pub workspace_env: Arc<HashMap<Arc<str>, Arc<str>>>,
    pub console: Option<console::Console>,
    pub load_result_cache: Arc<mtarget::LoadResultCache>,
    pub load_cycle_state: lock::StateLock<LoadCycleState>,
}

fn star_logger(console: console::Console) -> logger::Logger {
    logger::Logger::new(console, "starlark".into())
}

pub fn get_dialect() -> Dialect {
    let is_enforce_types =
        std::env::var("SPACES_ENV_IS_ENFORCE_TYPES").unwrap_or("ON".to_string()) == "ON";
    let enable_types = if is_enforce_types {
        starlark_syntax::dialect::DialectTypes::Enable
    } else {
        starlark_syntax::dialect::DialectTypes::ParseOnly
    };
    Dialect {
        enable_top_level_stmt: true,
        enable_types,
        ..Default::default()
    }
}

pub fn get_globals(config: GlobalsConfig) -> GlobalsBuilder {
    let mut builder = GlobalsBuilder::standard()
        .with_namespace("info", builtins::info::globals)
        .with_namespace("semver", builtins::semver::globals);

    match config {
        GlobalsConfig::All => {
            builder = builder
                .with(starstd::globals)
                .with_namespace("args", starstd::args::globals)
                .with_namespace("env", starstd::env::globals)
                .with_namespace("fs", starstd::fs::globals)
                .with_namespace("json", starstd::json::globals)
                .with_namespace("hash", starstd::hash::globals)
                .with_namespace("io", starstd::io::globals)
                .with_namespace("log", starstd::log::globals)
                .with_namespace("process", starstd::process::globals)
                .with_namespace("script", starstd::script::globals)
                .with_namespace("path", starstd::path::globals)
                .with_namespace("sh", starstd::sh::globals)
                .with_namespace("signal", starstd::signal::globals)
                .with_namespace("string", starstd::string::globals)
                .with_namespace("sys", starstd::sys::globals)
                .with_namespace("text", starstd::text::globals)
                .with_namespace("time", starstd::time::globals)
                .with_namespace("tmp", starstd::tmp::globals)
                .with_namespace("toml", starstd::toml::globals)
                .with_namespace("yaml", starstd::yaml::globals)
                .with_namespace("rlog", builtins::rlog::globals)
                .with_namespace("workspace", builtins::workspace::globals)
                .with_namespace("checkout", builtins::checkout::globals)
                .with_namespace("run", builtins::run::globals);
        }
        GlobalsConfig::StarStd => {
            builder = builder
                .with(starstd::globals)
                .with_namespace("args", starstd::args::globals)
                .with_namespace("env", starstd::env::globals)
                .with_namespace("fs", starstd::fs::globals)
                .with_namespace("json", starstd::json::globals)
                .with_namespace("hash", starstd::hash::globals)
                .with_namespace("io", starstd::io::globals)
                .with_namespace("log", starstd::log::globals)
                .with_namespace("process", starstd::process::globals)
                .with_namespace("script", starstd::script::globals)
                .with_namespace("path", starstd::path::globals)
                .with_namespace("sh", starstd::sh::globals)
                .with_namespace("signal", starstd::signal::globals)
                .with_namespace("string", starstd::string::globals)
                .with_namespace("sys", starstd::sys::globals)
                .with_namespace("text", starstd::text::globals)
                .with_namespace("time", starstd::time::globals)
                .with_namespace("tmp", starstd::tmp::globals)
                .with_namespace("toml", starstd::toml::globals)
                .with_namespace("yaml", starstd::yaml::globals);
        }
        GlobalsConfig::Rules => {
            builder = builder
                .with_namespace("rlog", builtins::rlog::globals)
                .with_namespace("workspace", builtins::workspace::globals)
                .with_namespace("checkout", builtins::checkout::globals)
                .with_namespace("run", builtins::run::globals);
        }
        GlobalsConfig::RulesLegacy => {
            builder = builder
                .with(starstd::globals)
                .with_namespace("rlog", builtins::rlog::globals)
                .with_namespace("fs", starstd::fs::globals)
                .with_namespace("json", starstd::json::globals)
                .with_namespace("hash", starstd::hash::globals)
                .with_namespace("io", starstd::io::globals)
                .with_namespace("process", starstd::process::globals)
                .with_namespace("script", starstd::script::globals)
                .with_namespace("text", starstd::text::globals)
                .with_namespace("time", starstd::time::globals)
                .with_namespace("workspace", builtins::workspace::globals)
                .with_namespace("checkout", builtins::checkout::globals)
                .with_namespace("run", builtins::run::globals);
        }
    }

    builder
}

/// Builds a ModuleEvaluationResult from the evaluation context.
///
/// This collects the load statements and created tasks from the context
/// and assembles them into a result structure suitable for caching.
fn build_module_target(
    module_name: Arc<str>,
    eval_context: &EvalContext,
) -> anyhow::Result<mtarget::ModuleTarget> {
    let created_rule_names = eval_context.get_created_rules();

    // Build task summaries from the task names
    let mut rules = std::collections::HashMap::new();
    for rule_name in created_rule_names {
        let task = rules::get_task(rule_name.as_ref()).context(format_context!(
            "Failed to get task '{}' while building module result for '{}'",
            rule_name,
            module_name
        ))?;
        // Rule deps include an untagged enum, which Postcard cannot deserialize.
        let task_bin = serde_json::to_vec(&task).context(format_context!(
            "Failed to serialize task '{}' while building module result for '{}'",
            rule_name,
            module_name
        ))?;
        let module_rule = mtarget::Rule::new(
            rule_name.clone(),
            task.phase.to_string().into(),
            eval_context.default_module_visibility.clone(),
            task_bin,
        );
        rules.insert(rule_name.clone(), module_rule);
    }

    let mut result = mtarget::ModuleTarget::new(module_name);
    result.rules = rules;
    Ok(result)
}

fn build_module_deps(
    module_name: Arc<str>,
    eval_context: &EvalContext,
    checkout_state_digest: Arc<str>,
) -> anyhow::Result<mtarget::ModuleDeps> {
    let mut result = mtarget::ModuleDeps {
        module_name,
        loads: Vec::new(),
        checkout_state_digest,
    };

    result.set_loads(eval_context.get_load_statements().to_vec());

    Ok(result)
}

const MODULE_CACHE_KEY_FORMAT_VERSION: &str = "binary-v1";
const EMBEDDED_PRELUDE_PREFIX: &str = "//@star/prelude/";

fn embedded_prelude_relative_path(module_id: &str) -> Option<&str> {
    module_id
        .strip_prefix(EMBEDDED_PRELUDE_PREFIX)
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Default, Clone)]
pub struct LoadCycleState {
    stack: Vec<Arc<str>>,
    stack_index_by_module: HashMap<Arc<str>, usize>,
}

impl LoadCycleState {
    fn push(&mut self, module_name: Arc<str>) {
        let idx = self.stack.len();
        self.stack_index_by_module.insert(module_name.clone(), idx);
        self.stack.push(module_name);
    }

    fn pop(&mut self, expected_module_name: &str) {
        if let Some(module_name) = self.stack.pop() {
            self.stack_index_by_module.remove(module_name.as_ref());
            if module_name.as_ref() != expected_module_name {
                panic!(
                    "Internal Error: load cycle stack mismatch. expected to pop '{expected_module_name}', got '{module_name}'"
                );
            }
        }
    }

    fn get_cycle(&self, repeated_module_name: &str) -> Option<Vec<Arc<str>>> {
        let start_idx = *self.stack_index_by_module.get(repeated_module_name)?;
        let mut cycle = self.stack[start_idx..].to_vec();
        cycle.push(repeated_module_name.into());
        Some(cycle)
    }
}

struct LoadCycleGuard {
    state: lock::StateLock<LoadCycleState>,
    module_name: Arc<str>,
}

impl LoadCycleGuard {
    fn new(state: lock::StateLock<LoadCycleState>, module_name: Arc<str>) -> Self {
        state.write().push(module_name.clone());

        Self { state, module_name }
    }
}

impl Drop for LoadCycleGuard {
    fn drop(&mut self) {
        self.state.write().pop(self.module_name.as_ref());
    }
}

pub fn evaluate_loads(
    ast: &AstModule,
    name: Arc<str>,
    workspace_path: Arc<str>,
    globals_config: GlobalsConfig,
    eval_config: &EvalConfig,
) -> starlark::Result<Vec<mtarget::LoadResult>> {
    let _load_timer = evaluation_profile::start_load_timer();

    let is_allow_internal_load = if let Some(workspace) = eval_config.workspace.as_ref() {
        let workspace_read = workspace.read();
        workspace_read
            .features
            .is_enabled(features::Feature::AllowInternalLoad)
    } else {
        false
    };

    // We can get the loaded modules from `ast.loads`.
    // And ultimately produce a `loader` capable of giving those modules to Starlark.
    let mut loads = Vec::new();
    for load in ast.loads() {
        let embedded_rel = embedded_prelude_relative_path(load.module_id);
        if !is_allow_internal_load
            && load.module_id.starts_with("//")
            && load.module_id.contains("/internal/")
        {
            singleton::set_is_show_latest_error();
            use starlark::{Error, ErrorKind};
            return Err(Error::new_spanned(
                ErrorKind::Fail(format_error!(
                    "attempted to load `internal` module using workspace path (//).\nInternal modules can only be loaded using relative paths."
                )),
                load.span.span,
                &load.span.file,
            ));
        }

        let module_load_path =
            workspace::resolve_load_path(workspace_path.as_ref(), name.as_ref(), load.module_id);
        if module_load_path.ends_with(workspace::SPACES_MODULE_NAME) {
            singleton::set_is_show_latest_error();
            use starlark::{Error, ErrorKind};
            return Err(Error::new_spanned(
                ErrorKind::Fail(format_error!(
                    "\nAttempting to load module ending with `spaces.star` module. This is a reserved module name."
                )),
                load.span.span,
                &load.span.file,
            ));
        }

        // Normalize the load path to workspace-relative format (no leading slashes)
        let normalized_path: Arc<str> = if let Some(relative_path) = embedded_rel {
            format!("@star/prelude/{relative_path}").into()
        } else {
            module_load_path
                .strip_prefix(workspace_path.as_ref())
                .map(|p| p.trim_start_matches(['/', '\\']))
                .map(|p| p.into())
                .unwrap_or_else(|| module_load_path.clone())
        };

        if let Some(cycle) = eval_config
            .load_cycle_state
            .read()
            .get_cycle(normalized_path.as_ref())
        {
            singleton::set_is_show_latest_error();
            use starlark::{Error, ErrorKind};
            let cycle_str = cycle
                .iter()
                .map(|module_name| module_name.as_ref())
                .collect::<Vec<_>>()
                .join(" -> ");
            return Err(Error::new_spanned(
                ErrorKind::Fail(format_error!(
                    "Circular load() dependency detected while loading '{normalized_path}' from '{name}'.\n\nCycle: {cycle_str}"
                )),
                load.span.span,
                &load.span.file,
            ));
        }

        let contents: Arc<str> = match std::fs::read_to_string(module_load_path.as_ref()) {
            Ok(contents) => contents.into(),
            Err(disk_error) => {
                if disk_error.kind() == std::io::ErrorKind::NotFound {
                    if let Some(relative_path) = embedded_rel {
                        match prelude::get_embedded_prelude_content(relative_path) {
                            Ok(Some(embedded_contents)) => embedded_contents,
                            Ok(None) => {
                                use starlark::{Error, ErrorKind};
                                return Err(Error::new_spanned(
                                    ErrorKind::Fail(format_error!(
                                        "Failed to load {module_load_path} from filesystem ({disk_error}), and embedded prelude file was not found: {relative_path}"
                                    )),
                                    load.span.span,
                                    &load.span.file,
                                ));
                            }
                            Err(embedded_error) => {
                                use starlark::{Error, ErrorKind};
                                return Err(Error::new_spanned(
                                    ErrorKind::Fail(format_error!(
                                        "Failed to load {module_load_path} from filesystem ({disk_error}), and embedded prelude lookup failed for {relative_path}: {embedded_error}"
                                    )),
                                    load.span.span,
                                    &load.span.file,
                                ));
                            }
                        }
                    } else {
                        use starlark::{Error, ErrorKind};
                        return Err(Error::new_spanned(
                            ErrorKind::Fail(format_error!(
                                "Failed to load {module_load_path} -> {disk_error}"
                            )),
                            load.span.span,
                            &load.span.file,
                        ));
                    }
                } else {
                    use starlark::{Error, ErrorKind};
                    return Err(Error::new_spanned(
                        ErrorKind::Fail(format_error!(
                            "Failed to load {module_load_path} -> {disk_error}"
                        )),
                        load.span.span,
                        &load.span.file,
                    ));
                }
            }
        };

        let content_hash: Arc<str> = blake3::hash(contents.as_bytes()).to_string().into();

        if let Some(mut cached_load_result) =
            eval_config.load_result_cache.get(content_hash.as_ref())
        {
            cached_load_result.module_id = load.module_id.to_owned();
            cached_load_result.normalized_path = normalized_path;
            loads.push(cached_load_result);
            continue;
        }

        evaluation_profile::set_next_module_metadata(
            evaluation_profile::ModuleCacheStatus::Bypass,
            Some("load-module".to_string()),
            None,
        );
        let result = evaluate_module_with_cycle_state(
            eval_config.workspace.clone(),
            workspace_path.clone(),
            ModuleEvalParams {
                globals_config,
                name: normalized_path.clone(),
                content: contents,
                checkout_state_digest: Arc::from(""),
            },
            eval_config.workspace_env.clone(),
            eval_config.console.clone(),
            eval_config.load_result_cache.clone(),
            eval_config.load_cycle_state.clone(),
        )?;
        let load_result = mtarget::LoadResult {
            module_id: load.module_id.to_owned(),
            normalized_path,
            frozen_module: result.frozen_module,
            module_deps: result.module_deps,
        };

        eval_config
            .load_result_cache
            .insert(content_hash, load_result.clone());
        loads.push(load_result);
    }
    Ok(loads)
}

pub fn evaluate_ast(
    ast: AstModule,
    params: ModuleEvalParams,
    workspace_path: Arc<str>,
    mut eval_context: Option<EvalContext>,
    eval_config: EvalConfig,
) -> starlark::Result<(
    FrozenModule,
    Option<mtarget::ModuleDeps>,
    Option<mtarget::ModuleTarget>,
)> {
    let loads = evaluate_loads(
        &ast,
        params.name.clone(),
        workspace_path.clone(),
        params.globals_config,
        &eval_config,
    )?;

    // Collect all load statements: direct loads (normalized) + transitive loads from children
    let mut all_loads: Vec<mtarget::LoadStatement> = Vec::new();
    for load_result in &loads {
        // Add the direct load with normalized path
        all_loads.push(mtarget::LoadStatement::new(
            load_result.normalized_path.clone(),
        ));

        // Add transitive loads from the child module (already normalized)
        if let Some(ref child_result) = load_result.module_deps {
            for transitive_load in &child_result.loads {
                all_loads.push(transitive_load.clone());
            }
        }
    }

    // Deduplicate loads by module_id
    all_loads.sort_by(|a, b| a.module_id.cmp(&b.module_id));
    all_loads.dedup_by(|a, b| a.module_id == b.module_id);

    // Store load statements in context if available
    if let Some(ref mut ctx) = eval_context {
        ctx.set_load_statements(all_loads);
    }

    let modules: std::collections::HashMap<&str, &FrozenModule> = loads
        .iter()
        .map(|lr| (lr.module_id.as_ref(), &lr.frozen_module))
        .collect();
    let loader = ReturnFileLoader { modules: &modules };
    let globals_builder = get_globals(params.globals_config);
    let globals = globals_builder.build();

    Module::with_temp_heap(move |module| {
        // `eval_context` is owned by the closure; `eval` borrows it for its
        // lifetime, which is strictly shorter than the closure body.
        let mut eval_context = eval_context;
        {
            let mut eval = Evaluator::new(&module);
            if let Some(ref mut ctx) = eval_context {
                eval.extra_mut = Some(ctx);
            }
            eval.set_loader(&loader);
            let _eval_timer = evaluation_profile::start_eval_timer();
            eval.eval_module(ast, &globals)?;
        }

        let (module_deps, module_target) =
            if singleton::is_lsp_mode() || singleton::get_is_checkout() || singleton::get_is_sync()
            {
                (None, None)
            } else {
                // Build module result for caching (caller will save if appropriate)
                let module_target = eval_context
                    .as_ref()
                    .map(|ctx| build_module_target(ctx.module_name.clone(), ctx))
                    .transpose()
                    .map_err(|e| format_error!("Failed to build module result: {}", e))?;

                let module_deps = eval_context
                    .as_ref()
                    .map(|ctx| {
                        build_module_deps(
                            ctx.module_name.clone(),
                            ctx,
                            params.checkout_state_digest.clone(),
                        )
                    })
                    .transpose()
                    .map_err(|e| format_error!("Failed to build module deps: {}", e))?;
                (module_deps, module_target)
            };

        if let Some(workspace) = eval_config.workspace
            && singleton::get_inspect_options().stardoc.is_some()
        {
            let mut workspace = workspace.write();
            let doc_items: Vec<(Arc<str>, _)> = module
                .names()
                .filter_map(|function_name| {
                    if let Some(value) = module.get(&function_name) {
                        // The signature is the full path to the function with the file path
                        // filter out values where the signature doesn't start with the module
                        // that is being processed. These are loaded from another module
                        // and don't belong in the docs for this module
                        let signature_starts_with_name = value
                            .parameters_spec()
                            .map(|spec| spec.signature())
                            .map(|signature| signature.starts_with(params.name.as_ref()))
                            .unwrap_or(false);
                        if signature_starts_with_name {
                            Some((function_name.as_str().into(), value.documentation()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect();
            let relative_name = params
                .name
                .strip_prefix(format!("{}/", workspace.get_absolute_path()).as_str())
                .unwrap_or(params.name.as_ref());
            workspace.stardoc.insert(relative_name.into(), doc_items);
        }

        let frozen_module = module.freeze()?;

        Ok((frozen_module, module_deps, module_target))
    })
}

fn evaluate_module_with_cycle_state(
    workspace: Option<WorkspaceArc>,
    workspace_path: Arc<str>,
    params: ModuleEvalParams,
    workspace_env: Arc<HashMap<Arc<str>, Arc<str>>>,
    console: Option<console::Console>,
    load_result_cache: Arc<mtarget::LoadResultCache>,
    load_cycle_state: lock::StateLock<LoadCycleState>,
) -> starlark::Result<EvaluateModuleResult> {
    let _module_profile_guard =
        evaluation_profile::enter_module(params.name.as_ref(), singleton::get_execution_phase());
    let _load_cycle_guard = LoadCycleGuard::new(load_cycle_state.clone(), params.name.clone());

    // Register the module name so that the global task-graph machinery can
    // track which modules exist, without writing to `latest_starlark_module`
    // (which would race with parallel evaluations).
    if workspace::is_rules_module(params.name.as_ref()) {
        rules::register_module(params.name.clone());
    }

    let is_module_caching_feature_enabled = workspace.as_ref().is_some_and(|workspace| {
        workspace
            .read()
            .features
            .is_enabled(features::Feature::ModuleCache)
    });

    // Build a per-evaluation context that builtins access via `eval.extra_mut`
    // instead of through the global singleton.
    let eval_context = workspace.as_ref().map(|w| {
        EvalContext::new(
            Some(w.clone()),
            params.name.clone(),
            workspace_env.clone(),
            console.clone(),
        )
    });

    let dialect = get_dialect();
    let ast = {
        let _parse_timer = evaluation_profile::start_parse_timer();
        AstModule::parse(params.name.as_ref(), params.content.to_string(), &dialect)?
    };
    let evaluate_ast_result = evaluate_ast(
        ast,
        params.clone(),
        workspace_path.clone(),
        eval_context,
        EvalConfig {
            workspace,
            workspace_env,
            console,
            load_result_cache,
            load_cycle_state,
        },
    );

    if let Err(error) = &evaluate_ast_result {
        evaluation_profile::record_current_module_error(format!("{error:#}"));
        singleton::set_is_show_latest_error();
    }

    let (module, module_deps, module_target) = evaluate_ast_result?;

    if workspace::is_rules_module(params.name.as_ref())
        && is_module_caching_feature_enabled
        && matches!(
            singleton::get_execution_phase(),
            task::Phase::Run | task::Phase::Inspect
        )
    {
        // Save module result for rules modules in Run/Inspect phases
        if let Some(ref result) = module_deps {
            result.save_to_binary().context(format_context!(
                "Internal Error: Failed to save module deps for {}",
                params.name.as_ref()
            ))?;
        }

        if let Some(ref target) = module_target {
            target.save_to_binary().context(format_context!(
                "Internal Error: Failed to save module target for {}",
                params.name.as_ref()
            ))?;
        }
    }

    Ok(EvaluateModuleResult {
        frozen_module: module,
        module_deps,
    })
}

pub fn evaluate_module(
    workspace: Option<WorkspaceArc>,
    workspace_path: Arc<str>,
    params: ModuleEvalParams,
    workspace_env: Arc<HashMap<Arc<str>, Arc<str>>>,
    console: Option<console::Console>,
    load_result_cache: Arc<mtarget::LoadResultCache>,
) -> starlark::Result<EvaluateModuleResult> {
    evaluate_module_with_cycle_state(
        workspace,
        workspace_path,
        params,
        workspace_env,
        console,
        load_result_cache,
        lock::StateLock::new(LoadCycleState::default()),
    )
}

/// Attempts to evaluate a module with rcache caching.
///
/// This function wraps module evaluation with rcache logic:
/// - If the module is `env.spaces.star`, it is always evaluated (never cached)
/// - If no cached module result exists, evaluation proceeds without caching
/// - If a cached result exists, computes a digest and uses rcache to either:
///   - Restore tasks from cache on hit (skipping evaluation)
///   - Evaluate and cache on miss
fn try_evaluate_with_cache(
    console: console::Console,
    workspace: WorkspaceArc,
    phase: task::Phase,
    params: ModuleEvalParams,
    workspace_env: Arc<HashMap<Arc<str>, Arc<str>>>,
    queue_wait: Option<Duration>,
    load_result_cache: Arc<mtarget::LoadResultCache>,
) -> anyhow::Result<()> {
    let workspace_path = workspace.read().get_absolute_path();
    let eval_logger = star_logger(console.clone());

    let module_start = Instant::now();

    // Try to load existing module result from build folder
    let module_deps_option = mtarget::ModuleDeps::new_from_binary(params.name.as_ref())
        .with_context(|| format_context!("Failed to load module deps for {:?}", params.name))?;

    let (is_always_evaluate, is_module_caching_feature_enabled, module_digest_option) = {
        let read_workspace = workspace.read();
        let digest = module_deps_option
            .as_ref()
            .and_then(|deps| {
                deps.compute_digest(&read_workspace.settings.bin.star_files)
                    .ok()
            })
            .map(|digest| -> Arc<str> {
                format!("{MODULE_CACHE_KEY_FORMAT_VERSION}-{digest}").into()
            });

        (
            read_workspace.settings.bin.is_always_evaluate,
            read_workspace
                .features
                .is_enabled(features::Feature::ModuleCache),
            digest,
        )
    };

    let bypass_reason = if module_deps_option.is_none() || module_digest_option.is_none() {
        Some("no-module-deps")
    } else if is_always_evaluate {
        Some("always-evaluate")
    } else if singleton::get_is_rescan() {
        Some("rescan")
    } else if phase == task::Phase::Checkout {
        Some("checkout-phase")
    } else if !is_module_caching_feature_enabled {
        Some("module-cache-feature-disabled")
    } else {
        None
    };

    if let Some(reason) = bypass_reason {
        evaluation_profile::set_next_module_metadata(
            evaluation_profile::ModuleCacheStatus::Bypass,
            Some(reason.to_string()),
            queue_wait,
        );
        let module_name = params.name.clone();
        let _ = evaluate_module(
            Some(workspace),
            workspace_path.clone(),
            params,
            workspace_env,
            Some(console.clone()),
            load_result_cache,
        )
        .map_err(|err| format_error!("{err:?}"))?;
        telemetry::record_module(
            &workspace_path,
            &module_name,
            "bypass",
            module_start.elapsed(),
        );
        return Ok(());
    }

    // If no cached result exists, evaluate without rcache
    let Some(module_digest) = module_digest_option else {
        return Err(format_error!("Internal Error: module_digest is None"));
    };

    // Get rcache path
    let cache_path = {
        let store_path = workspace.read().get_store_path();
        ws::get_rcache_path(std::path::Path::new(store_path.as_ref()))
    };

    // rcache target is the binary module result file
    let binary_target: Arc<str> = mtarget::ModuleTarget::get_path(params.name.as_ref())
        .to_string_lossy()
        .into();

    let cache_targets = vec![targets::Target::File(binary_target.clone())];

    // Execute with rcache
    let result = rcache::execute(
        console.clone(),
        cache_path.as_ref(),
        module_digest,
        &cache_targets,
        || {
            evaluation_profile::set_next_module_metadata(
                evaluation_profile::ModuleCacheStatus::Miss,
                None,
                queue_wait,
            );
            let result = evaluate_module(
                Some(workspace.clone()),
                workspace_path.clone(),
                params.clone(),
                workspace_env.clone(),
                Some(console.clone()),
                load_result_cache.clone(),
            )
            .map(|_| ());
            result.map_err(|err| format_error!("{err:?}"))
        },
        || vec![Arc::from(std::path::Path::new(binary_target.as_ref()))],
    );

    match result {
        Some(Ok(_)) => {
            eval_logger.debug(format!("No cache hit for module {:?}", params.name).as_str());
            telemetry::record_module(
                &workspace_path,
                &params.name,
                "miss",
                module_start.elapsed(),
            );
            Ok(())
        }
        Some(Err(e)) => Err(e),
        None => {
            let module_target = mtarget::ModuleTarget::new_from_binary(params.name.as_ref())
                .with_context(|| format_context!("Failed to load mtarget for cache hit"))?;
            let restored_from_cache = if let Some(mtarget) = module_target.as_ref() {
                rules::restore_tasks_from_cache(mtarget, &params.name)?
            } else {
                false
            };

            if restored_from_cache {
                eval_logger.debug(format!("Cache hit for module {:?}", params.name).as_str());
                evaluation_profile::record_cache_hit_module(
                    params.name.as_ref(),
                    phase,
                    queue_wait,
                    module_start.elapsed(),
                );
                telemetry::record_module(
                    &workspace_path,
                    &params.name,
                    "hit",
                    module_start.elapsed(),
                );
                return Ok(());
            }

            eval_logger.debug(
                format!(
                    "No usable module target for cache hit {:?}; reevaluating",
                    params.name
                )
                .as_str(),
            );
            evaluation_profile::set_next_module_metadata(
                evaluation_profile::ModuleCacheStatus::Miss,
                None,
                queue_wait,
            );
            evaluate_module(
                Some(workspace),
                workspace_path.clone(),
                params.clone(),
                workspace_env,
                Some(console.clone()),
                load_result_cache,
            )
            .map(|_| ())
            .map_err(|err| format_error!("{err:?}"))?;
            telemetry::record_module(
                &workspace_path,
                &params.name,
                "miss",
                module_start.elapsed(),
            );
            Ok(())
        }
    }
}

fn insert_setup_and_all_rules(
    workspace: workspace::WorkspaceArc,
    target: Option<Arc<str>>,
) -> anyhow::Result<Arc<str>> {
    // insert the //:setup rule

    rules::add_setup_dep_to_run_rules()
        .context(format_context!("Failed to add setup dep to run rules"))?;

    let setup_rule = rule::Rule {
        name: rule::SETUP_RULE_NAME.into(),
        help: Some("Builtin rule to run setup rules first".into()),
        type_: Some(rule::RuleType::Run),
        deps: Some(rules::get_setup_rules()),
        visibility: Some(rule::Visibility::Public),
        ..Default::default()
    };

    rules::insert_task(task::Task::new(
        setup_rule,
        task::Phase::Run,
        executor::Task::Target,
    ))
    .context(format_context!("Failed to insert task `setup`"))?;

    let mut deps: Vec<rule::AnyDep> = Vec::new();
    let all_deps = workspace.read().settings.bin.run_all.clone();
    for all_target in all_deps {
        deps.push(rule::AnyDep::Rule(all_target.clone()));
    }

    deps.push(rule::AnyDep::Rule(rule::SETUP_RULE_NAME.into()));

    let rule = rule::Rule {
        name: rule::ALL_RULE_NAME.into(),
        help: Some("Builtin rule to run default targets and dependencies".into()),
        type_: Some(rule::RuleType::Run),
        deps: Some(rule::Deps::Any(deps)),
        visibility: Some(rule::Visibility::Public),
        ..Default::default()
    };

    rules::insert_task(task::Task::new(
        rule,
        task::Phase::Run,
        executor::Task::Target,
    ))
    .context(format_context!("Failed to insert task `//:all`"))?;

    let test_rule = rule::Rule {
        name: rule::TEST_RULE_NAME.into(),
        help: Some("Builtin rule to run tests".into()),
        type_: Some(rule::RuleType::Test),
        deps: Some(rules::get_test_rules()),
        visibility: Some(rule::Visibility::Public),
        ..Default::default()
    };

    rules::insert_task(task::Task::new(
        test_rule,
        task::Phase::Run,
        executor::Task::Target,
    ))
    .context(format_context!("Failed to insert task `//:test`"))?;

    let pre_commit_rule = rule::Rule {
        name: rule::PRE_COMMIT_RULE_NAME.into(),
        help: Some("Builtin rule to run pre-commit checks".into()),
        type_: Some(rule::RuleType::PreCommit),
        deps: Some(rules::get_pre_commit_rules()),
        visibility: Some(rule::Visibility::Public),
        ..Default::default()
    };

    rules::insert_task(task::Task::new(
        pre_commit_rule,
        task::Phase::Run,
        executor::Task::Target,
    ))
    .context(format_context!("Failed to insert task `//:pre-commit`"))?;

    let clean_rule = rule::Rule {
        name: rule::CLEAN_RULE_NAME.into(),
        help: Some("Builtin rule to cleanup the workspace".into()),
        type_: Some(rule::RuleType::Clean),
        deps: Some(rules::get_clean_rules()),
        visibility: Some(rule::Visibility::Public),
        ..Default::default()
    };

    rules::insert_task(task::Task::new(
        clean_rule,
        task::Phase::Run,
        executor::Task::Target,
    ))
    .context(format_context!("Failed to insert task `//:clean`"))?;

    Ok(target.unwrap_or(rule::ALL_RULE_NAME.into()))
}

fn show_eval_progress(
    console: console::Console,
    name: &str,
    handle: std::thread::JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    // show a progress bar if the evaluation takes more than 100ms
    let mut progress_bar = None;
    let mut count = 0;
    loop {
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        count += 1;
        if count == 10 {
            progress_bar = Some(console::Progress::new(
                console.clone(),
                format!("evaluating [{name}]"),
                Some(200),
                None,
            ));
            progress_bar.as_mut().unwrap().set_message(name);
        }
        if let Some(progress_bar) = progress_bar.as_mut() {
            progress_bar.increment_with_overflow(1);
        }
    }

    match handle.join() {
        Ok(result) => {
            result.with_context(|| format_context!("Failed to evaluate module {}", name))?;
        }
        Err(_) => {
            return Err(format_error!("Failed to evaluate module {name}"));
        }
    }
    Ok(())
}

pub fn evaluate_starlark_modules(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    modules: &[(Arc<str>, Arc<str>)],
    phase: task::Phase,
) -> anyhow::Result<()> {
    let mut noop_timer = telemetry::Timer::noop();
    evaluate_starlark_modules_with_timer(console, workspace, modules, phase, &mut noop_timer)
}

fn evaluate_starlark_modules_with_timer(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    modules: &[(Arc<str>, Arc<str>)],
    phase: task::Phase,
    evaluate_timer: &mut telemetry::Timer,
) -> anyhow::Result<()> {
    let load_result_cache = Arc::new(mtarget::LoadResultCache::new());
    let logger = star_logger(console.clone());
    logger.message("--Run Starlark Modules--");
    let workspace_path = workspace.read().absolute_path.to_owned();
    let _evaluation_profile_session =
        evaluation_profile::begin_session(phase, workspace_path.clone());
    let rules_only_starlark = workspace
        .read()
        .features
        .is_enabled(features::Feature::RulesOnlyStarlark);
    let mut known_modules = HashSet::new();

    let mut eval_progress =
        console::Progress::new(console.clone(), "top-level-eval-progress", None, None);

    eval_progress.set_prefix("evaluate-starlark");

    logger.debug("Collect Known Modules");
    for (_, content) in modules.iter() {
        let hash = blake3::hash(content.as_bytes()).to_string();
        if !known_modules.contains(&hash) {
            known_modules.insert(hash);
        }
    }

    if phase == task::Phase::Checkout {
        workspace.write().clear_members();
        prelude::generate_checkout_prelude(console.clone(), workspace.clone()).context(
            format_context!("Failed to generate prelude checkout assets"),
        )?;
    }

    let mut module_queue = std::collections::VecDeque::new();
    let queue_start = Instant::now();
    module_queue.extend(
        modules
            .iter()
            .cloned()
            .map(|(name, content)| (name, content, queue_start)),
    );
    let mut total_modules = module_queue.len();

    logger.trace(format!("Input module queue:{module_queue:?}").as_str());

    let is_enable_all_builtins = workspace
        .read()
        .features
        .is_enabled(features::Feature::EnableAllBuiltins);

    let globals_config =
        if singleton::get_inspect_options().stardoc.is_some() || is_enable_all_builtins {
            // When generating stardoc, expose every builtin so that the full API
            // surface is reflected in the generated documentation.
            GlobalsConfig::All
        } else if rules_only_starlark {
            GlobalsConfig::Rules
        } else {
            GlobalsConfig::RulesLegacy
        };

    // Workspace environment management:
    // - In Run/Inspect modes: env.spaces.star is evaluated first (below), populating
    //   the workspace env. This env is then cached in EvalContext for all subsequent
    //   module evaluations, avoiding repeated lock acquisitions.
    // - In Checkout mode: the workspace env mutates after each module's rules execute.
    //   After executing rules, we repopulate inherited vars to ensure the env is
    //   up-to-date. Each module evaluation creates a fresh EvalContext that captures
    //   the current state of the workspace env.

    let mut eval_workspace_env = {
        let mut workspace_write = workspace.write();
        workspace_write
            .evaluate_env_vars()
            .context(format_context!("evaluating env vars"))?;
        workspace_write.get_frozen_env_vars()
    };

    // first module is the env module. It is always evaluated first.
    // It can't be evaluated in parallel with other modules.
    // After env.spaces.star is evaluated, the workspace env is fully populated
    // and available for subsequent modules in Run/Inspect modes.
    let checkout_state_digest = if phase != task::Phase::Checkout
        && let Some((name, content, queued_at)) = module_queue.pop_front()
    {
        let _timer = telemetry::time_step("eval.env_module");
        let queue_wait = Some(queued_at.elapsed());
        evaluation_profile::set_next_module_metadata(
            evaluation_profile::ModuleCacheStatus::Bypass,
            Some("env-module".to_string()),
            queue_wait,
        );
        eval_progress.set_message("env.spaces.star (first module)");
        let env_module_start = Instant::now();
        let _ = evaluate_module(
            Some(workspace.clone()),
            workspace_path.clone(),
            ModuleEvalParams {
                globals_config,
                name: name.clone(),
                content,
                checkout_state_digest: Arc::from(""),
            },
            eval_workspace_env.clone(),
            Some(console.clone()),
            load_result_cache.clone(),
        )
        .map_err(|e| format_error!("Failed to evaluate module {:?}", e))?;
        telemetry::record_module(&workspace_path, &name, "bypass", env_module_start.elapsed());

        // After env.spaces.star is evaluated, compute the checkout_state_digest
        // The workspace env is now fully populated and will be cached in
        // EvalContext for all subsequent module evaluations
        workspace.read().compute_checkout_state_digest()?
    } else {
        // During checkout phase, use empty digest for env module
        Arc::from("")
    };

    eval_workspace_env = {
        let mut workspace_write = workspace.write();
        workspace_write
            .evaluate_env_vars()
            .context(format_context!("evaluating env vars"))?;
        workspace_write.get_frozen_env_vars()
    };

    let mut progress = None;

    // All modules are evaulated in this loop
    // During checkout additional modules may be added to the queue
    // For Run mode, the env module is processed first and available
    // to subsequent modules
    const MAX_CONCURRENT_EVALS: usize = 8;
    let mut eval_handles: Vec<(Arc<str>, std::thread::JoinHandle<anyhow::Result<()>>)> = Vec::new();
    // Outside of checkout, modules are evaluated in parallel so the whole loop is timed.
    // During checkout, evaluation is interleaved with rule execution so each module
    // evaluation is timed separately below.
    let eval_modules_timer =
        (phase != task::Phase::Checkout).then(|| telemetry::time_step("eval.modules"));
    while !module_queue.is_empty() {
        if let Some((name, content, queued_at)) = module_queue.pop_front() {
            let queue_wait = Some(queued_at.elapsed());
            logger.debug(format!("evaluating {name} from front of queue").as_str());
            eval_progress.set_message(name.as_ref());
            let eval_name = name.clone();
            let eval_console = console.clone();
            let eval_workspace = workspace.clone();
            let eval_digest = checkout_state_digest.clone();
            let eval_workspace_env_inner = eval_workspace_env.clone();
            let load_result_cache_inner = load_result_cache.clone();

            let params = ModuleEvalParams {
                globals_config,
                name: eval_name.clone(),
                content,
                checkout_state_digest: eval_digest,
            };

            let handle = std::thread::spawn(move || -> anyhow::Result<()> {
                try_evaluate_with_cache(
                    eval_console,
                    eval_workspace,
                    phase,
                    params,
                    eval_workspace_env_inner,
                    queue_wait,
                    load_result_cache_inner,
                )
                .with_context(|| format_context!("Failed to evaluate module {eval_name}"))?;
                Ok(())
            });

            if phase != task::Phase::Checkout {
                // Drain any already-finished handles before checking the limit.

                let mut i = 0;
                while i < eval_handles.len() {
                    if eval_handles[i].1.is_finished() {
                        let (n, h) = eval_handles.remove(i);
                        h.join()
                            .map_err(|_| format_error!("eval thread panicked for {n}"))?
                            .with_context(|| format_context!("Failed to evaluate module {n}"))?;
                    } else {
                        i += 1;
                    }
                }
                // If still at the concurrency limit, wait with progress on the oldest handle.
                if eval_handles.len() >= MAX_CONCURRENT_EVALS {
                    let (n, h) = eval_handles.remove(0);
                    show_eval_progress(console.clone(), &n, h)
                        .with_context(|| format_context!("Failed to evaluate module {n}"))?;
                }
                eval_handles.push((name, handle));
            } else {
                // During checkout phase, additional modules may be added to the queue
                // if the repo contains more spaces.star files

                if progress.is_none() {
                    progress = Some(console::Progress::new_insert(
                        console.clone(),
                        0,
                        "Executing tasks",
                        Some(0),
                        None,
                    ));
                }

                let progress = progress.as_mut().unwrap();
                let module_name = utils::labels::get_path_label_from_rule_label(name.as_ref());
                let _ = console.write(module_name);
                let rule_name = utils::labels::get_rule_name_from_label(name.as_ref());
                progress.set_prefix(format!("[{rule_name}]").as_str());

                {
                    let _timer = telemetry::time_step("eval.modules");
                    show_eval_progress(console.clone(), &name, handle)
                        .with_context(|| format_context!("Failed to show eval progress"))?;
                }

                evaluate_timer.pause();

                logger.debug("--Checkout Phase--");

                {
                    let _timer = telemetry::time_step("graph.build");
                    rules::update_depedency_graph(console.clone(), None, phase)
                        .with_context(|| format_context!("Failed to evaluate dependency graph"))?;
                }

                {
                    let _timer = telemetry::time_step("graph.sort");
                    rules::update_target_dependency_graph(console.clone(), None).with_context(
                        || {
                            format_context!(
                                "Failed to update run target dependency graph during checkout"
                            )
                        },
                    )?;
                }

                rules::debug_sorted_tasks(console.clone(), phase)
                    .with_context(|| format_context!("Failed to debug sorted tasks"))?;

                progress.set_message(format!("Executing {phase} rules").as_str());

                let task_result = rules::execute(progress, workspace.clone(), phase)
                    .with_context(|| format_context!("Failed to execute tasks"))?;

                update_secrets(console.clone(), workspace.clone())
                    .with_context(|| format_context!("while running checkout tasks"))?;

                evaluate_timer.resume();

                // In checkout mode, the workspace env mutates after executing rules.
                // Repopulate inherited vars to ensure the env is up-to-date for
                // subsequent module evaluations.
                {
                    let mut workspace_write = workspace.write();
                    workspace_write
                        .get_env_mut()
                        .repopulate_inherited_vars()
                        .with_context(|| {
                            format_context!(
                                "While populating inherited vars after executing checkout rules"
                            )
                        })?;

                    workspace_write
                        .evaluate_env_vars()
                        .context(format_context!("evaluating env vars"))?;

                    eval_workspace_env = workspace_write.get_frozen_env_vars();
                }

                if !task_result.new_modules.is_empty() {
                    logger.trace(format!("New Modules:{:?}", task_result.new_modules).as_str());
                }

                let mut new_modules = Vec::new();
                total_modules += task_result.new_modules.len();
                for module in task_result.new_modules {
                    let path_to_module = format!("{workspace_path}/{module}");
                    let content = std::fs::read_to_string(path_to_module.as_str())
                        .with_context(|| format_context!("Failed to read file {path_to_module}"))?;

                    new_modules.push((module, content));
                }

                // sorts the modules lexicographically by the filename from back to front.
                // push_front below will execute the modules in lexicographical order.
                new_modules.sort_by(|first, second| second.0.cmp(&first.0));
                logger.debug(
                    format!(
                        "Adding new modules: {:?}",
                        new_modules
                            .iter()
                            .map(|(name, _content)| name)
                            .collect::<Vec<_>>()
                    )
                    .as_str(),
                );

                for (module, content) in new_modules {
                    let hash = blake3::hash(content.as_bytes()).to_string();
                    if !known_modules.contains(&hash) {
                        logger.debug(format!("Pushing: {module} on front of queue").as_str());
                        known_modules.insert(hash);
                        module_queue.push_front((module, content.into(), Instant::now()));
                    }
                }
            }
            if let Some(progress) = progress.as_mut() {
                progress.set_finalize_lines(logger::make_finalize_line(
                    logger::FinalType::Completed,
                    progress.elapsed(),
                    "Checkout rules",
                ));
            }
        }
    }
    // Join any remaining parallel eval threads (non-checkout phase).
    for (n, h) in eval_handles.drain(..) {
        h.join()
            .map_err(|_| format_error!("eval thread panicked for {n}"))??;
    }
    drop(eval_modules_timer);

    if let Some(stardoc) = singleton::get_inspect_options().stardoc {
        let workspace = workspace.read();
        workspace
            .stardoc
            .generate(stardoc.as_ref())
            .with_context(|| format_context!("Failed to generate stardoc"))?;
    }

    let final_message = if phase == task::Phase::Checkout {
        // check if sysroot/bin/spaces exists
        if !std::path::Path::new("sysroot/bin/spaces").exists() {
            logger.warning(
                "sysroot/bin/spaces not found. Add a rule to checkout a compatible version of spaces to the workspace.",
            );
        }
        let workspace_folder = std::path::Path::new(workspace_path.as_ref())
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(workspace_path.as_ref());
        format!("created {workspace_folder}")
    } else {
        format!("evaluated {total_modules} modules")
    };

    eval_progress.set_finalize_lines(logger::make_finalize_line(
        logger::FinalType::Finished,
        eval_progress.elapsed(),
        final_message.as_str(),
    ));

    Ok(())
}

fn update_secrets(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
) -> anyhow::Result<()> {
    let secrets = {
        let read_workspace = workspace.read();
        read_workspace
            .get_secret_values()
            .context(format_context!("while getting secrets for checkout phase"))?
    };
    console.set_secrets(secrets);
    Ok(())
}

fn remove_expired_checkout_entry(
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
) -> anyhow::Result<()> {
    if metadata.file_type().is_symlink() {
        symlink::remove_symlink_auto(path).context(format_context!(
            "Failed to remove symlink {}",
            path.display()
        ))?;
    } else {
        std::fs::remove_file(path)
            .context(format_context!("Failed to remove file {}", path.display()))?;
    }

    Ok(())
}

fn execute_tasks(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    phase: task::Phase,
    target: Option<Arc<str>>,
    run_target: Arc<str>,
    modules: &[(Arc<str>, Arc<str>)],
) -> anyhow::Result<IsSaveBin> {
    let logger = star_logger(console.clone());
    if phase == task::Phase::Checkout || singleton::get_is_rescan() || workspace.read().is_dirty {
        logger.debug("saving JSON workspace settings");
        workspace
            .read()
            .settings
            .save_json()
            .context(format_context!("Failed to save settings"))?;

        workspace
            .read()
            .settings
            .save_bin()
            .context(format_context!("Failed to save settings"))?;
    }

    match phase {
        task::Phase::Run => {
            update_secrets(console.clone(), workspace.clone())
                .context(format_context!("while entering run phase"))?;
            {
                let _timer = telemetry::time_step("graph.sort");
                rules::update_target_dependency_graph(console.clone(), Some(run_target.clone()))
                    .context(format_context!(
                        "Failed to update run target dependency graph for {run_target}"
                    ))?;
            }

            {
                // apply args_env to workspace
                let args_env = singleton::get_args_env();
                workspace
                    .write()
                    .get_env_mut()
                    .insert_assign_from_args(&args_env);
            }

            logger.message("--Run Phase--");

            let digest = workspace
                .read()
                .settings
                .json
                .digest
                .clone()
                .unwrap_or_default();
            logger.message(format!("Workspace digest: {digest}").as_str());

            rules::debug_sorted_tasks(console.clone(), phase)
                .context(format_context!("Failed to debug sorted tasks"))?;

            let mut progress =
                console::Progress::new(console.clone(), "Executing tasks", Some(0), None);

            let execute_result = rules::execute(&mut progress, workspace.clone(), phase);

            rules::export_log_status(workspace.clone())
                .context(format_context!("Failed to export log status"))?;

            if execute_result.is_err() {
                let read_workspace = workspace.read();
                if read_workspace.is_any_digest_updated {
                    read_workspace
                        .save_bin(console.clone())
                        .context(format_context!("Failed to save bin settings"))?;
                }
            }

            let _new_modules =
                execute_result.context(format_context!("Failed to execute tasks"))?;
        }
        task::Phase::Inspect => {
            update_secrets(console.clone(), workspace.clone())
                .context(format_context!("while entering inspect phase"))?;
            logger.message("--Inspect Phase--");

            {
                let _timer = telemetry::time_step("graph.sort");
                rules::update_target_dependency_graph(console.clone(), target.clone()).context(
                    format_context!("Failed to update target dependency graph for {target:?}"),
                )?;
            }

            rules::debug_sorted_tasks(console.clone(), task::Phase::Checkout)
                .context(format_context!("Failed to debug sorted tasks"))?;
            rules::debug_sorted_tasks(console.clone(), task::Phase::Run)
                .context(format_context!("Failed to debug sorted tasks"))?;

            if let Some(query_command) = singleton::get_query_command() {
                if let query::QueryCommand::Search {
                    ref query,
                    deps,
                    checkout,
                    limit,
                } = query_command
                {
                    let index = rules::open_or_build_rule_search_index(&console, &workspace)
                        .context(format_context!("Failed to open or build rule search index"))?;
                    let terms: Vec<&str> = query.iter().map(Arc::as_ref).collect();
                    let hits = index.search(&utils::search_index::RuleSearchOptions {
                        query_terms: &terms,
                        include_checkout: checkout,
                        limit,
                    })?;

                    let matched_names: std::collections::HashSet<&str> =
                        hits.iter().map(|h| h.name.as_str()).collect();
                    let dep_config = query::QueryContextConfig {
                        compute_expanded_deps: deps,
                        compute_serialization: false,
                        compute_graph: false,
                    };

                    let mut checkout_rules = Vec::new();
                    if checkout {
                        for task in &rules::get_checkout_rules() {
                            if matched_names.contains(task.rule.name.as_ref()) {
                                checkout_rules.push(
                                    build_query_rule(
                                        console.clone(),
                                        &workspace,
                                        task,
                                        &dep_config,
                                    )
                                    .context(
                                        format_context!(
                                            "Failed to build QueryRule for {}",
                                            task.rule.name
                                        ),
                                    )?,
                                );
                            }
                        }
                    }

                    let mut run_rules = Vec::new();
                    for task in &rules::get_run_rules() {
                        if matched_names.contains(task.rule.name.as_ref()) {
                            run_rules.push(
                                build_query_rule(console.clone(), &workspace, task, &dep_config)
                                    .context(format_context!(
                                        "Failed to build QueryRule for {}",
                                        task.rule.name
                                    ))?,
                            );
                        }
                    }

                    let relative_invoked_path = workspace.read().relative_invoked_path.clone();
                    singleton::set_query_context(query::QueryContext {
                        checkout_rules,
                        run_rules,
                        checkout_git_tasks: Vec::new(),
                        assign_from_arg_env: Vec::new(),
                        command_line_store: Vec::new(),
                        relative_invoked_path,
                        graph: None,
                        search_hits: Some(hits),
                    });
                    return Ok(IsSaveBin::No);
                }

                let config = query_command.required_config();
                let ctx = build_query_context(console.clone(), workspace.clone(), &config)
                    .context(format_context!("Failed to build query context"))?;
                singleton::set_query_context(ctx);
                return Ok(IsSaveBin::No);
            }

            // if not filters and called from a relative path, filter on the relative path
            let inspect_options = singleton::get_inspect_options();
            let mut globs = inspect_options.filter_globs.clone();
            let relative_path = workspace.read().relative_invoked_path.clone();
            let mut strip_prefix = None;
            if globs.is_empty() && !relative_path.is_empty() {
                globs.insert(format!("+{relative_path}**").into());
                strip_prefix = Some(format!("//{relative_path}").into());
            }

            if let Some(markdown_path) = inspect_options.markdown {
                rules::export_tasks_as_mardown(&markdown_path)
                    .context(format_context!("Failed to export tasks as markdown"))?;
            } else if inspect_options.details {
                if let Some(target) = inspect_options.target {
                    let task = rules::get_task(target.as_ref())
                        .context(format_context!("Failed to get task {target}"))?;
                    let output = if inspect_options.json {
                        let mut json = serde_json::to_string_pretty(&task)
                            .context(format_context!("Failed to serialize task as JSON"))?;
                        json.push('\n');
                        json
                    } else {
                        serde_yaml::to_string(&task)
                            .context(format_context!("Failed to serialize task as YAML"))?
                    };
                    console.clone().raw(output.as_str())?;
                } else {
                    return Err(format_error!(
                        "Internal Error: details requires a rule to be specified"
                    ));
                }
            } else if inspect_options.checkout {
                let checkout_tasks = rules::get_checkout_rules();
                let checkout_repo_path_hint =
                    get_checkout_repo_path_from_checkout_rules(&checkout_tasks);
                let inspect_checkout_git_rules = build_checkout_git_tasks_from_members(
                    &workspace,
                    checkout_repo_path_hint.as_deref(),
                );

                let (assign_from_arg_env, command_line_store) =
                    collect_checkout_repro_args(&workspace);

                inspect_options
                    .execute_inspect_checkout(
                        console.clone(),
                        inspect_checkout_git_rules.as_slice(),
                        assign_from_arg_env.as_slice(),
                        command_line_store.as_slice(),
                    )
                    .context(format_context!("while inspecting checkout rules"))?;
            } else {
                //only show checkout if log level is message or higher
                let fuzzy_query_ref = inspect_options.fuzzy.as_deref();
                if console.get_level() <= console::Level::Message {
                    rules::show_tasks(
                        console.clone(),
                        workspace.clone(),
                        task::Phase::Checkout,
                        &globs,
                        strip_prefix.clone(),
                        fuzzy_query_ref,
                    )
                    .context(format_context!("Failed to show tasks"))?;
                }
                rules::show_tasks(
                    console.clone(),
                    workspace.clone(),
                    task::Phase::Run,
                    &globs,
                    strip_prefix,
                    fuzzy_query_ref,
                )
                .context(format_context!("Failed to show tasks"))?;
            }
        }
        task::Phase::Checkout => {
            update_secrets(console.clone(), workspace.clone())
                .context(format_context!("while entering post checkout phase"))?;
            logger.message("--Post Checkout Phase--");

            rules::export_log_status(workspace.clone())
                .context(format_context!("Failed to export log status"))?;

            {
                let _timer = telemetry::time_step("graph.sort");
                rules::update_target_dependency_graph(console.clone(), None).context(
                    format_context!("Failed to update target dependency graph for {target:?}"),
                )?;
            }

            // warn if any new branches don't match a git rule
            let new_branches = singleton::get_new_branches();
            for item in new_branches {
                if !rules::is_git_rule(item.as_ref()) {
                    logger.warning(
                        format!("Did not create new branch for {item}. Not a git rule").as_str(),
                    );
                }
            }

            {
                let mut workspace_write = workspace.write();
                let minimum_version = workspace_write.minimum_version.to_string();
                workspace_write.settings.json.minimum_version = Some(minimum_version.into());
            }

            workspace
                .write()
                .save_env_file(modules)
                .context(format_context!("Failed to save env file"))?;

            let read_workspace = workspace.read();
            logger.debug("saving JSON workspace settings");
            read_workspace
                .settings
                .save_json()
                .context(format_context!("Failed to save json settings"))?;

            logger.debug("saving BIN workspace settings");
            read_workspace
                .settings
                .save_bin()
                .context(format_context!("Failed to save bin settings"))?;

            read_workspace
                .finalize_store(console.clone())
                .context(format_context!("Failed to finalize store"))?;

            logger.debug("saving checkout store");
            read_workspace
                .settings
                .save_checkout_store()
                .context(format_context!("Failed to save checkout store"))?;
        }
        _ => {}
    }

    let is_checkout = phase == task::Phase::Checkout;
    let is_clean_or_checkout = target
        .map(|t| t.as_ref() == rule::CLEAN_RULE_NAME)
        .unwrap_or(is_checkout);

    if is_checkout {
        // Remove files from previous checkout that are no longer needed
        let extraneous_files = {
            let mut workspace_write_lock = workspace.write();
            workspace_write_lock.settings.get_extraneous_files()
        };

        for file in extraneous_files {
            let path = std::path::Path::new(file.as_ref());
            match std::fs::symlink_metadata(path) {
                Ok(metadata) => {
                    logger.info(format!("Expired, removing: {file}").as_str());
                    if let Err(err) = remove_expired_checkout_entry(path, &metadata) {
                        logger.warning(format!("Failed to remove: {file} because {err}").as_str());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    logger.warning(format!("Expired file already removed: {file}").as_str())
                }
                Err(err) => logger.warning(
                    format!("Failed to inspect expired file before removal: {file} because {err}")
                        .as_str(),
                ),
            }
        }

        workspace
            .read()
            .settings
            .save_checkout()
            .context(format_context!("Failed to save checkout settings"))?;
    }

    let is_save_bin = if workspace.read().is_bin_dirty || is_clean_or_checkout {
        if is_clean_or_checkout {
            logger.debug("cleaning workspace: forgetting inputs");
            workspace.write().settings.bin = ws::BinSettings::default();
        }
        IsSaveBin::Yes
    } else {
        IsSaveBin::No
    };

    Ok(is_save_bin)
}

fn build_query_rule(
    console: console::Console,
    workspace: &WorkspaceArc,
    task: &task::Task,
    config: &query::QueryContextConfig,
) -> anyhow::Result<query::QueryRule> {
    // Only compute expanded_deps if the config requires it
    let expanded_deps = if config.compute_expanded_deps {
        let mut progress = console::Progress::new(console.clone(), "query-deps", None, None);
        progress.set_message("inspecting workspace inputs");

        let (rule_dep_globs, direct_globs) = rules::collect_task_nested_glob_deps(task);

        let mut result: Vec<query::ExpandedDep> = Vec::new();

        // Each rule dependency lists its expanded target files nested underneath.
        for (dep_name, globs) in rule_dep_globs {
            let targets = if globs.is_empty() {
                Vec::new()
            } else {
                let files = workspace
                    .read()
                    .inspect_inputs(&mut progress, &globs, utils::changes::IsAllowNoEntries::Yes)
                    .context(format_context!(
                        "Failed to inspect dep target globs for query"
                    ))?;
                files
                    .into_iter()
                    .map(query::ExpandedDep::format_path)
                    .collect()
            };
            result.push(query::ExpandedDep {
                type_: query::ExpandedDepType::Rule,
                name: dep_name,
                targets,
            });
        }

        // Direct glob-file dependencies are listed flat (no nested targets).
        if !direct_globs.is_empty() {
            let files = workspace
                .read()
                .inspect_inputs(
                    &mut progress,
                    &direct_globs,
                    utils::changes::IsAllowNoEntries::Yes,
                )
                .context(format_context!("Failed to inspect deps globs for query"))?;
            for file in files {
                result.push(query::ExpandedDep {
                    type_: query::ExpandedDepType::File,
                    name: query::ExpandedDep::format_path(file),
                    targets: Vec::new(),
                });
            }
        }

        Some(result)
    } else {
        None
    };

    // Only compute serialization if the config requires it
    let (serialized_yaml, serialized_json) = if config.compute_serialization {
        let json = {
            let mut s = serde_json::to_string_pretty(task).context(format_context!(
                "Internal Error: failed to serialize task for query"
            ))?;
            s.push('\n');
            s
        };
        // Derive YAML from the JSON value to avoid silent serialization failures
        let yaml = {
            let json_val: serde_json::Value =
                serde_json::from_str(json.trim()).context(format_context!(
                    "Internal Error: failed to deserialize task for query (to json from str)"
                ))?;
            serde_yaml::to_string(&json_val).context(format_context!(
                "Internal Error: failed to serialize task for query (str to yaml)"
            ))?
        };
        (Some(yaml), Some(json))
    } else {
        (None, None)
    };

    Ok(query::QueryRule {
        rule: task.rule.clone(),
        source: labels::get_source_from_label(task.rule.name.as_ref()),
        expanded_deps,
        executor_markdown: task.executor.to_markdown(),
        serialized_yaml,
        serialized_json,
    })
}

fn get_checkout_repo_path_from_checkout_rules(checkout_tasks: &[task::Task]) -> Option<Arc<str>> {
    for task in checkout_tasks {
        if !task.rule.name.starts_with("//checkout:") {
            continue;
        }

        if let executor::Task::Git(git_task) = &task.executor {
            return Some(git_task.spaces_key.clone());
        }
    }

    None
}

fn build_checkout_git_tasks_from_members(
    workspace: &WorkspaceArc,
    checkout_repo_path_hint: Option<&str>,
) -> Vec<inspect::GitTask> {
    let (workspace_absolute_path, members) = {
        let ws_read = workspace.read();
        (
            ws_read.get_absolute_path(),
            ws_read.settings.json.members.clone(),
        )
    };

    let mut repo_entries: Vec<(Arc<str>, Arc<str>, bool)> = Vec::new();
    let mut seen_paths: HashSet<Arc<str>> = HashSet::new();

    for member_list in members.values() {
        for member in member_list {
            if !seen_paths.insert(member.path.clone()) {
                continue;
            }

            let member_path = if std::path::Path::new(member.path.as_ref()).is_absolute() {
                std::path::Path::new(member.path.as_ref()).to_path_buf()
            } else {
                std::path::Path::new(workspace_absolute_path.as_ref()).join(member.path.as_ref())
            };

            if !member_path.join(".git").exists() {
                continue;
            }

            let is_checkout_repo = checkout_repo_path_hint
                .map(|hint| member.path.as_ref() == hint)
                .unwrap_or(false);

            repo_entries.push((member.path.clone(), member.url.clone(), is_checkout_repo));
        }
    }

    repo_entries.sort_by(|a, b| a.0.cmp(&b.0));
    repo_entries
        .into_iter()
        .map(|(path, url, is_checkout_repo)| inspect::GitTask {
            url,
            spaces_key: path,
            is_checkout_repo,
        })
        .collect()
}

fn build_query_context(
    console: console::Console,
    workspace: WorkspaceArc,
    config: &query::QueryContextConfig,
) -> anyhow::Result<query::QueryContext> {
    let checkout_tasks = rules::get_checkout_rules();
    let run_tasks = rules::get_run_rules();

    let mut checkout_rules = Vec::new();

    for task in &checkout_tasks {
        checkout_rules.push(
            build_query_rule(console.clone(), &workspace, task, config).context(
                format_context!("Failed to build QueryRule for {}", task.rule.name),
            )?,
        );
    }

    let mut run_rules = Vec::new();
    for task in &run_tasks {
        run_rules.push(
            build_query_rule(console.clone(), &workspace, task, config).context(
                format_context!("Failed to build QueryRule for {}", task.rule.name),
            )?,
        );
    }

    let checkout_repo_path_hint = get_checkout_repo_path_from_checkout_rules(&checkout_tasks);
    let checkout_git_tasks =
        build_checkout_git_tasks_from_members(&workspace, checkout_repo_path_hint.as_deref());

    let relative_invoked_path = workspace.read().relative_invoked_path.clone();
    let graph = if config.compute_graph {
        Some(Arc::new(rules::get_graph()))
    } else {
        None
    };

    let (assign_from_arg_env, command_line_store) = collect_checkout_repro_args(&workspace);

    Ok(query::QueryContext {
        checkout_rules,
        run_rules,
        checkout_git_tasks,
        assign_from_arg_env,
        command_line_store,
        relative_invoked_path,
        graph,
        search_hits: None,
    })
}

/// Extract the `--env=KEY=VALUE` and `--store=KEY=VALUE` arguments that were
/// supplied on the original `spaces checkout` / `checkout-repo` / `co` command
/// line so the `query checkout` subcommand can reproduce the workspace.
///
/// - `--env` args are stored as `Value::AssignFromArg` in the workspace env
///   (saved to `env.spaces.star`).
/// - `--store` args are stored under the synthetic `//` entry of the
///   checkout store (saved to `.spaces/store.spaces.json`).
type CheckoutReproArgs = Vec<(Arc<str>, Arc<str>)>;

fn collect_checkout_repro_args(workspace: &WorkspaceArc) -> (CheckoutReproArgs, CheckoutReproArgs) {
    let ws_read = workspace.read();

    let mut assign_from_arg_env: Vec<(Arc<str>, Arc<str>)> = ws_read
        .get_env()
        .vars
        .iter()
        .filter_map(|var| match &var.value {
            environment::Value::AssignFromArg(value) => Some((var.name.clone(), value.clone())),
            _ => None,
        })
        .collect();
    assign_from_arg_env.sort_by(|a, b| a.0.cmp(&b.0));

    let mut command_line_store: Vec<(Arc<str>, Arc<str>)> = ws_read
        .settings
        .checkout_store
        .entries
        .get("//" as &str)
        .map(|entry| {
            entry
                .values
                .iter()
                .map(|(key, value)| {
                    let value_str: Arc<str> = match value {
                        serde_json::Value::String(s) => s.as_str().into(),
                        other => other.to_string().into(),
                    };
                    (key.clone(), value_str)
                })
                .collect()
        })
        .unwrap_or_default();
    command_line_store.sort_by(|a, b| a.0.cmp(&b.0));

    (assign_from_arg_env, command_line_store)
}

pub fn run_starlark_modules(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    modules: Vec<(Arc<str>, Arc<str>)>,
    phase: task::Phase,
    target: Option<Arc<str>>,
    is_execute_tasks: IsExecuteTasks,
) -> anyhow::Result<()> {
    let logger = star_logger(console.clone());
    let is_dirty = workspace.read().is_dirty;
    let is_always_evaluate = workspace.read().settings.bin.is_always_evaluate;
    let phase_name = phase.to_string();
    let mut evaluate_timer = telemetry::time_evaluate(phase_name.as_str());

    let (run_target, is_save_bin) =
        if is_dirty || is_always_evaluate || phase == task::Phase::Checkout {
            if is_always_evaluate {
                logger.message("always evaluate modules enabled");
            } else if is_dirty {
                logger.message("workspace is dirty");
            } else {
                logger.message("always evaluate during checkout/sync");
            }
            evaluate_starlark_modules_with_timer(
                console.clone(),
                workspace.clone(),
                &modules,
                phase,
                &mut evaluate_timer,
            )?;

            logger.message("Inserting //:setup, //:all, //:test, //:clean rules");
            let run_target = {
                let _timer = telemetry::time_step("eval.insert_builtin_rules");
                insert_setup_and_all_rules(workspace.clone(), target.clone())
                    .context(format_context!("failed to insert run all"))?
            };

            evaluate_timer.pause();

            // after checkout, the dependencies need to be inserted for run rules
            {
                let _timer = telemetry::time_step("graph.build");
                rules::update_depedency_graph(console.clone(), Some(workspace.clone()), phase)
                    .context(format_context!("Failed to update dependency graph"))?;
            }

            // sorts all rules and hashes each rule definition in dependency order
            {
                let _timer = telemetry::time_step("graph.digest_rules");
                rules::update_tasks_digests(console.clone(), workspace.clone())
                    .context(format_context!("updating digests"))?;
            }

            (run_target, IsSaveBin::Yes)
        } else {
            logger.message("workspace is clean");
            let needs_graph = match is_execute_tasks {
                IsExecuteTasks::No => rules::NeedsGraph::No,
                IsExecuteTasks::Yes => rules::NeedsGraph::Yes(phase),
            };
            {
                let _timer = telemetry::time_step("eval.import_cached_rules");
                rules::import_tasks_from_workspace_settings(
                    console.clone(),
                    workspace.clone(),
                    needs_graph,
                )
                .context(format_context!("importing tasks"))?;
            }
            evaluate_timer.pause();
            logger.trace(format!("tasks {}", rules::get_pretty_tasks()).as_str());
            (
                target.clone().unwrap_or(rule::ALL_RULE_NAME.into()),
                IsSaveBin::No,
            )
        };

    let is_save_bin = if is_execute_tasks == IsExecuteTasks::Yes {
        evaluate_timer.resume();
        workspace
            .write()
            .evaluate_env_vars()
            .context(format_context!("evaluating env vars"))?;
        drop(evaluate_timer);

        execute_tasks(
            console.clone(),
            workspace.clone(),
            phase,
            target,
            run_target,
            modules.as_slice(),
        )
        .context(format_context!("executing tasks"))?
    } else {
        drop(evaluate_timer);
        is_save_bin
    };

    if is_save_bin == IsSaveBin::Yes {
        logger.debug("saving BIN workspace settings");
        workspace
            .read()
            .save_bin(console.clone())
            .context(format_context!("Failed to save bin settings"))?;
    }

    Ok(())
}

fn resolve_exec_script_module_name(name: Arc<str>) -> Arc<str> {
    let path = std::path::Path::new(name.as_ref());
    if path.exists()
        && let Ok(canonical_path) = path.canonicalize()
    {
        return canonical_path.to_string_lossy().into();
    }

    name
}

pub fn run_starlark_script(name: Arc<str>, script: Arc<str>) -> anyhow::Result<()> {
    let resolved_name = resolve_exec_script_module_name(name);

    // load SPACES_WORKSPACE from env
    let workspace = std::env::var(ws::SPACES_WORKSPACE_ENV_VAR)
        .unwrap_or(".".to_string())
        .into();

    let _ = evaluate_module(
        None,
        workspace,
        ModuleEvalParams {
            globals_config: GlobalsConfig::StarStd,
            name: resolved_name.clone(),
            content: script,
            checkout_state_digest: Arc::from(""),
        },
        Arc::new(HashMap::new()),
        None,
        Arc::new(mtarget::LoadResultCache::new()),
    )
    .map_err(|e| format_error!("Failed to evaluate module {resolved_name}: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{LoadCycleState, remove_expired_checkout_entry, resolve_exec_script_module_name};

    #[test]
    fn resolves_existing_relative_script_path_to_absolute_path() -> anyhow::Result<()> {
        let tempdir = tempfile::tempdir_in(std::env::current_dir()?)?;
        let script_path = tempdir.path().join("script.star");
        std::fs::write(&script_path, "x = 1\n")?;

        let cwd = std::env::current_dir()?;
        let relative_script_path = script_path.strip_prefix(&cwd).unwrap().to_string_lossy();
        let resolved_name =
            resolve_exec_script_module_name(relative_script_path.to_string().into());
        let expected = script_path.canonicalize()?.to_string_lossy().to_string();

        assert_eq!(resolved_name.as_ref(), expected);
        Ok(())
    }

    #[test]
    fn load_cycle_state_reports_cycle_from_repeated_module() {
        let mut state = LoadCycleState::default();
        state.push("a.star".into());
        state.push("b.star".into());
        state.push("c.star".into());

        let cycle = state.get_cycle("b.star").unwrap();
        let cycle_paths: Vec<&str> = cycle
            .iter()
            .map(|module_name| module_name.as_ref())
            .collect();

        assert_eq!(cycle_paths, vec!["b.star", "c.star", "b.star"]);
    }

    #[test]
    fn load_cycle_state_returns_none_when_module_not_in_stack() {
        let mut state = LoadCycleState::default();
        state.push("a.star".into());
        state.push("b.star".into());

        assert!(state.get_cycle("missing.star").is_none());
    }

    #[test]
    fn removes_regular_file() -> anyhow::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let file_path = tempdir.path().join("regular-file.txt");
        std::fs::write(&file_path, "content")?;

        let metadata = std::fs::symlink_metadata(&file_path)?;
        remove_expired_checkout_entry(&file_path, &metadata)?;

        assert!(std::fs::symlink_metadata(&file_path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn removes_dangling_symlink() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let tempdir = tempfile::tempdir()?;
        let source_path = tempdir.path().join("source.txt");
        let symlink_path = tempdir.path().join("symlink.txt");

        std::fs::write(&source_path, "content")?;
        symlink(&source_path, &symlink_path)?;
        std::fs::remove_file(&source_path)?;

        let metadata = std::fs::symlink_metadata(&symlink_path)?;
        remove_expired_checkout_entry(&symlink_path, &metadata)?;

        assert!(std::fs::symlink_metadata(&symlink_path).is_err());
        Ok(())
    }
}
