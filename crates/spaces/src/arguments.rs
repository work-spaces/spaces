use crate::{
    about, co, completions, docs, evaluator, rules, runner, singleton, sync, task, telemetry,
    tools, workspace,
};
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
use std::{io::IsTerminal, sync::Arc};
use utils::{ci, features, git, logger, logs, metrics_log, shell, store, version};

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Level {
    Trace,
    Debug,
    Message,
    Info,
    App,
    Passthrough,
    Warning,
    Error,
}

impl From<Level> for console::Level {
    fn from(level: Level) -> Self {
        match level {
            Level::Trace => console::Level::Trace,
            Level::Debug => console::Level::Debug,
            Level::Message => console::Level::Message,
            Level::Info => console::Level::Info,
            Level::App => console::Level::App,
            Level::Passthrough => console::Level::Passthrough,
            Level::Warning => console::Level::Warning,
            Level::Error => console::Level::Error,
        }
    }
}

#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
pub struct Arguments {
    #[arg(short, long, default_value = "app")]
    pub verbosity: Level,
    /// Dont show progress bars
    #[arg(long)]
    pub hide_progress_bars: bool,
    /// Show elapsed time - use with --verbosity=debug to instrument spaces performance
    #[arg(long)]
    pub show_elapsed_time: bool,
    /// If this is passed, info.is_ci() returns true in scripts.
    #[arg(long)]
    ci: bool,
    /// Disables creating log files
    #[arg(long)]
    disable_logs: bool,
    /// Rescan the workspace for *spaces.star files
    #[arg(long)]
    rescan: bool,
    /// Create per-rule digest reports under `.spaces/digests` when running rules.
    #[arg(long)]
    create_digest_reports: bool,
    /// Write a diagnostic trace to the run log folder (overrides `tracing-*` features)
    #[arg(long)]
    trace_level: Option<logger::TraceLevel>,
    /// Advanced: tracing EnvFilter directives (overrides --trace-level)
    #[arg(long, env = "SPACES_ENV_TRACE_FILTER")]
    trace_filter: Option<String>,
    /// Write the trace to this file instead of the run log folder (implies --trace-level=debug if no level is given)
    #[arg(long, value_hint = ValueHint::FilePath)]
    trace_file: Option<String>,
    #[command(subcommand)]
    commands: Commands,
}

fn handle_verbosity(
    console: console::Console,
    level: console::Level,
    is_ci: bool,
    disable_logs: bool,
    rescan: bool,
    is_hide_progress_bars: bool,
    show_elapsed_time: bool,
) {
    singleton::set_rescan(rescan);
    singleton::set_logging_disabled(disable_logs);
    console.set_level(level);
    if is_ci {
        singleton::set_ci(true);
        if level == console::Level::App {
            console.set_level(console::Level::Message);
        }
        console.set_is_show_progress_bars(false);
        console.set_is_show_elapsed_time(true);
        console.set_is_tty(false);
    } else {
        console.set_is_show_progress_bars(!is_hide_progress_bars);
        console.set_is_show_elapsed_time(show_elapsed_time);
    }
}

fn execute_script(filename: Arc<str>, input_contents: String) -> anyhow::Result<()> {
    evaluator::run_starlark_script(filename.clone(), input_contents.into()).map_err(|err| {
        let stdout_console = console::Console::new_stdout(console::Verbosity::default())
            .unwrap_or_else(|_| console::Console::new_null());

        let is_running_in_rule = std::env::var(utils::environment::SPACES_ENV_RUNNING_AS_A_RULE)
            .map(|value| value == "ON")
            .unwrap_or(false);

        logger::show_error(
            stdout_console,
            err.chain().map(|e| e.to_string()).collect(),
            logger::ShowBacktrace::No,
            logger::StripSourceLocation::Yes,
            if is_running_in_rule {
                logger::ShowFailedBanner::No
            } else {
                logger::ShowFailedBanner::Yes
            },
        );
        anyhow::anyhow!("{filename} failed\n{err:?}")
    })?;

    let exit_code = starstd::script::get_exit_code();
    if exit_code != 0 {
        std::process::exit(exit_code);
    }

    Ok(())
}

