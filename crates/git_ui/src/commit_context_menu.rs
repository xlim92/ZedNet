use crate::{commit_view::CommitView, create_tag_at_commit};
use anyhow::Result;
use futures::channel::oneshot;
use git::{
    Oid,
    repository::{GitOperation, ResetMode},
};
use git_ui_core::notifications::show_error_toast;
use gpui::{
    Action, ClipboardItem, Entity, FocusHandle, KeyContext, PromptLevel, SharedString, WeakEntity,
    Window, actions,
};
use project::{GIT_COMMAND_TASK_TAG, git_store::Repository};

use task::{TaskContext, TaskVariables, VariableName};
use ui::{Color, ContextMenu, ContextMenuEntry, IconName, IconPosition, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

actions!(
    git_graph,
    [
        /// Copies the SHA of the selected commit to the clipboard.
        CopyCommitSha,
        /// Copies a tag from the selected commit to the clipboard.
        CopyCommitTag,
        /// Opens the commit view for the selected commit.
        OpenCommitView,
    ]
);

const COMMIT_TAG_LIST_WIDTH_IN_REMS: Rems = rems(10.);
pub(crate) const CUSTOM_GIT_COMMANDS_DOCS_SLUG: &str = "tasks#custom-git-commands";

pub(crate) struct CommitContextMenuData {
    pub(crate) sha: Oid,
    pub(crate) tag_names: Vec<SharedString>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitContextMenuSource {
    GitGraph,
    GitPanel,
}

pub(crate) fn commit_context_menu(
    commit: CommitContextMenuData,
    source: CommitContextMenuSource,
    ref_name: Option<SharedString>,
    focus_handle: FocusHandle,
    key_context: Option<KeyContext>,
    repository: Option<WeakEntity<Repository>>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let sha = commit.sha;
    let sha_short = sha.display_short();
    let git_tasks = git_context_menu_tasks(
        git_task_context(&repository, sha, ref_name.as_deref(), cx),
        &workspace,
        cx,
    );
    let header = match &ref_name {
        Some(ref_name) => format!("Ref {ref_name}"),
        None => format!("Commit {sha_short}"),
    };
    let run = CommitMenuRunner {
        repository: repository.clone(),
        workspace: workspace.clone(),
    };

    ContextMenu::build(window, cx, move |context_menu, _, _| {
        context_menu
            .when_some(key_context.clone(), |menu, key_context| {
                menu.parent_key_context(key_context)
            })
            .context(focus_handle)
            .header(header)
            .entry("View Diff", Some(OpenCommitView.boxed_clone()), {
                let repository = repository.clone();
                let workspace = workspace.clone();
                move |window, cx| {
                    let Some(repository) = repository.clone() else {
                        return;
                    };
                    CommitView::open(
                        sha.to_string(),
                        repository,
                        workspace.clone(),
                        Default::default(),
                        window,
                        cx,
                    );
                }
            })
            .entry(
                "Copy SHA",
                Some(CopyCommitSha.boxed_clone()),
                move |_window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(sha.to_string()));
                },
            )
            .when_some(ref_name.clone(), |menu, ref_name| {
                menu.entry("Copy Ref Name", None, move |_window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(ref_name.to_string()));
                })
            })
            .when(ref_name.is_none(), |menu| {
                menu.map(|menu| {
                    let tag_names = commit.tag_names.clone();
                    let copy_tag_label = "Copy Tag";

                    match tag_names.as_slice() {
                        [] => menu.item(
                            ContextMenuEntry::new(copy_tag_label)
                                .action(CopyCommitTag.boxed_clone())
                                .disabled(true),
                        ),
                        [tag_name] => {
                            let tag_name = tag_name.clone();
                            let label = format!("{copy_tag_label}: {tag_name}");
                            menu.entry(
                                label,
                                Some(CopyCommitTag.boxed_clone()),
                                move |_window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        tag_name.to_string(),
                                    ));
                                },
                            )
                        }
                        _ => menu.submenu(copy_tag_label, move |menu, _window, _cx| {
                            let mut menu = menu.fixed_width(COMMIT_TAG_LIST_WIDTH_IN_REMS.into());

                            for tag_name in tag_names.clone() {
                                let tag_name_to_copy = tag_name.clone();
                                menu = menu.entry(tag_name, None, move |_window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        tag_name_to_copy.to_string(),
                                    ));
                                });
                            }
                            menu
                        }),
                    }
                })
            })
            .entry("Create Tag…", None, {
                let repository = repository.clone();
                let workspace = workspace.clone();
                move |window, cx| {
                    let Some(repository) = repository.as_ref().and_then(WeakEntity::upgrade) else {
                        return;
                    };
                    workspace
                        .update(cx, |workspace, cx| {
                            create_tag_at_commit(sha, false, repository, workspace, window, cx);
                        })
                        .log_err();
                }
            })
            .when(source == CommitContextMenuSource::GitPanel, |menu| {
                menu.entry("Show in Git Graph", None, move |window, cx| {
                    window.dispatch_action(
                        Box::new(crate::git_graph::OpenAtCommit {
                            sha: sha.to_string(),
                        }),
                        cx,
                    );
                })
            })
            .separator()
            .entry("Checkout Revision", None, {
                let run = run.clone();
                move |_, cx| {
                    run.job(
                        format!("switch --detach {}", sha.display_short()),
                        cx,
                        |repo, _| repo.checkout_revision(sha.to_string()),
                    )
                }
            })
            .entry("New Branch from Here…", None, {
                let run = run.clone();
                move |window, cx| {
                    let Some(repository) = run.repository() else {
                        return;
                    };
                    run.workspace
                        .update(cx, |workspace, cx| {
                            crate::branch_popup::open_new_branch_modal(
                                workspace,
                                repository,
                                Some(sha.to_string().into()),
                                window,
                                cx,
                            );
                        })
                        .log_err();
                }
            })
            .entry("Cherry-pick", None, {
                let run = run.clone();
                move |_, cx| {
                    run.job(
                        format!("cherry-pick {}", sha.display_short()),
                        cx,
                        |repo, _| repo.start_operation(GitOperation::CherryPick, sha.to_string()),
                    )
                }
            })
            .entry("Revert Commit", None, {
                let run = run.clone();
                move |_, cx| {
                    run.job(format!("revert {}", sha.display_short()), cx, |repo, _| {
                        repo.start_operation(GitOperation::Revert, sha.to_string())
                    })
                }
            })
            .submenu("Reset Current Branch to Here", {
                let run = run.clone();
                move |menu, _, _| {
                    menu.entry("Soft (keep changes staged)", None, {
                        let run = run.clone();
                        move |_, cx| run.reset(sha, ResetMode::Soft, cx)
                    })
                    .entry("Mixed (keep changes unstaged)", None, {
                        let run = run.clone();
                        move |_, cx| run.reset(sha, ResetMode::Mixed, cx)
                    })
                    .entry("Hard (discard changes)…", None, {
                        let run = run.clone();
                        move |window, cx| run.reset_hard(sha, window, cx)
                    })
                }
            })
            .map(|mut menu| {
                menu = menu.separator().header("Custom Commands");

                if git_tasks.is_empty() {
                    return menu.item(
                        ContextMenuEntry::new("Learn More")
                            .icon(IconName::ArrowUpRight)
                            .icon_color(Color::Muted)
                            .icon_position(IconPosition::End)
                            .handler(|_window, cx| {
                                let docs_url =
                                    release_channel::docs_url(CUSTOM_GIT_COMMANDS_DOCS_SLUG, cx);
                                cx.open_url(&docs_url);
                            }),
                    );
                }

                for (task_source_kind, resolved_task) in git_tasks {
                    let label = resolved_task.display_label().to_string();
                    let workspace = workspace.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.schedule_resolved_task(
                                    task_source_kind.clone(),
                                    resolved_task.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    });
                }

                menu
            })
    })
}

