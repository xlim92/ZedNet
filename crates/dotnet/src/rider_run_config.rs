use std::path::Path;

use anyhow::{Context as _, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use task::{RevealStrategy, SaveStrategy, TaskTemplate};

/// A Rider "Shell Script" run configuration (`ShConfigurationType`) from `.run/*.run.xml`,
/// with the `$PROJECT_DIR$` and `$USER_HOME$` path macros expanded.
#[derive(Clone, Debug, PartialEq)]
pub struct ShellRunConfiguration {
    pub name: String,
    pub script_path: String,
    pub script_options: String,
    pub working_directory: String,
    pub interpreter_path: String,
    pub interpreter_options: String,
    pub execute_script_file: bool,
    pub script_text: String,
    pub envs: Vec<(String, String)>,
}

/// Returns `Ok(None)` for configuration types other than `ShConfigurationType`.
pub fn parse_run_configuration(
    text: &str,
    project_dir: &Path,
    user_home: &Path,
) -> Result<Option<ShellRunConfiguration>> {
    let project_dir = project_dir.to_string_lossy();
    let user_home = user_home.to_string_lossy();
    let expand = |value: String| {
        value
            .replace("$PROJECT_DIR$", &project_dir)
            .replace("$USER_HOME$", &user_home)
    };
    let mut configuration: Option<ShellRunConfiguration> = None;
    let mut reader = Reader::from_str(text);
    loop {
        let element = match reader.read_event()? {
            Event::Start(element) | Event::Empty(element) => element,
            Event::Eof => break,
            _ => continue,
        };
        match element.local_name().as_ref() {
            b"configuration" => {
                let name = attribute(&element, "name")?.context("run configuration has no name")?;
                let kind = attribute(&element, "type")?.unwrap_or_default();
                if kind != "ShConfigurationType" {
                    log::info!("skipping run configuration {name:?} of unsupported type {kind:?}");
                    return Ok(None);
                }
                configuration = Some(ShellRunConfiguration {
                    name,
                    script_path: String::new(),
                    script_options: String::new(),
                    // Rider requires a working directory; fall back to the project root.
                    working_directory: project_dir.to_string(),
                    interpreter_path: String::new(),
                    interpreter_options: String::new(),
                    execute_script_file: true,
                    script_text: String::new(),
                    envs: Vec::new(),
                });
            }
            b"option" => {
                let Some(configuration) = configuration.as_mut() else {
                    continue;
                };
                let (Some(name), Some(value)) =
                    (attribute(&element, "name")?, attribute(&element, "value")?)
                else {
                    continue;
                };
                let value = expand(value);
                match name.as_str() {
                    "SCRIPT_PATH" => configuration.script_path = value,
                    "SCRIPT_OPTIONS" => configuration.script_options = value,
                    "SCRIPT_WORKING_DIRECTORY" if !value.is_empty() => {
                        configuration.working_directory = value
                    }
                    "INTERPRETER_PATH" => configuration.interpreter_path = value,
                    "INTERPRETER_OPTIONS" => configuration.interpreter_options = value,
                    "EXECUTE_SCRIPT_FILE" => configuration.execute_script_file = value != "false",
                    "SCRIPT_TEXT" => configuration.script_text = value,
                    _ => {}
                }
            }
            b"env" => {
                let Some(configuration) = configuration.as_mut() else {
                    continue;
                };
                if let (Some(name), Some(value)) =
                    (attribute(&element, "name")?, attribute(&element, "value")?)
                {
                    configuration.envs.push((name, expand(value)));
                }
            }
            _ => {}
        }
    }
    configuration
        .context("no <configuration> element")
        .map(Some)
}

impl ShellRunConfiguration {
    /// Builds the command the way Rider sends it to the terminal (`ShTerminalCommandBuilder`):
    /// `[interpreter [interpreter options]] script [script options]` with the options passed
    /// to the shell verbatim, or the script text itself. With an empty interpreter the script
    /// runs by its shebang.
    pub fn task_template(&self) -> TaskTemplate {
        let command = if self.execute_script_file {
            [
                quote_if_needed(&self.interpreter_path),
                self.interpreter_options.clone(),
                quote_if_needed(&self.script_path),
                self.script_options.clone(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
        } else {
            self.script_text.clone()
        };
        TaskTemplate {
            label: self.name.clone(),
            command,
            cwd: Some(self.working_directory.clone()),
            env: self.envs.iter().cloned().collect(),
            reveal: RevealStrategy::NoFocus,
            save: SaveStrategy::All,
            show_summary: true,
            show_command: true,
            ..TaskTemplate::default()
        }
    }
}

/// Rider's `quoteIfNeeded`: double-quotes a path only when it contains whitespace.
pub(crate) fn quote_if_needed(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("\"{}\"", path.replace('"', "\\\""))
    } else {
        path.to_string()
    }
}

fn attribute(element: &BytesStart, name: &str) -> Result<Option<String>> {
    for attribute in element.attributes() {
        let attribute = attribute?;
        if attribute.key.local_name().as_ref() == name.as_bytes() {
            return Ok(Some(
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .into_owned(),
            ));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT_DIR: &str = "/repo";
    const USER_HOME: &str = "/home/user";

    fn parse(text: &str) -> Option<ShellRunConfiguration> {
        parse_run_configuration(text, Path::new(PROJECT_DIR), Path::new(USER_HOME))
            .expect("fixture should parse")
    }

    fn command(text: &str) -> String {
        parse(text)
            .expect("fixture should be a shell configuration")
            .task_template()
            .command
    }

    #[test]
    fn test_rider_docker_configurations() {
        let start_full = parse(include_str!(
            "../test_data/run_configurations/Start docker env full.run.xml"
        ))
        .expect("shell configuration");
        assert_eq!(
            start_full,
            ShellRunConfiguration {
                name: "Start docker env".to_string(),
                script_path: "/repo/Docker/docker.sh".to_string(),
                script_options: "start full".to_string(),
                working_directory: "/repo/Docker".to_string(),
                interpreter_path: String::new(),
                interpreter_options: String::new(),
                execute_script_file: true,
                script_text: String::new(),
                envs: Vec::new(),
            }
        );
        let template = start_full.task_template();
        assert_eq!(template.label, "Start docker env");
        assert_eq!(template.command, "/repo/Docker/docker.sh start full");
        assert!(template.args.is_empty());
        assert_eq!(template.cwd.as_deref(), Some("/repo/Docker"));
        assert!(template.env.is_empty());

        assert_eq!(
            command(include_str!(
                "../test_data/run_configurations/Start docker env lite.run.xml"
            )),
            "/repo/Docker/docker.sh start lite"
        );
        let stop = parse(include_str!(
            "../test_data/run_configurations/Stop docker env.run.xml"
        ))
        .expect("shell configuration");
        assert_eq!(stop.name, "Stop docker env");
        assert_eq!(stop.task_template().command, "/repo/Docker/docker.sh stop");
    }

    #[test]
    fn test_interpreter_quoting_and_envs() {
        let configuration = parse(include_str!(
            "../test_data/run_configurations/With envs.run.xml"
        ))
        .expect("shell configuration");
        assert_eq!(
            configuration.envs,
            vec![
                ("SEED_ENV".to_string(), "Development".to_string()),
                ("DATA_DIR".to_string(), "/repo/data".to_string()),
            ]
        );
        let template = configuration.task_template();
        assert_eq!(
            template.command,
            r#"/bin/bash -x "/repo/Scripts/seed data.sh" --count 10 --tag "smoke test""#
        );
        assert_eq!(template.cwd.as_deref(), Some("/home/user/work"));
        assert_eq!(
            template.env.get("DATA_DIR").map(String::as_str),
            Some("/repo/data")
        );
        assert_eq!(template.env.len(), 2);
    }

    #[test]
    fn test_script_text_runs_without_interpreter() {
        let template = parse(include_str!(
            "../test_data/run_configurations/Script text.run.xml"
        ))
        .expect("shell configuration")
        .task_template();
        assert_eq!(template.label, "Migrate database");
        assert_eq!(
            template.command,
            "export TAG=\"local\"\ndotnet ef database update"
        );
        assert_eq!(template.cwd.as_deref(), Some("/repo/src/Api"));
        assert_eq!(
            template
                .env
                .get("ConnectionStrings__Main")
                .map(String::as_str),
            Some("Host=localhost;Port=5432")
        );
    }

    #[test]
    fn test_unsupported_type_is_skipped() {
        assert_eq!(
            parse(include_str!(
                "../test_data/run_configurations/Unknown type.run.xml"
            )),
            None
        );
    }

    #[test]
    fn test_empty_working_directory_falls_back_to_project_dir() {
        let configuration = parse(
            r#"<component name="ProjectRunConfigurationManager">
  <configuration name="Hello" type="ShConfigurationType">
    <option name="SCRIPT_PATH" value="$PROJECT_DIR$/hello.sh" />
    <option name="SCRIPT_WORKING_DIRECTORY" value="" />
  </configuration>
</component>"#,
        )
        .expect("shell configuration");
        assert_eq!(configuration.working_directory, PROJECT_DIR);
        assert_eq!(configuration.task_template().command, "/repo/hello.sh");
    }

    #[test]
    fn test_malformed_file_is_an_error() {
        assert!(
            parse_run_configuration(
                "<component><option name=\"SCRIPT_PATH\" value=\"x\" /></component>",
                Path::new(PROJECT_DIR),
                Path::new(USER_HOME),
            )
            .is_err()
        );
    }
}