pub fn execute() -> anyhow::Result<()> {
    if std::env::args().len() == 1 {
        if !std::io::stdin().is_terminal() {
            let mut stdin_contents = String::new();
            use std::io::Read;
            std::io::stdin().read_to_string(&mut stdin_contents)?;
            return execute_script("<stdin>".into(), stdin_contents);
        }

        return Err(format_error!(
            "Use `spaces help` for details or pipe a script to standard input"
        ));
    }

    if std::env::args().len() >= 2 {
        let filename: Arc<str> = std::env::args().nth(1).unwrap().into();
        let input = std::path::Path::new(filename.as_ref());
        if input.exists() && input.extension().unwrap_or_default() == "star" {
            starstd::script::set_args(std::env::args().skip(1).collect());
            let input_contents = std::fs::read_to_string(input)
                .context(format_context!("Failed to read input file {input:?}"))?;
            return execute_script(filename, input_contents);
        }
    }

    let args = Arguments::parse();
    let Arguments {
        verbosity,
        hide_progress_bars,
        show_elapsed_time,
        ci,
        disable_logs,
        rescan,
        create_digest_reports,
        trace_level,
        trace_filter,
        trace_file,
        commands,
    } = args;

    let stdout_console = console::Console::new_stdout(console::Verbosity {
        level: verbosity.into(),
        ..Default::default()
    })?;
    let null_console = console::Console::new_null();

    let effective_console = if matches!(commands, Commands::RunLsp { .. }) {
        &null_console
    } else {
        // terminate immediately if ctrl+c is received twice
        use signal_hook::consts::SIGINT;
        let term_now = Arc::new(std::sync::atomic::AtomicBool::new(false));
        signal_hook::flag::register_conditional_shutdown(SIGINT, 1, Arc::clone(&term_now))?;
        signal_hook::flag::register(SIGINT, Arc::clone(&term_now))?;

        stdout_console.set_is_tty(std::io::stdout().is_terminal());

        &stdout_console
    };

    handle_verbosity(
        effective_console.clone(),
        verbosity.into(),
        ci,
        disable_logs,
        rescan,
        hide_progress_bars,
        show_elapsed_time,
    );
    singleton::set_is_create_digest_reports(create_digest_reports);

    let _ = console::bootstrap::set_default_width(console::bootstrap::default_width_for_terminal(
        effective_console.is_tty(),
    ));

    let trace_level = if trace_file.is_some() && trace_filter.is_none() {
        Some(trace_level.unwrap_or(logger::TraceLevel::Debug))
    } else {
        trace_level
    };
    if let Err(error) = logger::init_tracing(logger::TraceOptions {
        level: trace_level,
        env_level: features::Features::new().get_trace_level(),
        filter: trace_filter.map(Into::into),
        file: trace_file.map(Into::into),
    }) {
        logger::Logger::new(effective_console.clone(), "tracing".into())
            .warning(format!("Tracing is disabled: {error:#}").as_str());
    }

    let refresh_handle = effective_console.start_refresh_thread();

    // The LSP server is long-lived; metrics are per-invocation. The metrics viewer
    // doesn't record metrics about itself.
    let telemetry_command =
        if matches!(commands, Commands::RunLsp { .. } | Commands::Metrics { .. }) {
            None
        } else {
            telemetry::init();
            let command_name: &'static str = (&commands).into();
            let targets: Vec<Arc<str>> = match &commands {
                Commands::Run { target, .. } | Commands::Inspect { target, .. } => {
                    target.iter().cloned().collect()
                }
                _ => Vec::new(),
            };
            Some((command_name, targets, std::time::Instant::now()))
        };

    let is_show_run_summary = matches!(
        commands,
        Commands::Run { .. }
            | Commands::Checkout { .. }
            | Commands::CheckoutRepo { .. }
            | Commands::Co { .. }
            | Commands::Sync { .. }
    );
    let result = execute_command(commands, effective_console.clone());
    let is_ok = result.is_ok();
    {
        let deferred_warnings = utils::logger::get_deferred_warnings();
        if !deferred_warnings.is_empty() {
            for warning in deferred_warnings {
                let _ = effective_console.log(console::Level::Warning, warning.as_ref());
            }
        }
    }

    utils::logger::show_deferred_errors(effective_console.clone());

    let result = if let Err(error) = result {
        let verbosity_level = effective_console.get_level();
        let args = std::env::args().collect::<Vec<String>>();
        singleton::process_anyhow_error(error);
        let error_chain = singleton::get_error_chain();
        let error_report = singleton::get_report_error_mode();
        let show_backtrace = if error_report == singleton::ErrorReport::Full
            || verbosity_level <= console::Level::Message
        {
            logger::ShowBacktrace::Yes
        } else {
            logger::ShowBacktrace::No
        };
        let strip_source_location = if matches!(
            verbosity_level,
            console::Level::Debug | console::Level::Trace
        ) {
            logger::StripSourceLocation::No
        } else {
            logger::StripSourceLocation::Yes
        };

        match error_report {
            singleton::ErrorReport::None => (),
            singleton::ErrorReport::One | singleton::ErrorReport::Full => logger::show_error(
                effective_console.clone(),
                error_chain,
                show_backtrace,
                strip_source_location,
                logger::ShowFailedBanner::Yes,
            ),
        };

        let _ = effective_console.error("While executing", args.join(" "));
        Err(anyhow::anyhow!("execution failed"))
    } else {
        Ok(())
    };

    if let Some((command_name, targets, start_time)) = telemetry_command {
        let elapsed = start_time.elapsed();
        // Must run before `finish_telemetry()`, which drains the samples.
        if is_show_run_summary && is_ok {
            telemetry::show_run_summary(effective_console, elapsed);
        }
        finish_telemetry(effective_console, command_name, &targets, is_ok, elapsed);
    }

    let is_tracing_enabled = logger::is_tracing_enabled();
    if let Some(trace_path) = logger::shutdown_tracing() {
        let _ = effective_console.log(
            console::Level::Message,
            format!("trace written to {trace_path}").as_str(),
        );
    } else if is_tracing_enabled {
        let _ = effective_console.log(
            console::Level::Message,
            "trace discarded: not running in a workspace, use --trace-file=<path> to capture it",
        );
    }

    effective_console.shutdown_refresh_thread();
    let _ = refresh_handle.join();
    effective_console.finalize();

    result
}

fn finish_telemetry(
    console: &console::Console,
    command_name: &'static str,
    targets: &[Arc<str>],
    is_ok: bool,
    elapsed: std::time::Duration,
) {
    let status = if is_ok {
        telemetry::Status::Ok
    } else {
        telemetry::Status::Err
    };
    let status_label: &'static str = status.into();
    let ci_label = if singleton::get_is_ci() {
        "true"
    } else {
        "false"
    };

    metrics::counter!(
        telemetry::USAGE_COMMAND,
        "command" => command_name,
        "status" => status_label,
        "ci" => ci_label
    )
    .increment(1);
    for target in targets {
        metrics::counter!(
            telemetry::USAGE_TARGET,
            "command" => command_name,
            "target" => target.clone()
        )
        .increment(1);
    }
    metrics::histogram!(telemetry::PERF_COMMAND_DURATION, "command" => command_name)
        .record(elapsed);

    let Some(report) = telemetry::finish(command_name, status) else {
        return;
    };
    for path in report.written {
        let _ = console.log(
            console::Level::Debug,
            format!("metrics appended to {}", path.display()).as_str(),
        );
    }
    for error in report.errors {
        let _ = console.log(
            console::Level::Debug,
            format!("Failed to write metrics: {error:#}").as_str(),
        );
    }
}

fn is_in_workspace() -> anyhow::Result<bool> {
    let current_working_directory = workspace::get_current_working_directory()
        .context(format_context!("while getting current working directory"))?;

    Ok(workspace::Workspace::find_workspace_root(current_working_directory.as_ref()).is_ok())
}

