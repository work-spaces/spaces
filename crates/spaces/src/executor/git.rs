use crate::{label, singleton, workspace};
use anyhow::Context;
use anyhow_source_location::{format_context, format_error};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utils::{features, git, lock, logger, ws};

fn logger(console: console::Console, url: Arc<str>) -> logger::Logger {
    logger::Logger::new(console, url)
}

#[derive(Clone, Copy, PartialEq)]
enum IsNewBranch {
    No,
    Yes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Git {
    pub url: Arc<str>,
    pub spaces_key: Arc<str>,
    pub worktree_path: Arc<str>,
    pub checkout: git::Checkout,
    pub clone: git::Clone,
    pub is_evaluate_spaces_modules: bool,
    pub sparse_checkout: Option<git::SparseCheckout>,
    pub working_directory: Option<Arc<str>>,
}

impl Git {
    fn is_commit_hash(revision: &str) -> bool {
        matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn fetch_commit_if_missing(
        progress: &mut console::Progress,
        repository: &git::Repository,
        revision: &str,
    ) -> anyhow::Result<()> {
        if !Self::is_commit_hash(revision) {
            return Ok(());
        }

        let commit = format!("{revision}^{{commit}}");
        if repository
            .execute(
                progress,
                vec!["cat-file".into(), "-e".into(), commit.into()],
            )
            .is_ok()
        {
            return Ok(());
        }

        repository
            .execute(
                progress,
                vec![
                    "fetch".into(),
                    "--recurse-submodules=no".into(),
                    "origin".into(),
                    revision.into(),
                ],
            )
            .context(format_context!(
                "while fetching commit {revision} from origin"
            ))?;
        Ok(())
    }

    fn rev_to_version(rev: Option<Arc<str>>) -> Option<Arc<str>> {
        if let Some(rev) = rev {
            // many projects use name-v1.2.3 as the tag
            let split_rev = rev.as_ref().split('-').next_back().unwrap_or(rev.as_ref());
            // if rev is semver parse-able, set the version
            let stripped_rev = split_rev.strip_prefix("v").unwrap_or(split_rev.as_ref());
            let version: Option<Arc<str>> = semver::Version::parse(stripped_rev)
                .ok()
                .map(|version| version.to_string().into());
            version
        } else {
            None
        }
    }

    pub fn get_member(&self) -> anyhow::Result<ws::Member> {
        let rev = match &self.checkout {
            git::Checkout::NewBranch(branch_name) => branch_name.clone(),
            git::Checkout::Revision(revision) => revision.clone(),
        };

        let version = Self::rev_to_version(Some(rev.clone()));

        Ok(ws::Member {
            path: self.spaces_key.clone(),
            url: self.url.clone(),
            rev,
            version,
            store_path: None,
        })
    }

    fn get_clone_working_directory(&self, workspace: workspace::WorkspaceArc) -> Arc<str> {
        if let Some(directory) = self.working_directory.as_ref() {
            directory.clone()
        } else {
            workspace.read().get_absolute_path()
        }
    }

    fn get_working_directory_in_repo(&self, workspace: workspace::WorkspaceArc) -> Arc<str> {
        if let Some(directory) = self.working_directory.as_ref() {
            format!("{directory}/{}", self.spaces_key).into()
        } else {
            format!(
                "{}/{}",
                self.get_clone_working_directory(workspace),
                self.spaces_key
            )
            .into()
        }
    }

    fn ensure_bare_repository(
        &self,
        progress: &mut console::Progress,
        workspace: workspace::WorkspaceArc,
        filter: Option<String>,
    ) -> anyhow::Result<(git::BareRepository, lock::FileLock)> {
        let (relative_bare_store_path, name_dot_git) =
            git::BareRepository::url_to_relative_path_and_name(&self.url).context(
                format_context!("Failed to parse repository URL: {}", self.url),
            )?;
        let store_path = workspace.read().get_store_path();
        let store_repo_name: Arc<str> = name_dot_git.clone();
        let bare_repo_path: Arc<str> = format!(
            "{store_path}/{}/{relative_bare_store_path}{store_repo_name}",
            utils::store::SPACES_STORE_BARE
        )
        .into();

        let local_logger = logger(progress.console.clone(), self.url.clone());

        local_logger.debug(format!("bare repository in store at {bare_repo_path}").as_str());

        // Create parent directory for bare repo
        if let Some(parent) = std::path::Path::new(bare_repo_path.as_ref()).parent() {
            std::fs::create_dir_all(parent).context(format_context!(
                "Failed to create bare repository parent directory {}",
                parent.display()
            ))?;
        }

        let mut lock_file = git::new_bare_repo_lock(&bare_repo_path);

        lock_file
            .lock(progress.console.clone())
            .context(format_context!(
                "Failed to lock bare repository {}",
                self.spaces_key
            ))?;

        // Ensure bare repository exists and is up to date
        if !std::path::Path::new(bare_repo_path.as_ref()).exists() {
            local_logger.debug(format!("Creating bare repository at {bare_repo_path}").as_str());

            let mut clone_arguments: Vec<Arc<str>> = vec!["clone".into(), "--bare".into()];

            if let Some(ref filter_str) = filter {
                clone_arguments.push(format!("--filter={filter_str}").into());
            }

            clone_arguments.push(self.url.clone());
            clone_arguments.push(bare_repo_path.clone());

            git::execute_git_command(
                progress,
                &self.url,
                console::ExecuteOptions {
                    arguments: clone_arguments,
                    ..Default::default()
                },
            )
            .with_context(|| {
                singleton::set_is_show_latest_error();
                format_context!("Failed to create bare repository at {bare_repo_path}")
            })?;
        } else {
            local_logger.debug(format!("Bare repository exists at {bare_repo_path}").as_str());

            if singleton::get_is_sync() && !matches!(self.clone, git::Clone::Worktree) {
                local_logger.debug("Skipping bare repository fetch during sync");
            } else {
                local_logger.debug("Fetching updates in bare repository");

                // Fetch updates in bare repo (safe - no working tree to corrupt).
                // `--all` can't be combined with a refspec, and the explicit
                // refspec is needed because `clone --bare` leaves
                // remote.origin.fetch unset.
                git::execute_git_command(
                    progress,
                    &self.url,
                    console::ExecuteOptions {
                        arguments: vec![
                            "--git-dir".into(),
                            bare_repo_path.clone(),
                            "fetch".into(),
                            "--tags".into(),
                            "--force".into(),
                            "--prune".into(),
                            "origin".into(),
                            git::BARE_REPO_FETCH_REFSPEC.into(),
                        ],
                        ..Default::default()
                    },
                )
                .context(format_context!(
                    "Failed to fetch in bare repository {bare_repo_path}"
                ))?;
            }
        }

        let bare_repo = git::BareRepository {
            url: self.url.clone(),
            full_path: bare_repo_path,
            spaces_key: self.spaces_key.clone(),
            name_dot_git,
        };

        Ok((bare_repo, lock_file))
    }

    fn execute_worktree_clone(
        &self,
        progress: &mut console::Progress,
        workspace: workspace::WorkspaceArc,
    ) -> anyhow::Result<()> {
        logger(progress.console.clone(), self.url.clone()).message("execute worktree clone");

        let (bare_repo, _lock_file) =
            self.ensure_bare_repository(progress, workspace.clone(), None)?;

        // Worktrees share the bare repository's config and `worktree add`
        // checks out immediately, so configure LFS on the bare repository.
        // The bare repository has no working tree to materialize.
        let _ = git::Repository::new(self.url.clone(), bare_repo.full_path.clone())
            .ensure_lfs_filter_config(progress)
            .context(format_context!(
                "while configuring git-lfs in bare repository"
            ))?;

        match &self.checkout {
            git::Checkout::NewBranch(branch_name) => {
                let worktree = bare_repo
                    .add_worktree(progress, &self.worktree_path)
                    .context(format_context!("Failed to add worktree"))?;

                let repository = worktree.to_repository();
                let revision = repository
                    .resolve_revision(progress, branch_name)
                    .context(format_context!("while resolving revision {branch_name}"))?;

                worktree
                    .switch_new_branch(progress, branch_name, &revision.commit)
                    .context(format_context!(
                        "while switching to new branch {branch_name}"
                    ))?;
            }
            git::Checkout::Revision(revision) => {
                // Check if revision is a branch using the bare repository
                let temp_repo = git::Repository::new(self.url.clone(), bare_repo.full_path.clone());

                if temp_repo.is_branch(progress, revision) {
                    // Create worktree directly on the branch
                    let _worktree = bare_repo
                        .add_worktree_on_branch(progress, &self.worktree_path, revision)
                        .context(format_context!(
                            "while adding worktree on branch {revision}"
                        ))?;
                } else {
                    // Create detached worktree and checkout the revision
                    let worktree = bare_repo
                        .add_worktree(progress, &self.worktree_path)
                        .context(format_context!("while adding detached worktree"))?;

                    let repository = worktree.to_repository();
                    let revision_result = repository
                        .resolve_revision(progress, revision)
                        .context(format_context!("while resolving revision {revision}"))?;

                    worktree
                        .checkout(progress, &revision_result.commit)
                        .context(format_context!(
                            "while checking out revision {revision} in worktree"
                        ))?;
                }
            }
        };

        // Track workspace link to bare repository
        let (relative_bare_store_path, name_dot_git) =
            git::BareRepository::url_to_relative_path_and_name(&self.url).context(
                format_context!("while parsing repository URL for store link"),
            )?;
        // `relative_bare_store_path` already ends with '/' so do NOT add
        // another separator before `name_dot_git` to avoid double-slash paths.
        let store_relative_path: Arc<str> = format!(
            "{}/{}{}",
            utils::store::SPACES_STORE_BARE,
            relative_bare_store_path,
            name_dot_git
        )
        .into();

        // Ensure store entry exists before adding workspace link
        workspace
            .write()
            .add_store_entry(store_relative_path.clone())
            .context(format_context!("while adding store entry"))?;

        workspace
            .write()
            .add_store_link(
                store_relative_path,
                self.spaces_key.clone(),
                utils::store::CloneType::Worktree,
            )
            .context(format_context!("while adding worktree store link"))?;

        Ok(())
    }

    fn clone_arguments_and_source(
        url: Arc<str>,
        bare_repo_path: Arc<str>,
        local_clone: git::LocalClone,
    ) -> (Vec<Arc<str>>, Arc<str>) {
        match local_clone {
            git::LocalClone::No => (
                vec!["--reference".into(), bare_repo_path, "--dissociate".into()],
                url,
            ),
            git::LocalClone::Yes => (
                // Defer checkout until after `origin` is rewritten so LFS smudge
                // uses the real remote instead of the bare cache.
                vec!["--local".into(), "--no-checkout".into()],
                bare_repo_path,
            ),
        }
    }

    fn fetch_ref_in_bare_repo(
        &self,
        progress: &mut console::Progress,
        bare_repo_path: &Arc<str>,
    ) -> anyhow::Result<()> {
        let rev = match &self.checkout {
            git::Checkout::Revision(rev) | git::Checkout::NewBranch(rev) => rev,
        };

        let bare_repo = git::Repository::new(self.url.clone(), bare_repo_path.clone());

        if Self::is_commit_hash(rev) {
            Self::fetch_commit_if_missing(progress, &bare_repo, rev)?;
            return Ok(());
        }

        // `git clone --local` copies `refs/heads/*` and `refs/tags/*` (not
        // `refs/remotes/origin/*`). Keep branch updates in remote-tracking refs
        // (matching `BARE_REPO_FETCH_REFSPEC`) so an existing worktree sharing
        // this bare repo cache cannot reject the fetch for a checked-out branch;
        // `sync_local_clone_refs_from_bare_repo` copies them into the clone.
        // Arbitrary revisions (abbreviated commit IDs, HEAD, refs/tags/...,
        // etc.) that already resolve in the refreshed bare repo are accepted.
        let target_ref = rev.split(':').next().unwrap_or(rev.as_ref());

        let fetch_refspec =
            |progress: &mut console::Progress, refspec: String| -> anyhow::Result<()> {
                bare_repo.execute(
                    progress,
                    vec![
                        "fetch".into(),
                        "--recurse-submodules=no".into(),
                        "--force".into(),
                        "origin".into(),
                        refspec.into(),
                    ],
                )
            };

        let ref_exists = |progress: &mut console::Progress, full_ref: &str| -> bool {
            bare_repo
                .execute(
                    progress,
                    vec!["show-ref".into(), "--verify".into(), full_ref.into()],
                )
                .is_ok()
        };

        let resolves_to_commit = |progress: &mut console::Progress, rev_expr: &str| -> bool {
            let commit = format!("{rev_expr}^{{commit}}");
            bare_repo
                .execute(
                    progress,
                    vec![
                        "rev-parse".into(),
                        "--verify".into(),
                        "--quiet".into(),
                        commit.into(),
                    ],
                )
                .is_ok()
        };

        // Explicit `refs/tags/<tag>`: verify locally or fetch without double-prefixing.
        if let Some(tag) = target_ref.strip_prefix("refs/tags/") {
            let tag_ref = format!("refs/tags/{tag}");
            if ref_exists(progress, &tag_ref) {
                return Ok(());
            }

            let tag_refspec = format!("+{tag_ref}:{tag_ref}");
            return fetch_refspec(progress, tag_refspec).context(format_context!(
                "while fetching ref {target_ref} into bare repository {}",
                bare_repo_path
            ));
        }

        // Explicit `refs/heads/<branch>` or `refs/remotes/origin/<branch>`:
        // update the remote-tracking ref in the bare repo.
        if let Some(branch) = target_ref
            .strip_prefix("refs/heads/")
            .or_else(|| target_ref.strip_prefix("refs/remotes/origin/"))
        {
            let branch_refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
            return fetch_refspec(progress, branch_refspec).context(format_context!(
                "while fetching ref {target_ref} into bare repository {}",
                bare_repo_path
            ));
        }

        // Any other explicit `refs/...` ref cannot be prefixed as a short
        // branch or tag name; accept it if it already resolves in the bare repo.
        if target_ref.starts_with("refs/") {
            if resolves_to_commit(progress, target_ref) {
                return Ok(());
            }
            return Err(format_error!(
                "while resolving ref {target_ref} in bare repository {}",
                bare_repo_path
            ));
        }

        // For short branch names, always refresh `refs/remotes/origin/<name>` so
        // it is current without touching `refs/heads/<name>` (which may be
        // checked out in a worktree sharing this bare repo).
        let is_known_branch = ref_exists(progress, &format!("refs/heads/{target_ref}"))
            || ref_exists(progress, &format!("refs/remotes/origin/{target_ref}"));
        if is_known_branch {
            let branch_refspec =
                format!("+refs/heads/{target_ref}:refs/remotes/origin/{target_ref}");
            return fetch_refspec(progress, branch_refspec).context(format_context!(
                "while fetching ref {target_ref} into bare repository {}",
                bare_repo_path
            ));
        }

        let tag_ref = format!("refs/tags/{target_ref}");
        if ref_exists(progress, &tag_ref) {
            return Ok(());
        }

        // Accept arbitrary revisions (e.g. abbreviated commit ID, HEAD, main~1)
        // that resolve in the refreshed bare repository.
        if resolves_to_commit(progress, target_ref) {
            return Ok(());
        }

        // Otherwise, the ref is not yet present locally; try fetching it as a
        // branch or tag from origin.
        let branch_refspec = format!("+refs/heads/{target_ref}:refs/remotes/origin/{target_ref}");
        if fetch_refspec(progress, branch_refspec).is_ok() {
            return Ok(());
        }

        let tag_refspec = format!("+refs/tags/{target_ref}:refs/tags/{target_ref}");
        fetch_refspec(progress, tag_refspec).context(format_context!(
            "while fetching ref {target_ref} into bare repository {}",
            bare_repo_path
        ))?;

        Ok(())
    }

    fn sync_local_clone_refs_from_bare_repo(
        progress: &mut console::Progress,
        workspace_repo: &git::Repository,
        bare_repo_path: &Arc<str>,
    ) -> anyhow::Result<()> {
        // `git clone --local` initializes `refs/remotes/origin/*` from the bare
        // repo's `refs/heads/*`, which may be stale or checked out in a worktree.
        // Pull the bare repo's refreshed `refs/remotes/origin/*` without pruning
        // so branches only present in `refs/heads/*` on a fresh bare clone remain.
        workspace_repo
            .execute(
                progress,
                vec![
                    "fetch".into(),
                    "--recurse-submodules=no".into(),
                    "--force".into(),
                    bare_repo_path.clone(),
                    "+refs/remotes/origin/*:refs/remotes/origin/*".into(),
                ],
            )
            .context(format_context!(
                "while updating remote-tracking refs from bare repository {}",
                bare_repo_path
            ))
    }

    fn execute_default_clone(
        &self,
        progress: &mut console::Progress,
        workspace: workspace::WorkspaceArc,
        filter: Option<String>,
        is_new_branch: IsNewBranch,
    ) -> anyhow::Result<()> {
        let local_clone = if workspace
            .read()
            .features
            .is_enabled(features::Feature::GitLocalClone)
        {
            git::LocalClone::Yes
        } else {
            git::LocalClone::No
        };
        let clone_strategy = match local_clone {
            git::LocalClone::No => "--reference --dissociate",
            git::LocalClone::Yes => "--local",
        };
        logger(progress.console.clone(), self.url.clone()).message(
            format!(
                "execute clone ({clone_strategy}) with filter {:?}",
                filter.clone().unwrap_or("None".to_string())
            )
            .as_str(),
        );

        if is_new_branch == IsNewBranch::Yes && singleton::get_is_sync() {
            if singleton::get_sync_options().force {
                logger(progress.console.clone(), self.url.clone())
                    .warning("Skipping update for dev branch during sync operation.");
            }
            return Ok(());
        }

        // Step 2: Handle existing workspace
        let repo_workspace_path = std::path::Path::new(self.spaces_key.as_ref());
        let repo_workspace_path_exists = repo_workspace_path.exists();
        let repo_workspace_has_content = if repo_workspace_path_exists {
            let entries = std::fs::read_dir(repo_workspace_path).context(format_context!(
                "while reading existing workspace directory {}",
                self.spaces_key
            ))?;
            entries.count() > 0
        } else {
            false
        };

        if repo_workspace_has_content {
            logger(progress.console.clone(), self.url.clone()).debug(
                format!(
                    "{} already exists and is populated - try to update",
                    repo_workspace_path.display()
                )
                .as_str(),
            );

            let existing_repo = git::Repository::new(self.url.clone(), self.spaces_key.clone());

            // Clones made before git-lfs was configured need it before any
            // checkout below. Files already checked out remain LFS pointers
            // until they are materialized.
            let is_lfs_newly_enabled =
                existing_repo
                    .ensure_lfs_filter_config(progress)
                    .context(format_context!(
                        "while configuring git-lfs in existing workspace"
                    ))?;

            if existing_repo.is_dirty(progress, git::IgnoreSubmodules::Yes) {
                logger(progress.console.clone(), self.url.clone()).warning(
                    format!(
                        "{} already exists and is dirty - not updating",
                        self.spaces_key
                    )
                    .as_str(),
                );
                // Materializing leaves files with local changes untouched.
                // This is the only chance, as the filter is now enabled.
                if is_lfs_newly_enabled == git::IsLfsFilterNewlyEnabled::Yes {
                    existing_repo
                        .materialize_lfs_files(progress)
                        .context(format_context!(
                            "while materializing LFS files in existing workspace"
                        ))?;
                }
                return Ok(());
            }

            logger(progress.console.clone(), self.url.clone())
                .debug("Fetching updates in existing workspace");

            let force_fetch_tags = !workspace
                .read()
                .features
                .is_enabled(features::Feature::SkipForceFetchTags);

            existing_repo
                .fetch_with_tags(progress, force_fetch_tags, git::IgnoreSubmodules::Yes)
                .context(format_context!(
                    "while fetching updates in existing workspace"
                ))?;

            if let git::Checkout::Revision(revision) = &self.checkout {
                Self::fetch_commit_if_missing(progress, &existing_repo, revision)?;
            }

            // Checkout the desired revision
            existing_repo
                .checkout(progress, &self.checkout)
                .context(format_context!(
                    "while checking out existing workspace revision"
                ))?;

            // If on a branch, pull latest unless sync explicitly disables branch updates
            // or the workspace is locked by top-level rev timestamp.
            let is_branch_update_disabled_for_sync = singleton::get_is_sync()
                && (singleton::get_sync_options().no_update_branches
                    || workspace.read().settings.is_locked_by_rev_timestamp());
            if !is_branch_update_disabled_for_sync
                && existing_repo.is_head_branch(progress)
                && existing_repo.is_remote_branch_tracked(progress)
            {
                existing_repo
                    .pull(progress, git::IsRecurseSubmodules::No)
                    .context(format_context!(
                        "while pulling latest changes in existing workspace"
                    ))?;
            }

            if is_lfs_newly_enabled == git::IsLfsFilterNewlyEnabled::Yes {
                existing_repo
                    .materialize_lfs_files(progress)
                    .context(format_context!(
                        "while materializing LFS files in existing workspace"
                    ))?;
            }

            return Ok(());
        }

        let (bare_repo, _lock_file) = self
            .ensure_bare_repository(progress, workspace.clone(), filter.clone())
            .context(format_context!("while ensuring bare repository"))?;

        if repo_workspace_path_exists {
            logger(progress.console.clone(), self.url.clone()).debug(
                format!(
                    "{} already exists, but is not populated, try to clone",
                    repo_workspace_path.display()
                )
                .as_str(),
            );
        }

        if local_clone == git::LocalClone::Yes {
            self.fetch_ref_in_bare_repo(progress, &bare_repo.full_path)?;
        }

        // Step 3: Clone from the bare repo.
        // By default, clone from origin using `--reference <bare_repo> --dissociate`,
        // leaving a fully self-contained clone. With the `git-local-clone` feature enabled,
        // clone directly from the bare repo using `--local` and rewrite `origin` back to `self.url`.
        logger(progress.console.clone(), self.url.clone()).debug(
            format!(
                "Cloning {} from bare repo using {clone_strategy}",
                self.spaces_key
            )
            .as_str(),
        );

        let workspace_directory = self.get_clone_working_directory(workspace.clone());

        let mut clone_arguments: Vec<Arc<str>> = vec!["clone".into()];

        let is_clone_with_commit_graph = workspace
            .read()
            .features
            .is_enabled(features::Feature::CloneWithCommitGraph);

        if !is_clone_with_commit_graph {
            clone_arguments.extend(vec![
                "-c".into(),
                "core.commitGraph=false".into(),
                "-c".into(),
                "fetch.writeCommitGraph=false".into(),
                "-c".into(),
                "gc.writeCommitGraph=false".into(),
            ]);
        }

        clone_arguments.extend(git::get_lfs_clone_arguments(
            progress,
            &self.url,
            &workspace_directory,
        ));

        let (strategy_arguments, clone_source) = Self::clone_arguments_and_source(
            self.url.clone(),
            bare_repo.full_path.clone(),
            local_clone,
        );
        clone_arguments.extend(strategy_arguments);

        // Add filter if specified (currently unused - Default and Blobless both use full clones)
        if let Some(ref filter_str) = filter {
            clone_arguments.push(format!("--filter={filter_str}").into());
        }

        // Handle sparse checkout (local clones already pass --no-checkout)
        if self.sparse_checkout.is_some() && local_clone == git::LocalClone::No {
            clone_arguments.push("--no-checkout".into());
        }

        // Add the clone source (original URL for reference clone, bare repo path for local clone)
        clone_arguments.push(clone_source);

        // Add the destination
        clone_arguments.push(self.spaces_key.clone());

        git::execute_git_command(
            progress,
            &self.url,
            console::ExecuteOptions {
                arguments: clone_arguments,
                working_directory: Some(workspace_directory),
                ..Default::default()
            },
        )
        .context(format_context!(
            "while cloning repository with {clone_strategy}"
        ))?;

        // Step 4: Setup sparse checkout if needed
        let workspace_repo = git::Repository::new(self.url.clone(), self.spaces_key.clone());

        if local_clone == git::LocalClone::Yes {
            Self::sync_local_clone_refs_from_bare_repo(
                progress,
                &workspace_repo,
                &bare_repo.full_path,
            )?;
            workspace_repo
                .set_remote_url(progress, "origin", &self.url)
                .context(format_context!(
                    "while rewriting origin remote URL to {}",
                    self.url
                ))?;
        }

        // Conditional user LFS config (e.g. `includeIf "gitdir:..."`) can only
        // be evaluated now that the repository exists.
        let is_lfs_newly_enabled =
            workspace_repo
                .ensure_lfs_filter_config(progress)
                .context(format_context!(
                    "while configuring git-lfs in cloned repository"
                ))?;

        if let Some(sparse_checkout) = self.sparse_checkout.as_ref() {
            workspace_repo
                .setup_sparse_checkout(progress, sparse_checkout)
                .context(format_context!("while setting up sparse checkout"))?;
        }

        // A raw commit ID may not be reachable from any branch or tag, so the
        // regular clone fetch will not include it. Fetch it explicitly if needed.
        if let git::Checkout::Revision(revision) = &self.checkout {
            Self::fetch_commit_if_missing(progress, &workspace_repo, revision)?;
        }

        // Step 5: Checkout the desired revision
        workspace_repo
            .checkout(progress, &self.checkout)
            .context(format_context!(
                "while checking out revision in cloned repository"
            ))?;

        // Step 6: If on a branch, reset to origin
        if let git::Checkout::Revision(rev) = &self.checkout
            && workspace_repo.is_branch(progress, rev)
        {
            logger(progress.console.clone(), self.url.clone())
                .debug(format!("Resetting to origin/{rev}").as_str());
            workspace_repo
                .reset_hard_origin_branch(progress, rev)
                .context(format_context!("while resetting to origin/{rev}"))?;
        }

        // The clone may have checked out pointers if the LFS filter was only
        // enabled above.
        if is_lfs_newly_enabled == git::IsLfsFilterNewlyEnabled::Yes {
            workspace_repo
                .materialize_lfs_files(progress)
                .context(format_context!(
                    "while materializing LFS files in cloned repository"
                ))?;
        }

        logger(progress.console.clone(), self.url.clone())
            .debug("Reference clone completed successfully");

        // Track workspace link to bare repository
        let (relative_bare_store_path, name_dot_git) =
            git::BareRepository::url_to_relative_path_and_name(&self.url).context(
                format_context!("while parsing repository URL for store link"),
            )?;
        // `relative_bare_store_path` already ends with '/' so do NOT add
        // another separator before `name_dot_git` to avoid double-slash paths.
        let store_relative_path: Arc<str> = format!(
            "{}/{}{}",
            utils::store::SPACES_STORE_BARE,
            relative_bare_store_path,
            name_dot_git
        )
        .into();

        // Ensure store entry exists before adding workspace link
        workspace
            .write()
            .add_store_entry(store_relative_path.clone())
            .context(format_context!("while adding store entry"))?;

        workspace
            .write()
            .add_store_link(
                store_relative_path.clone(),
                self.spaces_key.clone(),
                utils::store::CloneType::Reference,
            )
            .context(format_context!("while adding reference store link"))?;

        Ok(())
    }

    fn execute_shallow_clone(
        &self,
        progress: &mut console::Progress,
        workspace_directory: Arc<str>,
    ) -> anyhow::Result<()> {
        let url_logger = logger(progress.console.clone(), self.url.clone());
        url_logger.message("execute shallow clone");

        let revision = match &self.checkout {
            git::Checkout::NewBranch(branch_name) => {
                return Err(anyhow::anyhow!(
                    "Cannot create a new branch {branch_name} with a shallow clone"
                ))
                .context(format_context!(
                    "while validating shallow clone checkout mode"
                ));
            }
            git::Checkout::Revision(revision) => revision.clone(),
        };
        let is_commit = Self::is_commit_hash(&revision);

        let mut clone_arguments: Vec<Arc<str>> = vec!["clone".into()];
        clone_arguments.extend(git::get_lfs_clone_arguments(
            progress,
            &self.url,
            &workspace_directory,
        ));
        clone_arguments.extend([
            "--depth".into(),
            "1".into(),
            self.url.clone(),
            self.spaces_key.clone(),
            "--branch".into(),
            revision.clone(),
            "--single-branch".into(),
        ]);

        // Add --no-checkout if sparse checkout is specified
        if self.sparse_checkout.is_some() {
            clone_arguments.push("--no-checkout".into());
        }

        let clone_options = console::ExecuteOptions {
            arguments: clone_arguments,
            working_directory: Some(workspace_directory.clone()),
            ..Default::default()
        };

        let clone_path: Arc<str> = std::path::Path::new(workspace_directory.as_ref())
            .join(self.spaces_key.as_ref())
            .to_string_lossy()
            .into();
        let incomplete_clone =
            std::path::Path::new(clone_path.as_ref()).join(".git/spaces-shallow-clone-incomplete");
        let is_resuming_clone = incomplete_clone.is_file();
        let should_run_clone = if is_resuming_clone {
            anyhow::ensure!(
                is_commit,
                "Incomplete shallow clone at {clone_path}; retry with a full commit hash or remove the incomplete clone directory"
            );
            url_logger.debug(format!("Resuming incomplete shallow clone at {clone_path}").as_str());
            true
        } else if std::path::Path::new(clone_path.as_ref()).exists() {
            let entries = std::fs::read_dir(clone_path.as_ref()).context(format_context!(
                "while reading existing shallow clone directory {clone_path}"
            ))?;

            if entries.count() > 0 {
                url_logger
                    .warning(format!("{clone_path} already exists and is populated").as_str());
                false
            } else {
                url_logger
                    .debug(format!("{clone_path} already exists but is empty - cloning").as_str());
                true
            }
        } else {
            true
        };

        let workspace_repo = git::Repository::new(self.url.clone(), clone_path.clone());
        if is_commit {
            if !should_run_clone
                && (workspace_repo.is_dirty(progress, git::IgnoreSubmodules::Yes)
                    || workspace_repo.is_head_branch(progress)
                    || (workspace_repo.get_commit_hash(progress)?.as_deref()
                        != Some(revision.as_ref())
                        && workspace_repo
                            .has_local_commits_not_on_remotes(progress)
                            .context(format_context!(
                                "while checking for local commits in existing shallow clone"
                            ))?))
            {
                url_logger.warning(
                    format!("{clone_path} has local changes, a checked out branch, or unpublished commits - not updating")
                        .as_str(),
                );
                return Ok(());
            }

            if should_run_clone {
                // Mark the directory before init so an interrupted fetch or checkout
                // is not mistaken for a completed clone on the next run.
                std::fs::create_dir_all(incomplete_clone.parent().unwrap()).context(
                    format_context!("while creating shallow clone directory {clone_path}"),
                )?;
                std::fs::write(&incomplete_clone, "").context(format_context!(
                    "while marking shallow clone incomplete at {clone_path}"
                ))?;

                // Older Git versions only support SHA-1 and ignore this variable.
                // On newer versions it overrides the user's default object format.
                git::execute_git_command(
                    progress,
                    &self.url,
                    console::ExecuteOptions {
                        arguments: vec!["init".into()],
                        working_directory: Some(clone_path.clone()),
                        environment: vec![(
                            "GIT_DEFAULT_HASH".into(),
                            if revision.len() == 64 {
                                "sha256"
                            } else {
                                "sha1"
                            }
                            .into(),
                        )],
                        ..Default::default()
                    },
                )
                .context(format_context!("while initializing shallow clone"))?;

                // Resolve insteadOf aliases before distinguishing local paths from
                // remote URLs. --get-url does not contact the remote.
                let resolved_url = git::execute_git_command(
                    progress,
                    &self.url,
                    console::ExecuteOptions {
                        arguments: vec!["ls-remote".into(), "--get-url".into(), self.url.clone()],
                        working_directory: Some(clone_path.clone()),
                        is_return_stdout: true,
                        ..Default::default()
                    },
                )
                .context(format_context!("while resolving shallow clone source"))?
                .ok_or_else(|| format_error!("Git did not return a URL for {}", self.url))?;
                let resolved_url = resolved_url.trim_end_matches(['\r', '\n']);
                // Unlike clone, fetch resolves local paths from inside the new repo.
                // A colon before the first slash denotes a URL or scp-style remote.
                let origin_url = if std::path::Path::new(resolved_url).is_relative()
                    && !resolved_url.split('/').next().unwrap_or("").contains(':')
                {
                    std::path::absolute(workspace_directory.as_ref())
                        .context(format_context!("while resolving shallow clone source"))?
                        .join(resolved_url)
                        .to_string_lossy()
                        .into()
                } else {
                    self.url.clone()
                };
                // Setting the URL is idempotent when resuming an incomplete clone.
                workspace_repo
                    .execute(
                        progress,
                        vec!["config".into(), "remote.origin.url".into(), origin_url],
                    )
                    .context(format_context!("while configuring shallow clone origin"))?;
            }

            workspace_repo
                .execute(
                    progress,
                    vec![
                        "fetch".into(),
                        "--depth=1".into(),
                        "--tags".into(),
                        // Keep the previous tracking ref until checkout succeeds,
                        // so a failed update is not mistaken for unpublished work.
                        "--refmap=".into(),
                        "origin".into(),
                        revision.clone(),
                    ],
                )
                .context(format_context!(
                    "while fetching shallow commit {revision}; the remote must allow fetching this full commit ID"
                ))?;
        } else if should_run_clone {
            url_logger.trace(format!("git clone {clone_options:?}").as_str());

            progress
                .execute_process("git", clone_options)
                .context(format_context!("while executing shallow clone"))?;
        }

        let is_resuming_checkout = is_resuming_clone
            && workspace_repo
                .get_commit_hash(progress)
                .ok()
                .flatten()
                .is_some();

        // For a new clone, conditional user LFS config (e.g.
        // `includeIf "gitdir:..."`) can only be evaluated now that the
        // repository exists.
        let is_lfs_newly_enabled =
            workspace_repo
                .ensure_lfs_filter_config(progress)
                .context(format_context!(
                    "while configuring git-lfs in shallow clone"
                ))?;

        // Setup sparse checkout if needed
        if let Some(sparse_checkout) = self.sparse_checkout.as_ref() {
            url_logger.debug("Setting up sparse checkout for shallow clone");

            workspace_repo
                .setup_sparse_checkout(progress, sparse_checkout)
                .context(format_context!(
                    "while setting up sparse checkout for shallow clone"
                ))?;
        }

        if is_commit {
            workspace_repo
                .execute(
                    progress,
                    vec!["checkout".into(), "--detach".into(), revision.clone()],
                )
                .context(format_context!("while checking out shallow commit"))?;
            workspace_repo
                .execute(
                    progress,
                    vec![
                        "update-ref".into(),
                        "refs/remotes/origin/spaces-commit".into(),
                        revision.clone(),
                    ],
                )
                .context(format_context!("while tracking checked out shallow commit"))?;
            // Preserve the pinned tracking ref across ordinary fetches and pruning.
            // Only change the refspec after checkout succeeds, so failed updates
            // leave the previous commit tracked and can be retried safely.
            workspace_repo
                .execute(
                    progress,
                    vec![
                        "config".into(),
                        "remote.origin.fetch".into(),
                        format!("+{revision}:refs/remotes/origin/spaces-commit").into(),
                    ],
                )
                .context(format_context!(
                    "while configuring shallow commit fetch refspec"
                ))?;
        } else if self.sparse_checkout.is_some() {
            url_logger.debug("Checking out files for sparse checkout");
            workspace_repo
                .checkout(progress, &self.checkout)
                .context(format_context!(
                    "while checking out sparse files for shallow clone"
                ))?;
        }

        // A fresh commit checkout already smudges selected files. Avoid an LFS
        // pull that would also fetch excluded sparse files. Existing checkouts,
        // including interrupted ones, may still contain pointers.
        if (!is_commit || !should_run_clone || is_resuming_checkout)
            && is_lfs_newly_enabled == git::IsLfsFilterNewlyEnabled::Yes
        {
            workspace_repo
                .materialize_lfs_files(progress)
                .context(format_context!(
                    "while materializing LFS files in shallow clone"
                ))?;
        }

        if is_commit && should_run_clone {
            std::fs::remove_file(&incomplete_clone).context(format_context!(
                "while marking shallow clone complete at {clone_path}"
            ))?;
        }

        Ok(())
    }

    pub fn execute(
        &self,
        progress: &mut console::Progress,
        workspace: workspace::WorkspaceArc,
        name: &str,
    ) -> anyhow::Result<()> {
        // The logic in Repo::uses_bare_repository() needs to stay in sync
        // with the logic here. Default and Blobless use a bare repository cache.
        // By default, `--reference <bare_repo> --dissociate` copies objects locally
        // from the bare repo cache and removes the alternates file. With the
        // `git-local-clone` feature enabled, spaces fetches the target ref into the
        // bare repo, clones directly with `git clone --local <bare_repo>`, and
        // rewrites `origin` back to the remote URL.
        // Note: Default and Blobless are now equivalent - both create full clones
        // without filters to avoid "unable to read sha1 file" errors.
        //
        let is_new_branch = if workspace.read().is_dev_branch(name) {
            IsNewBranch::Yes
        } else {
            IsNewBranch::No
        };

        self.clone
            .validate_feature_flags(&workspace.read().features)
            .context(format_context!("while validating clone feature flags"))?;

        match self.clone {
            git::Clone::Worktree => self.execute_worktree_clone(progress, workspace.clone()),
            git::Clone::Default | git::Clone::Blobless => {
                self.execute_default_clone(progress, workspace.clone(), None, is_new_branch)
            }
            git::Clone::Shallow => self.execute_shallow_clone(
                progress,
                self.get_clone_working_directory(workspace.clone()),
            ),
        }
        .map_err(|err| {
            format_error!("Failed to execute git clone workflow for rule {name}\n{err:?}")
        })?;

        let ref_name = match &self.checkout {
            git::Checkout::NewBranch(branch_name) => branch_name.clone(),
            git::Checkout::Revision(branch_name) => branch_name.clone(),
        };
        logger(progress.console.clone(), self.url.clone())
            .debug(format!("using ref {ref_name}").as_str());

        let mut is_locked = false;
        let working_directory = self.get_working_directory_in_repo(workspace.clone());

        let mut member = match self.get_member() {
            Ok(mut member) => {
                if member.version.is_none() {
                    let latest_tag = git::get_latest_tag(progress, &self.url, &self.spaces_key)
                        .map_err(|err| {
                            format_error!("Failed to get latest tag for rule {name}\n{err:?}")
                        })?;
                    member.version = Self::rev_to_version(latest_tag.clone());
                }
                Some(member)
            }
            Err(_) => {
                logger(progress.console.clone(), self.url.clone())
                    .warning(format!("Failed to member to settings for: {}", self.url).as_str());
                None
            }
        };

        let is_locked_by_rev_timestamp = singleton::get_is_locked_by_rev_timestamp()
            || workspace.read().settings.is_locked_by_rev_timestamp();
        let is_top_level_checkout_repo = name.starts_with("//checkout:");

        let is_use_lock = if is_new_branch == IsNewBranch::No {
            workspace.read().settings.is_use_locks()
        } else {
            false
        };

        let is_create_lock_file = workspace.read().is_create_lock_file;

        logger(progress.console.clone(), self.url.clone())
            .debug(format!("Is Create lock file: {is_create_lock_file}").as_str());
        logger(progress.console.clone(), self.url.clone())
            .debug(format!("Is use lock: {is_use_lock}").as_str());

        if !is_create_lock_file || is_locked_by_rev_timestamp {
            let repo_name = label::get_rule_name_from_label(name);

            // First check locks pinned in workspace settings (includes `--lock=<path>=<rev>`).
            let settings_lock = workspace.read().get_settings_lock_for_repo(name);

            // Then check workspace lock-file locks if --locked is enabled.
            let workspace_lock = if settings_lock.is_none() && is_use_lock {
                let workspace_read = workspace.read();
                let workspace_lock = workspace_read
                    .locks
                    .get(name)
                    .or(workspace_read.locks.get(repo_name))
                    .cloned();
                if workspace_lock.is_some() {
                    logger(progress.console.clone(), self.url.clone()).debug(
                        format!("Found workspace lock for {name}: {workspace_lock:?}").as_str(),
                    );
                }
                workspace_lock
            } else {
                None
            };

            let rev_timestamp_lock = if is_locked_by_rev_timestamp
                && !is_top_level_checkout_repo
                && is_new_branch == IsNewBranch::No
            {
                singleton::get_rev_timestamp_lock()
            } else {
                None
            };

            // Finally fall back to rev timestamp lock for branch-specified dependent repos.
            let (commit_hash_lock, lock_source) = if let Some(lock) = settings_lock {
                logger(progress.console.clone(), self.url.clone())
                    .debug(format!("Found settings lock for {name}: {lock}").as_str());
                (Some(lock), "workspace settings")
            } else if let Some(lock) = workspace_lock {
                (Some(lock), "workspace lock file")
            } else if let Some(timestamp) = rev_timestamp_lock {
                if git::is_branch_ref(progress, &self.url, working_directory.as_ref(), &ref_name) {
                    let search_ref = git::resolve_branch_search_ref(
                        progress,
                        &self.url,
                        working_directory.as_ref(),
                        &ref_name,
                    );
                    let mut commit_hash = git::get_commit_at_timestamp(
                        progress,
                        &self.url,
                        working_directory.as_ref(),
                        &search_ref,
                        timestamp,
                    )
                    .map_err(|err| {
                        format_error!(
                            "Failed to find commit on `{search_ref}` at timestamp {timestamp} for rule {name}\n{err:?}"
                        )
                    })?;

                    if commit_hash.is_none()
                        && git::is_shallow_repository(
                            progress,
                            &self.url,
                            working_directory.as_ref(),
                        )
                        .unwrap_or(false)
                    {
                        let (remote, branch) = search_ref
                            .strip_prefix("refs/remotes/")
                            .and_then(|rest| rest.split_once('/'))
                            .unwrap_or(("origin", ref_name.as_ref()));

                        logger(progress.console.clone(), self.url.clone()).debug(
                            format!(
                                "shallow repo {name} has no commit at or before {timestamp}; fetching history from {remote} {branch}"
                            )
                            .as_str(),
                        );

                        if let Err(err) = git::fetch_shallow_since(
                            progress,
                            &self.url,
                            working_directory.as_ref(),
                            remote,
                            branch,
                            timestamp,
                        ) {
                            logger(progress.console.clone(), self.url.clone()).debug(
                                format!(
                                    "shallow-since fetch failed for {name}, will fall back to unshallow: {err:?}"
                                )
                                .as_str(),
                            );
                        }

                        commit_hash = git::get_commit_at_timestamp(
                            progress,
                            &self.url,
                            working_directory.as_ref(),
                            &search_ref,
                            timestamp,
                        )
                        .map_err(|err| {
                            format_error!(
                                "Failed to find commit on `{search_ref}` at timestamp {timestamp} for rule {name}\n{err:?}"
                            )
                        })?;

                        if commit_hash.is_none()
                            && git::is_shallow_repository(
                                progress,
                                &self.url,
                                working_directory.as_ref(),
                            )
                            .unwrap_or(false)
                        {
                            git::fetch_unshallow(
                                progress,
                                &self.url,
                                working_directory.as_ref(),
                                remote,
                            )
                            .map_err(|err| {
                                format_error!(
                                    "Failed to unshallow repo `{name}` from `{remote}` to find commit at or before timestamp {timestamp}\n{err:?}"
                                )
                            })?;

                            commit_hash = git::get_commit_at_timestamp(
                                progress,
                                &self.url,
                                working_directory.as_ref(),
                                &search_ref,
                                timestamp,
                            )
                            .map_err(|err| {
                                format_error!(
                                    "Failed to find commit on `{search_ref}` at timestamp {timestamp} for rule {name}\n{err:?}"
                                )
                            })?;
                        }
                    }

                    let commit_hash = commit_hash.ok_or_else(|| {
                        format_error!(
                            "No commit found on branch `{ref_name}` (searched `{search_ref}`) at or before timestamp {timestamp} for rule {name}"
                        )
                    })?;
                    (Some(commit_hash), "rev timestamp")
                } else {
                    (None, "")
                }
            } else {
                (None, "")
            };

            logger(progress.console.clone(), self.url.clone())
                .debug(format!("Is lock for {name}: {commit_hash_lock:?}").as_str());

            let effective_rev = commit_hash_lock.clone().unwrap_or_else(|| ref_name.clone());

            if let Some(commit_hash) = commit_hash_lock {
                logger(progress.console.clone(), self.url.clone()).info(
                    format!("applying locked revision {commit_hash} from {lock_source} at {name}")
                        .as_str(),
                );

                let options = console::ExecuteOptions {
                    working_directory: Some(working_directory.clone()),
                    arguments: vec!["checkout".into(), "--detach".into(), commit_hash.clone()],
                    ..Default::default()
                };

                if let Some(member) = member.as_mut() {
                    member.rev = commit_hash.clone();
                    member.version = Self::rev_to_version(Some(commit_hash.clone()));
                }

                logger(progress.console.clone(), self.url.clone())
                    .debug(format!("{}: git {options:?}", self.spaces_key).as_str());

                git::execute_git_command(progress, &self.url, options).map_err(|err| {
                    format_error!("Failed to checkout lock revision for rule {name}\n{err:?}")
                })?;

                is_locked = true;
            }

            if is_locked_by_rev_timestamp && is_top_level_checkout_repo {
                if git::is_branch_ref(
                    progress,
                    &self.url,
                    working_directory.as_ref(),
                    effective_rev.as_ref(),
                ) {
                    return Err(format_error!(
                        "--locked-by-rev-timestamp requires the top-level repo rev (`{effective_rev}`) to be a commit or tag, not a branch"
                    ));
                }

                let timestamp = git::get_commit_timestamp(
                    progress,
                    &self.url,
                    working_directory.as_ref(),
                    "HEAD",
                )
                .map_err(|err| {
                    format_error!(
                        "Failed to get commit timestamp for top-level repo rev `{effective_rev}`\n{err:?}"
                    )
                })?;
                singleton::set_rev_timestamp_lock(timestamp);
                logger(progress.console.clone(), self.url.clone()).info(
                    format!(
                        "locking dependent branch repos to rev `{effective_rev}` timestamp {timestamp}"
                    )
                    .as_str(),
                );
            }
        }

        if is_create_lock_file {
            logger(progress.console.clone(), self.url.clone()).debug("creating lock file");
            if let Some(commit_hash) =
                git::get_commit_hash(progress, &self.url, working_directory.as_ref()).map_err(
                    |err| format_error!("Failed to get commit hash for rule {name}\n{err:?}"),
                )?
            {
                let rev: Arc<str> =
                    if let Some(tag) = git::get_commit_tag(progress, &self.url, &self.spaces_key) {
                        tag
                    } else {
                        commit_hash
                    };
                // strip the trailing newline
                workspace.write().add_git_commit_lock(name, rev);
            }
        }

        if is_new_branch == IsNewBranch::Yes && !singleton::get_is_sync() {
            logger(progress.console.clone(), self.url.clone()).message("creating new branch");
            let new_branch = workspace.read().get_new_branch_name();
            let options = console::ExecuteOptions {
                working_directory: Some(working_directory.clone()),
                arguments: vec!["switch".into(), "-c".into(), new_branch],
                ..Default::default()
            };

            logger(progress.console.clone(), self.url.clone())
                .debug(format!("{}: git {options:?}", self.spaces_key).as_str());

            git::execute_git_command(progress, &self.url, options)
                .map_err(|err| format_error!("Failed to create branch for rule {name}\n{err:?}"))?;
        }

        // after possibly checking out the lock commit, check if on a branch or commit
        if !is_locked {
            let is_branch =
                git::is_branch(progress, &self.url, working_directory.as_ref(), &ref_name);
            if is_branch {
                logger(progress.console.clone(), self.url.clone())
                    .debug(format!("{} is a branch", self.spaces_key).as_str());
            }
        }

        if let Some(member) = member {
            logger(progress.console.clone(), self.url.clone()).debug("Adding member to workspace");
            workspace.write().add_member(member);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_arguments_and_source_match_local_clone_mode() {
        let (default_args, default_source) = Git::clone_arguments_and_source(
            "https://example.com/repo.git".into(),
            "bare-repo".into(),
            git::LocalClone::No,
        );
        assert_eq!(default_args.len(), 3);
        assert_eq!(default_args[0].as_ref(), "--reference");
        assert_eq!(default_args[1].as_ref(), "bare-repo");
        assert_eq!(default_args[2].as_ref(), "--dissociate");
        assert_eq!(default_source.as_ref(), "https://example.com/repo.git");

        let (local_args, local_source) = Git::clone_arguments_and_source(
            "https://example.com/repo.git".into(),
            "bare-repo".into(),
            git::LocalClone::Yes,
        );
        assert_eq!(local_args.len(), 2);
        assert_eq!(local_args[0].as_ref(), "--local");
        assert_eq!(local_args[1].as_ref(), "--no-checkout");
        assert_eq!(local_source.as_ref(), "bare-repo");
    }

    #[test]
    fn fetch_ref_in_bare_repo_updates_stale_branch_for_local_clone() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("source.git");
        let dest = temp_dir.path().join("dest");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let initial_commit = commit_shallow_clone_files(&source, "initial");
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        let updated_commit = commit_shallow_clone_files(&source, "updated");
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"]),
            initial_commit
        );

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: dest.to_str().unwrap().into(),
            worktree_path: "dest".into(),
            checkout: git::Checkout::Revision("main".into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: None,
        };
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        let bare_path: Arc<str> = bare.to_str().unwrap().into();
        executor
            .fetch_ref_in_bare_repo(&mut progress, &bare_path)
            .unwrap();
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/remotes/origin/main"]),
            updated_commit
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"]),
            initial_commit
        );

        let (args, clone_source) = Git::clone_arguments_and_source(
            executor.url.clone(),
            bare_path.clone(),
            git::LocalClone::Yes,
        );
        let mut clone_cmd = vec!["clone".to_string()];
        clone_cmd.extend(args.iter().map(|a| a.to_string()));
        clone_cmd.push(clone_source.to_string());
        clone_cmd.push(dest.to_str().unwrap().to_string());
        let clone_cmd_refs: Vec<&str> = clone_cmd.iter().map(String::as_str).collect();
        run_git(temp_dir.path(), &clone_cmd_refs);

        let workspace_repo =
            git::Repository::new(executor.url.clone(), executor.spaces_key.clone());
        Git::sync_local_clone_refs_from_bare_repo(&mut progress, &workspace_repo, &bare_path)
            .unwrap();
        workspace_repo
            .set_remote_url(&mut progress, "origin", &executor.url)
            .unwrap();
        workspace_repo
            .checkout(&mut progress, &executor.checkout)
            .unwrap();
        workspace_repo
            .reset_hard_origin_branch(&mut progress, "main")
            .unwrap();

        assert_eq!(run_git(&dest, &["rev-parse", "HEAD"]), updated_commit);
        assert_eq!(
            run_git(&dest, &["remote", "get-url", "origin"]),
            source.to_str().unwrap()
        );
        assert!(!dest.join(".git/objects/info/alternates").exists());
    }

