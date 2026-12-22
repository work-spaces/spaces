use crate::{runner, singleton, task, telemetry, tools, workspace};
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use std::sync::Arc;
use utils::{ci, git, logger, workflows};

fn co_logger(console: console::Console) -> logger::Logger {
    logger::Logger::new(console, "co".into())
}

fn handle_new_branch(new_branch: Vec<Arc<str>>) {
    // Add any new branches specified by the command line
    let mut new_branches = singleton::get_new_branches();
    new_branches.extend(new_branch);
    singleton::set_new_branches(new_branches);
}

fn set_workspace_env(env: Vec<Arc<str>>) -> anyhow::Result<()> {
    for env_pair in env.iter() {
        let parts = env_pair.split_once('=');
        if parts.is_none() {
            return Err(format_error!(
                "Invalid env format: {env_pair}.\n Use `--env=VAR=VALUE`"
            ));
        }
    }

    singleton::set_args_env(env).context(format_context!(
        "while setting environment variables for checkout rules"
    ))?;

    Ok(())
}

fn set_workspace_store(store: Vec<Arc<str>>) -> anyhow::Result<()> {
    for store_pair in store.iter() {
        let parts = store_pair.split_once('=');
        if parts.is_none() {
            return Err(format_error!(
                "Invalid store format: {store_pair}.\n Use `--store=KEY=VALUE`"
            ));
        }
    }

    singleton::set_args_store(store).context(format_context!(
        "while setting store values for checkout rules"
    ))?;

    Ok(())
}