fn is_workspace_rules_cache_fresh(json_settings: &utils::ws::JsonSettings) -> bool {
    if json_settings.is_scanned != Some(true) {
        return false;
    }

    for module_path in &json_settings.scanned_modules {
        if !std::path::Path::new(module_path.as_ref()).exists() {
            return false;
        }
    }

    let Ok(bin_settings) = utils::ws::BinSettings::load(utils::ws::BIN_SETTINGS_FILE_NAME) else {
        return false;
    };

    if bin_settings.is_always_evaluate
        || bin_settings.star_files.is_empty()
        || bin_settings.env_json.is_empty()
        || bin_settings.tasks_json.is_empty()
    {
        return false;
    }

    for (module_path, bin_detail) in &bin_settings.star_files {
        let mod_path = std::path::Path::new(module_path.as_ref());
        if !mod_path.exists() {
            return false;
        }
        let modified = utils::changes::get_modified_time(mod_path.metadata());
        if utils::changes::is_modified(modified, bin_detail.modified) {
            return false;
        }
    }

    true
}

fn execute_query_command(
    command: utils::query::QueryCommand,
    effective_console: console::Console,
) -> anyhow::Result<()> {
    singleton::set_execution_phase(task::Phase::Inspect);
    if let utils::query::QueryCommand::Search {
        query,
        deps,
        checkout,
        limit,
    } = &command
    {
        if *limit == 0 {
            return Err(format_error!("--limit must be greater than 0"));
        }

        telemetry::record_search(telemetry::SearchScope::Rules, query);

        // Fast path: when `--deps` is not requested, `--rescan` is not set, and the
        // workspace rule inputs are still fresh against persisted settings, serve the
        // query directly from the cached rules search index without evaluating Starlark.
        if !*deps
            && !singleton::get_is_rescan()
            && let Ok(json_settings) = utils::ws::JsonSettings::load(utils::ws::SETTINGS_FILE_NAME)
            && is_workspace_rules_cache_fresh(&json_settings)
            && let Some(digest) = json_settings.rules_digest.as_deref()
            && let Ok(Some(index)) = utils::search_index::RuleSearchIndex::open_if_fresh(
                &utils::ws::get_rules_search_index_path(),
                digest,
            )
        {
            let terms: Vec<&str> = query.iter().map(Arc::as_ref).collect();
            let hits = index.search(&utils::search_index::RuleSearchOptions {
                query_terms: &terms,
                include_checkout: *checkout,
                limit: *limit,
            })?;
            utils::query::emit_rule_search_hits(&effective_console, query, &hits)?;
            return Ok(());
        }
    }
    singleton::set_query_command(command.clone());

    // When exporting stardoc, reuse the inspect --stardoc pipeline:
    // set_rescan forces re-evaluation (clears cached hashes → is_dirty=true)
    // so evaluate_starlark_modules runs and collects per-module docs, then
    // calls workspace.stardoc.generate(path) before execute_tasks returns.
    if let Some(stardoc_path) = command.export_stardoc_path() {
        singleton::set_rescan(true);
        singleton::set_inspect_options(utils::inspect::Options {
            stardoc: Some(stardoc_path),
            ..Default::default()
        });
    }

    if effective_console.get_level() > console::Level::Info {
        effective_console.set_level(console::Level::Info);
    }

    runner::run_starlark_modules_in_workspace(
        effective_console.clone(),
        task::Phase::Inspect,
        None,
        workspace::IsClearInputs::No,
        runner::RunWorkspace::Target(None, vec![]),
        runner::IsCreateLockFile::No,
        runner::IsExecuteTasks::Yes,
    )
    .context(format_context!("while loading workspace for query"))?;

    let ctx = singleton::take_query_context()
        .ok_or_else(|| format_error!("Internal error: query context was not built"))?;

    command
        .execute(effective_console, &ctx)
        .context(format_context!("while executing query command"))?;

    Ok(())
}

fn execute_query_co_command(
    command: utils::co::QueryCoCommand,
    effective_console: console::Console,
) -> anyhow::Result<()> {
    if effective_console.get_level() > console::Level::Info {
        effective_console.set_level(console::Level::Info);
    }

    if let utils::co::QueryCoCommand::Search { keywords, .. } = &command {
        telemetry::record_search(telemetry::SearchScope::Workflows, keywords);
    }

    command
        .execute(effective_console)
        .context(format_context!("while executing query-co command"))?;

    Ok(())
}

