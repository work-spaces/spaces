use crate::{completions, evaluator, executor, rules, task, telemetry, workspace};
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use std::{collections::HashMap, sync::Arc};
use utils::{
    ci, features, git, labels, lock, logger, logs, metrics_log, mtarget, rcache, shell, store,
    version, ws,
};

use crate::{lsp_context, singleton, sync};
use itertools::Itertools;

pub use evaluator::IsExecuteTasks;

pub enum IsCreateLockFile {
    No,
    Yes,
}
impl From<IsCreateLockFile> for bool {
    fn from(value: IsCreateLockFile) -> bool {
        match value {
            IsCreateLockFile::No => false,
            IsCreateLockFile::Yes => true,
        }
    }
}

impl From<bool> for IsCreateLockFile {
    fn from(is_create_lock_file: bool) -> Self {
        match is_create_lock_file {
            false => IsCreateLockFile::No,
            true => IsCreateLockFile::Yes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForEachRepo {
    Repo,
    Branch,
    DirtyBranch,
    DevBranch,
}

#[derive(Debug, Clone)]
pub enum RunWorkspace {
    Target(Option<Arc<str>>, Vec<Arc<str>>),
    Script(Vec<(Arc<str>, Arc<str>)>),
}

fn get_workspace(
    console: console::Console,
    run_workspace: RunWorkspace,
    absolute_path_to_workspace: Option<Arc<str>>,
    is_clear_inputs: workspace::IsClearInputs,
    is_checkout_phase: workspace::IsCheckoutPhase,
    is_create_log_folder: workspace::IsCreateLogFolder,
) -> anyhow::Result<workspace::Workspace> {
    let _timer = telemetry::time_step("workspace.load");
    let checkout_scripts: Option<Vec<Arc<str>>> = match &run_workspace {
        RunWorkspace::Target(_, _) => None,
        RunWorkspace::Script(scripts) => Some(scripts.iter().map(|e| e.0.clone()).collect()),
    };

    workspace::Workspace::new(
        console.clone(),
        absolute_path_to_workspace,
        is_clear_inputs,
        checkout_scripts,
        is_checkout_phase,
        is_create_log_folder,
    )
    .map_err(|err| format_error!("while initializing workspace\n{err:?}"))
}

fn evaluate_environment(
    console: console::Console,
    workspace_arc: workspace::WorkspaceArc,
) -> anyhow::Result<()> {
    let workspace_modules = workspace_arc.read().modules.clone();
    let modules: Vec<_> = workspace_modules
        .iter()
        .filter_map(|(name, module)| {
            if name.as_ref() == workspace::ENV_FILE_NAME {
                Some((name.clone(), module.clone()))
            } else {
                None
            }
        })
        .collect();

    // evaluate the modules to bring in env.spaces.star
    evaluator::evaluate_starlark_modules(
        console.clone(),
        workspace_arc.clone(),
        modules.as_slice(),
        task::Phase::Inspect,
    )
    .context(format_context!("while evaluating starlark env module"))?;

    Ok(())
}

struct ProgressBarVisibilityGuard {
    console: console::Console,
    show_progress_bars: bool,
}

impl ProgressBarVisibilityGuard {
    fn hide(console: console::Console) -> Self {
        let show_progress_bars = console.is_show_progress_bars();
        console.set_is_show_progress_bars(false);
        Self {
            console,
            show_progress_bars,
        }
    }

    fn restore(&self) {
        self.console
            .set_is_show_progress_bars(self.show_progress_bars);
    }
}

impl Drop for ProgressBarVisibilityGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn emit_foreach_separator(console: &console::Console) {
    console.emit_line(console::Line::default());
}

fn emit_foreach_header(
    console: &console::Console,
    index: usize,
    total: usize,
    working_directory: &str,
    command_string: &str,
) {
    let badge_style = console::style::ContentStyle {
        foreground_color: Some(console::style::Color::DarkCyan),
        background_color: None,
        underline_color: None,
        attributes: console::style::Attributes::from(console::style::Attribute::Bold),
    };
    let repo_style = console::style::ContentStyle {
        foreground_color: Some(console::style::Color::Cyan),
        background_color: None,
        underline_color: None,
        attributes: console::style::Attributes::from(console::style::Attribute::Bold),
    };
    let command_style = console::style::ContentStyle {
        foreground_color: Some(console::style::Color::DarkGrey),
        background_color: None,
        underline_color: None,
        attributes: console::style::Attributes::default(),
    };

    let mut line = console::Line::default();
    line.push(console::Span::new_styled_lossy(
        console::style::StyledContent::new(badge_style, format!("[{index}/{total}] ")),
    ));
    line.push(console::Span::new_styled_lossy(
        console::style::StyledContent::new(repo_style, working_directory.to_string()),
    ));
    line.push(console::Span::new_unstyled_lossy(" $ "));
    line.push(console::Span::new_styled_lossy(
        console::style::StyledContent::new(command_style, command_string.to_string()),
    ));
    console.emit_line(line);
}

pub fn foreach_repo(
    console: console::Console,
    run_workspace: RunWorkspace,
    for_each_repo: ForEachRepo,
    command_arguments: &[Arc<str>],
) -> anyhow::Result<()> {
    let progress_bar_visibility = ProgressBarVisibilityGuard::hide(console.clone());

    let workspace = get_workspace(
        console.clone(),
        run_workspace,
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::Yes,
    )
    .context(format_context!("while getting workspace"))?;

    let workspace_arc = workspace::WorkspaceArc::new(lock::StateLock::new(workspace));
    evaluate_environment(console.clone(), workspace_arc.clone())
        .context(format_context!("while evaluating starlark env module"))?;

    let workspace_members = workspace_arc.read().settings.json.members.clone();
    let dev_branch_rules = workspace_arc.read().settings.json.dev_branches.clone();

    let mut repos = Vec::new();

    let is_run_on_branches_only = matches!(
        for_each_repo,
        ForEachRepo::Branch | ForEachRepo::DirtyBranch
    );
    let is_run_on_dirty_branches = matches!(for_each_repo, ForEachRepo::DirtyBranch);

    progress_bar_visibility.restore();
    for (url, member_list) in workspace_members.iter() {
        for member in member_list.iter() {
            if is_run_on_branches_only {
                let mut repo_progress = console::Progress::new(
                    console.clone(),
                    format!("//{}", member.path),
                    Some(100),
                    None,
                );
                repo_progress.set_message("Checking repository");
                // use git to check if member is on a branch
                let repo = git::Repository::new(url.clone(), member.path.clone());
                if repo.is_branch(&mut repo_progress, &member.rev) {
                    if repo.is_currently_on_a_branch(&mut repo_progress) {
                        if is_run_on_dirty_branches {
                            // check if the branch is dirty
                            if repo.is_dirty(&mut repo_progress, git::IgnoreSubmodules::No) {
                                repos.push(member.clone());
                            } else {
                                repo_progress.set_finalize("Skipping: branch is clean");
                            }
                        } else {
                            repos.push(member.clone());
                        }
                    } else {
                        repo_progress.set_finalize("Skipping: not currently on a branch");
                    }
                } else {
                    repo_progress.set_finalize("Skipping: rev is not a branch");
                }
            } else if for_each_repo == ForEachRepo::DevBranch {
                // get the dev-branches from the workspace settings
                let normalized_member_path = ws::normalize_repo_selector(member.path.as_ref());
                for dev_branch_rule in dev_branch_rules.iter() {
                    let location_in_workspace =
                        labels::get_rule_name_from_label(dev_branch_rule.as_ref());
                    let normalized_location = ws::normalize_repo_selector(location_in_workspace);
                    if ws::normalized_selector_matches_member_path(
                        normalized_member_path.as_ref(),
                        normalized_location.as_ref(),
                    ) {
                        repos.push(member.clone());
                        // skip the rest of the loop
                        break;
                    }
                }
            } else {
                // check if member.path is an existing directory
                let path = std::path::Path::new(member.path.as_ref());
                if path.exists() && path.is_dir() {
                    repos.push(member.clone());
                }
            }
        }
    }

    let command_string = command_arguments.join(" ");
    let command_label = command_arguments.join("_");
    let total_repos = repos.len();

    if total_repos == 0 {
        return Ok(());
    }

    let mut foreach_progress =
        console::Progress::new(console.clone(), "foreach", Some(total_repos as u64), None);
    for (index, member) in repos.iter().enumerate() {
        let mut args = command_arguments.to_owned().split_off(1);
        let command = command_arguments[0].clone();
        if command.as_ref() == "git" {
            args.insert(0, "-c".into());
            args.insert(1, "color.ui=always".into());
        }
        let working_directory: Arc<str> = format!("//{}", member.path).into();

        foreach_progress.set_prefix(working_directory.as_ref());
        foreach_progress.set_message("Analyzing repository");

        if index > 0 {
            console.emit_line(console::Line::default());
        }
        emit_foreach_header(
            &console,
            index + 1,
            total_repos,
            working_directory.as_ref(),
            command_string.as_ref(),
        );
        emit_foreach_separator(&console);

        let name = format!("__foreach_{working_directory}_{command_label}");

        let exec = executor::exec::Exec {
            command: command.clone(),
            args: Some(args),
            env: None,
            working_directory: Some(working_directory.clone()),
            redirect_stdout: None,
            expect: None,
            log_level: Some(console::Level::Passthrough),
            timeout: None,
        };

        if let Err(err) = exec.execute(
            &mut foreach_progress,
            workspace_arc.clone(),
            name.as_str(),
            executor::exec::UseWorkspaceEnv::Yes,
        ) {
            foreach_progress.set_finalize("Failed");
            return Err(err).context(format_context!(
                "while executing command {} in workspace",
                command
            ));
        }
        foreach_progress.increment(1);
    }

    Ok(())
}

pub fn run_shell_in_workspace(
    console: console::Console,
    path: Option<Arc<str>>,
    completions_command: Option<(clap::Command, rules::HasHelp)>,
    sandbox: shell::IsSandbox,
) -> anyhow::Result<()> {
    let workspace = get_workspace(
        console.clone(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    )
    .context(format_context!("while getting workspace"))?;

    let workspace_arc = workspace::WorkspaceArc::new(lock::StateLock::new(workspace));
    let shell_config_path = std::path::Path::new(workspace::SHELL_TOML_NAME);
    let shell_config_path_option = if shell_config_path.exists() {
        Some(workspace::SHELL_TOML_NAME.into())
    } else {
        None
    };

    let shell_config = shell::Config::load(shell_config_path_option, path)
        .context(format_context!("while loading shell config"))?;

    let shell_md = shell_config.to_markdown();
    std::fs::write(workspace::SHELL_MD_FILE_NAME, shell_md).context(format_context!(
        "while writing {}",
        workspace::SHELL_MD_FILE_NAME
    ))?;

    let completion_content = if let Some((command, has_help)) = completions_command {
        // rules are now available
        let clap_shell = shell_config
            .get_shell()
            .context(format_context!("Shell does not support completions"))?;

        let run_targets = run_starlark_with_workspace_get_targets(
            console.clone(),
            workspace_arc.clone(),
            has_help,
        )
        .context(format_context!("Failed to get targets"))?;

        completions::generate_workspace_completions(&command, clap_shell, run_targets)
            .context(format_context!("Failed to generate workspace completions"))?
    } else {
        evaluate_environment(console.clone(), workspace_arc.clone())
            .context(format_context!("while evaluating starlark env module"))?;
        Vec::new()
    };

    let run_environment = workspace_arc
        .read()
        .get_env_vars()
        .context(format_context!("while getting env vars"))?;

    let absolute_path = workspace_arc.read().absolute_path.clone();
    let absolute_workspace_path = std::path::Path::new(absolute_path.as_ref());
    let relative_directory = workspace_arc.read().relative_invoked_path.clone();
    let working_directory = absolute_workspace_path.join(relative_directory.as_ref());

    const RELATIVE_SHELL_DIR: &str = ".spaces/shell";
    let startup_dir = absolute_workspace_path.join(RELATIVE_SHELL_DIR);

    std::fs::create_dir_all(&startup_dir)
        .context(format_context!("while creating shell startup dir"))?;

    console.shutdown_refresh_thread();

    while !console.is_refresh_thread_ready_to_join() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Run the interactive shell. This blocks until the user exits.
    let pristine_shell = if workspace_arc
        .read()
        .features
        .is_enabled(features::Feature::AllowShellConfig)
    {
        shell::IsPristineShell::No
    } else {
        shell::IsPristineShell::Yes
    };

    // Finalize the console output to flush all pending output before starting the shell
    console.finalize();
    if bool::from(sandbox) {
        let env_path: Arc<str> = run_environment
            .get("PATH")
            .cloned()
            .unwrap_or_else(|| "".into());
        let store_path = workspace_arc.read().get_store_path();
        let mut default_sandbox = shell::create_sandbox(env_path, store_path)
            .context(format_context!("while creating sandbox"))?;

        let mut workspace_sandbox = workspace_arc.read().settings.json.sandbox.clone();
        workspace_sandbox
            .resolve(absolute_workspace_path)
            .context(format_context!("while resolving workspace sandbox paths"))?;

        default_sandbox.extend(&workspace_sandbox);
        default_sandbox
            .apply()
            .context(format_context!("while applying sandbox"))?;
    }

    shell::run(
        &shell_config,
        &run_environment,
        &startup_dir,
        completion_content,
        &working_directory,
        pristine_shell,
    )
    .context(format_context!("while running shell"))?;

    Ok(())
}

pub fn run_store_command_in_workspace(
    console: console::Console,
    store_command: store::StoreCommand,
) -> anyhow::Result<()> {
    let workspace_result = get_workspace(
        console.clone(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    );
    let store_path_str = match workspace_result {
        Ok(workspace) => workspace.get_store_path(),
        Err(_) => ws::get_checkout_store_path(),
    };
    let store_path = std::path::Path::new(store_path_str.as_ref());
    let mut store =
        store::Store::new_from_store_path_with_console(store_path, Some(console.clone())).context(
            format_context!("Failed to load store at {}", store_path_str),
        )?;
    let is_ci: ci::IsCi = singleton::get_is_ci().into();

    match store_command {
        store::StoreCommand::Info { sort_by, format } => {
            let rcache_path = ws::get_rcache_path(store_path);
            store
                .show_info(console.clone(), sort_by, format, is_ci, &rcache_path)
                .context(format_context!("While getting store info"))?;
            store
                .save(store_path)
                .context(format_context!("Failed to save store at {store_path_str}"))?;
        }
        store::StoreCommand::Fix { dry_run, git_fsck } => {
            store
                .fix(console.clone(), dry_run, is_ci, git_fsck)
                .context(format_context!("While fixing store"))?;

            store
                .save(store_path)
                .context(format_context!("Failed to save store at {store_path_str}",))?;
        }
        store::StoreCommand::Fetch => {
            store
                .fetch(console.clone(), is_ci)
                .context(format_context!("While fetching store bare repos"))?;
        }
        store::StoreCommand::Prune {
            age,
            dry_run,
            rcache_only,
        } => {
            let dry_run_value = if dry_run {
                store::IsDryRun::Yes
            } else {
                store::IsDryRun::No
            };
            if !rcache_only {
                store
                    .prune(console.clone(), age, dry_run_value, is_ci)
                    .context(format_context!("While pruning store"))?;

                store
                    .save(store_path)
                    .context(format_context!("Failed to save store at {store_path_str}",))?;
            }

            let rcache_path = ws::get_rcache_path(store_path);
            rcache::prune(&rcache_path, age, dry_run, console.clone(), is_ci)
                .context(format_context!("While pruning rcache"))?;
        }
    }

    Ok(())
}

pub fn run_features_command_in_workspace(
    console: console::Console,
    features_command: features::FeaturesCommand,
) -> anyhow::Result<()> {
    let workspace_result = get_workspace(
        console.clone(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    );
    let store_path_str = match workspace_result {
        Ok(workspace) => workspace.get_store_path(),
        Err(_) => ws::get_checkout_store_path(),
    };
    let store_path = std::path::Path::new(store_path_str.as_ref());

    features_command
        .execute(&console, store_path)
        .context(format_context!("Failed to execute features command"))?;

    Ok(())
}

fn resolve_metrics_file_paths(
    command: &mut metrics_log::MetricsCommand,
    invocation_directory: &std::path::Path,
) {
    let resolve_file = |file: &mut Option<std::path::PathBuf>| {
        if let Some(path) = file.as_mut().filter(|path| path.is_relative()) {
            *path = invocation_directory.join(&*path);
        }
    };

    match command {
        metrics_log::MetricsCommand::Info { file, .. }
        | metrics_log::MetricsCommand::Prune { file, .. } => resolve_file(file),
        metrics_log::MetricsCommand::Summary { query, .. }
        | metrics_log::MetricsCommand::Histogram { query, .. }
        | metrics_log::MetricsCommand::Top { query, .. }
        | metrics_log::MetricsCommand::Trend { query, .. } => resolve_file(&mut query.file),
    }
}

pub fn run_metrics_command_in_workspace(
    console: console::Console,
    metrics_command: metrics_log::MetricsCommand,
) -> anyhow::Result<()> {
    let invocation_directory = std::env::current_dir()
        .context(format_context!("Failed to get current working directory"))?;
    let mut metrics_command = metrics_command;
    resolve_metrics_file_paths(&mut metrics_command, &invocation_directory);

    let workspace_result = get_workspace(
        console::Console::new_null(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    );
    // `perf.*` metrics need a workspace (or --file); `usage.*` metrics work anywhere.
    let (workspace_path, store_path) = match workspace_result {
        Ok(workspace) => (
            Some(std::path::PathBuf::from(workspace.absolute_path.as_ref())),
            workspace.get_store_path(),
        ),
        Err(_) => (None, ws::get_checkout_store_path()),
    };
    let context = metrics_log::MetricsContext {
        workspace_path,
        store_path: std::path::PathBuf::from(store_path.as_ref()),
        is_tty: console.is_tty(),
    };

    metrics_log::execute(&console, &context, metrics_command)
        .context(format_context!("Failed to execute metrics command"))
}

pub fn run_logs_command_in_workspace(
    console: console::Console,
    logs_command: logs::LogsCommand,
) -> anyhow::Result<()> {
    let workspace = get_workspace(
        console.clone(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    )
    .context(format_context!(
        "Logs command must be run from within a workspace"
    ))?;

    let workspace_path = std::path::Path::new(workspace.absolute_path.as_ref());
    logs::execute(console, workspace_path, logs_command)
        .context(format_context!("Failed to run logs command"))
}

pub fn run_version_command_in_workspace(
    console: console::Console,
    command: version::Command,
) -> anyhow::Result<()> {
    let workspace_result = get_workspace(
        console.clone(),
        RunWorkspace::Target(None, vec![]),
        None,
        workspace::IsClearInputs::No,
        workspace::IsCheckoutPhase::No,
        workspace::IsCreateLogFolder::No,
    );
    let store_path_str = match workspace_result {
        Ok(workspace) => workspace.get_store_path(),
        Err(_) => ws::get_checkout_store_path(),
    };
    let store_path = std::path::Path::new(store_path_str.as_ref());
    let version_manager = version::Manager::new(store_path);

    match command {
        version::Command::List {} => {
            version_manager
                .list(console)
                .context(format_context!("Failed to list versions"))?;
        }
        version::Command::Fetch { tag, prerelease } => {
            let include_prerelease = if prerelease {
                version::IncludePrerelease::Yes
            } else {
                version::IncludePrerelease::No
            };
            version_manager
                .fetch(console, tag.clone(), include_prerelease)
                .context(format_context!(
                    "Failed to fetch {}",
                    tag.as_ref().map(|e| e.as_ref()).unwrap_or("latest")
                ))?;
        }
        version::Command::SetConfig { path } => {
            version_manager
                .set_config(console, path.clone())
                .context(format_context!(
                    "Failed to set version config from {}",
                    path
                ))?;
        }
        version::Command::UnsetConfig {} => {
            version_manager
                .unset_config(console)
                .context(format_context!("Failed to unset version config"))?;
        }
        version::Command::ShowConfig {} => {
            version_manager
                .show_config(console)
                .context(format_context!("Failed to show version config"))?;
        }
    }

    Ok(())
}

fn run_starlark_with_workspace_get_targets(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    has_help: rules::HasHelp,
) -> anyhow::Result<Vec<Arc<str>>> {
    run_starlark_modules_with_workspace(
        console,
        workspace,
        task::Phase::Inspect,
        RunWorkspace::Target(None, vec![]),
        IsCreateLockFile::No,
        IsExecuteTasks::No,
    )
    .context(format_context!("while executing run rules"))?;

    rules::get_run_targets(has_help).context(format_context!("Failed to get run targets"))
}

pub fn run_starlark_get_targets(
    console: console::Console,
    has_help: rules::HasHelp,
) -> anyhow::Result<Vec<Arc<str>>> {
    run_starlark_modules_in_workspace(
        console,
        task::Phase::Inspect,
        None,
        workspace::IsClearInputs::No,
        RunWorkspace::Target(None, vec![]),
        IsCreateLockFile::No,
        IsExecuteTasks::No,
    )
    .context(format_context!("while executing run rules"))?;

    rules::get_run_targets(has_help).context(format_context!("Failed to get run targets"))
}

fn run_starlark_modules_with_workspace(
    console: console::Console,
    workspace: workspace::WorkspaceArc,
    phase: task::Phase,
    run_workspace: RunWorkspace,
    is_create_lock_file: IsCreateLockFile,
    is_execute_tasks: IsExecuteTasks,
) -> anyhow::Result<()> {
    match run_workspace {
        RunWorkspace::Target(target, trailing_args) => {
            workspace.write().trailing_args = trailing_args;
            let target = target.map(|e| workspace.read().transform_target_path(e));
            workspace.write().target = target.clone();
            let modules = workspace.read().modules.clone();
            evaluator::run_starlark_modules(
                console.clone(),
                workspace.clone(),
                modules,
                phase,
                target,
                is_execute_tasks,
            )?
        }
        RunWorkspace::Script(scripts) => {
            for (name, _) in scripts.iter() {
                logger::Logger::new(console.clone(), name.clone()).debug("Digesting");
            }

            workspace.write().is_create_lock_file = is_create_lock_file.into();

            let eval_result = evaluator::run_starlark_modules(
                console.clone(),
                workspace.clone(),
                scripts,
                phase,
                None,
                is_execute_tasks,
            )
            .context(format_context!("while evaluating starlark modules"));

            if eval_result.is_err() && phase == task::Phase::Checkout {
                // Save settings so .spaces/settings.spaces.json is written with the
                // "order" and "dev-branches" entries when --keep-workspace-on-failure
                // is used. If the workspace is being cleaned up, the file will be
                // removed as part of that cleanup anyway.
                let _ = workspace.read().settings.save_json();
            }

            eval_result?;

            workspace
                .read()
                .save_lock_file()
                .context(format_context!("Failed to save workspace lock file"))?;
        }
    }

    Ok(())
}

pub fn run_starlark_modules_in_workspace(
    console: console::Console,
    phase: task::Phase,
    absolute_path_to_workspace: Option<Arc<str>>,
    is_clear_inputs: workspace::IsClearInputs,
    run_workspace: RunWorkspace,
    is_create_lock_file: IsCreateLockFile,
    is_execute_tasks: IsExecuteTasks,
) -> anyhow::Result<()> {
    let is_checkout_phase = if phase == task::Phase::Checkout {
        workspace::IsCheckoutPhase::Yes
    } else {
        workspace::IsCheckoutPhase::No
    };
    let is_create_log_folder = if phase == task::Phase::Checkout || phase == task::Phase::Run {
        workspace::IsCreateLogFolder::Yes
    } else {
        workspace::IsCreateLogFolder::No
    };
    let workspace = get_workspace(
        console.clone(),
        run_workspace.clone(),
        absolute_path_to_workspace,
        is_clear_inputs,
        is_checkout_phase,
        is_create_log_folder,
    )
    .context(format_context!("while getting workspace"))?;

    let workspace_lock = if phase == task::Phase::Checkout {
        let lock_file_name = format!("checkout.{}", lock::LOCK_FILE_SUFFIX);
        let mut workspace_lock = lock::FileLock::new(
            std::path::Path::new(".spaces")
                .join("locks")
                .join(&lock_file_name)
                .into(),
        );

        let try_lock_result = workspace_lock.try_lock().context(format_context!(
            "Failed to create the checkout workspace lock"
        ))?;
        if lock::LockStatus::Busy == try_lock_result {
            return Err(format_error!(
                "Cannot checkout/sync on this workspace. Another sync is in progress."
            ));
        }

        mtarget::ModuleDeps::clear_deps_dir().context(format_context!(
            "while clearing module deps directory before checkout/sync"
        ))?;

        Some(workspace_lock)
    } else {
        None
    };

    let workspace_arc = workspace::WorkspaceArc::new(lock::StateLock::new(workspace));

    // If this is a sync operation, create and apply a pre-sync plan before task execution.
    let sync_options = singleton::get_sync_options();
    let is_sync_checkout = phase == task::Phase::Checkout && singleton::get_is_sync();

    let (before_sync_snapshots, repo_sync_plan, stashed_repos, before_tracked_repos) =
        if is_sync_checkout {
            let mut pre_evaluation_sync_progress =
                console::Progress::new(console.clone(), "pre-eval sync", None, None);

            pre_evaluation_sync_progress.set_message("collecting pre-eval sync repo status");
            let before_snapshots = sync::collect_repo_sync_snapshots(
                console.clone(),
                workspace_arc.clone(),
                sync::SnapshotStage::PreEvalSync,
            )
            .context(format_context!(
                "while collecting pre-eval repository revisions"
            ))?;

            let before_tracked_repos = ws::CheckoutSettings::load().unwrap_or_default().repos;

            if sync_options.force {
                pre_evaluation_sync_progress.set_finalize_lines(console::make_finalize_line(
                console::FinalType::Completed,
                pre_evaluation_sync_progress.elapsed(),
                "pre-eval sync snapshots collected (--skip-pre-evaluation/--allow-dirty enabled; checks are non-blocking)",
            ));

                if sync_options.dry_run {
                    drop(pre_evaluation_sync_progress);
                    sync::emit_dry_run_repo_plan(console.clone(), &[])
                        .context(format_context!("while emitting dry-run sync plan"))?;
                    return Ok(());
                }

                (
                    before_snapshots,
                    Vec::new(),
                    Vec::new(),
                    before_tracked_repos,
                )
            } else {
                pre_evaluation_sync_progress.set_message("building repo sync plan");
                let repo_sync_plan = sync::build_repo_sync_plan(
                    console.clone(),
                    &mut pre_evaluation_sync_progress,
                    workspace_arc.clone(),
                )
                .context(format_context!("while building repositories sync plan"))?;

                if sync_options.dry_run {
                    pre_evaluation_sync_progress.set_finalize_lines(console::make_finalize_line(
                        console::FinalType::Completed,
                        pre_evaluation_sync_progress.elapsed(),
                        "pre-eval sync dry-run completed",
                    ));

                    drop(pre_evaluation_sync_progress);
                    sync::emit_dry_run_repo_plan(console.clone(), repo_sync_plan.as_slice())
                        .context(format_context!("while emitting dry-run sync plan"))?;

                    return Ok(());
                }

                pre_evaluation_sync_progress.set_message("executing pre sync actions");
                let stashed_repos = sync::execute_repo_sync_plan(
                    console.clone(),
                    workspace_arc.clone(),
                    repo_sync_plan.as_slice(),
                )
                .context(format_context!(
                    "while applying repositories pre-eval sync plan"
                ))?;

                pre_evaluation_sync_progress.set_finalize_lines(console::make_finalize_line(
                    console::FinalType::Completed,
                    pre_evaluation_sync_progress.elapsed(),
                    "pre-eval sync plan applied",
                ));

                (
                    before_snapshots,
                    repo_sync_plan,
                    stashed_repos,
                    before_tracked_repos,
                )
            }
        } else {
            (Vec::new(), Vec::new(), Vec::new(), HashMap::new())
        };

    // Capture the sync result so we can always pop stashes, even if sync fails
    let evaluation_result = if is_sync_checkout && sync_options.skip_evaluation {
        let mut skip_eval_progress = console::Progress::new(
            console.clone(),
            "sync",
            None,
            Some("sync --skip-evaluation".into()),
        );
        skip_eval_progress.set_message("saving sync metadata without starlark evaluation");

        let save_result = (|| -> anyhow::Result<()> {
            let workspace_read = workspace_arc.read();
            workspace_read
                .settings
                .save_json()
                .context(format_context!(
                    "while saving sync settings for --skip-evaluation"
                ))?;
            Ok(())
        })();

        let (final_type, final_message) = if save_result.is_ok() {
            (
                console::FinalType::Completed,
                "sync metadata saved; skipped starlark evaluation",
            )
        } else {
            (
                console::FinalType::Failed,
                "failed to save sync metadata while skipping starlark evaluation",
            )
        };

        skip_eval_progress.set_finalize_lines(console::make_finalize_line(
            final_type,
            skip_eval_progress.elapsed(),
            final_message,
        ));

        save_result
    } else {
        run_starlark_modules_with_workspace(
            console.clone(),
            workspace_arc.clone(),
            phase,
            run_workspace,
            is_create_lock_file,
            is_execute_tasks,
        )
    };

    if is_sync_checkout {
        let mut post_eval_sync_progress = console::Progress::new(
            console.clone(),
            "executing post-eval sync actions",
            None,
            None,
        );

        // Pop stashes after sync is complete (or failed)
        // This must happen regardless of sync success to avoid leaving the workspace in a stashed state
        if !stashed_repos.is_empty() {
            post_eval_sync_progress.set_message("popping stashes");
            sync::pop_stashed_repos(console.clone(), workspace_arc.clone(), stashed_repos)
                .context(format_context!("while popping stashes after sync"))?;
        }

        if evaluation_result.is_ok() {
            post_eval_sync_progress.set_message("collect post-eval sync repo status");
            let after_sync_snapshots = sync::collect_repo_sync_snapshots(
                console.clone(),
                workspace_arc.clone(),
                sync::SnapshotStage::PostEvalSync,
            )
            .context(format_context!(
                "while collecting post-eval sync repository revisions"
            ))?;

            let after_tracked_repos = ws::CheckoutSettings::load().unwrap_or_default().repos;

            post_eval_sync_progress.set_finalize_lines(console::make_finalize_line(
                console::FinalType::Finished,
                post_eval_sync_progress.elapsed(),
                "post-eval sync successful",
            ));

            drop(post_eval_sync_progress);

            sync::execute_removed_repo_post_sync_actions(
                console.clone(),
                &before_tracked_repos,
                &after_tracked_repos,
            )
            .context(format_context!(
                "while executing post-eval removed repository actions"
            ))?;

            sync::emit_sync_complete_report(
                console.clone(),
                before_sync_snapshots.as_slice(),
                after_sync_snapshots.as_slice(),
                repo_sync_plan.as_slice(),
            )
            .context(format_context!("while emitting sync completion report"))?;
        }
    }

    let is_new_checkout =
        phase == task::Phase::Checkout && !is_sync_checkout && singleton::get_is_checkout();
    if is_new_checkout && evaluation_result.is_ok() {
        // The workspace has already been created successfully. Don't propagate report
        // errors because a checkout failure causes the new workspace to be removed.
        let report_result = sync::collect_repo_sync_snapshots(
            console.clone(),
            workspace_arc.clone(),
            sync::SnapshotStage::Checkout,
        )
        .map(|snapshots| {
            let store_maintenance_status = if singleton::get_is_ci() {
                None
            } else {
                let store_path = workspace_arc.read().get_store_path();
                store::Store::new_from_store_path(std::path::Path::new(store_path.as_ref()))
                    .ok()
                    .map(|store| store.get_maintenance_status(utils::age::get_now()))
            };
            let report_console = console.clone();
            ci::after_github_group(move || {
                if let Err(error) = sync::emit_checkout_complete_report(
                    report_console.clone(),
                    snapshots.as_slice(),
                    store_maintenance_status,
                ) {
                    logger::Logger::new(report_console, "checkout".into())
                        .warning(format!("Failed to emit checkout report: {error:?}").as_str());
                }
            });
        });

        if let Err(error) = report_result {
            logger::Logger::new(console.clone(), "checkout".into())
                .warning(format!("Failed to emit checkout report: {error:?}").as_str());
        }
    }

    drop(workspace_lock);

    // Now return the original sync result
    evaluation_result
}

pub fn run_lsp(console: console::Console) -> anyhow::Result<()> {
    let workspace = {
        workspace::Workspace::new(
            console.clone(),
            None,
            workspace::IsClearInputs::No,
            None,
            workspace::IsCheckoutPhase::No,
            workspace::IsCreateLogFolder::No,
        )
        .context(format_context!("while running workspace"))?
    };

    let workspace_arc = workspace::WorkspaceArc::new(lock::StateLock::new(workspace));

    use starlark_lsp::server;
    eprintln!("Starting Spaces Starlark server-");

    // collect .star files in workspace
    let workspace_path = workspace_arc.read().absolute_path.to_owned();
    let mut modules = Vec::new();
    let walkdir = walkdir::WalkDir::new(workspace_path.as_ref());
    for entry in walkdir {
        let entry = entry.context(format_context!("Failed to walk directory"))?;
        if entry.file_type().is_file() {
            let path = entry.path();
            if let Some(ext) = path.extension()
                && ext == "star"
                && !path
                    .components()
                    .contains(&std::path::Component::Normal("script".as_ref()))
            {
                modules.push(path.to_path_buf());
            }
        }
    }

    let lsp_context = lsp_context::SpacesContext::new(workspace_arc, lsp_context::ContextMode::Run)
        .context(format_context!(
            "Internal Error: Failed to create spaces lsp context"
        ))?;

    // Note that  we must have our logging only write out to stderr.

    server::stdio_server(lsp_context).context(format_context!("spaces LSP server exited"))?;
    eprintln!("Stopping Spaces Starlark server");

    Ok(())
}

pub fn checkout(
    console: console::Console,
    name: Arc<str>,
    script: Vec<Arc<str>>,
    checkout_repo_script: Option<Arc<str>>,
    create_lock_file: IsCreateLockFile,
    keep_workspace_on_failure: bool,
) -> anyhow::Result<()> {
    let mut checkout_timer = telemetry::time_step("co.checkout_workspace");

    #[derive(Debug, Clone, PartialEq)]
    enum CheckoutCleanup {
        Workspace,
        WorkspaceContents,
    }

    // Checkout will fail if the target dir exists and is not empty
    let checkout_cleanup = if std::path::Path::new(name.as_ref()).exists() {
        let dir = std::fs::read_dir(name.as_ref())
            .context(format_context!("while reading directory {name}"))?;
        if dir.count() > 0 {
            return Err(format_error!(
                "checkout directory must be non-existent or empty"
            ));
        }

        // on cleanup, delete only the contents of the directory
        CheckoutCleanup::WorkspaceContents
    } else {
        // on cleanup, delete the entire directory since it doesn't exist yet
        CheckoutCleanup::Workspace
    };

    std::fs::create_dir_all(name.as_ref())
        .context(format_context!("while creating workspace directory {name}"))?;

    let mut scripts = Vec::new();

    for one_script in script {
        let script_path = if workspace::is_rules_module(&one_script) {
            one_script.clone()
        } else {
            format!("{one_script}.{}", workspace::SPACES_MODULE_NAME).into()
        };

        let script_as_path = std::path::Path::new(script_path.as_ref());
        let file_name: Arc<str> = script_as_path.file_name().unwrap().to_string_lossy().into();

        let one_script_contents = std::fs::read_to_string(script_path.as_ref())
            .context(format_context!("while reading script file {script_path}"))?;

        std::fs::write(format!("{name}/{file_name}"), one_script_contents.as_str()).context(
            format_context!("while writing script file {script_path} to workspace"),
        )?;

        scripts.push((file_name, one_script_contents.into()));
    }

    if let Some(checkout_repo_script) = checkout_repo_script {
        scripts.push((
            workspace::CHECKOUT_FILE_NAME.into(),
            checkout_repo_script.clone(),
        ));
        std::fs::write(
            format!("{name}/{}", workspace::CHECKOUT_FILE_NAME),
            checkout_repo_script.as_ref(),
        )
        .context(format_context!(
            "while writing script file {} to workspace",
            workspace::CHECKOUT_FILE_NAME
        ))?;
    }

    // ENV file is empty at the beginning of checkout
    let env_path = std::path::Path::new(name.as_ref()).join(workspace::ENV_FILE_NAME);
    std::fs::write(env_path, "").context(format_context!(
        "while creating {} file",
        workspace::ENV_FILE_NAME
    ))?;

    let current_working_directory = std::env::current_dir()
        .context(format_context!("Failed to get current working directory"))?;

    let target_workspace_directory = current_working_directory.join(name.as_ref());
    let absolute_path_to_workspace: Arc<str> = target_workspace_directory.to_string_lossy().into();

    checkout_timer.pause();
    let checkout_result = run_starlark_modules_in_workspace(
        console.clone(),
        task::Phase::Checkout,
        Some(absolute_path_to_workspace.clone()),
        workspace::IsClearInputs::No,
        RunWorkspace::Script(scripts),
        create_lock_file,
        IsExecuteTasks::Yes,
    )
    .context(format_context!(
        "while evaluating starlark modules for checkout"
    ));
    checkout_timer.resume();

    if !keep_workspace_on_failure && checkout_result.is_err() {
        {
            if checkout_cleanup == CheckoutCleanup::WorkspaceContents {
                console.log(
                    console::Level::Debug,
                    format!(
                        "Removing contents from existing workspace {absolute_path_to_workspace}",
                    )
                    .as_str(),
                )?;
                let contents = std::fs::read_dir(absolute_path_to_workspace.as_ref()).context(
                    format_context!(
                        "while reading workspace contents for failed workspace {absolute_path_to_workspace}"
                    ),
                )?;

                for entry in contents {
                    let entry = entry.context(format_context!(
                        "while reading workspace entry in failed workspace {absolute_path_to_workspace}"
                    ))?;
                    let path = entry.path();
                    if path.is_file() {
                        std::fs::remove_file(path).context(format_context!(
                            "while removing file in failed workspace {absolute_path_to_workspace}"
                        ))?;
                    } else if path.is_dir() {
                        std::fs::remove_dir_all(path)
                            .context(format_context!("while removing directory in failed workspace {absolute_path_to_workspace}"))?;
                    }
                }
            } else {
                console.log(
                    console::Level::Debug,
                    format!("Cleaning up workspace {absolute_path_to_workspace}").as_str(),
                )?;

                std::fs::remove_dir_all(absolute_path_to_workspace.as_ref()).context(
                    format_context!(
                        "while cleaning up failed workspace {absolute_path_to_workspace}"
                    ),
                )?;
            }
        }
    }

    checkout_result
}