/// Runs the git operations picked from a commit's context menu.
#[derive(Clone)]
struct CommitMenuRunner {
    repository: Option<WeakEntity<Repository>>,
    workspace: WeakEntity<Workspace>,
}

impl CommitMenuRunner {
    fn repository(&self) -> Option<Entity<Repository>> {
        self.repository.as_ref()?.upgrade()
    }

    fn job(
        &self,
        command: String,
        cx: &mut App,
        job: impl FnOnce(&mut Repository, &mut Context<Repository>) -> oneshot::Receiver<Result<()>>,
    ) {
        let Some(repository) = self.repository() else {
            return;
        };
        let job = repository.update(cx, job);
        let workspace = self.workspace.clone();
        cx.spawn(async move |cx| {
            let result = job
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("The git operation was canceled")));
            if let Err(error) = result
                && let Some(workspace) = workspace.upgrade()
            {
                cx.update(|cx| show_error_toast(workspace, command, error, cx));
            }
        })
        .detach();
    }

    fn reset(&self, sha: Oid, mode: ResetMode, cx: &mut App) {
        let flag = match mode {
            ResetMode::Soft => "--soft",
            ResetMode::Mixed => "--mixed",
            ResetMode::Hard => "--hard",
        };
        self.job(
            format!("reset {flag} {}", sha.display_short()),
            cx,
            |repo, cx| repo.reset(sha.to_string(), mode, cx),
        );
    }

    fn reset_hard(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Reset the current branch to {}?", sha.display_short()),
            Some("All uncommitted changes to tracked files will be lost."),
            &["Reset", "Cancel"],
            cx,
        );
        let run = self.clone();
        cx.spawn(async move |cx| {
            if answer.await == Ok(0) {
                cx.update(|cx| run.reset(sha, ResetMode::Hard, cx));
            }
        })
        .detach();
    }
}