fn execute_command(command: Commands, effective_console: console::Console) -> anyhow::Result<()> {
    match command {
        Commands::Checkout {
            name,
            local_clone,
            env,
            store,
            new_branch,
            script,
            workflow,
            wf,
            create_lock_file,
            force_install_tools,
            keep_workspace_on_failure,
            lock,
        } => {
            let local_clone = if local_clone {
                git::LocalClone::Yes
            } else {
                git::LocalClone::No
            };
            singleton::set_is_checkout();
            singleton::set_local_clone(local_clone);
            co::checkout_workflow(
                effective_console,
                name,
                utils::co::CheckoutWorkflowArgs {
                    script,
                    workflow,
                    wf,
                },
                utils::co::CheckoutArgs {
                    env,
                    store,
                    store_for_docstring: None,
                    new_branch,
                    create_lock_file,
                    force_install_tools,
                    keep_workspace_on_failure,
                    local_clone,
                    lock,
                },
            )
            .context(format_context!("While checking out workflow"))?;
        }
        Commands::CheckoutRepo {
            name,
            rule_name,
            url,
            rev,
            clone,
            local_clone,
            env,
            store,
            new_branch,
            create_lock_file,
            force_install_tools,
            keep_workspace_on_failure,
            lock,
            locked,
            locked_by_rev_timestamp,
            sparse_mode,
            sparse_list,
        } => {
            let local_clone = if local_clone {
                git::LocalClone::Yes
            } else {
                git::LocalClone::No
            };
            singleton::set_execution_phase(task::Phase::Checkout);
            singleton::set_is_checkout();
            singleton::set_local_clone(local_clone);
            if locked {
                singleton::set_use_locks();
            }
            if locked_by_rev_timestamp {
                singleton::set_locked_by_rev_timestamp();
            }

            let is_ci = singleton::get_is_ci().into();
            let group_name = format!("Spaces Checkout Repo {url}");
            ci::in_github_group(
                effective_console.clone(),
                is_ci,
                group_name.as_str(),
                move || {
                    let sparse_checkout = sparse_mode.map(|mode| git::SparseCheckout {
                        mode,
                        list: sparse_list,
                    });

                    co::checkout_repo(
                        effective_console.clone(),
                        name,
                        utils::co::CheckoutRepoArgs {
                            rule_name,
                            url,
                            rev,
                            clone,
                            sparse_checkout,
                            locked_by_rev_timestamp,
                        },
                        utils::co::CheckoutArgs {
                            env,
                            store,
                            store_for_docstring: None,
                            new_branch,
                            create_lock_file,
                            force_install_tools,
                            keep_workspace_on_failure,
                            local_clone,
                            lock,
                        },
                    )
                    .context(format_context!("while checking out repo"))
                },
            )?;
        }
        Commands::Co { args } => {
            let local_clone = if args.local_clone {
                git::LocalClone::Yes
            } else {
                git::LocalClone::No
            };
            singleton::set_is_checkout();
            singleton::set_local_clone(local_clone);
            if args.locked {
                singleton::set_use_locks();
            }
            let (checkout_map, checkout_file_path) =
                utils::co::Checkout::load().context(format_context!("Failed to load co file"))?;

            let mut checkout = checkout_map.get(&args.checkout).cloned().ok_or_else(|| {
                utils::co::get_checkout_not_found_error(
                    args.checkout.clone(),
                    &checkout_map,
                    checkout_file_path.as_path(),
                )
            })?;

            checkout
                .apply_overrides(&args)
                .context(format_context!("while applying co overrides"))?;

            if args.locked_by_rev_timestamp {
                if !matches!(checkout, utils::co::Checkout::Repo(_)) {
                    return Err(format_error!(
                        "--locked-by-rev-timestamp is only supported for Repo entries in co.spaces.toml"
                    ));
                }
                singleton::set_locked_by_rev_timestamp();
            }

            co::checkout_co(
                checkout,
                effective_console,
                args.name,
                args.keep_workspace_on_failure,
                args.lock,
                args.locked_by_rev_timestamp,
            )
            .context(format_context!("while checking out repo"))?;
        }
        Commands::Sync { args } => {
            let sync::SyncArgs {
                env,
                store,
                no_store,
                no_lock,
                dev_branch,
                new_branch,
                no_dev_branch,
                stash,
                allow_dirty,
                skip_pre_evaluation,
                merge,
                no_rebase_repo,
                no_rebase,
                no_update_branches,
                dev_branch_base,
                no_dev_branch_base,
                dry_run,
                skip_evaluation,
                locked,
            } = args;
            singleton::set_execution_phase(task::Phase::Checkout);

            if shell::is_spaces_shell() {
                return Err(format_error!("Exit the spaces shell to run `spaces sync`"));
            }

            singleton::set_args_env(env).context(format_context!(
                "while setting environment variables for sync"
            ))?;

            singleton::set_args_store(store)
                .context(format_context!("while setting store values for sync"))?;

            singleton::set_args_store_removals(no_store);

            let skip_pre_evaluation_enabled = allow_dirty || skip_pre_evaluation;
            let effective_no_rebase = no_rebase || no_update_branches;

            if skip_pre_evaluation_enabled
                && (!merge.is_empty()
                    || !no_rebase_repo.is_empty()
                    || effective_no_rebase
                    || !dev_branch_base.is_empty()
                    || !new_branch.is_empty())
            {
                return Err(format_error!(
                    "`--skip-pre-evaluation` (or deprecated `--allow-dirty`) cannot be combined with:\n  - `--merge`\n  - `--no-rebase`\n  - `--no-update-branches`\n  - `--no-rebase-repo`\n  - `--dev-branch-base`\n  - `--new-branch`"
                ));
            }

            // Add any dev branches specified by the command line
            if !dev_branch.is_empty() || !new_branch.is_empty() {
                let mut new_branches = singleton::get_new_branches();
                new_branches.extend(dev_branch.iter().cloned());
                new_branches.extend(new_branch.iter().cloned());
                singleton::set_new_branches(new_branches);
            }

            // Remove any dev branches specified by --no-dev-branch
            if !no_dev_branch.is_empty() {
                let mut removed_branches = singleton::get_removed_branches();
                removed_branches.extend(no_dev_branch);
                singleton::set_removed_branches(removed_branches);
            }

            singleton::set_rescan(true);
            singleton::set_is_sync();
            singleton::set_sync_options(singleton::SyncOptions {
                stash,
                force: skip_pre_evaluation_enabled,
                merge_repos: merge,
                no_rebase_repos: no_rebase_repo,
                no_rebase: effective_no_rebase,
                no_update_branches,
                dev_branch_bases: dev_branch_base,
                no_dev_branch_bases: no_dev_branch_base,
                dev_branch_repos: dev_branch,
                new_branch_repos: new_branch,
                dry_run,
                skip_evaluation,
                no_locks: no_lock,
            });

            if locked {
                singleton::set_use_locks();
            }

            runner::run_starlark_modules_in_workspace(
                effective_console,
                task::Phase::Checkout,
                None,
                workspace::IsClearInputs::Yes,
                runner::RunWorkspace::Target(None, vec![]),
                runner::IsCreateLockFile::No,
                runner::IsExecuteTasks::Yes,
            )
            .context(format_context!(
                "while running starlark modules in workspace"
            ))?;
        }

        Commands::Foreach { mode } => {
            // Extract command_args from the mode

            let (for_each_repo, command_args) = match &mode {
                ForEachMode::Repo { command_args } => (runner::ForEachRepo::Repo, command_args),
                ForEachMode::Branch { command_args } => (runner::ForEachRepo::Branch, command_args),
                ForEachMode::DevBranch { command_args } => {
                    (runner::ForEachRepo::DevBranch, command_args)
                }
                ForEachMode::DirtyBranch { command_args } => {
                    (runner::ForEachRepo::DirtyBranch, command_args)
                }
            };

            if command_args.is_empty() {
                return Err(format_error!(
                    "No command provided to run on each repo. Pass after ` -- `."
                ));
            }

            runner::foreach_repo(
                effective_console,
                runner::RunWorkspace::Target(None, vec![]),
                for_each_repo,
                command_args,
            )
            .context(format_context!("while running command in each repo"))?;
        }

        Commands::Shell {
            path,
            completions,
            all_targets,
            sandbox,
        } => {
            singleton::set_execution_phase(task::Phase::Inspect);
            if shell::is_spaces_shell() {
                return Err(format_error!("Already running in a `spaces shell`"));
            }
            let completions_command = if completions {
                let has_help = if all_targets {
                    rules::HasHelp::No
                } else {
                    rules::HasHelp::Yes
                };

                Some((Arguments::command(), has_help))
            } else {
                None
            };

            runner::run_shell_in_workspace(
                effective_console,
                path,
                completions_command,
                sandbox.into(),
            )
            .context(format_context!("while running user shell"))?;
        }

        Commands::RunLsp {} => {
            #[cfg(feature = "lsp-debug")]
            {
                // Open (or create) a log file for append
                let log_file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(".spaces/lsp.log")?;

                // Redirect the process's stderr to this file
                use std::os::fd::IntoRawFd;
                let fd = log_file.into_raw_fd();
                unsafe {
                    libc::dup2(fd, libc::STDERR_FILENO);
                }
            }

            singleton::enable_lsp_mode();
            starstd::enable_lsp_mode();

            runner::run_lsp(effective_console).context(format_context!("during runner sync"))?;
        }

        Commands::Run {
            target,
            env,
            forget_inputs,
            skip_deps,
            extra_rule_args,
        } => {
            singleton::set_execution_phase(task::Phase::Run);

            if target.is_none() && skip_deps {
                return Err(format_error!(
                    "Skipping dependencies is only allowed when a target is specified."
                ));
            }

            if target.is_none() && !extra_rule_args.is_empty() {
                return Err(format_error!(
                    "Extra rule arguments are only allowed when a target is specified."
                ));
            }

            singleton::set_args_env(env).context(format_context!(
                "while setting environment variables for run rules"
            ))?;

            if skip_deps {
                singleton::enable_skip_deps_mode();
            }

            let is_ci: ci::IsCi = singleton::get_is_ci().into();
            let target_message = target
                .as_ref()
                .map(|target| format!(" {target}"))
                .unwrap_or_default();
            let group_name = format!("Spaces Run{target_message}");
            ci::in_github_group(
                effective_console.clone(),
                is_ci,
                group_name.as_str(),
                move || {
                    runner::run_starlark_modules_in_workspace(
                        effective_console.clone(),
                        task::Phase::Run,
                        None,
                        forget_inputs.into(),
                        runner::RunWorkspace::Target(target, extra_rule_args),
                        runner::IsCreateLockFile::No,
                        runner::IsExecuteTasks::Yes,
                    )
                    .context(format_context!("while executing run rules"))
                },
            )?;
        }

        Commands::Inspect {
            target,
            filter,
            has_help,
            markdown,
            stardoc,
            fuzzy,
            details,
            json,
            checkout,
            force,
        } => {
            singleton::set_execution_phase(task::Phase::Inspect);
            if checkout {
                if target.is_some() {
                    return Err(format_error!(
                        "checkout mode does not support specifying a target"
                    ));
                }

                if details {
                    return Err(format_error!(
                        "checkout mode does not support specifying `--details`"
                    ));
                }

                if has_help {
                    return Err(format_error!(
                        "checkout mode does not support specifying `--has-help`"
                    ));
                }

                if json {
                    return Err(format_error!(
                        "checkout mode does not support specifying `--json`"
                    ));
                }

                if filter.is_some() {
                    return Err(format_error!(
                        "checkout mode does not support specifying `--filter`"
                    ));
                }

                if markdown.is_some() {
                    return Err(format_error!(
                        "checkout mode does not support specifying `--markdown`"
                    ));
                }
            } else if force {
                return Err(format_error!(
                    "`--force` is only supported with `--checkout`"
                ));
            }

            if effective_console.get_level() > console::Level::Info {
                effective_console.set_level(console::Level::Info);
            }

            if details && target.is_none() {
                return Err(format_error!("details requires a rule to be specified"));
            }

            if json && !details {
                return Err(format_error!("json requires `--details`"));
            }

            if details {
                effective_console.set_is_show_progress_bars(false);
                effective_console.set_level(console::Level::Warning);
            }

            let mut filter_globs = std::collections::HashSet::new();
            if let Some(filter) = filter {
                let filter_parts = filter.split(',');
                for glob_expression in filter_parts {
                    let effective_expressions =
                        if glob_expression.starts_with('-') || glob_expression.starts_with('+') {
                            vec![glob_expression.to_string()]
                        } else if glob_expression.contains('*') {
                            vec![format!("+{}", glob_expression)]
                        } else {
                            vec![
                                format!("+**/*:*{}*", glob_expression),
                                format!("+**/*{}*:*", glob_expression),
                                format!("+**/{}*:*", glob_expression),
                                format!("+**/*{}*/*:*", glob_expression),
                            ]
                        };
                    for exp in effective_expressions {
                        filter_globs.insert(exp.into());
                    }
                }
            }

            if stardoc.is_some() {
                singleton::set_rescan(true);
            }
            singleton::set_inspect_options(utils::inspect::Options {
                target: target.clone(),
                filter_globs,
                has_help,
                markdown,
                stardoc,
                fuzzy,
                details,
                json,
                checkout,
                force,
            });

            runner::run_starlark_modules_in_workspace(
                effective_console,
                task::Phase::Inspect,
                None,
                workspace::IsClearInputs::No,
                runner::RunWorkspace::Target(target, vec![]),
                runner::IsCreateLockFile::No,
                runner::IsExecuteTasks::Yes,
            )
            .context(format_context!("while executing run rules"))?;
        }

        Commands::Query { command } => {
            execute_query_command(command, effective_console)
                .context(format_context!("while executing query command"))?;
        }

        Commands::Search {
            query,
            deps,
            checkout,
            limit,
            format,
        } => {
            if is_in_workspace().context(format_context!("while detecting workspace for search"))? {
                if format.is_some() {
                    return Err(format_error!(
                        "`--format` is only supported outside a workspace"
                    ));
                }

                execute_query_command(
                    utils::query::QueryCommand::Search {
                        query,
                        deps,
                        checkout,
                        limit,
                    },
                    effective_console,
                )?;
            } else {
                if deps {
                    return Err(format_error!(
                        "`--deps` is only supported when running in a workspace"
                    ));
                }

                if checkout {
                    return Err(format_error!(
                        "`--checkout` is only supported when running in a workspace"
                    ));
                }

                execute_query_co_command(
                    utils::co::QueryCoCommand::Search {
                        keywords: query,
                        limit,
                        format: format.unwrap_or(console::Format::Pretty),
                    },
                    effective_console,
                )?;
            }
        }

        Commands::QueryCo { command } => {
            execute_query_co_command(command, effective_console)?;
        }

        Commands::Completions {
            shell,
            output,
            all_targets,
        } => {
            singleton::set_execution_phase(task::Phase::Inspect);
            let has_help = if all_targets {
                rules::HasHelp::No
            } else {
                rules::HasHelp::Yes
            };

            // rules are now available
            let run_targets = runner::run_starlark_get_targets(effective_console, has_help)
                .context(format_context!("Failed to get targets"))?;

            let completion_content = completions::generate_workspace_completions(
                &Arguments::command(),
                shell,
                run_targets,
            )
            .context(format_context!("Failed to generate workspace completions"))?;

            //write content to output
            std::fs::write(std::path::Path::new(output.as_ref()), completion_content).context(
                format_context!("Failed to write workspace completions to file {output}"),
            )?;
        }
        Commands::Docs {} => {
            docs::show(effective_console)?;
        }
        Commands::About {} => {
            about::show(effective_console).context(format_context!("Failed to show about"))?;
        }
        Commands::Tools { command } => {
            effective_console.set_level(console::Level::Info);
            tools::handle_command(effective_console, command)
                .context(format_context!("Failed to handle tool command"))?;
        }
        Commands::Logs { command } => {
            effective_console.set_is_show_progress_bars(false);
            runner::run_logs_command_in_workspace(effective_console, command)
                .context(format_context!("Failed to run logs command"))?
        }
        Commands::Store { command } => {
            if effective_console.get_level() > console::Level::Info {
                effective_console.set_level(console::Level::Info);
            }
            runner::run_store_command_in_workspace(effective_console, command)
                .context(format_context!("Failed to run store command"))?
        }
        Commands::Features { command } => {
            if effective_console.get_level() > console::Level::Info {
                effective_console.set_level(console::Level::Info);
            }
            runner::run_features_command_in_workspace(effective_console, command)
                .context(format_context!("Failed to run features command"))?
        }
        Commands::Metrics { command } => {
            effective_console.set_is_show_progress_bars(false);
            if effective_console.get_level() > console::Level::Info {
                effective_console.set_level(console::Level::Info);
            }
            runner::run_metrics_command_in_workspace(effective_console, command)
                .context(format_context!("Failed to run metrics command"))?
        }
        Commands::Version { command } => {
            if effective_console.get_level() > console::Level::Info {
                effective_console.set_level(console::Level::Info);
            }
            runner::run_version_command_in_workspace(effective_console, command)
                .context(format_context!("Failed to run version command"))?
        }
    }
    Ok(())
}

