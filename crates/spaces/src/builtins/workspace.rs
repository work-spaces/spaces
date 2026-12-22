use crate::builtins::eval_context::{get_eval_context, get_eval_context_mut};
use crate::evaluation_profile;
use crate::rules;
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::values::Value;
use starlark::values::none::NoneType;
use std::collections::HashMap;
use utils::{environment, labels, rule, ws};

#[starlark_module]
pub fn globals(builder: &mut GlobalsBuilder) {
    /// Returns true if the workspace is reproducible.
    ///
    /// This function is deprecated and always returns `False`.
    ///
    /// ```python
    /// if workspace.is_reproducible():
    ///     # ...
    /// ```
    ///
    /// # Returns
    /// * `bool`: False (deprecated functionality).
    fn is_reproducible() -> anyhow::Result<bool> {
        evaluation_profile::profile_builtin_call("workspace", "is_reproducible", || {
            // Use cached value from EvalContext to avoid lock contention
            Ok(false)
        })
    }

    /// Returns the path to the shell config file.
    ///
    /// ```python
    /// shell_config = workspace.get_path_to_shell_config()
    /// ```
    ///
    /// # Returns
    /// * `str`: The path to the shell configuration file used by the workspace.
    fn get_path_to_shell_config() -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_shell_config", || {
            Ok(crate::workspace::SHELL_TOML_NAME.to_string())
        })
    }

    /// Returns the digest of the workspace.
    ///
    /// This is only meaningful if the workspace is reproducible, which is typically
    /// determined after the checkout process is complete.
    ///
    /// ```python
    /// digest = workspace.get_digest()
    /// ```
    ///
    /// # Returns
    /// * `str`: The unique digest string of the workspace.
    fn get_digest(eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_digest", || {
            let ctx = get_eval_context(eval)?;
            // Use cached value from EvalContext to avoid lock contention
            Ok(ctx.workspace_digest.to_string())
        })
    }

    /// Returns the short digest of the workspace.
    ///
    /// ```python
    /// short_digest = workspace.get_short_digest()
    /// ```
    ///
    /// # Returns
    /// * `str`: The short digest string of the workspace.
    fn get_short_digest(eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_short_digest", || {
            let ctx = get_eval_context(eval)?;
            // Use cached value from EvalContext to avoid lock contention
            Ok(ctx.workspace_short_digest.to_string())
        })
    }

    /// Returns true if the workspace environment variable is set.
    ///
    /// ```python
    /// if workspace.is_env_var_set("DEBUG_MODE"):
    ///     # ...
    /// ```
    ///
    /// # Arguments
    /// * `var_name`: The name of the environment variable to check.
    ///
    /// # Returns
    /// * `bool`: True if the variable exists in the workspace environment, False otherwise.
    fn is_env_var_set(var_name: &str, eval: &mut Evaluator) -> anyhow::Result<bool> {
        evaluation_profile::profile_builtin_call("workspace", "is_env_var_set", || {
            if var_name == "PATH" {
                return Ok(true);
            }
            let ctx = get_eval_context(eval)?;
            Ok(ctx.workspace_env_vars.contains_key(var_name))
        })
    }

    /// Returns true if the workspace environment variable is set.
    ///
    /// ```python
    /// if workspace.is_env_var_set_to("DEBUG_MODE", "ON"):
    ///     # ...
    /// ```
    ///
    /// # Arguments
    /// * `var_name`: The name of the environment variable to check.
    /// * `var_value`: The expected value of the environment variable.
    ///
    /// # Returns
    /// * `bool`: True if the variable exists and is equal to the expected value, False otherwise.
    fn is_env_var_set_to(
        var_name: &str,
        var_value: &str,
        eval: &mut Evaluator,
    ) -> anyhow::Result<bool> {
        evaluation_profile::profile_builtin_call("workspace", "is_env_var_set_to", || {
            let ctx = get_eval_context(eval)?;
            Ok(ctx
                .workspace_env_vars
                .get(var_name)
                .map(|v| v.as_ref() == var_value)
                .unwrap_or(false))
        })
    }

    /// Returns the value of a workspace environment variable.
    ///
    /// ```python
    /// home_dir = workspace.get_env_var("HOME")
    /// ```
    ///
    /// # Arguments
    /// * `var_name`: The name of the environment variable.
    ///
    /// # Returns
    /// * `str`: The value of the environment variable.
    fn get_env_var(var_name: &str, eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_env_var", || {
            let ctx = get_eval_context(eval)?;

            if let Some(value) = ctx.workspace_env_vars.get(var_name) {
                Ok(value.to_string())
            } else if ctx.is_lsp {
                Ok("<not available to LSP>".to_string())
            } else {
                Err(format_error!(
                    "{var_name} is not set in the workspace environment"
                ))
            }
        })
    }

    /// Sets the workspace environment.
    ///
    /// This is meant for internal use only from the `env.spaces.star` module.
    ///
    /// ```python
    /// workspace.set_env(
    ///     env = {
    ///         "vars": {"CC": "clang", "CXX": "clang++"},
    ///     },
    /// )
    /// ```
    ///
    /// # Arguments
    /// * `env`: Environment definition containing `vars` (`dict`), `paths` (`list`), and `inherited` (`list`).
    fn set_env(
        #[starlark(require = named)] env: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<NoneType> {
        evaluation_profile::profile_builtin_call("workspace", "set_env", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("No active workspace found"))?;

            let any_env = environment::AnyEnvironment::try_from(env.to_json_value()?)
                .context(format_context!("Failed to parse set_env arguments"))?;

            let mut workspace = workspace_arc.write();
            workspace
                .set_env_from_workspace_builtin(any_env)
                .context(format_context!("Failed to update workspace env"))?;

            Ok(NoneType)
        })
    }

    /// Sets the workspace locks.
    ///
    /// This is meant for internal use only from a lock module.
    ///
    /// ```python
    /// workspace.set_locks(
    ///     locks = {"my_lock": "lock_value"},
    /// )
    /// ```
    ///
    /// # Arguments
    /// * `locks`: A dictionary of lock names to lock values.
    fn set_locks(
        #[starlark(require = named)] locks: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<NoneType> {
        evaluation_profile::profile_builtin_call("workspace", "set_locks", || {
            let locks = serde_json::from_value(locks.to_json_value()?)
                .context(format_context!("Failed to parse set_locks arguments"))?;

            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("Internal Error: No active workspace found"))?;
            let mut workspace = workspace_arc.write();

            workspace.update_locks(&locks);

            Ok(NoneType)
        })
    }

    /// Sets whether the workspace should always evaluate scripts.
    ///
    /// ```python
    /// workspace.set_always_evaluate(True)
    /// ```
    ///
    /// # Arguments
    /// * `always_evaluate`: If True, scripts will always be evaluated regardless of caching.
    fn set_always_evaluate(
        always_evaluate: bool,
        eval: &mut Evaluator,
    ) -> anyhow::Result<NoneType> {
        evaluation_profile::profile_builtin_call("workspace", "set_always_evaluate", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("Internal Error: No active workspace found"))?;
            let mut workspace = workspace_arc.write();
            workspace.settings.bin.is_always_evaluate = always_evaluate;
            Ok(NoneType)
        })
    }

    /// Returns the path to the workspace member matching the specified requirement.
    ///
    /// If the member cannot be found, an error is raised.
    ///
    /// ```python
    /// member_req = {
    ///     "url": "https://github.com/example/repo.git",
    ///     "required": {"SemVer": "^1.2.0"}
    /// }
    /// path = workspace.get_path_to_member(member = member_req)
    /// ```
    ///
    /// # Arguments
    /// * `member`: The requirements for the member, containing `url` (`str`) and `required` (`dict`).
    ///
    /// # Returns
    /// * `str`: The workspace path to the matching member.
    fn get_path_to_member(
        #[starlark(require = named)] member: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_member", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("Internal Error: No active workspace found"))?;
            let member_requirement_json = member.to_json_value()?;
            let member_requirement: ws::MemberRequirement =
                serde_json::from_value(member_requirement_json.clone())
                    .context(format_context!("bad options for workspace member"))?;

            let path = workspace_arc
                .read()
                .settings
                .json
                .get_path_to_member(&member_requirement);
            match path {
                Some(p) => Ok(p.to_string()),
                None => Err(format_error!(
                    "`{}` not found in workspace matching {:?}",
                    member_requirement.url,
                    member_requirement.required
                )),
            }
        })
    }

    /// Returns the extracted Spaces store path for the workspace member matching the specified requirement.
    ///
    /// Useful for archives checked out with `link = "None"` so rules can point `PATH` or other
    /// environment variables directly at the extracted archive in the store.
    ///
    /// If no matching member is found, or if the matched member does not have a store path
    /// (for example, a git clone or a pre-upgrade workspace member), an error is raised.
    ///
    /// ```python
    /// member_req = {
    ///     "url": "https://github.com/Kitware/CMake/releases/download/v3.31.0/cmake-3.31.0-linux-x86_64.tar.gz",
    ///     "required": {"SemVer": "^3.31.0"},  # optional: SemVer, Revision, or omit to match any version
    /// }
    /// store_path = workspace.get_path_to_member_in_store(member = member_req)
    /// ```
    ///
    /// # Arguments
    /// * `member`: The requirements for the member, containing `url` (`str`) and optional `required` (`dict` with `SemVer` or `Revision`).
    ///
    /// # Returns
    /// * `str`: The extracted store path for the matching member.
    fn get_path_to_member_in_store(
        #[starlark(require = named)] member: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_member_in_store", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("Internal Error: No active workspace found"))?;
            let member_requirement_json = member.to_json_value()?;
            let member_requirement: ws::MemberRequirement =
                serde_json::from_value(member_requirement_json.clone())
                    .context(format_context!("bad options for workspace member"))?;

            let ws_lock = workspace_arc.read();
            if let Some(store_path) = ws_lock
                .settings
                .json
                .get_store_path_to_member(&member_requirement)
            {
                Ok(store_path.to_string())
            } else if ws_lock
                .settings
                .json
                .get_path_to_member(&member_requirement)
                .is_some()
            {
                Err(format_error!(
                    "`{}` matching {:?} does not have a store path (only store-backed members such as archives record one)",
                    member_requirement.url,
                    member_requirement.required
                ))
            } else {
                Err(format_error!(
                    "`{}` not found in workspace matching {:?}",
                    member_requirement.url,
                    member_requirement.required
                ))
            }
        })
    }

    /// Returns true if the workspace satisfies the specified member requirements.
    ///
    /// ```python
    /// member_req = {
    ///     "url": "https://github.com/example/repo.git",
    ///     "required": {"Revision": "a1b2c3d4e5f6"}
    /// }
    /// if workspace.is_path_to_member_available(member = member_req):
    ///     # ...
    /// ```
    ///
    /// # Arguments
    /// * `member`: The requirements for the member, containing `url` (`str`) and `required` (`dict`).
    ///
    /// # Returns
    /// * `bool`: True if the workspace contains a member matching the requirements, False otherwise.
    fn is_path_to_member_available(
        #[starlark(require = named)] member: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<bool> {
        evaluation_profile::profile_builtin_call("workspace", "is_path_to_member_available", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("Internal Error: No active workspace found"))?;
            let member_requirement_json = member.to_json_value()?;
            let member_requirement: ws::MemberRequirement =
                serde_json::from_value(member_requirement_json.clone())
                    .context(format_context!("bad options for workspace member"))?;

            let path = workspace_arc
                .read()
                .settings
                .json
                .get_path_to_member(&member_requirement);
            match path {
                Some(_) => Ok(true),
                None => Ok(false),
            }
        })
    }

    /// Returns the relative workspace path to the log file for the specified target.
    ///
    /// ```python
    /// log_file = workspace.get_path_to_log_file("build_service")
    /// ```
    ///
    /// # Arguments
    /// * `rule`: The name of the target rule.
    ///
    /// # Returns
    /// * `str`: The relative path to the log file within the workspace.
    fn get_path_to_log_file(rule: &str, eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_log_file", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("No active workspace found"))?;
            {
                let mut workspace = workspace_arc.write();
                workspace.settings.bin.is_always_evaluate = true;
            }
            let workspace = workspace_arc.read();
            let rule_name =
                rules::get_sanitized_rule_name_for_module(rule.into(), &ctx.module_name).context(
                    format_context!("while getting sanitized rule name for `{rule}`"),
                )?;
            Ok(workspace.get_log_file(rule_name.as_ref()).to_string())
        })
    }

    /// Returns the absolute path to the workspace.
    ///
    /// ```python
    /// workspace_path = workspace.get_absolute_path()
    /// ```
    ///
    /// # Returns
    /// * `str`: The absolute path to the workspace.
    fn get_absolute_path(eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_absolute_path", || {
            let ctx = get_eval_context(eval)?;
            Ok(ctx.workspace_absolute_path.to_string())
        })
    }

    /// Returns the repository path in the workspace of the calling script.
    ///
    /// ```python
    /// script_location = workspace.get_path_to_checkout()
    /// ```
    ///
    /// # Returns
    /// * `str`: The path to the directory containing the current script.
    fn get_path_to_checkout(eval: &mut Evaluator) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_checkout", || {
            let ctx = get_eval_context(eval)?;
            Ok(rules::get_checkout_path_for_module(&ctx.module_name).to_string())
        })
    }

    /// Returns the path to the workspace build folder for the current script.
    ///
    /// ```python
    /// build_path = workspace.get_path_to_build_checkout(rule_name = "my_rule")
    /// ```
    ///
    /// # Arguments
    /// * `rule_name`: The name of the rule to get the build checkout path for.
    ///
    /// # Returns
    /// * `str`: The path to the build directory associated with the current script evaluation.
    fn get_path_to_build_checkout(
        #[starlark(require = named)] rule_name: &str,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_build_checkout", || {
            let ctx = get_eval_context(eval)?;
            Ok(
                rules::get_path_to_build_checkout_for_module(rule_name.into(), &ctx.module_name)
                    .context(format_context!(
                        "while getting path to build checkout for `{rule_name}`"
                    ))?
                    .to_string(),
            )
        })
    }

    /// Returns the path to where `run.add_archive()` creates the output archive.
    ///
    /// ```python
    /// archive_info = {
    ///     "input": "dist",
    ///     "name": "release_pkg",
    ///     "version": "2.1.0",
    ///     "driver": "zip",
    /// }
    /// path = workspace.get_path_to_build_archive(rule_name = "package_rule", archive = archive_info)
    /// ```
    ///
    /// # Arguments
    /// * `rule_name`: The name of the rule used to create the archive.
    /// * `archive`: The archive info used to create the archive.
    ///
    /// # Returns
    /// * `str`: The path to the generated output archive.
    fn get_path_to_build_archive(
        #[starlark(require = named)] rule_name: &str,
        #[starlark(require = named)] archive: starlark::values::Value,
        eval: &mut Evaluator,
    ) -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_build_archive", || {
            let ctx = get_eval_context(eval)?;
            let create_archive: archiver::CreateArchive =
                serde_json::from_value(archive.to_json_value()?)
                    .context(format_context!("bad options for archive"))?;

            let sanitized_rule_name =
                rules::get_sanitized_rule_name_for_module(rule_name.into(), &ctx.module_name)
                    .context(format_context!(
                        "while getting sanitized rule name for `{rule_name}`"
                    ))?;

            let folder_name = labels::get_folder_name_from_rule(&sanitized_rule_name);

            Ok(format!(
                "//build/{folder_name}/{}",
                create_archive.get_output_file()
            ))
        })
    }

    /// Returns the archive and sha256 file paths for a build archive.
    ///
    /// ```python
    /// archive_info = {
    ///     "input": "build/install",
    ///     "name": "my_archive",
    ///     "version": "1.0",
    ///     "driver": "tar.gz",
    /// }
    /// info = workspace.get_build_archive_info(rule_name = "my_rule", archive = archive_info)
    /// ```
    ///
    /// # Arguments
    /// * `rule_name`: The name of the rule used to create the archive.
    /// * `archive`: The archive info used to create the archive.
    ///
    /// # Returns
    /// * `dict`: A dictionary containing `archive_path` (`str`) and `sha256_path` (`str`).
    fn get_build_archive_info<'v>(
        #[starlark(require = named)] rule_name: &str,
        #[starlark(require = named)] archive: starlark::values::Value,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        evaluation_profile::profile_builtin_call("workspace", "get_build_archive_info", || {
            let ctx = get_eval_context(eval)?;
            let create_archive: archiver::CreateArchive =
                serde_json::from_value(archive.to_json_value()?)
                    .context(format_context!("bad options for archive"))?;

            let create_archive_output = create_archive.get_output_file();
            let output_sha_suffix = create_archive.get_output_sha256_file();

            let sanitized_rule_name =
                rules::get_sanitized_rule_name_for_module(rule_name.into(), &ctx.module_name)
                    .context(format_context!(
                        "while getting sanitized rule name for `{rule_name}`"
                    ))?;

            let folder_name = labels::get_folder_name_from_rule(&sanitized_rule_name);

            let mut output = HashMap::new();
            let rule_output_path = format!("build/{folder_name}");

            output.insert(
                "archive_path".to_string(),
                format!("{rule_output_path}/{create_archive_output}",),
            );
            output.insert(
                "sha256_path".to_string(),
                format!("{rule_output_path}/{output_sha_suffix}"),
            );

            let json_value = serde_json::to_value(&output)
                .context(format_context!("Failed to convert Result to JSON"))?;

            // Convert the JSON value to a Starlark value
            let heap = eval.heap();
            let alloc_value = heap.alloc(json_value);

            Ok(alloc_value)
        })
    }

    /// Sets the default visibility to private for the current module.
    ///
    ///
    /// ```python
    /// workspace.set_default_module_visibility_private()
    /// ```
    fn set_default_module_visibility_private(eval: &mut Evaluator) -> anyhow::Result<NoneType> {
        evaluation_profile::profile_builtin_call(
            "workspace",
            "set_default_module_visibility_private",
            || {
                let ctx = get_eval_context_mut(eval)?;
                ctx.default_module_visibility = rule::Visibility::Private;
                Ok(NoneType)
            },
        )
    }

    /// Loads a value from the checkout store.
    ///
    /// Values can be set in three ways, listed from highest to lowest priority:
    ///
    /// 1. **Command line**: `--store=KEY=VALUE` (on `checkout`, `checkout-repo`, `co`, `sync`, or `run`).
    ///    These are stored with path `//` and url `<command line>`, and always take
    ///    precedence over all other sources regardless of the `url` or `path` argument.
    /// 2. **`co.spaces.toml`**: The `store` table in a `[entry.Repo]` or `[entry.Workflow]` section.
    ///    TOML values preserve their types (strings, integers, bools, arrays, tables).
    /// 3. **`checkout.store_value()`**: Called from starlark scripts during checkout or sync.
    ///
    /// Returns the stored value associated with the given key, or `None` if the key
    /// does not exist. Values are namespaced by the value written by
    /// `checkout.store_value(..., path = ...)`, or by member path when no
    /// path is provided.
    ///
    /// Exactly one of `url` or `path` may be specified. If neither is given, all
    /// members are searched and the first match is returned. Note that command-line
    /// values are checked first and returned immediately if the key matches,
    /// before consulting `url` or `path`.
    ///
    /// ```python
    /// # Load from a specific member URL (command-line values still take priority)
    /// value = workspace.load_value("my_key", url = "https://github.com/example/repo")
    ///
    /// # Load from a specific path in the workspace
    /// value = workspace.load_value("my_key", path = "spaces")
    ///
    /// # Search all members for the key, returning the first match
    /// value = workspace.load_value("my_key")
    /// ```
    ///
    /// # Arguments
    /// * `key`: The string key to look up.
    /// * `url`: Optional member URL to load from (ignored when a command-line value exists for the key).
    /// * `path`: Optional namespace or workspace path to identify the store entry.
    ///   For member paths, the member with the longest matching path prefix is used
    ///   (ignored when a command-line value exists for the key).
    ///
    /// # Returns
    /// * The stored JSON value (string, number, bool, list, dict), or `None` if the key is not found.
    fn load_value<'v>(
        key: &str,
        #[starlark(require = named, default = NoneType)] url: Value,
        #[starlark(require = named, default = NoneType)] path: Value,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        evaluation_profile::profile_builtin_call("workspace", "load_value", || {
            if !url.is_none() && !path.is_none() {
                return Err(format_error!(
                    "Cannot specify both `url` and `path` in workspace.load_value()"
                ));
            }

            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("No active workspace found"))?;
            let workspace = workspace_arc.read();

            // Command-line store values (path "//") always take priority
            let command_line_value = workspace
                .settings
                .checkout_store
                .entries
                .get("//" as &str)
                .and_then(|entry| entry.values.get(key));

            let json_value = if command_line_value.is_some() {
                command_line_value
            } else if !url.is_none() {
                let url_str = url
                    .unpack_str()
                    .ok_or_else(|| format_error!("url must be a string, got {}", url.get_type()))?;
                // Find the entry whose url matches, then look up the key
                workspace
                    .settings
                    .checkout_store
                    .entries
                    .values()
                    .find(|entry| entry.url.as_ref() == url_str)
                    .and_then(|entry| entry.values.get(key))
            } else if !path.is_none() {
                let path_str = path.unpack_str().ok_or_else(|| {
                    format_error!("path must be a string, got {}", path.get_type())
                })?;
                // Find the member whose path best matches, then look up by that member's path
                let member_path: std::sync::Arc<str> = workspace
                    .settings
                    .json
                    .get_member_from_module_path(path_str.into())
                    .map(|member| member.path.clone())
                    .unwrap_or_else(|| path_str.into());
                workspace
                    .settings
                    .checkout_store
                    .entries
                    .get(&member_path)
                    .and_then(|entry| entry.values.get(key))
            } else {
                // Search all member entries for the key, error if more than one match
                let mut matches: Vec<_> = workspace
                    .settings
                    .checkout_store
                    .entries
                    .iter()
                    .filter_map(|(member_path, entry)| {
                        entry.values.get(key).map(|v| (member_path, v))
                    })
                    .collect();
                if matches.len() > 1 {
                    let paths: Vec<_> = matches.iter().map(|(p, _)| p.as_ref()).collect();
                    return Err(format_error!(
                        "Key '{key}' found in multiple members: {paths:?}. Use `url` or `path` to disambiguate."
                    ));
                }
                matches.pop().map(|(_, v)| v)
            };

            match json_value {
                Some(json_value) => {
                    let heap = eval.heap();
                    let alloc_value = heap.alloc(json_value.clone());
                    Ok(alloc_value)
                }
                None => Ok(Value::new_none()),
            }
        })
    }

    /// Loads all values matching a key from the checkout store.
    ///
    /// This returns values for `key` from the underlying checkout store that
    /// `workspace.load_value()` reads from, across all URLs and paths.
    ///
    /// ```python
    /// values = workspace.load_values("my_key")
    /// for item in values:
    ///     print(item["url"], item["path"], item["value"])
    /// ```
    ///
    /// # Arguments
    /// * `key`: The string key to look up in all checkout store entries.
    ///
    /// # Returns
    /// * `list[dict]`: A list of dictionaries with `url` (`str`), `path` (`str`),
    ///   and `value` (JSON-compatible value).
    fn load_values<'v>(key: &str, eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<Value<'v>> {
        evaluation_profile::profile_builtin_call("workspace", "load_values", || {
            let ctx = get_eval_context(eval)?;
            let workspace_arc = ctx
                .workspace
                .clone()
                .ok_or_else(|| format_error!("No active workspace found"))?;
            let workspace = workspace_arc.read();

            let mut items: Vec<(String, String, serde_json::Value)> = workspace
                .settings
                .checkout_store
                .entries
                .iter()
                .filter_map(|(path, entry)| {
                    entry
                        .values
                        .get(key)
                        .map(|value| (path.to_string(), entry.url.to_string(), value.clone()))
                })
                .collect();

            // Return a deterministic order for callers.
            items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

            let output: Vec<_> = items
                .into_iter()
                .map(|(path, url, value)| {
                    serde_json::json!({
                        "url": url,
                        "path": path,
                        "value": value,
                    })
                })
                .collect();

            let heap = eval.heap();
            let alloc_value = heap.alloc(serde_json::Value::Array(output));
            Ok(alloc_value)
        })
    }

    /// Returns the relative workspace path to the workspce HOME directory.
    ///
    ///
    /// Returns an error if no active workspace is found in the evaluator context.
    fn get_path_to_home() -> anyhow::Result<String> {
        evaluation_profile::profile_builtin_call("workspace", "get_path_to_home", || {
            Ok(ws::SPACES_HOME_NAME.into())
        })
    }
}
