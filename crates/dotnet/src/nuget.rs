use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use gpui::{App, Entity, Task};
use project::Project;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde::Deserialize;
use util::ResultExt as _;
use util::command::{Child, Command, Stdio};

use crate::solution::ProjectFile;

/// A package that a project references directly, as reported by `dotnet list package`.
#[derive(Clone, Debug, PartialEq)]
pub struct InstalledPackage {
    pub id: String,
    pub project: PathBuf,
    pub requested_version: Option<String>,
    pub resolved_version: String,
    /// Reported with `--outdated` only: the newest version in the package sources.
    pub latest_version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PackageList {
    pub packages: Vec<InstalledPackage>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchPackage {
    pub id: String,
    /// The latest version for a regular search, every version for `--exact-match`.
    pub version: String,
    pub source: String,
    pub total_downloads: Option<u64>,
    pub owners: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub packages: Vec<SearchPackage>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackageSource {
    pub name: String,
    pub url: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PackageChange {
    /// Adds the package to the projects, or moves the projects that reference it to `version`.
    Install {
        id: String,
        version: String,
    },
    Remove {
        id: String,
    },
}

pub struct DotnetOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Deserialize)]
struct Problem {
    text: String,
}

#[derive(Deserialize)]
struct ListOutput {
    #[serde(default)]
    problems: Vec<Problem>,
    #[serde(default)]
    projects: Vec<ListProject>,
}

#[derive(Deserialize)]
struct ListProject {
    path: PathBuf,
    #[serde(default)]
    frameworks: Vec<ListFramework>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListFramework {
    #[serde(default)]
    top_level_packages: Vec<ListPackage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListPackage {
    id: String,
    requested_version: Option<String>,
    resolved_version: String,
    latest_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchOutput {
    #[serde(default)]
    problems: Vec<Problem>,
    #[serde(default)]
    search_result: Vec<SearchSource>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchSource {
    source_name: String,
    #[serde(default)]
    problems: Vec<Problem>,
    #[serde(default)]
    packages: Vec<SearchOutputPackage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchOutputPackage {
    id: String,
    #[serde(alias = "latestVersion")]
    version: String,
    total_downloads: Option<u64>,
    owners: Option<String>,
    description: Option<String>,
}

/// Parses `dotnet list <sln> package --format json [--outdated]`.
/// A package that targets several frameworks of one project is listed once.
pub fn parse_package_list(json: &str) -> Result<PackageList> {
    let output: ListOutput =
        serde_json::from_str(json).context("unexpected `dotnet list package` output")?;
    let mut packages = Vec::new();
    for project in output.projects {
        let mut seen = HashSet::new();
        for package in project
            .frameworks
            .into_iter()
            .flat_map(|framework| framework.top_level_packages)
        {
            if !seen.insert(package.id.clone()) {
                continue;
            }
            packages.push(InstalledPackage {
                id: package.id,
                project: project.path.clone(),
                requested_version: package.requested_version,
                resolved_version: package.resolved_version,
                // A package missing from every source is reported as "Not found at the sources".
                latest_version: package
                    .latest_version
                    .filter(|version| version.starts_with(|c: char| c.is_ascii_digit())),
            });
        }
    }
    Ok(PackageList {
        packages,
        problems: output
            .problems
            .into_iter()
            .map(|problem| problem.text)
            .collect(),
    })
}

/// Parses `dotnet package search --format json [--exact-match]`.
/// The same package version found in several sources is kept from the first one.
pub fn parse_search_results(json: &str) -> Result<SearchResults> {
    let output: SearchOutput =
        serde_json::from_str(json).context("unexpected `dotnet package search` output")?;
    let mut problems: Vec<String> = output
        .problems
        .into_iter()
        .map(|problem| problem.text)
        .collect();
    let mut seen = HashSet::new();
    let mut packages = Vec::new();
    for source in output.search_result {
        problems.extend(source.problems.into_iter().map(|problem| problem.text));
        for package in source.packages {
            if seen.insert((package.id.to_lowercase(), package.version.clone())) {
                packages.push(SearchPackage {
                    id: package.id,
                    version: package.version,
                    source: source.source_name.clone(),
                    total_downloads: package.total_downloads,
                    owners: package.owners,
                    description: package.description,
                });
            }
        }
    }
    Ok(SearchResults { packages, problems })
}

/// Parses the text of `dotnet nuget list source`, which has no JSON format:
///
/// ```text
///   1.  nuget.org [Enabled]
///       https://api.nuget.org/v3/index.json
/// ```
pub fn parse_sources(output: &str) -> Vec<PackageSource> {
    let mut sources = Vec::new();
    let mut lines = output.lines().map(str::trim);
    while let Some(line) = lines.next() {
        let Some((number, rest)) = line.split_once('.') else {
            continue;
        };
        if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let rest = rest.trim();
        let (name, enabled) = if let Some(name) = rest.strip_suffix("[Enabled]") {
            (name, true)
        } else if let Some(name) = rest.strip_suffix("[Disabled]") {
            (name, false)
        } else {
            continue;
        };
        let Some(url) = lines.next() else {
            break;
        };
        sources.push(PackageSource {
            name: name.trim().to_string(),
            url: url.to_string(),
            enabled,
        });
    }
    sources
}

/// The `dotnet` invocations that apply each change to its projects, followed by a restore of the
/// solution so that `packages.lock.json` files of dependent projects are updated too.
///
/// Under Central Package Management `dotnet add` updates the `<PackageVersion>` in
/// `Directory.Packages.props` itself (it must not run with `--no-restore`, which loses that),
/// so projects that already reference the package centrally need only one invocation.
pub fn change_commands(
    changes: &[(PackageChange, Vec<&ProjectFile>)],
    solution: &Path,
) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    for (change, projects) in changes {
        let mut central_version_updated = false;
        for project in projects {
            let project_path = project.path.to_string_lossy().into_owned();
            match change {
                PackageChange::Install { id, version } => {
                    let is_central = project.package_references.iter().any(|package| {
                        package.name.eq_ignore_ascii_case(id) && package.version.is_none()
                    });
                    if is_central && central_version_updated {
                        continue;
                    }
                    central_version_updated |= is_central;
                    commands.push(vec![
                        "add".to_string(),
                        project_path,
                        "package".to_string(),
                        id.clone(),
                        "--version".to_string(),
                        version.clone(),
                    ]);
                }
                PackageChange::Remove { id } => commands.push(vec![
                    "remove".to_string(),
                    project_path,
                    "package".to_string(),
                    id.clone(),
                ]),
            }
        }
    }
    if !commands.is_empty() {
        commands.push(vec![
            "restore".to_string(),
            solution.to_string_lossy().into_owned(),
        ]);
    }
    commands
}

#[derive(Clone, Debug, PartialEq)]
pub struct DependencyGroup {
    /// `None` when the package lists its dependencies without target frameworks.
    pub target_framework: Option<String>,
    pub dependencies: Vec<Dependency>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dependency {
    pub id: String,
    pub version: Option<String>,
}

/// Parses `dotnet nuget locals global-packages --list`: `global-packages: /Users/me/.nuget/packages/`.
pub fn parse_global_packages_folder(output: &str) -> Option<PathBuf> {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("global-packages:"))
        .map(|path| PathBuf::from(path.trim()))
}

/// Where restore puts a package: `<global packages>/<id>/<version>`, both in lower case.
pub fn package_folder(global_packages: &Path, id: &str, version: &str) -> PathBuf {
    global_packages
        .join(id.to_lowercase())
        .join(version.to_lowercase())
}

/// The source a restored package came from, from the `.nupkg.metadata` in its folder.
pub fn parse_restored_source(metadata: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct NupkgMetadata {
        source: Option<String>,
    }
    serde_json::from_str::<NupkgMetadata>(metadata)
        .context("unexpected .nupkg.metadata")
        .log_err()?
        .source
}

/// Dependencies by target framework from a package's `.nuspec`.
pub fn parse_nuspec_dependencies(nuspec: &str) -> Result<Vec<DependencyGroup>> {
    let mut groups: Vec<DependencyGroup> = Vec::new();
    let mut in_dependencies = false;
    let mut in_group = false;
    let mut reader = Reader::from_str(nuspec);
    loop {
        let (element, has_children) = match reader.read_event()? {
            Event::Start(element) => (element, true),
            Event::Empty(element) => (element, false),
            Event::End(element) => {
                match element.local_name().as_ref() {
                    b"dependencies" => in_dependencies = false,
                    b"group" => in_group = false,
                    _ => {}
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match element.local_name().as_ref() {
            b"dependencies" => in_dependencies = has_children,
            b"group" if in_dependencies => {
                groups.push(DependencyGroup {
                    target_framework: xml_attribute(&element, "targetFramework")?,
                    dependencies: Vec::new(),
                });
                in_group = has_children;
            }
            b"dependency" if in_dependencies => {
                let Some(id) = xml_attribute(&element, "id")? else {
                    continue;
                };
                let dependency = Dependency {
                    id,
                    version: xml_attribute(&element, "version")?,
                };
                let group = match groups.last_mut() {
                    Some(group) if in_group => group,
                    // Old packages list dependencies without groups, for every framework.
                    _ => match groups
                        .iter_mut()
                        .position(|group| group.target_framework.is_none())
                    {
                        Some(index) => &mut groups[index],
                        None => {
                            groups.push(DependencyGroup {
                                target_framework: None,
                                dependencies: Vec::new(),
                            });
                            let index = groups.len() - 1;
                            &mut groups[index]
                        }
                    },
                };
                group.dependencies.push(dependency);
            }
            _ => {}
        }
    }
    Ok(groups)
}

fn xml_attribute(element: &BytesStart, name: &str) -> Result<Option<String>> {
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

/// What to show for a failed `dotnet` invocation: its `error` lines, or else its last line.
pub fn failure_message(output: &DotnetOutput) -> String {
    let lines = || {
        output
            .stdout
            .lines()
            .chain(output.stderr.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let errors: Vec<&str> = lines()
        .filter(|line| {
            line.get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("error"))
        })
        .collect();
    if errors.is_empty() {
        lines()
            .next_back()
            .unwrap_or("dotnet exited with an error")
            .to_string()
    } else {
        errors.join("\n")
    }
}

/// Parses the JSON that `dotnet` prints even when it fails (its problems are reported inside);
/// when there is none, the failure itself is the error.
pub fn parse_json_output<T>(
    output: &DotnetOutput,
    parse: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    parse(&output.stdout).map_err(|error| {
        if output.success {
            error
        } else {
            anyhow!(failure_message(output))
        }
    })
}

/// Runs `dotnet <args>` in `directory` with the environment a shell would have there.
pub fn run_dotnet(
    project: &Entity<Project>,
    directory: &Path,
    args: Vec<String>,
    cx: &mut App,
) -> Task<Result<DotnetOutput>> {
    let environment = project.read(cx).environment().clone();
    let environment = environment.update(cx, |environment, cx| {
        environment.directory_environment(directory.into(), cx)
    });
    let directory = directory.to_path_buf();
    cx.background_executor().spawn(async move {
        let environment = environment.await.unwrap_or_default();
        let child = spawn_dotnet(&mut dotnet_command(&directory, &args, environment))
            .with_context(|| format!("failed to run `dotnet {}`", args.join(" ")))?;
        dotnet_output(child).await
    })
}

fn dotnet_command(
    directory: &Path,
    args: &[String],
    environment: impl IntoIterator<Item = (String, String)>,
) -> Command {
    let mut command = util::command::new_command("dotnet");
    command
        .args(args)
        .envs(environment)
        // The panel reads English messages and source states from the output.
        .env("DOTNET_CLI_UI_LANGUAGE", "en")
        // Otherwise restore leaves MSBuild worker nodes running after `dotnet` exits.
        .env("MSBUILDDISABLENODEREUSE", "1")
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A reload or a timeout drops the running command.
        .kill_on_drop(true);
    command
}

/// Spawns `dotnet` with no signals blocked.
///
/// GPUI's background threads on macOS are GCD workers, which block every signal, and a process
/// inherits the signal mask of the thread that spawns it. .NET then never sees `SIGCHLD` and
/// waits forever for the processes it starts itself (NuGet for `dotnet nuget`, MSBuild for restore).
#[cfg(unix)]
fn spawn_dotnet(command: &mut Command) -> io::Result<Child> {
    // SAFETY: only the mask of the current thread changes, and it is restored right after the spawn.
    unsafe {
        let mut no_signals = std::mem::zeroed();
        libc::sigemptyset(&mut no_signals);
        let mut previous_mask = std::mem::zeroed();
        let result = libc::pthread_sigmask(libc::SIG_SETMASK, &no_signals, &mut previous_mask);
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        let child = command.spawn();
        let result = libc::pthread_sigmask(libc::SIG_SETMASK, &previous_mask, std::ptr::null_mut());
        if result != 0 {
            log::error!(
                "failed to restore the signal mask: {}",
                io::Error::from_raw_os_error(result)
            );
        }
        child
    }
}

#[cfg(not(unix))]
fn spawn_dotnet(command: &mut Command) -> io::Result<Child> {
    command.spawn()
}

async fn dotnet_output(child: Child) -> Result<DotnetOutput> {
    let output = child.output().await?;
    Ok(DotnetOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solution::PackageReference;

    fn project(path: &str, packages: &[(&str, Option<&str>)]) -> ProjectFile {
        ProjectFile {
            path: PathBuf::from(path),
            name: String::new(),
            output_type: None,
            is_test_project: false,
            package_references: packages
                .iter()
                .map(|(name, version)| PackageReference {
                    name: name.to_string(),
                    version: version.map(str::to_string),
                })
                .collect(),
            project_references: Vec::new(),
        }
    }

    fn installed(id: &str, resolved: &str, latest: Option<&str>) -> InstalledPackage {
        InstalledPackage {
            id: id.to_string(),
            project: PathBuf::from("/repo/src/Api/Api.csproj"),
            requested_version: Some(resolved.to_string()),
            resolved_version: resolved.to_string(),
            latest_version: latest.map(str::to_string),
        }
    }

    #[test]
    fn test_parse_package_list() {
        let list = parse_package_list(include_str!("../test_data/nuget/list.json")).unwrap();
        assert_eq!(
            list,
            PackageList {
                packages: vec![
                    InstalledPackage {
                        requested_version: Some("12.0.*".to_string()),
                        ..installed("Newtonsoft.Json", "12.0.3", None)
                    },
                    installed("Serilog", "3.1.1", None),
                ],
                problems: Vec::new(),
            }
        );
    }

    #[test]
    fn test_parse_outdated_package_list() {
        let list =
            parse_package_list(include_str!("../test_data/nuget/list_outdated.json")).unwrap();
        assert_eq!(
            list.packages,
            vec![
                installed("Newtonsoft.Json", "12.0.1", Some("14.0.1-beta2")),
                installed("Contoso.Internal", "1.0.0", None),
            ]
        );
    }

    #[test]
    fn test_parse_package_list_problems() {
        let list = parse_package_list(include_str!("../test_data/nuget/list_restore_failed.json"))
            .unwrap();
        assert_eq!(list.packages, Vec::new());
        assert_eq!(
            list.problems,
            vec!["Restore failed. Run `dotnet restore` for more details on the issue.".to_string()]
        );
        assert!(parse_package_list("Unknown option: --format").is_err());

        // .NET 8 does not restore before listing.
        let list =
            parse_package_list(include_str!("../test_data/nuget/list_not_restored.json")).unwrap();
        assert_eq!(list.packages, Vec::new());
        assert_eq!(
            list.problems,
            vec![
                "No assets file was found for `/repo/src/Api/Api.csproj`. Please run restore before running this command."
                    .to_string()
            ]
        );
    }

    #[test]
    fn test_parse_search_results() {
        let results = parse_search_results(include_str!("../test_data/nuget/search.json")).unwrap();
        assert_eq!(
            results,
            SearchResults {
                packages: vec![
                    SearchPackage {
                        id: "Newtonsoft.Json".to_string(),
                        version: "13.0.4".to_string(),
                        source: "nuget.org".to_string(),
                        total_downloads: Some(10038357843),
                        owners: Some("dotnetfoundation, jamesnk, newtonsoft".to_string()),
                        description: Some(
                            "Json.NET is a popular high-performance JSON framework for .NET"
                                .to_string()
                        ),
                    },
                    SearchPackage {
                        id: "Newtonsoft.Json.Bson".to_string(),
                        version: "1.0.3".to_string(),
                        source: "nuget.org".to_string(),
                        total_downloads: Some(1501047280),
                        owners: Some("dotnetfoundation, jamesnk, newtonsoft".to_string()),
                        description: None,
                    },
                ],
                problems: vec![
                    "Unable to load the service index for source https://feed.invalid/index.json."
                        .to_string()
                ],
            }
        );
    }

    #[test]
    fn test_parse_exact_match_versions() {
        let results =
            parse_search_results(include_str!("../test_data/nuget/search_exact.json")).unwrap();
        let versions: Vec<&str> = results
            .packages
            .iter()
            .map(|package| package.version.as_str())
            .collect();
        assert_eq!(versions, ["12.0.3", "13.0.4", "14.0.1-beta2"]);
    }

    #[test]
    fn test_parse_sources() {
        assert_eq!(
            parse_sources(include_str!("../test_data/nuget/sources.txt")),
            vec![
                PackageSource {
                    name: "mirror".to_string(),
                    url: "https://mirror.invalid/repository/nuget-group/index.json".to_string(),
                    enabled: true,
                },
                PackageSource {
                    name: "nuget.org".to_string(),
                    url: "https://api.nuget.org/v3/index.json".to_string(),
                    enabled: true,
                },
                PackageSource {
                    name: "Local packages".to_string(),
                    url: "/repo/local-feed".to_string(),
                    enabled: false,
                },
            ]
        );
        assert_eq!(parse_sources("No sources found."), Vec::new());
    }

    #[test]
    fn test_change_commands() {
        let api = project("/repo/Api/Api.csproj", &[("Serilog", Some("3.1.1"))]);
        let worker = project("/repo/Worker/Worker.csproj", &[]);
        let install = PackageChange::Install {
            id: "Serilog".to_string(),
            version: "4.0.0".to_string(),
        };
        assert_eq!(
            change_commands(
                &[(install, vec![&api, &worker])],
                Path::new("/repo/App.slnx")
            ),
            vec![
                vec![
                    "add",
                    "/repo/Api/Api.csproj",
                    "package",
                    "Serilog",
                    "--version",
                    "4.0.0"
                ],
                vec![
                    "add",
                    "/repo/Worker/Worker.csproj",
                    "package",
                    "Serilog",
                    "--version",
                    "4.0.0"
                ],
                vec!["restore", "/repo/App.slnx"],
            ]
        );
        let remove = PackageChange::Remove {
            id: "Serilog".to_string(),
        };
        assert_eq!(
            change_commands(&[(remove.clone(), vec![&api])], Path::new("/repo/App.slnx")),
            vec![
                vec!["remove", "/repo/Api/Api.csproj", "package", "Serilog"],
                vec!["restore", "/repo/App.slnx"],
            ]
        );
        assert_eq!(
            change_commands(&[(remove, Vec::new())], Path::new("/repo/App.slnx")),
            Vec::<Vec<String>>::new()
        );
    }

    #[test]
    fn test_central_package_is_updated_once() {
        let api = project("/repo/Api/Api.csproj", &[("Serilog", None)]);
        let worker = project("/repo/Worker/Worker.csproj", &[("serilog", None)]);
        let tests = project("/repo/Tests/Tests.csproj", &[]);
        let update = PackageChange::Install {
            id: "Serilog".to_string(),
            version: "4.0.0".to_string(),
        };
        assert_eq!(
            change_commands(
                &[(update, vec![&api, &worker, &tests])],
                Path::new("/repo/App.slnx")
            ),
            vec![
                vec![
                    "add",
                    "/repo/Api/Api.csproj",
                    "package",
                    "Serilog",
                    "--version",
                    "4.0.0"
                ],
                vec![
                    "add",
                    "/repo/Tests/Tests.csproj",
                    "package",
                    "Serilog",
                    "--version",
                    "4.0.0"
                ],
                vec!["restore", "/repo/App.slnx"],
            ]
        );
    }

    #[test]
    fn test_several_changes_restore_once() {
        let api = project(
            "/repo/Api/Api.csproj",
            &[("Serilog", Some("3.1.1")), ("Dapper", None)],
        );
        let worker = project("/repo/Worker/Worker.csproj", &[("Dapper", None)]);
        let changes = [
            (
                PackageChange::Install {
                    id: "Serilog".to_string(),
                    version: "4.3.0".to_string(),
                },
                vec![&api],
            ),
            (
                PackageChange::Install {
                    id: "Dapper".to_string(),
                    version: "2.1.66".to_string(),
                },
                vec![&api, &worker],
            ),
        ];
        assert_eq!(
            change_commands(&changes, Path::new("/repo/App.slnx")),
            vec![
                vec![
                    "add",
                    "/repo/Api/Api.csproj",
                    "package",
                    "Serilog",
                    "--version",
                    "4.3.0"
                ],
                vec![
                    "add",
                    "/repo/Api/Api.csproj",
                    "package",
                    "Dapper",
                    "--version",
                    "2.1.66"
                ],
                vec!["restore", "/repo/App.slnx"],
            ]
        );
    }

    #[test]
    fn test_parse_nuspec_dependencies() {
        let dependency = |id: &str, version: &str| Dependency {
            id: id.to_string(),
            version: Some(version.to_string()),
        };
        assert_eq!(
            parse_nuspec_dependencies(include_str!("../test_data/nuget/package.nuspec")).unwrap(),
            vec![
                DependencyGroup {
                    target_framework: Some(".NETFramework4.5".to_string()),
                    dependencies: vec![dependency("Newtonsoft.Json", "10.0.1")],
                },
                DependencyGroup {
                    target_framework: Some(".NETStandard1.3".to_string()),
                    dependencies: vec![
                        dependency("NETStandard.Library", "1.6.1"),
                        dependency("Newtonsoft.Json", "[10.0.1, 14.0.0)"),
                    ],
                },
                DependencyGroup {
                    target_framework: Some("net8.0".to_string()),
                    dependencies: Vec::new(),
                },
            ]
        );
        assert_eq!(
            parse_nuspec_dependencies(include_str!("../test_data/nuget/legacy.nuspec")).unwrap(),
            vec![DependencyGroup {
                target_framework: None,
                dependencies: vec![
                    dependency("Contoso.Core", "1.2.0"),
                    Dependency {
                        id: "Contoso.Abstractions".to_string(),
                        version: None,
                    },
                ],
            }]
        );
    }

    #[test]
    fn test_restored_package_location_and_source() {
        assert_eq!(
            parse_global_packages_folder("global-packages: /Users/me/.nuget/packages/\n"),
            Some(PathBuf::from("/Users/me/.nuget/packages/"))
        );
        assert_eq!(parse_global_packages_folder("error: something"), None);
        assert_eq!(
            package_folder(
                Path::new("/Users/me/.nuget/packages"),
                "Newtonsoft.Json",
                "14.0.1-Beta2"
            ),
            PathBuf::from("/Users/me/.nuget/packages/newtonsoft.json/14.0.1-beta2")
        );
        assert_eq!(
            parse_restored_source(include_str!("../test_data/nuget/nupkg.metadata")).as_deref(),
            Some("https://api.nuget.org/v3/index.json")
        );
    }

    #[test]
    fn test_failure_message() {
        let output = DotnetOutput {
            success: false,
            stdout: include_str!("../test_data/nuget/add_failed.txt").to_string(),
            stderr: String::new(),
        };
        assert_eq!(
            failure_message(&output),
            "error: NU1102: Unable to find package Newtonsoft.Json with version (>= 99.0.0)\n\
             error:   - Found 86 version(s) in nuget.org [ Nearest version: 14.0.1-beta2 ]\n\
             error: Package 'Newtonsoft.Json' is incompatible with 'all' frameworks in project 'src/Api/Api.csproj'."
        );
        let output = DotnetOutput {
            success: false,
            stdout: String::new(),
            stderr: "Could not execute because the specified command or file was not found.\n"
                .to_string(),
        };
        assert_eq!(
            failure_message(&output),
            "Could not execute because the specified command or file was not found."
        );
    }

    #[test]
    fn test_parse_json_output() {
        let failed_with_json = DotnetOutput {
            success: false,
            stdout: include_str!("../test_data/nuget/list_restore_failed.json").to_string(),
            stderr: String::new(),
        };
        let list = parse_json_output(&failed_with_json, parse_package_list).unwrap();
        assert_eq!(list.problems.len(), 1);

        let failed_without_json = DotnetOutput {
            success: false,
            stdout: include_str!("../test_data/nuget/add_failed.txt").to_string(),
            stderr: String::new(),
        };
        let error = parse_json_output(&failed_without_json, parse_package_list).unwrap_err();
        assert!(error.to_string().starts_with("error: NU1102"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs the real `dotnet` CLI"]
    fn test_dotnet_finishes_when_spawned_from_a_thread_that_blocks_signals() {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Like GPUI's background threads on macOS: GCD workers block every signal.
            unsafe {
                let mut all_signals = std::mem::zeroed();
                libc::sigfillset(&mut all_signals);
                libc::pthread_sigmask(libc::SIG_BLOCK, &all_signals, std::ptr::null_mut());
            }
            let args = ["nuget", "list", "source"].map(String::from);
            let child = spawn_dotnet(&mut dotnet_command(
                &std::env::temp_dir(),
                &args,
                std::env::vars(),
            ))
            .unwrap();
            sender.send(Err(child.id())).unwrap();
            sender
                .send(Ok(futures::executor::block_on(dotnet_output(child))))
                .unwrap();
        });
        let Ok(Err(pid)) = receiver.recv() else {
            panic!("dotnet was not started");
        };
        match receiver.recv_timeout(std::time::Duration::from_secs(60)) {
            Ok(Ok(output)) => {
                let output = output.unwrap();
                assert!(output.success, "{}", failure_message(&output));
                assert!(
                    output.stdout.contains("Registered Sources"),
                    "{}",
                    output.stdout
                );
            }
            _ => {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                panic!("`dotnet nuget list source` did not finish in 60 seconds");
            }
        }
    }
}
