use std::{collections::HashMap, path::PathBuf};

use db::kvp::KeyValueStore;
use fuzzy_nucleo::{MaxResults, StringMatchCandidate, StringMatchOptions, match_strings};
use gpui::{App, AppContext as _, Global, TaskExt as _};
use remote::RemoteConnectionOptions;
use serde::{Deserialize, Serialize};
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{PathList, ProjectGroupKey};

const PROJECT_GROUPS_NAMESPACE: &str = "recent_projects";
const PROJECT_GROUPS_KEY: &str = "project_groups";

static NO_PROJECT_GROUPS: ProjectGroups = ProjectGroups {
    groups: Vec::new(),
    next_id: 0,
    names: Vec::new(),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct GroupId(u64);

/// A project the user put into a group, identified like a recent project: by its main worktree
/// paths and its remote host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct GroupedProject {
    pub paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<RemoteConnectionOptions>,
}

impl GroupedProject {
    pub fn from_key(key: &ProjectGroupKey) -> Self {
        let mut host = key.host().cloned();
        // The groups are stored in plain text; a password typed for a live connection must not
        // end up there (it is not part of the connection identity anyway).
        if let Some(RemoteConnectionOptions::Ssh(options)) = &mut host {
            options.password = None;
        }
        Self {
            paths: key.path_list().ordered_paths().cloned().collect(),
            host,
        }
    }

    pub fn key(&self) -> ProjectGroupKey {
        ProjectGroupKey::new(self.host.clone(), PathList::new(&self.paths))
    }

