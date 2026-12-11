use std::path::Path;

use anyhow::Result;
use task::{RevealStrategy, SaveStrategy, TaskTemplate};

use crate::rider_run_config::quote_if_needed;

/// Names of the `launchSettings.json` profiles, in file order, that `dotnet run --launch-profile`
/// can start: only `"commandName": "Project"` profiles (IIS Express, Docker and others are not
/// run by `dotnet run`).
pub fn parse_launch_settings(text: &str) -> Result<Vec<String>> {
    let settings = settings::parse_json_with_comments::<serde_json::Value>(text)?;
    let Some(profiles) = settings
        .get("profiles")
        .and_then(|profiles| profiles.as_object())
    else {
        return Ok(Vec::new());
    };
    Ok(profiles
        .iter()
        .filter(|(name, profile)| {
            let command_name = profile.get("commandName").and_then(|name| name.as_str());
            if command_name == Some("Project") {
                true
            } else {
                log::info!("skipping launch profile {name:?} with commandName {command_name:?}");
                false
            }
        })
        .map(|(name, _)| name.clone())
        .collect())
}

/// `dotnet run --project <project> --launch-profile <profile>` in the project directory,
/// labeled `<project name>: <profile>` as in Rider's selector.
pub fn launch_profile_task_template(
    project_name: &str,
    project_path: &Path,
    profile: &str,
) -> TaskTemplate {
    TaskTemplate {
        label: format!("{project_name}: {profile}"),
        command: "dotnet".to_string(),
        args: vec![
            "run".to_string(),
            "--project".to_string(),
            quote_if_needed(&project_path.to_string_lossy()),
            "--launch-profile".to_string(),
            quote_if_needed(profile),
        ],
        cwd: project_path
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned()),
        reveal: RevealStrategy::NoFocus,
        save: SaveStrategy::All,
        show_summary: true,
        show_command: true,
        ..TaskTemplate::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_project_profiles_in_file_order() {
        let profiles = parse_launch_settings(include_str!(
            "../test_data/run_configurations/launchSettings.json"
        ))
        .expect("fixture should parse");
        assert_eq!(profiles, ["https", "http", "Local profile"]);
    }

    #[test]
    fn test_settings_without_profiles() {
        assert_eq!(
            parse_launch_settings("{}").expect("valid json"),
            Vec::<String>::new()
        );
        assert!(parse_launch_settings("{ \"profiles\": ").is_err());
    }

    #[test]
    fn test_launch_profile_task_template() {
        let template =
            launch_profile_task_template("Api", Path::new("/repo/src/Api/Api.csproj"), "https");
        assert_eq!(template.label, "Api: https");
        assert_eq!(template.command, "dotnet");
        assert_eq!(
            template.args.join(" "),
            "run --project /repo/src/Api/Api.csproj --launch-profile https"
        );
        assert_eq!(template.cwd.as_deref(), Some("/repo/src/Api"));

        let template = launch_profile_task_template(
            "Api",
            Path::new("/my repo/Api/Api.csproj"),
            "Local profile",
        );
        assert_eq!(
            template.args.join(" "),
            r#"run --project "/my repo/Api/Api.csproj" --launch-profile "Local profile""#
        );
    }
}