    #[test]
    fn fetch_ref_in_bare_repo_handles_branch_checked_out_in_worktree() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("source.git");
        let worktree = temp_dir.path().join("worktree");
        let dest = temp_dir.path().join("dest");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let initial_commit = commit_shallow_clone_files(&source, "initial");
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

        let updated_commit = commit_shallow_clone_files(&source, "updated");

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: dest.to_str().unwrap().into(),
            worktree_path: "dest".into(),
            checkout: git::Checkout::Revision("main".into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: None,
        };
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        let bare_path: Arc<str> = bare.to_str().unwrap().into();
        executor
            .fetch_ref_in_bare_repo(&mut progress, &bare_path)
            .unwrap();
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/remotes/origin/main"]),
            updated_commit
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"]),
            initial_commit
        );

        let (args, clone_source) = Git::clone_arguments_and_source(
            executor.url.clone(),
            bare_path.clone(),
            git::LocalClone::Yes,
        );
        let mut clone_cmd = vec!["clone".to_string()];
        clone_cmd.extend(args.iter().map(|a| a.to_string()));
        clone_cmd.push(clone_source.to_string());
        clone_cmd.push(dest.to_str().unwrap().to_string());
        let clone_cmd_refs: Vec<&str> = clone_cmd.iter().map(String::as_str).collect();
        run_git(temp_dir.path(), &clone_cmd_refs);