#[derive(Debug, Subcommand, Clone)]
enum ForEachMode {
    /// Run the command in each repository in the workspace.
    Repo {
        /// The arguments to pass to the command.
        #[arg(
            trailing_var_arg = true,
            help = r"Command plus arguments to run in each repo (passed after `--`)"
        )]
        command_args: Vec<Arc<str>>,
    },
    /// Run the command in each repository in the workspace that is checked out on a branch .
    Branch {
        /// The arguments to pass to the command.
        #[arg(
            trailing_var_arg = true,
            help = r"Command plus arguments to run in each repo on a branch (passed after `--`)"
        )]
        command_args: Vec<Arc<str>>,
    },
    /// Run the command in each repository where the branch is dirty.
    DirtyBranch {
        /// The arguments to pass to the command.
        #[arg(
            trailing_var_arg = true,
            help = r"Command plus arguments to run in each repo on a dirty branch (passed after `--`)"
        )]
        command_args: Vec<Arc<str>>,
    },
    /// Run the command in each repository that was checked out as a development branch.
    DevBranch {
        /// The arguments to pass to the command.
        #[arg(
            trailing_var_arg = true,
            help = r"Command plus arguments to run in each repo on a development branch (passed after `--`)"
        )]
        command_args: Vec<Arc<str>>,
    },
}

