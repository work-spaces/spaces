use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVE_GROUP_DEPTH: AtomicUsize = AtomicUsize::new(0);
static DEFERRED_AFTER_GROUP: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IsCi {
    No,
    Yes,
}

impl From<bool> for IsCi {
    fn from(value: bool) -> Self {
        if value { IsCi::Yes } else { IsCi::No }
    }
}

pub fn is_github_actions() -> bool {
    std::env::var("GITHUB_ACTIONS")
        .map(|e| e == "true")
        .unwrap_or(false)
}

pub struct GithubLogGroup {
    is_github: bool,
    is_ci: IsCi,
    console: console::Console,
}

impl GithubLogGroup {
    pub fn new_group(
        console: console::Console,
        is_ci: IsCi,
        group_name: &str,
    ) -> anyhow::Result<Self> {
        let is_github = is_github_actions();

        if is_github && is_ci == IsCi::Yes {
            console.raw(format!("::group::{group_name}\n").as_str())?;
            ACTIVE_GROUP_DEPTH.fetch_add(1, Ordering::SeqCst);
        }

        Ok(GithubLogGroup {
            is_github,
            is_ci,
            console,
        })
    }

    fn end_group(&self) -> anyhow::Result<()> {
        if self.is_github && self.is_ci == IsCi::Yes {
            let result = self.console.raw("::endgroup::\n");
            let deferred: Vec<_> = {
                let mut guard = DEFERRED_AFTER_GROUP.lock().unwrap();
                let prev = ACTIVE_GROUP_DEPTH.fetch_sub(1, Ordering::SeqCst);
                if prev == 1 {
                    std::mem::take(&mut *guard)
                } else {
                    Vec::new()
                }
            };
            for callback in deferred {
                callback();
            }
            result?;
        }
        Ok(())
    }
}

/// Runs `f` immediately unless currently inside an active GitHub Actions log
/// group, in which case it is deferred until the outermost group ends so its
/// output appears outside the collapsed group.
pub fn after_github_group<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    let mut guard = DEFERRED_AFTER_GROUP.lock().unwrap();
    if ACTIVE_GROUP_DEPTH.load(Ordering::SeqCst) > 0 {
        guard.push(Box::new(f));
        return;
    }
    drop(guard);
    f();
}

impl Drop for GithubLogGroup {
    fn drop(&mut self) {
        let _ = self.end_group();
    }
}

pub fn in_github_group<T, Func>(
    console: console::Console,
    is_ci: IsCi,
    group_name: &str,
    f: Func,
) -> anyhow::Result<T>
where
    Func: FnOnce() -> anyhow::Result<T>,
{
    let group = GithubLogGroup::new_group(console, is_ci, group_name)?;
    let result = f();
    drop(group);
    result
}