        let workspace_repo =
            git::Repository::new(executor.url.clone(), executor.spaces_key.clone());
        Git::sync_local_clone_refs_from_bare_repo(&mut progress, &workspace_repo, &bare_path)
            .unwrap();
        workspace_repo
            .set_remote_url(&mut progress, "origin", &executor.url)
            .unwrap();
        workspace_repo
            .checkout(&mut progress, &executor.checkout)
            .unwrap();
        workspace_repo
            .reset_hard_origin_branch(&mut progress, "main")
            .unwrap();

        assert_eq!(run_git(&dest, &["rev-parse", "HEAD"]), updated_commit);
    }

    #[test]
    fn fetch_ref_in_bare_repo_fetches_dangling_commit() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("source.git");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        commit_shallow_clone_files(&source, "initial");
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        run_git(&source, &["checkout", "--detach"]);
        let dangling_commit = commit_shallow_clone_files(&source, "dangling");

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "checkout".into(),
            worktree_path: "checkout".into(),
            checkout: git::Checkout::Revision(dangling_commit.clone().into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: None,
        };
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        let bare_path: Arc<str> = bare.to_str().unwrap().into();
        executor
            .fetch_ref_in_bare_repo(&mut progress, &bare_path)
            .unwrap();

        let commit_obj = format!("{dangling_commit}^{{commit}}");
        run_git(&bare, &["cat-file", "-e", &commit_obj]);
    }

    #[test]
    fn fetch_ref_in_bare_repo_accepts_arbitrary_revisions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let bare = temp_dir.path().join("source.git");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let initial_commit = commit_shallow_clone_files(&source, "initial");
        run_git(&source, &["tag", "v1.0"]);
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        let updated_commit = commit_shallow_clone_files(&source, "updated");
        run_git(&source, &["tag", "v1.1"]);

        let abbreviated_initial = &initial_commit[..7];
        let bare_path: Arc<str> = bare.to_str().unwrap().into();

        for rev in [
            abbreviated_initial,
            "HEAD",
            "refs/tags/v1.0",
            "refs/tags/v1.1",
            "refs/heads/main",
        ] {
            let executor = Git {
                url: source.to_str().unwrap().into(),
                spaces_key: "checkout".into(),
                worktree_path: "checkout".into(),
                checkout: git::Checkout::Revision(rev.into()),
                clone: git::Clone::Default,
                is_evaluate_spaces_modules: false,
                sparse_checkout: None,
                working_directory: None,
            };
            let mut progress =
                console::Progress::new(console::Console::new_null(), "test", None, None);
            executor
                .fetch_ref_in_bare_repo(&mut progress, &bare_path)
                .unwrap_or_else(|err| panic!("failed for rev {rev}: {err:#}"));
        }

        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/remotes/origin/main"]),
            updated_commit
        );
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/tags/v1.1"]),
            updated_commit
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

    fn commit_shallow_clone_files(directory: &std::path::Path, contents: &str) -> String {
        for name in ["selected", "excluded"] {
            std::fs::create_dir_all(directory.join(name)).unwrap();
            std::fs::write(directory.join(name).join("file.txt"), contents).unwrap();
        }
        run_git(directory, &["add", "."]);
        run_git(directory, &["commit", "-m", contents]);
        run_git(directory, &["rev-parse", "HEAD"])
    }

    fn shallow_commit_clone_fixture(
        is_sparse: bool,
    ) -> (tempfile::TempDir, Git, console::Progress) {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let revision = commit_shallow_clone_files(&source, "initial");
        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "checkout".into(),
            worktree_path: "checkout".into(),
            checkout: git::Checkout::Revision(revision.into()),
            clone: git::Clone::Shallow,
            is_evaluate_spaces_modules: false,
            sparse_checkout: is_sparse.then(|| git::SparseCheckout {
                list: vec!["selected".into()],
                ..Default::default()
            }),
            working_directory: None,
        };
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into())
            .unwrap();
        (temp_dir, executor, progress)
    }

    #[test]
    fn fetches_dangling_commit_by_hash() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let target = temp_dir.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&target).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        run_git(
            &source,
            &["commit", "--allow-empty", "-m", "dangling commit"],
        );
        let revision = run_git(&source, &["rev-parse", "HEAD"]);
        run_git(&source, &["update-ref", "-d", "refs/heads/main"]);

        run_git(&target, &["init", "--object-format=sha1"]);
        run_git(
            &target,
            &["remote", "add", "origin", source.to_str().unwrap()],
        );

        let repository = git::Repository::new(
            source.to_str().unwrap().into(),
            target.to_str().unwrap().into(),
        );
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        Git::fetch_commit_if_missing(&mut progress, &repository, &revision).unwrap();
        assert_eq!(run_git(&target, &["rev-parse", "FETCH_HEAD"]), revision);

        Git::fetch_commit_if_missing(&mut progress, &repository, &revision).unwrap();
    }

    #[test]
    fn shallow_commit_clone_updates_existing_checkout() {
        for is_sparse in [false, true] {
            let (temp_dir, mut executor, mut progress) = shallow_commit_clone_fixture(is_sparse);
            let checkout = temp_dir.path().join("checkout");
            let revision = commit_shallow_clone_files(&temp_dir.path().join("source"), "updated");
            executor.checkout = git::Checkout::Revision(revision.clone().into());

            // Updating and rerunning the same rule must both keep the requested commit.
            for _ in 0..2 {
                executor
                    .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into())
                    .unwrap();
                assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), revision);
                assert_eq!(
                    std::fs::read_to_string(checkout.join("selected/file.txt")).unwrap(),
                    "updated"
                );
                assert_eq!(checkout.join("excluded/file.txt").exists(), !is_sparse);
                assert_eq!(run_git(&checkout, &["status", "--porcelain"]), "");
                assert_eq!(run_git(&checkout, &["rev-list", "--count", "HEAD"]), "1");
                assert_eq!(
                    run_git(
                        &checkout,
                        &["rev-parse", "refs/remotes/origin/spaces-commit"]
                    ),
                    revision
                );
                assert_eq!(
                    run_git(&checkout, &["config", "--get", "remote.origin.fetch"]),
                    format!("+{revision}:refs/remotes/origin/spaces-commit")
                );
            }
        }
    }

    #[test]
    fn shallow_commit_clone_fetches_tags_for_locks_and_versions() {
        for is_sparse in [false, true] {
            for is_annotated in [false, true] {
                let (temp_dir, mut executor, mut progress) =
                    shallow_commit_clone_fixture(is_sparse);
                let source = temp_dir.path().join("source");
                let original_revision = run_git(&source, &["rev-parse", "HEAD"]);
                commit_shallow_clone_files(&source, "untagged intermediate commit");
                let revision = commit_shallow_clone_files(&source, "release");
                for (tag, commit) in [
                    ("v1.0.0", original_revision.as_str()),
                    ("v1.2.3", revision.as_str()),
                ] {
                    if is_annotated {
                        run_git(
                            &source,
                            &[
                                "-c",
                                "tag.gpgsign=false",
                                "tag",
                                "-a",
                                tag,
                                "-m",
                                tag,
                                commit,
                            ],
                        );
                    } else {
                        run_git(&source, &["tag", tag, commit]);
                    }
                }
                executor.checkout = git::Checkout::Revision(revision.clone().into());

                for spaces_key in ["checkout", "fresh-checkout"] {
                    executor.spaces_key = spaces_key.into();
                    executor
                        .execute_shallow_clone(
                            &mut progress,
                            temp_dir.path().to_str().unwrap().into(),
                        )
                        .unwrap();
                    let checkout = temp_dir.path().join(spaces_key);
                    let directory = checkout.to_str().unwrap();
                    assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), revision);
                    assert_eq!(run_git(&checkout, &["rev-list", "--count", "HEAD"]), "1");
                    assert_eq!(run_git(&checkout, &["rev-list", "--all", "--count"]), "2");

                    let tag = git::get_latest_tag(&mut progress, &executor.url, directory).unwrap();
                    assert_eq!(tag.as_deref(), Some("v1.2.3"));
                    assert_eq!(Git::rev_to_version(tag).as_deref(), Some("1.2.3"));

                    // Locks can name either the fetched commit's tag or an older release.
                    for (tag, commit) in [
                        ("v1.2.3", revision.as_str()),
                        ("v1.0.0", original_revision.as_str()),
                    ] {
                        run_git(&checkout, &["checkout", "--detach", tag]);
                        assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), commit);
                        assert_eq!(run_git(&checkout, &["rev-list", "--count", "HEAD"]), "1");
                        assert_eq!(
                            git::get_commit_tag(&mut progress, &executor.url, directory).as_deref(),
                            Some(tag)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shallow_commit_clone_retries_failed_updates() {
        for is_sparse in [false, true] {
            for lock_file in ["index.lock", "refs/remotes/origin/spaces-commit.lock"] {
                let (temp_dir, mut executor, mut progress) =
                    shallow_commit_clone_fixture(is_sparse);
                let checkout = temp_dir.path().join("checkout");
                let original_revision = run_git(&checkout, &["rev-parse", "HEAD"]);
                let revision =
                    commit_shallow_clone_files(&temp_dir.path().join("source"), "updated");
                executor.checkout = git::Checkout::Revision(revision.clone().into());
                let lock_path = checkout.join(".git").join(lock_file);
                std::fs::write(&lock_path, "").unwrap();
                let result = executor
                    .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into());
                assert!(
                    result.is_err(),
                    "{lock_file} must prevent completing the update"
                );
                std::fs::remove_file(lock_path).unwrap();
                let expected_head = if lock_file == "index.lock" {
                    &original_revision
                } else {
                    &revision
                };
                assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), *expected_head);
                assert_eq!(
                    run_git(&checkout, &["config", "--get", "remote.origin.fetch"]),
                    format!("+{original_revision}:refs/remotes/origin/spaces-commit")
                );
                let repository =
                    git::Repository::new(executor.url.clone(), checkout.to_str().unwrap().into());
                repository
                    .fetch_with_prune(&mut progress, git::IgnoreSubmodules::Yes)
                    .unwrap();
                assert_eq!(
                    run_git(
                        &checkout,
                        &["rev-parse", "refs/remotes/origin/spaces-commit"]
                    ),
                    original_revision
                );

                executor
                    .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into())
                    .unwrap();
                assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), revision);
                assert_eq!(
                    run_git(
                        &checkout,
                        &["rev-parse", "refs/remotes/origin/spaces-commit"]
                    ),
                    revision
                );
                assert_eq!(
                    std::fs::read_to_string(checkout.join("selected/file.txt")).unwrap(),
                    "updated"
                );
            }
        }
    }

    #[test]
    fn shallow_commit_clone_preserves_local_work() {
        for is_sparse in [false, true] {
            for local_work in ["modified", "staged", "untracked", "branch", "commit"] {
                let (temp_dir, mut executor, mut progress) =
                    shallow_commit_clone_fixture(is_sparse);
                let checkout = temp_dir.path().join("checkout");
                let original_revision = run_git(&checkout, &["rev-parse", "HEAD"]);
                let revision =
                    commit_shallow_clone_files(&temp_dir.path().join("source"), "updated");
                match local_work {
                    "modified" | "staged" => {
                        std::fs::write(checkout.join("selected/file.txt"), "local changes")
                            .unwrap();
                        if local_work == "staged" {
                            run_git(&checkout, &["add", "selected/file.txt"]);
                        }
                    }
                    "untracked" => {
                        std::fs::write(checkout.join("selected/local.txt"), "local changes")
                            .unwrap();
                    }
                    "branch" => {
                        run_git(&checkout, &["switch", "-c", "development"]);
                    }
                    "commit" => {
                        std::fs::write(checkout.join("selected/file.txt"), "local commit").unwrap();
                        run_git(&checkout, &["add", "selected/file.txt"]);
                        run_git(&checkout, &["commit", "-m", "local commit"]);
                    }
                    _ => unreachable!(),
                }
                let head = run_git(&checkout, &["rev-parse", "HEAD"]);
                let status = run_git(&checkout, &["status", "--porcelain"]);
                let contents = std::fs::read_to_string(checkout.join("selected/file.txt")).unwrap();
                executor.checkout = git::Checkout::Revision(revision.into());
                if let Some(sparse_checkout) = executor.sparse_checkout.as_mut() {
                    sparse_checkout.list = vec!["excluded".into()];
                }
                executor
                    .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into())
                    .unwrap();
                assert_eq!(
                    run_git(&checkout, &["rev-parse", "HEAD"]),
                    head,
                    "{local_work}"
                );
                assert_eq!(run_git(&checkout, &["status", "--porcelain"]), status);
                assert_eq!(
                    std::fs::read_to_string(checkout.join("selected/file.txt")).unwrap(),
                    contents
                );
                assert_eq!(checkout.join("excluded/file.txt").exists(), !is_sparse);
                assert_eq!(
                    run_git(
                        &checkout,
                        &["rev-parse", "refs/remotes/origin/spaces-commit"]
                    ),
                    original_revision
                );
                if local_work == "branch" {
                    assert_eq!(
                        run_git(&checkout, &["branch", "--show-current"]),
                        "development"
                    );
                }
                if local_work == "untracked" {
                    assert_eq!(
                        std::fs::read_to_string(checkout.join("selected/local.txt")).unwrap(),
                        "local changes"
                    );
                }
            }
        }
    }

    #[test]
    fn shallow_commit_clone_tracks_remote_commit_across_fetches() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        run_git(&source, &["commit", "--allow-empty", "-m", "initial"]);
        let revision = run_git(&source, &["rev-parse", "HEAD"]);
        run_git(&source, &["commit", "--allow-empty", "-m", "remote update"]);

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "checkout".into(),
            worktree_path: "checkout".into(),
            checkout: git::Checkout::Revision(revision.clone().into()),
            clone: git::Clone::Shallow,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: None,
        };
        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute_shallow_clone(&mut progress, temp_dir.path().to_str().unwrap().into())
            .unwrap();

        let checkout = temp_dir.path().join("checkout");
        let repository = git::Repository::new(executor.url, checkout.to_str().unwrap().into());
        assert_eq!(run_git(&checkout, &["rev-parse", "HEAD"]), revision);
        assert_eq!(run_git(&checkout, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(
            run_git(&checkout, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );
        assert!(
            !repository
                .has_local_commits_not_on_remotes(&mut progress)
                .unwrap(),
            "the fetched commit must not be considered unpublished"
        );

        repository.fetch(&mut progress).unwrap();
        repository
            .fetch_with_prune(&mut progress, git::IgnoreSubmodules::Yes)
            .unwrap();
        assert_eq!(
            run_git(
                &checkout,
                &["rev-parse", "refs/remotes/origin/spaces-commit"]
            ),
            revision
        );
        assert_eq!(run_git(&checkout, &["rev-list", "--count", "HEAD"]), "1");
        assert!(
            !repository
                .has_local_commits_not_on_remotes(&mut progress)
                .unwrap(),
            "fetching and pruning must preserve the pinned remote-tracking ref"
        );

        run_git(
            &checkout,
            &["commit", "--allow-empty", "-m", "local update"],
        );
        assert!(
            repository
                .has_local_commits_not_on_remotes(&mut progress)
                .unwrap(),
            "genuinely local commits must still be detected"
        );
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

    struct CwdGuard(std::path::PathBuf);

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    fn make_test_workspace(workspace_dir: &std::path::Path) -> (workspace::WorkspaceArc, CwdGuard) {
        let orig_cwd = std::env::current_dir().unwrap();
        std::fs::write(workspace_dir.join("env.spaces.star"), "").unwrap();
        let console = console::Console::new_null();
        let ws = workspace::Workspace::new(
            console,
            Some(workspace_dir.to_str().unwrap().into()),
            workspace::IsClearInputs::No,
            None,
            workspace::IsCheckoutPhase::Yes,
            workspace::IsCreateLogFolder::No,
        )
        .unwrap();
        (Arc::new(lock::StateLock::new(ws)), CwdGuard(orig_cwd))
    }

    #[test]
    fn top_level_lock_override_determines_rev_timestamp_cutoff() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("source");
        let ws_dir = temp_dir.path().join("ws");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&ws_dir).unwrap();

        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let c1 = commit_at_timestamp(&source, "v1 commit", 1_700_000_000);
        run_git(&source, &["tag", "-a", "v1", "-m", "v1"]);
        let _c2 = commit_at_timestamp(&source, "v2 commit", 1_700_002_000);
        run_git(&source, &["tag", "-a", "v2", "-m", "v2"]);

        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--quiet",
                source.to_str().unwrap(),
                ws_dir.join("root").to_str().unwrap(),
            ],
        );

        let (ws, _cwd_guard) = make_test_workspace(&ws_dir);
        {
            let mut ws_write = ws.write();
            ws_write.settings.json.is_locked_by_rev_timestamp = Some(true);
            ws_write
                .settings
                .json
                .locks
                .insert("//checkout:root".into(), "v1".into());
        }

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "root".into(),
            worktree_path: "root".into(),
            checkout: git::Checkout::Revision("v2".into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: Some(ws_dir.to_str().unwrap().into()),
        };

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute(&mut progress, ws.clone(), "//checkout:root")
            .unwrap();

        assert_eq!(run_git(&ws_dir.join("root"), &["rev-parse", "HEAD"]), c1);
        assert_eq!(singleton::get_rev_timestamp_lock(), Some(1_700_000_000));
    }

    #[test]
    fn create_lock_file_records_timestamp_locked_commits() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("dep");
        let ws_dir = temp_dir.path().join("ws");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&ws_dir).unwrap();

        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let c1 = commit_at_timestamp(&source, "first", 1_700_000_000);
        let _c2 = commit_at_timestamp(&source, "second", 1_700_002_000);

        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--quiet",
                source.to_str().unwrap(),
                ws_dir.join("dep").to_str().unwrap(),
            ],
        );

        singleton::set_rev_timestamp_lock(1_700_001_000);
        let (ws, _cwd_guard) = make_test_workspace(&ws_dir);
        {
            let mut ws_write = ws.write();
            ws_write.is_create_lock_file = true;
            ws_write.settings.json.is_locked_by_rev_timestamp = Some(true);
        }

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "dep".into(),
            worktree_path: "dep".into(),
            checkout: git::Checkout::Revision("main".into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: Some(ws_dir.to_str().unwrap().into()),
        };

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute(&mut progress, ws.clone(), "//dep:lib")
            .unwrap();

        assert_eq!(run_git(&ws_dir.join("dep"), &["rev-parse", "HEAD"]), c1);
        assert_eq!(
            ws.read().locks.get("//dep:lib").map(|s| s.as_ref()),
            Some(c1.as_str())
        );
    }

    #[test]
    fn sync_searches_fetched_remote_branch_for_eligible_commit() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("dep");
        let ws_dir = temp_dir.path().join("ws");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&ws_dir).unwrap();

        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let c1 = commit_at_timestamp(&source, "first", 1_700_000_000);
        let c2 = commit_at_timestamp(&source, "second", 1_700_001_000);
        let _c3 = commit_at_timestamp(&source, "third", 1_700_003_000);

        let dep_dir = ws_dir.join("dep");
        run_git(
            temp_dir.path(),
            &[
                "clone",
                "--quiet",
                source.to_str().unwrap(),
                dep_dir.to_str().unwrap(),
            ],
        );
        // Keep local branch `main` at c1 without upstream tracking so pull is skipped,
        // simulating sync while refs/remotes/origin/main already has c2 and c3.
        run_git(&dep_dir, &["reset", "--quiet", "--hard", &c1]);
        run_git(&dep_dir, &["branch", "--unset-upstream", "main"]);

        singleton::set_rev_timestamp_lock(1_700_002_000);
        let (ws, _cwd_guard) = make_test_workspace(&ws_dir);
        ws.write().settings.json.is_locked_by_rev_timestamp = Some(true);

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "dep".into(),
            worktree_path: "dep".into(),
            checkout: git::Checkout::Revision("main".into()),
            clone: git::Clone::Default,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: Some(ws_dir.to_str().unwrap().into()),
        };

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute(&mut progress, ws.clone(), "//dep:lib")
            .unwrap();

        assert_eq!(run_git(&dep_dir, &["rev-parse", "HEAD"]), c2);
    }

    #[test]
    fn shallow_dependency_fetches_history_for_rev_timestamp_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("dep");
        let ws_dir = temp_dir.path().join("ws");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&ws_dir).unwrap();

        run_git(
            &source,
            &["init", "--initial-branch=main", "--object-format=sha1"],
        );
        let c1 = commit_at_timestamp(&source, "first", 1_700_000_000);
        let _c2 = commit_at_timestamp(&source, "second", 1_700_002_000);

        singleton::set_rev_timestamp_lock(1_700_001_000);
        let (ws, _cwd_guard) = make_test_workspace(&ws_dir);
        ws.write().settings.json.is_locked_by_rev_timestamp = Some(true);

        let executor = Git {
            url: source.to_str().unwrap().into(),
            spaces_key: "dep".into(),
            worktree_path: "dep".into(),
            checkout: git::Checkout::Revision("main".into()),
            clone: git::Clone::Shallow,
            is_evaluate_spaces_modules: false,
            sparse_checkout: None,
            working_directory: Some(ws_dir.to_str().unwrap().into()),
        };

        let mut progress = console::Progress::new(console::Console::new_null(), "test", None, None);
        executor
            .execute(&mut progress, ws.clone(), "//dep:lib")
            .unwrap();

        assert_eq!(run_git(&ws_dir.join("dep"), &["rev-parse", "HEAD"]), c1);
    }
}
