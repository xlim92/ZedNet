use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use fs::Fs;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, EventEmitter, Global, Subscription, Task,
    WeakEntity,
};
use project::Project;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use util::paths::normalize_path;

const PROJECT_EXTENSIONS: &[&str] = &["csproj", "fsproj", "vbproj"];
const SOLUTION_FOLDER_TYPE_GUID: &str = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
const TEST_PACKAGES: &[&str] = &[
    "Microsoft.NET.Test.Sdk",
    "xunit",
    "xunit.v3",
    "NUnit",
    "MSTest",
    "MSTest.TestFramework",
];

#[derive(Debug, Clone, PartialEq)]
pub struct SolutionFile {
    pub path: PathBuf,
    pub items: Vec<SolutionItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SolutionItem {
    Folder(SolutionFolder),
    Project(ProjectReference),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SolutionFolder {
    pub name: String,
    pub items: Vec<SolutionItem>,
    /// Solution Items of the folder: absolute paths in file order.
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectReference {
    pub name: String,
    pub path: PathBuf,
}

impl SolutionFile {
    pub fn projects(&self) -> impl Iterator<Item = &ProjectReference> {
        let mut projects = Vec::new();
        collect_projects(&self.items, &mut projects);
        projects.into_iter()
    }
}

pub(crate) fn collect_projects<'a>(
    items: &'a [SolutionItem],
    projects: &mut Vec<&'a ProjectReference>,
) {
    for item in items {
        match item {
            SolutionItem::Folder(folder) => collect_projects(&folder.items, projects),
            SolutionItem::Project(project) => projects.push(project),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectFile {
    pub path: PathBuf,
    pub name: String,
    pub output_type: Option<String>,
    pub is_test_project: bool,
    pub package_references: Vec<PackageReference>,
    pub project_references: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageReference {
    pub name: String,
    pub version: Option<String>,
}

/// Chooses the format by the extension of `path`: `.slnx` is XML, `.sln` is the classic text format.
pub fn parse_solution(path: &Path, text: &str) -> Result<SolutionFile> {
    let directory = path
        .parent()
        .context("solution path has no parent directory")?;
    let nodes = match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("slnx") => parse_slnx(directory, text)?,
        Some(extension) if extension.eq_ignore_ascii_case("sln") => parse_sln(directory, text),
        _ => bail!("not a solution file: {}", path.display()),
    };
    Ok(SolutionFile {
        path: path.to_path_buf(),
        items: build_items(&nodes, None),
    })
}

/// Both solution formats are first flattened into nodes that point at their parent folder.
struct Node {
    parent: Option<usize>,
    item: NodeItem,
}

enum NodeItem {
    Folder(String, Vec<PathBuf>),
    Project(ProjectReference),
}

fn build_items(nodes: &[Node], parent: Option<usize>) -> Vec<SolutionItem> {
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.parent == parent)
        .map(|(index, node)| match &node.item {
            NodeItem::Folder(name, files) => SolutionItem::Folder(SolutionFolder {
                name: name.clone(),
                items: build_items(nodes, Some(index)),
                files: files.clone(),
            }),
            NodeItem::Project(project) => SolutionItem::Project(project.clone()),
        })
        .collect()
}

fn parse_slnx(directory: &Path, text: &str) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    let mut folders_by_path = HashMap::new();
    let mut current_folder = None;
    let mut reader = Reader::from_str(text);
    loop {
        let (element, has_children) = match reader.read_event()? {
            Event::Start(element) => (element, true),
            Event::Empty(element) => (element, false),
            Event::End(element) => {
                if element.local_name().as_ref() == b"Folder" {
                    current_folder = None;
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match element.local_name().as_ref() {
            b"Folder" => {
                let Some(name) = attribute(&element, "Name")? else {
                    continue;
                };
                // Folder names are full paths from the solution root, e.g. `/1. Agent/4. Tests/`.
                let mut parent = None;
                let mut folder_path = String::new();
                for segment in name.split('/').filter(|segment| !segment.is_empty()) {
                    folder_path.push('/');
                    folder_path.push_str(segment);
                    let index = *folders_by_path
                        .entry(folder_path.clone())
                        .or_insert_with(|| {
                            nodes.push(Node {
                                parent,
                                item: NodeItem::Folder(segment.to_string(), Vec::new()),
                            });
                            nodes.len() - 1
                        });
                    parent = Some(index);
                }
                if has_children {
                    current_folder = parent;
                }
            }
            b"Project" => {
                if let Some(project) = attribute(&element, "Path")?
                    .and_then(|path| project_reference(directory, &path))
                {
                    nodes.push(Node {
                        parent: current_folder,
                        item: NodeItem::Project(project),
                    });
                }
            }
            b"File" => {
                if let Some(path) = attribute(&element, "Path")?
                    && let Some(Node {
                        item: NodeItem::Folder(_, files),
                        ..
                    }) = current_folder.and_then(|folder| nodes.get_mut(folder))
                {
                    files.push(resolve_path(directory, &path));
                }
            }
            _ => {}
        }
    }
    Ok(nodes)
}

fn parse_sln(directory: &Path, text: &str) -> Vec<Node> {
    let mut nodes = Vec::new();
    let mut indices_by_guid = HashMap::new();
    let mut parents_by_guid = Vec::new();
    let mut in_nested_projects = false;
    // The solution folder whose `ProjectSection(SolutionItems)` lists its files.
    let mut current_folder = None;
    let mut in_solution_items = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("Project(") {
            current_folder = None;
            // Project("{TYPE-GUID}") = "Name", "relative\path.csproj", "{GUID}"
            let mut quoted = line.split('"').skip(1).step_by(2);
            let (Some(type_guid), Some(name), Some(path), Some(guid)) =
                (quoted.next(), quoted.next(), quoted.next(), quoted.next())
            else {
                continue;
            };
            let item = if type_guid.eq_ignore_ascii_case(SOLUTION_FOLDER_TYPE_GUID) {
                current_folder = Some(nodes.len());
                NodeItem::Folder(name.to_string(), Vec::new())
            } else if let Some(project) = project_reference(directory, path) {
                NodeItem::Project(project)
            } else {
                continue;
            };
            indices_by_guid.insert(guid.to_ascii_uppercase(), nodes.len());
            nodes.push(Node { parent: None, item });
        } else if line.starts_with("ProjectSection(SolutionItems)") {
            in_solution_items = true;
        } else if line.starts_with("EndProjectSection") {
            in_solution_items = false;
        } else if in_solution_items && let Some((path, _)) = line.split_once('=') {
            // `relative\path = relative\path`
            if let Some(Node {
                item: NodeItem::Folder(_, files),
                ..
            }) = current_folder.and_then(|folder| nodes.get_mut(folder))
            {
                files.push(resolve_path(directory, path));
            }
        } else if line.starts_with("GlobalSection(NestedProjects)") {
            in_nested_projects = true;
        } else if line.starts_with("EndGlobalSection") {
            in_nested_projects = false;
        } else if in_nested_projects && let Some((child, parent)) = line.split_once('=') {
            parents_by_guid.push((
                child.trim().to_ascii_uppercase(),
                parent.trim().to_ascii_uppercase(),
            ));
        }
    }
    for (child, parent) in parents_by_guid {
        if let (Some(&child), Some(&parent)) =
            (indices_by_guid.get(&child), indices_by_guid.get(&parent))
            && let Some(node) = nodes.get_mut(child)
        {
            node.parent = Some(parent);
        }
    }
    nodes
}

fn project_reference(directory: &Path, relative_path: &str) -> Option<ProjectReference> {
    let path = resolve_path(directory, relative_path);
    let extension = path.extension()?.to_str()?;
    if !PROJECT_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension))
    {
        return None;
    }
    Some(ProjectReference {
        name: path.file_stem()?.to_string_lossy().into_owned(),
        path,
    })
}

/// MSBuild files use backslashes on every platform; paths are normalized so that they match worktree paths.
fn resolve_path(directory: &Path, relative_path: &str) -> PathBuf {
    normalize_path(&directory.join(relative_path.trim().replace('\\', "/")))
}

fn attribute(element: &BytesStart, name: &str) -> Result<Option<String>> {
    for attribute in element.attributes() {
        let attribute = attribute?;
        if attribute
            .key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(name.as_bytes())
        {
            return Ok(Some(
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .trim()
                    .to_string(),
            ));
        }
    }
    Ok(None)
}

enum ProjectProperty {
    OutputType,
    IsTestProject,
    PackageVersion,
}

pub fn parse_project(path: &Path, text: &str) -> Result<ProjectFile> {
    let directory = path
        .parent()
        .context("project path has no parent directory")?;
    let name = path
        .file_stem()
        .context("project path has no file name")?
        .to_string_lossy()
        .into_owned();
    let mut output_type = None;
    let mut is_test_project_property = false;
    let mut package_references: Vec<PackageReference> = Vec::new();
    let mut project_references = Vec::new();
    let mut in_package_reference = false;
    let mut property = None;
    let mut value = String::new();
    let mut reader = Reader::from_str(text);
    loop {
        let (element, has_children) = match reader.read_event()? {
            Event::Start(element) => (element, true),
            Event::Empty(element) => (element, false),
            Event::Text(text) => {
                if property.is_some() {
                    value.push_str(&text.decode()?);
                }
                continue;
            }
            Event::End(element) => {
                let value = value.trim().to_string();
                match property.take() {
                    Some(ProjectProperty::OutputType) => output_type = Some(value),
                    Some(ProjectProperty::IsTestProject) => {
                        is_test_project_property = value.eq_ignore_ascii_case("true")
                    }
                    Some(ProjectProperty::PackageVersion) => {
                        if let Some(package) = package_references.last_mut() {
                            package.version = Some(value);
                        }
                    }
                    None => {}
                }
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"PackageReference")
                {
                    in_package_reference = false;
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        let element_name = element.local_name();
        let element_name = element_name.as_ref();
        if element_name.eq_ignore_ascii_case(b"PackageReference") {
            if let Some(name) = attribute(&element, "Include")? {
                package_references.push(PackageReference {
                    name,
                    version: attribute(&element, "Version")?,
                });
                in_package_reference = has_children;
            }
        } else if element_name.eq_ignore_ascii_case(b"ProjectReference") {
            if let Some(path) = attribute(&element, "Include")? {
                project_references.push(resolve_path(directory, &path));
            }
        } else if has_children {
            property = if element_name.eq_ignore_ascii_case(b"OutputType") {
                Some(ProjectProperty::OutputType)
            } else if element_name.eq_ignore_ascii_case(b"IsTestProject") {
                Some(ProjectProperty::IsTestProject)
            } else if in_package_reference && element_name.eq_ignore_ascii_case(b"Version") {
                Some(ProjectProperty::PackageVersion)
            } else {
                None
            };
            value.clear();
        }
    }
    let is_test_project = is_test_project_property
        || package_references.iter().any(|package| {
            TEST_PACKAGES
                .iter()
                .any(|test_package| test_package.eq_ignore_ascii_case(&package.name))
        });
    Ok(ProjectFile {
        path: path.to_path_buf(),
        name,
        output_type,
        is_test_project,
        package_references,
        project_references,
    })
}

/// One store per `Project`: finds the solution closest to the root (via `dotnet::find_solution`),
/// parses it and all of its projects, and reloads them when these files change.
pub struct SolutionStore {
    project: WeakEntity<Project>,
    solution: Option<SolutionFile>,
    project_files: Vec<ProjectFile>,
    reload_task: Task<()>,
    _subscription: Subscription,
}

pub enum SolutionStoreEvent {
    Changed,
}

impl EventEmitter<SolutionStoreEvent> for SolutionStore {}

#[derive(Default)]
struct SolutionStores(HashMap<EntityId, Entity<SolutionStore>>);

impl Global for SolutionStores {}

impl SolutionStore {
    pub fn for_project(project: &Entity<Project>, cx: &mut App) -> Entity<SolutionStore> {
        let project_id = project.entity_id();
        if let Some(store) = cx
            .try_global::<SolutionStores>()
            .and_then(|stores| stores.0.get(&project_id))
        {
            return store.clone();
        }
        let store = cx.new(|cx| Self::new(project, cx));
        cx.observe_release(project, move |_, cx| {
            cx.default_global::<SolutionStores>().0.remove(&project_id);
        })
        .detach();
        cx.default_global::<SolutionStores>()
            .0
            .insert(project_id, store.clone());
        store
    }

    fn new(project: &Entity<Project>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                this.reload(cx)
            }
            project::Event::WorktreeUpdatedEntries(_, changes) => {
                if changes.iter().any(|(path, _, _)| {
                    path.extension().is_some_and(|extension| {
                        extension == "sln"
                            || extension == "slnx"
                            || PROJECT_EXTENSIONS.contains(&extension)
                    })
                }) {
                    this.reload(cx);
                }
            }
            _ => {}
        });
        let mut this = Self {
            project: project.downgrade(),
            solution: None,
            project_files: Vec::new(),
            reload_task: Task::ready(()),
            _subscription: subscription,
        };
        this.reload(cx);
        this
    }

    pub fn solution(&self) -> Option<&SolutionFile> {
        self.solution.as_ref()
    }

    pub fn project_file(&self, path: &Path) -> Option<&ProjectFile> {
        self.project_files
            .iter()
            .find(|project_file| project_file.path == path)
    }

    pub fn project_files(&self) -> impl Iterator<Item = &ProjectFile> {
        self.project_files.iter()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let project = project.read(cx);
        if !project.is_local() {
            return;
        }
        let solution_path = crate::find_solution(project, cx)
            .map(|solution| solution.directory.join(&solution.file_name));
        let fs = project.fs().clone();
        let load = cx.background_spawn(async move {
            match solution_path {
                Some(path) => load_solution(fs, path).await.map(Some),
                None => Ok(None),
            }
        });
        // Replacing the task cancels a reload that is still running.
        self.reload_task = cx.spawn(async move |this, cx| {
            let (solution, project_files) = match load.await {
                Ok(Some((solution, project_files))) => (Some(solution), project_files),
                Ok(None) => (None, Vec::new()),
                Err(error) => {
                    log::error!("failed to load the .NET solution: {error:#}");
                    return;
                }
            };
            this.update(cx, |this, cx| {
                if this.solution != solution || this.project_files != project_files {
                    this.solution = solution;
                    this.project_files = project_files;
                    cx.emit(SolutionStoreEvent::Changed);
                    cx.notify();
                }
            })
            .ok();
        });
    }
}

async fn load_solution(fs: Arc<dyn Fs>, path: PathBuf) -> Result<(SolutionFile, Vec<ProjectFile>)> {
    let text = fs.load(&path).await?;
    let solution = parse_solution(&path, &text)?;
    let mut project_files = Vec::new();
    for project in solution.projects() {
        let project_file = match fs.load(&project.path).await {
            Ok(text) => parse_project(&project.path, &text),
            Err(error) => Err(error),
        };
        match project_file {
            Ok(project_file) => project_files.push(project_file),
            Err(error) => log::warn!("failed to load {}: {error:#}", project.path.display()),
        }
    }
    Ok((solution, project_files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;
    use std::cell::Cell;
    use std::rc::Rc;
    use util::path;

    fn project(name: &str, path: &str) -> SolutionItem {
        SolutionItem::Project(ProjectReference {
            name: name.to_string(),
            path: PathBuf::from(path),
        })
    }

    fn folder(name: &str, items: Vec<SolutionItem>) -> SolutionItem {
        folder_with_files(name, items, &[])
    }

    fn folder_with_files(name: &str, items: Vec<SolutionItem>, files: &[&str]) -> SolutionItem {
        SolutionItem::Folder(SolutionFolder {
            name: name.to_string(),
            items,
            files: files.iter().map(PathBuf::from).collect(),
        })
    }

    #[test]
    fn test_parse_slnx_with_nested_folders() {
        let text = r#"<Solution>
  <Folder Name="/1. Agent/">
    <Project Path="agent/Agent.Api/Agent.Api.csproj" />
  </Folder>
  <Folder Name="/1. Agent/4. Tests/">
    <File Path="agent/README.md" />
    <Project Path="agent\Agent.Tests\Agent.Tests.csproj">
      <BuildType Project="Debug" />
    </Project>
  </Folder>
  <Folder Name="/2. Empty/" />
  <Project Path="tools/Tool/Tool.fsproj" />
  <Project Path="docker/docker-compose.dcproj" />
</Solution>"#;
        let solution = parse_solution(Path::new(path!("/repo/App.slnx")), text).unwrap();
        assert_eq!(
            solution,
            SolutionFile {
                path: PathBuf::from(path!("/repo/App.slnx")),
                items: vec![
                    folder(
                        "1. Agent",
                        vec![
                            project("Agent.Api", path!("/repo/agent/Agent.Api/Agent.Api.csproj")),
                            folder_with_files(
                                "4. Tests",
                                vec![project(
                                    "Agent.Tests",
                                    path!("/repo/agent/Agent.Tests/Agent.Tests.csproj"),
                                )],
                                &[path!("/repo/agent/README.md")],
                            ),
                        ],
                    ),
                    folder("2. Empty", Vec::new()),
                    project("Tool", path!("/repo/tools/Tool/Tool.fsproj")),
                ],
            }
        );
        assert_eq!(
            solution
                .projects()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            ["Agent.Api", "Agent.Tests", "Tool"]
        );
    }

    #[test]
    fn test_parse_sln_with_nested_projects() {
        let text = r#"
Microsoft Visual Studio Solution File, Format Version 12.00
# Visual Studio Version 17
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "1. Agent", "1. Agent", "{11111111-1111-1111-1111-111111111111}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Agent.Api", "agent\Agent.Api\Agent.Api.csproj", "{22222222-2222-2222-2222-222222222222}"
EndProject
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "4. Tests", "4. Tests", "{33333333-3333-3333-3333-333333333333}"
EndProject
Project("{9A19103F-16F7-4668-BE54-9A1E7A4F7556}") = "Agent.Tests", "agent\Agent.Tests\Agent.Tests.csproj", "{44444444-4444-4444-4444-444444444444}"
EndProject
Project("{9A19103F-16F7-4668-BE54-9A1E7A4F7556}") = "Shared", "..\shared\Shared\Shared.csproj", "{55555555-5555-5555-5555-555555555555}"
EndProject
Global
	GlobalSection(SolutionConfigurationPlatforms) = preSolution
		Debug|Any CPU = Debug|Any CPU
	EndGlobalSection
	GlobalSection(NestedProjects) = preSolution
		{22222222-2222-2222-2222-222222222222} = {11111111-1111-1111-1111-111111111111}
		{33333333-3333-3333-3333-333333333333} = {11111111-1111-1111-1111-111111111111}
		{44444444-4444-4444-4444-444444444444} = {33333333-3333-3333-3333-333333333333}
	EndGlobalSection
EndGlobal
"#;
        let solution = parse_solution(Path::new(path!("/repo/App.sln")), text).unwrap();
        assert_eq!(
            solution.items,
            vec![
                folder(
                    "1. Agent",
                    vec![
                        project("Agent.Api", path!("/repo/agent/Agent.Api/Agent.Api.csproj")),
                        folder(
                            "4. Tests",
                            vec![project(
                                "Agent.Tests",
                                path!("/repo/agent/Agent.Tests/Agent.Tests.csproj"),
                            )],
                        ),
                    ],
                ),
                project("Shared", path!("/shared/Shared/Shared.csproj")),
            ]
        );
    }

    #[test]
    fn test_parse_sln_solution_items() {
        let text = r#"
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "Solution Items", "Solution Items", "{11111111-1111-1111-1111-111111111111}"
	ProjectSection(SolutionItems) = preProject
		.editorconfig = .editorconfig
	EndProjectSection
EndProject
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "Docker", "Docker", "{22222222-2222-2222-2222-222222222222}"
	ProjectSection(SolutionItems) = preProject
		Docker\docker.sh = Docker\docker.sh
		Docker\.env = Docker\.env
	EndProjectSection
EndProject
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "certs", "certs", "{33333333-3333-3333-3333-333333333333}"
	ProjectSection(SolutionItems) = preProject
		Docker\certs\ca.crt = Docker\certs\ca.crt
	EndProjectSection
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Tests", "Tests\Tests.csproj", "{44444444-4444-4444-4444-444444444444}"
	ProjectSection(ProjectDependencies) = postProject
		{11111111-1111-1111-1111-111111111111} = {11111111-1111-1111-1111-111111111111}
	EndProjectSection
EndProject
Global
	GlobalSection(NestedProjects) = preSolution
		{33333333-3333-3333-3333-333333333333} = {22222222-2222-2222-2222-222222222222}
	EndGlobalSection
EndGlobal
"#;
        let solution = parse_solution(Path::new(path!("/repo/App.sln")), text).unwrap();
        assert_eq!(
            solution.items,
            vec![
                folder_with_files(
                    "Solution Items",
                    Vec::new(),
                    &[path!("/repo/.editorconfig")]
                ),
                folder_with_files(
                    "Docker",
                    vec![folder_with_files(
                        "certs",
                        Vec::new(),
                        &[path!("/repo/Docker/certs/ca.crt")],
                    )],
                    &[path!("/repo/Docker/docker.sh"), path!("/repo/Docker/.env")],
                ),
                project("Tests", path!("/repo/Tests/Tests.csproj")),
            ]
        );
    }

    #[test]
    fn test_parse_slnx_folder_files() {
        let text = r#"<Solution>
  <Folder Name="/Solution Items/">
    <File Path=".editorconfig" />
  </Folder>
  <Folder Name="/Docker/">
    <File Path="Docker/docker.sh" />
  </Folder>
  <Folder Name="/Docker/certs/">
    <File Path="Docker\certs\ca.crt" />
  </Folder>
  <Project Path="Tests/Tests.csproj" />
</Solution>"#;
        let solution = parse_solution(Path::new(path!("/repo/App.slnx")), text).unwrap();
        assert_eq!(
            solution.items,
            vec![
                folder_with_files(
                    "Solution Items",
                    Vec::new(),
                    &[path!("/repo/.editorconfig")]
                ),
                folder_with_files(
                    "Docker",
                    vec![folder_with_files(
                        "certs",
                        Vec::new(),
                        &[path!("/repo/Docker/certs/ca.crt")],
                    )],
                    &[path!("/repo/Docker/docker.sh")],
                ),
                project("Tests", path!("/repo/Tests/Tests.csproj")),
            ]
        );
    }

    #[test]
    fn test_parse_solution_rejects_unknown_extension() {
        assert!(parse_solution(Path::new(path!("/repo/App.txt")), "").is_err());
    }

    #[test]
    fn test_parse_test_project() {
        let text = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net10.0</TargetFramework>
    <IsPackable>false</IsPackable>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.12.0" />
    <PackageReference Include="xunit">
      <Version>2.9.2</Version>
      <PrivateAssets>all</PrivateAssets>
    </PackageReference>
  </ItemGroup>
  <ItemGroup>
    <ProjectReference Include="..\Agent.Api\Agent.Api.csproj" />
  </ItemGroup>
</Project>"#;
        let project_path = path!("/repo/agent/Agent.Tests/Agent.Tests.csproj");
        let project = parse_project(Path::new(project_path), text).unwrap();
        assert_eq!(
            project,
            ProjectFile {
                path: PathBuf::from(project_path),
                name: "Agent.Tests".to_string(),
                output_type: None,
                is_test_project: true,
                package_references: vec![
                    PackageReference {
                        name: "Microsoft.NET.Test.Sdk".to_string(),
                        version: Some("17.12.0".to_string()),
                    },
                    PackageReference {
                        name: "xunit".to_string(),
                        version: Some("2.9.2".to_string()),
                    },
                ],
                project_references: vec![PathBuf::from(path!(
                    "/repo/agent/Agent.Api/Agent.Api.csproj"
                ))],
            }
        );
    }

    #[test]
    fn test_parse_web_project() {
        let text = r#"<Project Sdk="Microsoft.NET.Sdk.Web">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <IsTestProject>false</IsTestProject>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Swashbuckle.AspNetCore" Version="6.9.0" />
  </ItemGroup>
</Project>"#;
        let project = parse_project(Path::new(path!("/repo/Api/Api.csproj")), text).unwrap();
        assert_eq!(project.output_type.as_deref(), Some("Exe"));
        assert!(!project.is_test_project);
        assert_eq!(
            project.package_references,
            [PackageReference {
                name: "Swashbuckle.AspNetCore".to_string(),
                version: Some("6.9.0".to_string()),
            }]
        );
    }

    #[test]
    fn test_parse_project_with_central_package_management() {
        let text = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <IsTestProject>true</IsTestProject>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="NUnit" />
    <PackageReference Update="Newtonsoft.Json" Version="13.0.3" />
  </ItemGroup>
</Project>"#;
        let project = parse_project(Path::new(path!("/repo/Lib/Lib.csproj")), text).unwrap();
        assert!(project.is_test_project);
        assert_eq!(
            project.package_references,
            [PackageReference {
                name: "NUnit".to_string(),
                version: None,
            }]
        );
    }

    #[gpui::test]
    async fn test_solution_store_loads_and_reloads(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/Tests/">
    <Project Path="Api.Tests/Api.Tests.csproj" />
  </Folder>
  <Project Path="Api/Api.csproj" />
</Solution>"#,
                "Api": { "Api.csproj": "<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup></Project>" },
                "Api.Tests": { "Api.Tests.csproj": "<Project><PropertyGroup><IsTestProject>true</IsTestProject></PropertyGroup></Project>" },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/repo").as_ref()], cx).await;
        let store = cx.update(|cx| SolutionStore::for_project(&project, cx));
        assert_eq!(
            cx.update(|cx| SolutionStore::for_project(&project, cx)),
            store,
            "a project has a single store"
        );
        let changes = Rc::new(Cell::new(0));
        cx.update(|cx| {
            let changes = changes.clone();
            cx.subscribe(&store, move |_, _: &SolutionStoreEvent, _| {
                changes.set(changes.get() + 1)
            })
            .detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let solution = store.solution().expect("solution should be loaded");
            assert_eq!(solution.path, PathBuf::from(path!("/repo/App.slnx")));
            assert_eq!(
                store
                    .project_files()
                    .map(|project| (project.name.as_str(), project.is_test_project))
                    .collect::<Vec<_>>(),
                [("Api.Tests", true), ("Api", false)]
            );
            let api = store
                .project_file(Path::new(path!("/repo/Api/Api.csproj")))
                .expect("project should be loaded");
            assert_eq!(api.output_type.as_deref(), Some("Exe"));
        });
        let changes_after_load = changes.get();
        assert!(changes_after_load > 0);

        fs.insert_file(
            path!("/repo/Api/Api.csproj"),
            br#"<Project><ItemGroup><PackageReference Include="Serilog" Version="4.0.0" /></ItemGroup></Project>"#.to_vec(),
        )
        .await;
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let api = store
                .project_file(Path::new(path!("/repo/Api/Api.csproj")))
                .expect("project should be reloaded");
            assert_eq!(api.output_type, None);
            assert_eq!(
                api.package_references,
                [PackageReference {
                    name: "Serilog".to_string(),
                    version: Some("4.0.0".to_string()),
                }]
            );
        });
        assert!(changes.get() > changes_after_load);

        fs.remove_file(path!("/repo/App.slnx").as_ref(), Default::default())
            .await
            .unwrap();
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert_eq!(store.solution(), None);
            assert_eq!(store.project_files().count(), 0);
        });
    }
}