#[derive(Debug, Subcommand, strum::IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
enum Commands {
    #[command(about = r#"
Executes the checkout rules in the specified scripts or workflow files."#)]
    Checkout {
        /// The name of the workspace to create.
        #[arg(long)]
        name: Arc<str>,
        /// Clone from the bare store repository using `git clone --local` and rewrite origin to the remote URL.
        #[arg(long)]
        local_clone: bool,
        #[arg(
            long,
            help = r#"Environment variables to add to the checked out workspace.
  Use `--env=VAR=VALUE`. Makes workspace not reproducible."#
        )]
        env: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Store values in the checkout store accessible via workspace.load_value().
  Use `--store=KEY=VALUE`. Values are stored with path `//` and url `<command line>`.
  Command line store values take priority over all other path or url values."#
        )]
        store: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Use --new-branch=<rule> to have spaces create a new branch for the rule.
  Branch name will match the workspace name."#
        )]
        new_branch: Vec<Arc<str>>,
        /// The path(s) to the `spaces.star` file containing checkout rules. Paths are processed in order.
        #[arg(long, value_hint = ValueHint::FilePath)]
        script: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Scripts to process in the format of `--workflow=<directory>:<script>,<script>,...`.
  `--script` is processed before `--workflow`.

  If <directory> has `workflows.spaces.toml`, it will be parsed for shortcuts if only one <script> is passed.
  - `spaces checkout --workflow=workflows:my-shortcut --name=workspace-name`
    - run scripts listed in `my-shortcut` in `workflows/workflows.spaces.toml`
  - `spaces checkout --workflow=workflows:preload,my-shortcut --name=workspace-name`
    - run `workflows/preload.spaces.star` then `workflows/my-shortcut.spaces.star`

  ```toml
  my-shortcut = ["preload", "my-shortcut"]
  ```"#
        )]
        workflow: Option<Arc<str>>,
        /// Shortcut for --workflow
        #[arg(long)]
        wf: Option<Arc<str>>,
        #[arg(
            long,
            help = r#"Create a lock file for the workspace.
  This file can be passed on the next checkout as a script to re-create the exact workspace."#
        )]
        create_lock_file: bool,
        /// Force install the tools spaces needs to run.
        #[arg(long)]
        force_install_tools: bool,
        /// Do not delete the workspace directory if checkout fails.
        #[arg(long)]
        keep_workspace_on_failure: bool,
        #[arg(
            long,
            help = r#"Override locks set in the rules.
  Use `--lock=REPO=REV`. Can be used multiple times."#
        )]
        lock: Vec<Arc<str>>,
    },
    #[command(about = r#"