    pub fn display_name(&self) -> String {
        self.paths
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The same string recent projects are matched against, so highlight positions line up with
    /// `highlights_for_path`.
    pub fn match_string(&self) -> String {
        self.paths
            .iter()
            .map(|path| path.compact().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .concat()
    }

    fn matches(&self, key: &ProjectGroupKey) -> bool {
        self.key().matches_identity(key)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Group {
    pub id: GroupId,
    pub name: String,
    #[serde(default)]
    pub parent: Option<GroupId>,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub projects: Vec<GroupedProject>,
}

/// A name the user gave a project, shown instead of its folder names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProjectName {
    pub project: GroupedProject,
    pub name: String,
}

/// The user's folder tree for the recent projects picker, shared by all windows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProjectGroups {
    groups: Vec<Group>,
    next_id: u64,
    /// Kept apart from the groups, so a project keeps its name in and out of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    names: Vec<ProjectName>,
}

impl Global for ProjectGroups {}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GroupRow {
    Group {
        id: GroupId,
        depth: usize,
        expanded: bool,
        positions: Vec<usize>,
    },
    Project {
        group: GroupId,
        index: usize,
        depth: usize,
        positions: Vec<usize>,
    },
}

/// Query matches inside the groups tree: highlight positions keyed by what matched.
#[derive(Debug, Default)]
pub(crate) struct GroupFilter {
    groups: HashMap<GroupId, Vec<usize>>,
    projects: HashMap<(GroupId, usize), Vec<usize>>,
}

impl ProjectGroups {
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    fn group_mut(&mut self, id: GroupId) -> Option<&mut Group> {
        self.groups.iter_mut().find(|group| group.id == id)
    }

    pub fn project(&self, group: GroupId, index: usize) -> Option<&GroupedProject> {
        self.group(group)?.projects.get(index)
    }

    pub fn group_of(&self, key: &ProjectGroupKey) -> Option<GroupId> {
        self.groups
            .iter()
            .find(|group| group.projects.iter().any(|project| project.matches(key)))
            .map(|group| group.id)
    }

    pub fn contains_project(&self, key: &ProjectGroupKey) -> bool {
        self.group_of(key).is_some()
    }

    pub fn create_group(&mut self, name: &str, parent: Option<GroupId>) -> GroupId {
        self.next_id += 1;
        let id = GroupId(self.next_id);
        let parent = parent.filter(|parent| self.group(*parent).is_some());
        self.groups.push(Group {
            id,
            name: name.to_string(),
            parent,
            collapsed: false,
            projects: Vec::new(),
        });
        id
    }

    pub fn rename_group(&mut self, id: GroupId, name: &str) {
        if let Some(group) = self.group_mut(id) {
            group.name = name.to_string();
        }
    }

    /// Deletes the group with all its subgroups; their projects go back to the plain list.
    pub fn delete_group(&mut self, id: GroupId) {
        let mut removed = vec![id];
        let mut next = 0;
        while let Some(current) = removed.get(next).copied() {
            removed.extend(
                self.groups
                    .iter()
                    .filter(|group| group.parent == Some(current))
                    .map(|group| group.id),
            );
            next += 1;
        }
        self.groups.retain(|group| !removed.contains(&group.id));
    }

    pub fn is_descendant(&self, id: GroupId, ancestor: GroupId) -> bool {
        let mut current = self.group(id).and_then(|group| group.parent);
        while let Some(parent) = current {
            if parent == ancestor {
                return true;
            }
            current = self.group(parent).and_then(|group| group.parent);
        }
        false
    }

    /// Moves a group under `parent` (or to the top level); refuses moves that would create a cycle.
    pub fn move_group(&mut self, id: GroupId, parent: Option<GroupId>) -> bool {
        if let Some(parent) = parent
            && (parent == id || self.group(parent).is_none() || self.is_descendant(parent, id))
        {
            return false;
        }
        match self.group_mut(id) {
            Some(group) => {
                group.parent = parent;
                true
            }
            None => false,
        }
    }

    pub fn toggle_collapsed(&mut self, id: GroupId) {
        if let Some(group) = self.group_mut(id) {
            group.collapsed = !group.collapsed;
        }
    }

    /// Puts the project into `group`, taking it out of any other group first.
    pub fn move_project(&mut self, project: GroupedProject, group: GroupId) {
        if self.group(group).is_none() {
            return;
        }
        self.remove_project(&project.key());
        if let Some(group) = self.group_mut(group) {
            group.projects.push(project);
        }
    }

    pub fn project_name(&self, key: &ProjectGroupKey) -> Option<&str> {
        self.names
            .iter()
            .find(|entry| entry.project.matches(key))
            .map(|entry| entry.name.as_str())
    }

    /// The user's name of the project, or its folder names.
    pub fn project_label(&self, project: &GroupedProject) -> String {
        self.project_name(&project.key())
            .map(ToString::to_string)
            .unwrap_or_else(|| project.display_name())
    }

    /// An empty name restores the folder names.
    pub fn rename_project(&mut self, project: GroupedProject, name: &str) {
        let key = project.key();
        self.names.retain(|entry| !entry.project.matches(&key));
        let name = name.trim();
        if !name.is_empty() {
            self.names.push(ProjectName {
                project,
                name: name.to_string(),
            });
        }
    }

    pub fn remove_project(&mut self, key: &ProjectGroupKey) {
        for group in &mut self.groups {
            group.projects.retain(|project| !project.matches(key));
        }
    }

    fn children(&self, parent: Option<GroupId>) -> Vec<&Group> {
        let mut children: Vec<_> = self
            .groups
            .iter()
            .filter(|group| group.parent == parent)
            .collect();
        children.sort_by_cached_key(|group| group.name.to_lowercase());
        children
    }

    /// Every group in tree order, labeled with its full path, e.g. `Work / Backend`.
    pub fn group_paths(&self) -> Vec<(GroupId, String)> {
        let mut paths = Vec::new();
        self.push_group_paths(None, "", &mut paths);
        paths
    }

    fn push_group_paths(
        &self,
        parent: Option<GroupId>,
        prefix: &str,
        paths: &mut Vec<(GroupId, String)>,
    ) {
        for group in self.children(parent) {
            let path = if prefix.is_empty() {
                group.name.clone()
            } else {
                format!("{prefix} / {}", group.name)
            };
            paths.push((group.id, path.clone()));
            self.push_group_paths(Some(group.id), &path, paths);
        }
    }

    pub fn filter(&self, query: &str) -> GroupFilter {
        let options = StringMatchOptions {
            max_results: MaxResults::limit::<100>(),
            ..Default::default()
        };

        let group_candidates: Vec<_> = self
            .groups
            .iter()
            .enumerate()
            .map(|(id, group)| StringMatchCandidate::new(id, &group.name))
            .collect();
        let groups = match_strings(&group_candidates, query, options)
            .into_iter()
            .filter_map(|hit| {
                let group = self.groups.get(hit.candidate_id)?;
                Some((group.id, hit.positions))
            })
            .collect();

        let project_ids: Vec<_> = self
            .groups
            .iter()
            .flat_map(|group| (0..group.projects.len()).map(|index| (group.id, index)))
            .collect();
        let project_candidates: Vec<_> = project_ids
            .iter()
            .enumerate()
            .filter_map(|(id, (group, index))| {
                let project = self.project(*group, *index)?;
                Some(StringMatchCandidate::new(id, &project.match_string()))
            })
            .collect();
        let projects = match_strings(&project_candidates, query, options)
            .into_iter()
            .filter_map(|hit| Some((*project_ids.get(hit.candidate_id)?, hit.positions)))
            .collect();

        GroupFilter { groups, projects }
    }

    /// The tree flattened into picker rows: subgroups before projects, each sorted by name.
    /// Without a filter collapsed groups hide their contents; with one every group is expanded
    /// and only matches (and whole groups whose name matches) are kept.
    pub fn rows(&self, filter: Option<&GroupFilter>) -> Vec<GroupRow> {
        let mut rows = Vec::new();
        self.push_rows(None, 0, filter, false, &mut rows);
        rows
    }

    fn push_rows(
        &self,
        parent: Option<GroupId>,
        depth: usize,
        filter: Option<&GroupFilter>,
        ancestor_matched: bool,
        rows: &mut Vec<GroupRow>,
    ) {
        for group in self.children(parent) {
            let name_positions = filter.and_then(|filter| filter.groups.get(&group.id));
            let show_everything = filter.is_none() || ancestor_matched || name_positions.is_some();

            let expanded = filter.is_some() || !group.collapsed;
            let mut nested = Vec::new();
            if expanded {
                self.push_rows(
                    Some(group.id),
                    depth + 1,
                    filter,
                    show_everything,
                    &mut nested,
                );

                let mut project_indices: Vec<_> = (0..group.projects.len()).collect();
                project_indices.sort_by_cached_key(|index| {
                    group
                        .projects
                        .get(*index)
                        .map(|project| project.display_name().to_lowercase())
                });
                for index in project_indices {
                    let positions =
                        filter.and_then(|filter| filter.projects.get(&(group.id, index)));
                    if show_everything || positions.is_some() {
                        nested.push(GroupRow::Project {
                            group: group.id,
                            index,
                            depth: depth + 1,
                            positions: positions.cloned().unwrap_or_default(),
                        });
                    }
                }
            }

            if show_everything || !nested.is_empty() {
                rows.push(GroupRow::Group {
                    id: group.id,
                    depth,
                    expanded,
                    positions: name_positions.cloned().unwrap_or_default(),
                });
                rows.append(&mut nested);
            }
        }
    }
}

pub(crate) fn project_groups(cx: &App) -> &ProjectGroups {
    cx.try_global::<ProjectGroups>()
        .unwrap_or(&NO_PROJECT_GROUPS)
}

/// The groups are only persisted when the app database is installed, which keeps tests from
/// sharing them through the fallback test database.
pub(crate) fn init(cx: &mut App) {
    if !cx.has_global::<db::AppDatabase>() {
        return;
    }
    let groups = KeyValueStore::global(cx)
        .scoped(PROJECT_GROUPS_NAMESPACE)
        .read(PROJECT_GROUPS_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<ProjectGroups>(&json).log_err());
    if let Some(groups) = groups {
        cx.set_global(groups);
    }
}

pub(crate) fn update_project_groups(cx: &mut App, update: impl FnOnce(&mut ProjectGroups)) {
    update(cx.default_global::<ProjectGroups>());
    if !cx.has_global::<db::AppDatabase>() {
        return;
    }
    let Some(json) = serde_json::to_string(cx.global::<ProjectGroups>()).log_err() else {
        return;
    };
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.scoped(PROJECT_GROUPS_NAMESPACE)
            .write(PROJECT_GROUPS_KEY.to_string(), json)
            .await
    })
    .detach_and_log_err(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(path: &str) -> GroupedProject {
        GroupedProject {
            paths: vec![PathBuf::from(path)],
            host: None,
        }
    }

    fn names(groups: &ProjectGroups, rows: &[GroupRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                GroupRow::Group { id, depth, .. } => format!(
                    "{}{}/",
                    "  ".repeat(*depth),
                    groups
                        .group(*id)
                        .map(|group| group.name.as_str())
                        .unwrap_or("?")
                ),
                GroupRow::Project {
                    group,
                    index,
                    depth,
                    ..
                } => format!(
                    "{}{}",
                    "  ".repeat(*depth),
                    groups
                        .project(*group, *index)
                        .map(|project| project.display_name())
                        .unwrap_or_default()
                ),
            })
            .collect()
    }