pub fn checkout_repo(
    console: console::Console,
    name: Arc<str>,
    repo_args: utils::co::CheckoutRepoArgs,
    args: utils::co::CheckoutArgs,
) -> anyhow::Result<()> {
    let clone = repo_args.clone.unwrap_or(git::Clone::Default);
    let command_docstring =
        utils::co::build_checkout_command_docstring(&name, clone, &repo_args, &args);

    set_workspace_env(args.env).context(format_context!("While checking out repo"))?;
    set_workspace_store(args.store).context(format_context!("While checking out repo"))?;
    singleton::set_args_locks(args.lock).context(format_context!("While checking out repo"))?;

    // get the repo name from the url
    let repo_name = if let Some(rule_name) = repo_args.rule_name {
        rule_name
    } else {
        let repo_name = repo_args
            .url
            .split('/')
            .next_back()
            .context(format_context!("URL is mal-formed {}", repo_args.url))?;

        repo_name.strip_suffix(".git").unwrap_or(repo_name).into()
    };

    let url = &repo_args.url;
    let rev = &repo_args.rev;

    let sparse_args = if let Some(sparse) = repo_args.sparse_checkout.as_ref() {
        if sparse.list.is_empty() {
            return Err(format_error!(
                "--sparse-list must contain at least one entry when --sparse-mode is set"
            ));
        }
        let mode = &sparse.mode;
        let list_items = sparse
            .list
            .iter()
            .map(|item| {
                // Escape for Starlark string literal (backslash must be first)
                let escaped = item
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r");
                format!("\"{escaped}\"")
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("\n    sparse_mode = \"{mode}\",\n    sparse_list = [{list_items}],")
    } else {
        String::new()
    };

    let script: Arc<str> = format!(
        r#"{command_docstring}
load("//@star/prelude/rules/checkout.star", "checkout_add_repo")

checkout_add_repo(
    "{repo_name}",
    url = "{url}",
    rev = "{rev}",
    clone = "{clone}",{sparse_args}
)
"#
    )
    .into();

    {
        let _timer = telemetry::time_step("co.install_tools");
        tools::install_tools(console.clone(), args.force_install_tools)
            .context(format_context!("while installing tools"))?;
    }

    co_logger(console.clone()).debug(format!("Adding branches {:?}", args.new_branch).as_str());
    handle_new_branch(args.new_branch);

    runner::checkout(
        console.clone(),
        name,
        vec![],
        Some(script),
        args.create_lock_file.into(),
        args.keep_workspace_on_failure,
    )
    .context(format_context!("during runner checkout"))?;

    Ok(())
}

pub fn checkout_workflow(
    console: console::Console,
    name: Arc<str>,
    workflow_args: utils::co::CheckoutWorkflowArgs,
    args: utils::co::CheckoutArgs,
) -> anyhow::Result<()> {
    singleton::set_execution_phase(task::Phase::Run);

    let mut script_inputs: Vec<Arc<str>> = vec![];
    script_inputs.extend(workflow_args.script.clone());

    if workflow_args.wf.is_some() && workflow_args.workflow.is_some() {
        return Err(format_error!("Cannot use both --workflow and --wf"));
    }

    set_workspace_env(args.env).context(format_context!("While checking out workflow"))?;
    set_workspace_store(args.store).context(format_context!("While checking out workflow"))?;
    singleton::set_args_locks(args.lock).context(format_context!("While checking out workflow"))?;

    if let Some(workflow) = workflow_args.workflow.or(workflow_args.wf) {
        let _timer = telemetry::time_step("co.resolve_workflow");
        let parts: Vec<_> = workflow.split(':').collect();
        if parts.len() != 2 {
            return Err(format_error!(
                "Invalid workflow format: {}.\n Use --workflow=<directory>:<script>,<script>,...",
                workflow
            ));
        }
        let directory = parts[0];

        let inputs: Vec<_> = parts[1].split(',').collect();
        let mut scripts: Vec<Arc<str>> = vec![];

        let is_workspace_toml = if inputs.len() == 1 {
            let dev_flow = workflows::try_workflows(directory, inputs[0])
                .context(format_context!("Failed to parse workflows"))?;
            if let Some(dev_flow) = dev_flow {
                scripts.extend(dev_flow.checkout_scripts);
                singleton::set_new_branches(dev_flow.new_branches);
                true
            } else {
                false
            }
        } else {
            false
        };

        if !is_workspace_toml {
            scripts.extend(inputs.iter().map(|s| (*s).into()));
        }

        for script in scripts {
            let short_path = format!("{directory}/{script}");
            let long_path = format!("{directory}/{script}.spaces.star");
            if !std::path::Path::new(long_path.as_str()).exists()
                && !std::path::Path::new(short_path.as_str()).exists()
            {
                return Err(format_error!(
                    "Script file not found: {}/{}",
                    directory,
                    script
                ));
            }

            script_inputs.push(format!("{directory}/{script}").into());
        }
    }

    handle_new_branch(args.new_branch);

    for script_path in script_inputs.iter() {
        let script_as_path = std::path::Path::new(script_path.as_ref());
        if let Some(file_name) = script_as_path.file_name() {
            let file_name = file_name.to_string_lossy();
            if file_name == "env" || file_name == workspace::ENV_FILE_NAME {
                return Err(format_error!(
                    "`{}` is a reserved script name",
                    workspace::ENV_FILE_NAME
                ));
            }
        }
    }

    {
        let _timer = telemetry::time_step("co.install_tools");
        tools::install_tools(console.clone(), args.force_install_tools)
            .context(format_context!("while installing tools"))?;
    }

    runner::checkout(
        console.clone(),
        name,
        script_inputs,
        None,
        args.create_lock_file.into(),
        args.keep_workspace_on_failure,
    )
    .context(format_context!("during runner checkout"))?;

    Ok(())
}

fn checkout_co_workflow(
    console: console::Console,
    co: utils::co::CheckoutWorkflow,
    name: Arc<str>,
    keep_workspace_on_failure: bool,
    lock: Vec<Arc<str>>,
) -> anyhow::Result<()> {
    let is_ci: ci::IsCi = singleton::get_is_ci().into();
    let group_name = format!("Spaces Checkout Workflow {name}");
    ci::in_github_group(console.clone(), is_ci, group_name.as_str(), move || {
        let no_dissociate = if co.no_dissociate {
            git::NoDissociate::Yes
        } else {
            singleton::get_no_dissociate()
        };
        singleton::set_no_dissociate(no_dissociate);
        if let Some(toml_store) = co.store {
            singleton::set_args_store_from_toml(toml_store)
                .context(format_context!("while setting toml store values"))?;
        }
        checkout_workflow(
            console.clone(),
            name,
            utils::co::CheckoutWorkflowArgs {
                script: co.script.unwrap_or_default(),
                workflow: co.workflow,
                wf: None,
            },
            utils::co::CheckoutArgs {
                env: co.env.unwrap_or_default(),
                store: vec![],
                store_for_docstring: None,
                new_branch: co.new_branch.unwrap_or_default(),
                create_lock_file: co.create_lock_file.unwrap_or_default(),
                force_install_tools: false,
                keep_workspace_on_failure,
                no_dissociate,
                lock,
            },
        )
        .context(format_context!("in CheckoutWorkflow"))
    })
}

fn render_store_for_docstring(
    store: &std::collections::HashMap<Arc<str>, toml::Value>,
) -> Vec<Arc<str>> {
    let mut values: Vec<Arc<str>> = store
        .iter()
        .map(|(key, value)| {
            let rendered_value = value.to_string();
            format!("{key}={rendered_value}").into()
        })
        .collect();
    values.sort();
    values
}

fn checkout_co_repo(
    console: console::Console,
    co: utils::co::CheckoutRepo,
    name: Arc<str>,
    keep_workspace_on_failure: bool,
    lock: Vec<Arc<str>>,
    locked_by_rev_timestamp: bool,
) -> anyhow::Result<()> {
    let is_ci: ci::IsCi = singleton::get_is_ci().into();
    let group_name = format!("Spaces Checkout Repo {}", co.url);
    ci::in_github_group(console.clone(), is_ci, group_name.as_str(), move || {
        let no_dissociate = if co.no_dissociate {
            git::NoDissociate::Yes
        } else {
            singleton::get_no_dissociate()
        };
        singleton::set_no_dissociate(no_dissociate);
        let store_for_docstring = co.store.as_ref().map(render_store_for_docstring);
        if let Some(toml_store) = co.store {
            singleton::set_args_store_from_toml(toml_store)
                .context(format_context!("while setting toml store values"))?;
        }
        checkout_repo(
            console.clone(),
            name,
            utils::co::CheckoutRepoArgs {
                rule_name: co.rule_name,
                url: co.url,
                rev: co.rev,
                clone: co.clone,
                sparse_checkout: co.sparse_checkout,
                locked_by_rev_timestamp,
            },
            utils::co::CheckoutArgs {
                env: co.env.unwrap_or_default(),
                store: vec![],
                store_for_docstring,
                new_branch: co.new_branch.unwrap_or_default(),
                create_lock_file: co.create_lock_file.unwrap_or_default(),
                force_install_tools: false,
                keep_workspace_on_failure,
                no_dissociate,
                lock,
            },
        )
        .context(format_context!("in CheckoutRepo"))
    })
}

pub fn checkout_co(
    co: utils::co::Checkout,
    console: console::Console,
    name: Arc<str>,
    keep_workspace_on_failure: bool,
    lock: Vec<Arc<str>>,
    locked_by_rev_timestamp: bool,
) -> anyhow::Result<()> {
    let result = match co {
        utils::co::Checkout::Workflow(workflow) => checkout_co_workflow(
            console.clone(),
            workflow,
            name,
            keep_workspace_on_failure,
            lock,
        ),
        utils::co::Checkout::Repo(repo) => checkout_co_repo(
            console.clone(),
            repo,
            name,
            keep_workspace_on_failure,
            lock,
            locked_by_rev_timestamp,
        ),
        utils::co::Checkout::RepoDerived(_) => {
            return Err(format_error!(
                "Internal Error: RepoDerived should be resolved before checkout"
            ));
        }
    };
    result.context(format_context!("during co checkout"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::render_store_for_docstring;
    use std::{collections::HashMap, sync::Arc};

    fn arc(value: &str) -> Arc<str> {
        Arc::from(value)
    }

    #[test]
    fn render_store_for_docstring_preserves_string_quoting_and_types() {
        let store = HashMap::from([
            (arc("bool_like"), toml::Value::String("true".to_string())),
            (arc("actual_bool"), toml::Value::Boolean(true)),
            (
                arc("with_space"),
                toml::Value::String("hello world".to_string()),
            ),
            (
                arc("triple_quote"),
                toml::Value::String("\"\"\"".to_string()),
            ),
        ]);

        let rendered = render_store_for_docstring(&store);

        let expected_actual_bool = format!("actual_bool={}", toml::Value::Boolean(true));
        let expected_bool_like = format!("bool_like={}", toml::Value::String("true".to_string()));
        let expected_with_space = format!(
            "with_space={}",
            toml::Value::String("hello world".to_string())
        );
        let expected_triple_quote =
            format!("triple_quote={}", toml::Value::String("\"\"\"".to_string()));

        assert!(
            rendered
                .iter()
                .any(|value| value.as_ref() == expected_actual_bool)
        );
        assert!(
            rendered
                .iter()
                .any(|value| value.as_ref() == expected_bool_like)
        );
        assert!(
            rendered
                .iter()
                .any(|value| value.as_ref() == expected_with_space)
        );
        assert!(
            rendered
                .iter()
                .any(|value| value.as_ref() == expected_triple_quote)
        );
    }
}