Uses git to clone a repository in a new workspace and evaluates the top level [*]spaces.star files.
This can be used if the repository defines all of its own dependencies."#)]
    CheckoutRepo {
        #[arg(long)]
        /// The new workspace name.
        name: Arc<str>,
        #[arg(
            long,
            help = r#"The name to give to the repo checkout rule.
  This will also be the name of the directory where the repository is cloned.
  The default behavior is to infer the name from the URL."#
        )]
        rule_name: Option<Arc<str>>,
        /// The URL of the repository to clone.
        #[arg(long)]
        url: Arc<str>,
        /// The revision (branch/commit/tag) to checkout
        #[arg(long)]
        rev: Arc<str>,
        /// Clone from the bare store repository using `git clone --local` and rewrite origin to the remote URL.
        #[arg(long)]
        local_clone: bool,
        #[arg(
            long,
            help = r#"Use --new-branch=<rule> to have spaces create a new branch for the rule.
  Branch name will match the workspace name. This can be used multiple times."#
        )]
        new_branch: Vec<Arc<str>>,
        /// The method to use for cloning the repository (default is a standard clone).
        #[arg(long)]
        clone: Option<git::Clone>,
        /// Enable sparse checkout with the given mode (cone or no-cone). Required to activate sparse checkout.
        #[arg(long, value_name = "MODE")]
        sparse_mode: Option<git::SparseCheckoutMode>,
        /// Path pattern to include in the sparse checkout. Can be used multiple times. Only used when --sparse-mode is set.
        #[arg(long, value_name = "PATH")]
        sparse_list: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Environment variables to add to the checked out workspace.
  Use `--env=VAR=VALUE`. Makes workspace not reproducible."#
        )]
        env: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Store values in the checkout store accessible via workspace.load_value().
  Use `--store=KEY=VALUE`. Values are stored with path `//` and url `<command line>`.
  Command line store values take priority over all other path or url values."#
        )]
        store: Vec<Arc<str>>,
        #[arg(
            long,
            help = r#"Create a lock file for the workspace.
  This file can be passed on the next checkout as a script to re-create the exact workspace.
  This argument is deprecated and will be removed in a future release."#
        )]
        create_lock_file: bool,
        /// Force install the tools spaces needs to run.
        #[arg(long)]
        force_install_tools: bool,
        /// Do not delete the workspace directory if checkout fails.
        #[arg(long)]
        keep_workspace_on_failure: bool,
        #[arg(
            long,
            help = r#"Override locks set in the rules.
  Use `--lock=REPO=REV`. Can be used multiple times."#
        )]
        lock: Vec<Arc<str>>,
        /// The workspaces lock rev's will override the rule rev for repos
        #[arg(long)]
        locked: bool,
        /// Lock dependent branch repos to the timestamp of the top-level repo rev (must be a commit or tag, not a branch).
        #[arg(long)]
        locked_by_rev_timestamp: bool,
    },
    #[command(about = r#"
The shortform version of `checkout` and `checkout-repo`. The details of the command are
loaded from `co.spaces.toml` in the current directory.