pub(crate) fn git_task_context(
    repository: &Option<WeakEntity<Repository>>,
    commit_sha: git::Oid,
    ref_name: Option<&str>,
    cx: &App,
) -> Option<TaskContext> {
    let repository_path = repository
        .as_ref()?
        .upgrade()?
        .read(cx)
        .work_directory_abs_path
        .to_path_buf();
    let repository_name = repository_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToString::to_string);
    let mut task_variables = TaskVariables::from_iter([
        (VariableName::GitSha, commit_sha.to_string()),
        (VariableName::GitShaShort, commit_sha.display_short()),
        (
            VariableName::GitRepositoryPath,
            repository_path.to_string_lossy().into_owned(),
        ),
    ]);

    if let Some(repository_name) = repository_name {
        task_variables.insert(VariableName::GitRepositoryName, repository_name);
    }
    if let Some(ref_name) = ref_name {
        task_variables.insert(VariableName::GitRef, ref_name.to_string());
    }

    Some(TaskContext {
        cwd: Some(repository_path),
        task_variables,
        ..TaskContext::default()
    })
}

pub(crate) fn git_context_menu_tasks(
    task_context: Option<TaskContext>,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Vec<(project::TaskSourceKind, task::ResolvedTask)> {
    let Some(task_context) = task_context else {
        return Vec::new();
    };
    let Some(workspace) = workspace.upgrade() else {
        return Vec::new();
    };
    let project = workspace.read(cx).project().clone();
    let task_inventory = project.read_with(cx, |project, cx| {
        project.task_store().read(cx).task_inventory().cloned()
    });
    let Some(task_inventory) = task_inventory else {
        return Vec::new();
    };

    task_inventory
        .read(cx)
        .resolve_global_tasks_with_tag(GIT_COMMAND_TASK_TAG, &task_context)
}