    #[test]
    fn creates_nested_groups_and_lists_them_as_a_tree() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let backend = groups.create_group("backend", Some(work));
        let archive = groups.create_group("Archive", None);
        groups.move_project(project("/code/zed"), work);
        groups.move_project(project("/code/api"), backend);
        groups.move_project(project("/code/billing"), work);

        assert_eq!(
            names(&groups, &groups.rows(None)),
            [
                "Archive/",
                "Work/",
                "  backend/",
                "    api",
                "  billing",
                "  zed",
            ]
        );
        assert_eq!(
            groups.group_paths(),
            [
                (archive, "Archive".to_string()),
                (work, "Work".to_string()),
                (backend, "Work / backend".to_string()),
            ]
        );
    }

    #[test]
    fn collapsed_group_hides_its_contents() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let nested = groups.create_group("Nested", Some(work));
        groups.move_project(project("/code/zed"), nested);

        groups.toggle_collapsed(work);
        assert_eq!(names(&groups, &groups.rows(None)), ["Work/"]);

        groups.toggle_collapsed(work);
        assert_eq!(
            names(&groups, &groups.rows(None)),
            ["Work/", "  Nested/", "    zed"]
        );
    }

    #[test]
    fn renames_a_group() {
        let mut groups = ProjectGroups::default();
        let id = groups.create_group("Wrok", None);
        groups.rename_group(id, "Work");
        assert_eq!(
            groups.group(id).map(|group| group.name.as_str()),
            Some("Work")
        );
    }

    #[test]
    fn renames_a_project_and_restores_its_folder_name() {
        let mut groups = ProjectGroups::default();
        let api = project("/code/interserviceapi");
        assert_eq!(groups.project_label(&api), "interserviceapi");

        groups.rename_project(api.clone(), "  Auth API ");
        groups.rename_project(api.clone(), "IAM Auth API");
        assert_eq!(groups.project_name(&api.key()), Some("IAM Auth API"));
        assert_eq!(groups.project_label(&api), "IAM Auth API");

        let group = groups.create_group("Auth", None);
        groups.move_project(api.clone(), group);
        assert_eq!(
            groups.project_label(&api),
            "IAM Auth API",
            "the name does not depend on the group"
        );

        let restored: ProjectGroups =
            serde_json::from_str(&serde_json::to_string(&groups).unwrap()).unwrap();
        assert_eq!(restored, groups);

        groups.rename_project(api.clone(), " ");
        assert_eq!(groups.project_name(&api.key()), None);
        assert_eq!(groups.project_label(&api), "interserviceapi");
    }

    #[test]
    fn groups_saved_before_project_names_still_load() {
        let groups: ProjectGroups = serde_json::from_str(r#"{"groups":[],"next_id":0}"#).unwrap();
        assert_eq!(groups, ProjectGroups::default());
    }

    #[test]
    fn deleting_a_group_releases_projects_of_the_whole_subtree() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let nested = groups.create_group("Nested", Some(work));
        let other = groups.create_group("Other", None);
        groups.move_project(project("/code/zed"), nested);
        groups.move_project(project("/code/api"), other);

        groups.delete_group(work);

        assert!(groups.group(nested).is_none());
        assert!(!groups.contains_project(&project("/code/zed").key()));
        assert_eq!(groups.group_of(&project("/code/api").key()), Some(other));
        assert_eq!(names(&groups, &groups.rows(None)), ["Other/", "  api"]);
    }

    #[test]
    fn project_belongs_to_one_group_at_a_time() {
        let mut groups = ProjectGroups::default();
        let first = groups.create_group("First", None);
        let second = groups.create_group("Second", None);
        let zed = project("/code/zed");

        groups.move_project(zed.clone(), first);
        groups.move_project(zed.clone(), second);
        assert_eq!(groups.group_of(&zed.key()), Some(second));
        assert!(
            groups
                .group(first)
                .is_some_and(|group| group.projects.is_empty())
        );

        groups.remove_project(&zed.key());
        assert!(!groups.contains_project(&zed.key()));
    }

    #[test]
    fn grouped_project_matches_recent_project_keys_by_identity() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let key = ProjectGroupKey::new(
            None,
            PathList::new(&[PathBuf::from("/code/b"), PathBuf::from("/code/a")]),
        );
        groups.move_project(GroupedProject::from_key(&key), work);

        let same_paths_other_order = ProjectGroupKey::new(
            None,
            PathList::new(&[PathBuf::from("/code/a"), PathBuf::from("/code/b")]),
        );
        assert_eq!(groups.group_of(&same_paths_other_order), Some(work));
        assert!(!groups.contains_project(&project("/code/a").key()));
    }

    #[test]
    fn grouped_remote_project_does_not_keep_the_ssh_password() {
        let options = remote::SshConnectionOptions {
            host: "example.com".to_string().into(),
            password: Some("secret".to_string()),
            ..Default::default()
        };
        let key = ProjectGroupKey::new(
            Some(RemoteConnectionOptions::Ssh(options)),
            PathList::new(&[PathBuf::from("/srv/app")]),
        );

        let project = GroupedProject::from_key(&key);

        let json = serde_json::to_string(&project).expect("serializes");
        assert!(!json.contains("secret"));
        assert!(project.matches(&key));
    }

    #[test]
    fn moves_groups_but_never_into_their_own_subtree() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let nested = groups.create_group("Nested", Some(work));
        let other = groups.create_group("Other", None);

        assert!(!groups.move_group(work, Some(work)));
        assert!(!groups.move_group(work, Some(nested)));
        assert!(groups.move_group(other, Some(nested)));
        assert!(groups.is_descendant(other, work));
        assert!(groups.move_group(nested, None));
        assert_eq!(
            names(&groups, &groups.rows(None)),
            ["Nested/", "  Other/", "Work/"]
        );
    }

    #[test]
    fn serialization_round_trips() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let nested = groups.create_group("Nested", Some(work));
        groups.move_project(project("/code/zed"), nested);
        groups.toggle_collapsed(work);

        let json = serde_json::to_string(&groups).expect("serializes");
        let restored: ProjectGroups = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(restored, groups);

        let mut restored = restored;
        let next = restored.create_group("Next", None);
        assert!(next != work && next != nested);
    }

    #[test]
    fn filter_keeps_matches_with_their_ancestors() {
        let mut groups = ProjectGroups::default();
        let work = groups.create_group("Work", None);
        let nested = groups.create_group("Nested", Some(work));
        let tools = groups.create_group("Tools", None);
        groups.move_project(project("/code/zed"), nested);
        groups.move_project(project("/code/api"), nested);
        groups.move_project(project("/code/scripts"), tools);
        groups.toggle_collapsed(work);

        let filter = groups.filter("zed");
        assert_eq!(
            names(&groups, &groups.rows(Some(&filter))),
            ["Work/", "  Nested/", "    zed"]
        );

        let filter = groups.filter("tools");
        assert_eq!(
            names(&groups, &groups.rows(Some(&filter))),
            ["Tools/", "  scripts"]
        );

        assert!(
            groups
                .rows(Some(&groups.filter("nothing-like-this")))
                .is_empty()
        );
    }
}