```toml
[spaces-dev.Repo]
url = "https://github.com/work-spaces/spaces"
rule-name = "spaces" # optionally checkout in a different directory - default is from URL
rev = "main" # branch/tag/commit to checkout
new-branch = ["spaces"] # optionally create a new branch for a git repository
clone = "Default" # optionally clone type Default/Blobless
env = ["SET_VALUE=VALUE", "ANOTHER_VALUE=ANOTHER_VALUE"] # optionally add environment variables
create-lock-file = false # optionally create a lock file

# Repo entries can derive from another checkout entry and override selected fields.
# `env` and `store` values are inherited from the base entry and used to initialize
# the derived entry: derived values are added and replace base values with the same name.
[spaces-dev-base.Repo]
url = "https://github.com/work-spaces/spaces"
rule-name = "spaces"
rev = "main"
env = ["SET_VALUE=VALUE"]
store = { REGION = "us" }

[spaces-dev-fork.RepoDerived]
derive-from = "spaces-dev-base"
url = "https://github.com/my-org/spaces"
rev = "feature-branch"
env = ["FORK_VALUE=VALUE"] # results in SET_VALUE=VALUE and FORK_VALUE=VALUE
store = { REGION = "eu" } # overrides REGION from spaces-dev-base

[ninja-build.Workflow]
# Loads the ninja-build-dev flow from workflows/workflows.spaces.toml
workflow = "workflows:ninja-build-dev" # Workflow to checkout or use script
script = ["workflows/preload", "workflows/ninja-build"] # Use in place of or addition to workflow
env = ["SET_VALUE=VALUE", "ANOTHER_VALUE=ANOTHER_VALUE"] # optionally add environment variables
new-branch = ["spaces"] # optionally create a new branch for a git repository
create-lock-file = false # optionally create a lock file
```
"#)]
    Co {
        #[command(flatten)]
        args: utils::co::CoArgs,
    },
    /// Runs checkout rules within an existing workspace
    Sync {
        #[command(flatten)]
        args: sync::SyncArgs,
    },
    #[command(about = r"Runs a spaces run rule.
  - `spaces run`: Run all non-optional rules with dependencies
  - `spaces run my-target`: Run a single target plus dependencies
  - `spaces run my-target -- --some-arg --some-other-arg`: pass additional arguments to a rule")]
    Run {
        /// The name of the target to run (default is all targets).
        target: Option<Arc<str>>,
        /// Forces rules to run even if input globs are the same as last time.
        #[arg(long)]
        forget_inputs: bool,
        /// Runs only the target specified, without executing dependencies.
        #[arg(long)]
        skip_deps: bool,
        /// Environment variables to override during the run. Use `--env=VAR=VALUE`.
        #[arg(long)]
        env: Vec<Arc<str>>,
        #[arg(
            trailing_var_arg = true,
            help = r"Extra arguments to pass to the rule (passed after `--`)"
        )]
        extra_rule_args: Vec<Arc<str>>,
    },
    #[command(
        about = r"Inspect all the scripts in the workspace without running any rules.
  - `spaces inspect`: show the rules that have `help` entries:
  - `spaces inspect <target-name>`: show target plus dependencies
  - `spaces --verbosity=message inspect`: show all rules
  - `spaces --verbosity=debug inspect`: show all rules in detail"
    )]
    Inspect {
        /// The name of the target to evaluate (default is all targets).
        target: Option<Arc<str>>,
        /// Filter targets with a glob (e.g. `--filter=**/my-target`)
        #[arg(long)]
        filter: Option<Arc<str>>,
        /// Only show rules with the help entry populated
        #[arg(long)]
        has_help: bool,
        /// Inspect the command that will checkout the workspace in the current state
        #[arg(long)]
        checkout: bool,
        /// When used with --checkout, warn if a repo is dirty but still print the checkout command
        #[arg(long)]
        force: bool,
        /// Write the output of the inspect command to a markdown file
        #[arg(long)]
        markdown: Option<Arc<str>>,
        /// Write the starlark documentation to the specified path
        #[arg(long)]
        stardoc: Option<Arc<str>>,
        /// Use fuzzy matching when searching for targets (e.g. `--fuzzy="my query"`)
        #[arg(long)]
        fuzzy: Option<Arc<str>>,
        /// Show the rule details of the specified rule
        #[arg(long)]
        details: bool,
        /// Show the rule details in JSON format (works with details)
        #[arg(long)]
        json: bool,
    },
    /// Query workspace rules without running any of them.
    Query {
        #[command(subcommand)]
        command: utils::query::QueryCommand,
    },
    #[command(about = r"Search rules or checkout entries depending on context.
  - In a workspace: equivalent to `spaces query search ...`
  - Outside a workspace: equivalent to `spaces query-co search ...`")]
    Search {
        /// One or more search terms/keywords
        #[arg(required = true, num_args = 1..)]
        query: Vec<Arc<str>>,
        /// Include expanded deps and targets in results (workspace only)
        #[arg(long)]
        deps: bool,
        /// Include checkout-phase rules in search (workspace only)
        #[arg(long)]
        checkout: bool,
        /// Maximum number of results to show
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Output format (outside workspace only)
        #[arg(long, value_enum)]
        format: Option<console::Format>,
    },
    /// Query checkout entries from co.spaces.toml.
    QueryCo {
        #[command(subcommand)]
        command: utils::co::QueryCoCommand,
    },
    /// Generates shell completions for the spaces command.
    Completions {
        /// Target shell
        #[arg(long, value_enum)]
        shell: clap_complete::Shell,
        /// Output file path
        #[arg(long)]
        output: Arc<str>,
        /// Show rules for all run targets not just those with help populated
        #[arg(long)]
        all_targets: bool,
    },
    /// Shows the documentation for spaces starlark modules.
    Docs {},
    /// Shows the spaces logo and version.
    About {},
    /// Commands for managing internal spaces tools.
    Tools {
        /// The mode to run the command in.
        #[command(subcommand)]
        command: tools::Command,
    },
    /// Runs a command in each repo or branch in the workspace.
    Foreach {
        /// The mode to run the command in.
        #[command(subcommand)]
        mode: ForEachMode,
    },
    /// Runs an interactive shell using the workspace environment.
    Shell {
        /// Path to the shell to run. Default is /bin/bash
        #[arg(long)]
        path: Option<Arc<str>>,
        /// Generate and source completions for the shell
        #[arg(long)]
        completions: bool,
        /// Include all run targets in completions not just those with help populated
        #[arg(long)]
        all_targets: bool,
        /// Apply a sandbox to restrict filesystem and network access
        #[arg(long)]
        sandbox: bool,
    },
    /// Query the status of rules from the logs.
    Logs {
        /// The logs command to run.
        #[command(subcommand)]
        command: logs::LogsCommand,
    },
    /// Commands for managing the spaces store (cache).
    Store {
        /// The mode to run the command in.
        #[command(subcommand)]
        command: store::StoreCommand,
    },
    /// Commands for managing feature flags.
    Features {
        /// The mode to run the command in.
        #[command(subcommand)]
        command: features::FeaturesCommand,
    },
    /// View perf and usage metrics (tables and terminal plots).
    #[command(
        after_help = r#"Metrics are recorded when the `collect-metrics` feature is enabled
(`spaces features enable collect-metrics`). `perf.*` metrics are stored in the
workspace, `usage.*` metrics in the store.

Examples:
  spaces metrics info
  spaces metrics summary perf.rule --label cache=executed --since 7d
  # slowest rules by mean, or by p90
  spaces metrics top perf.rule --limit 10
  spaces metrics top perf.rule --stat p90 --limit 10
  # most-used commands and top search keywords
  spaces metrics top usage.command
  spaces metrics top usage.search
  # cache hit breakdown
  spaces metrics top perf.rule --group-by cache --stat count
  # distribution of `spaces run` time, and is it getting slower?
  spaces metrics histogram perf.command --command run
  spaces metrics trend perf.command --command run --bucket day
  # compare spaces releases
  spaces metrics summary perf.command --group-by @version
  spaces metrics trend perf.repo_step --label step=sync.fetch --group-by repo
  spaces metrics prune --age 90 --dry-run"#
    )]
    Metrics {
        /// The metrics command to run.
        #[command(subcommand)]
        command: metrics_log::MetricsCommand,
    },
    /// Commands for managing the spaces version including checking for updates.
    Version {
        /// The mode to run the command in.
        #[command(subcommand)]
        command: version::Command,
    },
    /// Run the Spaces language server protocol (experimental).
    RunLsp {},
}
