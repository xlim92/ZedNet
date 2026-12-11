use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOutcome {
    Passed,
    Failed,
    Skipped,
}

/// One `UnitTestResult` of a TRX file joined with its `TestDefinitions/UnitTest/TestMethod`.
#[derive(Debug, Clone, PartialEq)]
pub struct TestResult {
    /// Full name of the class, nested classes joined with `+`.
    pub class_name: String,
    pub method_name: String,
    /// The display name, which carries the arguments of parameterized tests.
    pub test_name: String,
    pub outcome: TestOutcome,
    pub duration: Option<Duration>,
    pub message: Option<String>,
    pub stack_trace: Option<String>,
    pub std_out: Option<String>,
}

impl TestResult {
    pub fn method_full_name(&self) -> String {
        format!("{}.{}", self.class_name, self.method_name)
    }

    /// The name of one case of a parameterized test, `None` for the result of the whole method.
    pub fn case_name(&self) -> Option<&str> {
        let name = self
            .test_name
            .strip_prefix(&self.class_name)
            .and_then(|name| name.strip_prefix('.'))
            .unwrap_or(&self.test_name);
        (name != self.method_name).then_some(name)
    }
}

/// What a TRX file reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrxReport {
    pub results: Vec<TestResult>,
    /// Texts of run messages with the `Error` outcome, e.g. a test adapter that could not run.
    pub errors: Vec<String>,
}

#[derive(Clone, Copy)]
enum Field {
    Message,
    StackTrace,
    StdOut,
    RunError,
}

#[derive(Default)]
struct PendingResult {
    test_id: String,
    test_name: String,
    outcome: String,
    duration: Option<Duration>,
    message: String,
    stack_trace: String,
    std_out: String,
}

/// Parses a TRX file written by `dotnet test --logger trx`.
pub fn parse_trx(text: &str) -> Result<TrxReport> {
    let mut reader = Reader::from_str(text.trim_start_matches('\u{feff}'));
    // MSTest nests the rows of a data-driven test inside the result of the whole method.
    let mut open_results: Vec<PendingResult> = Vec::new();
    let mut results = Vec::new();
    let mut definitions: HashMap<String, (String, String)> = HashMap::new();
    let mut definition_id = None;
    let mut field = None;
    let mut in_error_run_info = false;
    let mut run_error = String::new();
    let mut errors = Vec::new();
    loop {
        let (element, has_children) = match reader.read_event()? {
            Event::Start(element) => (element, true),
            Event::Empty(element) => (element, false),
            Event::Text(text) => {
                append(
                    &mut open_results,
                    &mut run_error,
                    field,
                    &text.xml_content(XmlVersion::Implicit1_0)?,
                );
                continue;
            }
            Event::CData(text) => {
                append(&mut open_results, &mut run_error, field, &text.decode()?);
                continue;
            }
            Event::GeneralRef(reference) => {
                let text = match reference.resolve_char_ref()? {
                    Some(character) => character.to_string(),
                    None => {
                        let name = reference.decode()?;
                        quick_xml::escape::resolve_predefined_entity(&name)
                            .unwrap_or_default()
                            .to_string()
                    }
                };
                append(&mut open_results, &mut run_error, field, &text);
                continue;
            }
            Event::End(element) => {
                match element.local_name().as_ref() {
                    b"UnitTestResult" => results.extend(open_results.pop()),
                    b"Message" | b"StackTrace" | b"StdOut" => field = None,
                    b"Text" if matches!(field, Some(Field::RunError)) => {
                        errors.extend(non_empty(std::mem::take(&mut run_error)));
                        field = None;
                    }
                    b"RunInfo" => in_error_run_info = false,
                    _ => {}
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match element.local_name().as_ref() {
            b"UnitTestResult" => {
                let mut result = PendingResult::default();
                for attribute in element.attributes() {
                    let attribute = attribute?;
                    let value = attribute
                        .normalized_value(XmlVersion::Implicit1_0)?
                        .into_owned();
                    match attribute.key.local_name().as_ref() {
                        b"testId" => result.test_id = value,
                        b"testName" => result.test_name = value,
                        b"outcome" => result.outcome = value,
                        b"duration" => result.duration = parse_duration(&value),
                        _ => {}
                    }
                }
                if has_children {
                    open_results.push(result);
                } else {
                    results.push(result);
                }
            }
            b"Message" if !open_results.is_empty() => field = Some(Field::Message),
            b"StackTrace" if !open_results.is_empty() => field = Some(Field::StackTrace),
            b"StdOut" if !open_results.is_empty() => field = Some(Field::StdOut),
            b"RunInfo" => {
                in_error_run_info =
                    attribute_value(&element, b"outcome")?.as_deref() == Some("Error");
            }
            b"Text" if in_error_run_info => field = Some(Field::RunError),
            b"UnitTest" => {
                definition_id = attribute_value(&element, b"id")?;
            }
            b"TestMethod" => {
                if let (Some(id), Some(class_name), Some(name)) = (
                    definition_id.clone(),
                    attribute_value(&element, b"className")?,
                    attribute_value(&element, b"name")?,
                ) {
                    // NUnit puts the arguments of a test case into the method name.
                    let method_name = name.split('(').next().unwrap_or_default().trim();
                    definitions.insert(id, (class_name, method_name.to_string()));
                }
            }
            _ => {}
        }
    }
    let results = results
        .into_iter()
        .filter_map(|result| {
            let (class_name, method_name) = definitions.get(&result.test_id)?.clone();
            Some(TestResult {
                class_name,
                method_name,
                test_name: result.test_name,
                outcome: match result.outcome.as_str() {
                    "Passed" | "PassedButRunAborted" => TestOutcome::Passed,
                    "Failed" | "Error" | "Timeout" | "Aborted" => TestOutcome::Failed,
                    _ => TestOutcome::Skipped,
                },
                duration: result.duration,
                message: non_empty(result.message),
                stack_trace: non_empty(result.stack_trace),
                std_out: non_empty(result.std_out),
            })
        })
        .collect();
    Ok(TrxReport { results, errors })
}

fn append(
    open_results: &mut [PendingResult],
    run_error: &mut String,
    field: Option<Field>,
    text: &str,
) {
    let buffer = match (field, open_results.last_mut()) {
        (Some(Field::RunError), _) => run_error,
        (Some(Field::Message), Some(result)) => &mut result.message,
        (Some(Field::StackTrace), Some(result)) => &mut result.stack_trace,
        (Some(Field::StdOut), Some(result)) => &mut result.std_out,
        _ => return,
    };
    buffer.push_str(text);
}

fn attribute_value(element: &quick_xml::events::BytesStart, name: &[u8]) -> Result<Option<String>> {
    for attribute in element.attributes() {
        let attribute = attribute?;
        if attribute.key.local_name().as_ref() == name {
            return Ok(Some(
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .into_owned(),
            ));
        }
    }
    Ok(None)
}

fn non_empty(text: String) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim_end();
    (!text.trim().is_empty()).then(|| text.to_string())
}

/// Parses a TRX duration such as `00:00:00.0201234` or `1.02:03:04.5`.
fn parse_duration(text: &str) -> Option<Duration> {
    let (days, time) = match text.split_once('.') {
        Some((days, time)) if time.contains(':') => (days.parse::<u64>().ok()?, time),
        _ => (0, text),
    };
    let mut parts = time.split(':');
    let hours = parts.next()?.parse::<u64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    Some(
        Duration::from_secs((days * 24 + hours) * 3600 + minutes * 60)
            + Duration::try_from_secs_f64(seconds).ok()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_run_errors() {
        let report = parse_trx(include_str!("../test_data/tests/run_error.trx")).unwrap();
        assert_eq!(report.results, []);
        assert_eq!(
            report.errors,
            [
                "An exception occurred while invoking executor 'executor://nunit3testexecutor/': Incorrect format for TestCaseFilter Error: Missing ')'\nStack trace:\n   at Microsoft.VisualStudio.TestPlatform.CrossPlatEngine.Discovery.DiscoveryContext.GetTestCaseFilter(IEnumerable`1 supportedProperties, Func`2 propertyProvider) in /_/src/Microsoft.TestPlatform.CrossPlatEngine/Discovery/DiscoveryContext.cs:line 44"
            ]
        );
    }

    #[test]
    fn test_parse_trx() {
        let report = parse_trx(include_str!("../test_data/tests/results.trx")).unwrap();
        assert_eq!(report.errors, Vec::<String>::new());
        let results = report.results;
        let summary = results
            .iter()
            .map(|result| {
                format!(
                    "{} | {:?} | {:?} | {:?}",
                    result.method_full_name(),
                    result.case_name(),
                    result.outcome,
                    result.duration.map(|duration| duration.as_micros())
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                "Calculator.Tests.CalculatorTests.Adds | None | Passed | Some(20123)",
                "Calculator.Tests.CalculatorTests.Divides | Some(\"Divides(a: 1, b: 0)\") | Failed | Some(5000)",
                "Calculator.Tests.CalculatorTests.Divides | Some(\"Divides(a: 4, b: 2)\") | Passed | Some(1000)",
                "Calculator.Tests.CalculatorTests+Nested.Skipped | None | Skipped | Some(0)",
                "Calculator.MSTest.MultiplyTests.Multiplies | Some(\"Multiplies (2,3)\") | Passed | Some(750000)",
                "Calculator.MSTest.MultiplyTests.Multiplies | Some(\"Multiplies (0,1)\") | Failed | Some(750000)",
                "Calculator.MSTest.MultiplyTests.Multiplies | None | Failed | Some(1500000)",
            ]
        );

        let failed = &results[1];
        assert_eq!(
            failed.message.as_deref(),
            Some("System.DivideByZeroException : Attempted to divide by zero & failed <here>.")
        );
        assert_eq!(
            failed.stack_trace.as_deref(),
            Some(
                "   at Calculator.Calculator.Divide(Int32 a, Int32 b) in /repo/src/Calculator/Calculator.cs:line 12\n   at Calculator.Tests.CalculatorTests.Divides(Int32 a, Int32 b) in /repo/tests/Calculator.Tests/CalculatorTests.cs:line 27"
            )
        );
        assert_eq!(failed.std_out.as_deref(), Some("dividing 1 by 0"));
        assert_eq!(results[3].message.as_deref(), Some("not ready"));
        assert_eq!(
            results[5].message.as_deref(),
            Some("Assert.AreEqual failed. Expected:<1>. Actual:<0>.")
        );
        assert_eq!(results[6].message, None);
    }

    #[test]
    fn test_nunit_case_name() {
        let result = TestResult {
            class_name: "Calculator.NUnit.Tests".into(),
            method_name: "Adds".into(),
            test_name: "Adds(1,2)".into(),
            outcome: TestOutcome::Passed,
            duration: None,
            message: None,
            stack_trace: None,
            std_out: None,
        };
        assert_eq!(result.case_name(), Some("Adds(1,2)"));
    }

    #[test]
    fn test_parse_duration() {
        assert_eq!(parse_duration("00:00:00"), Some(Duration::ZERO));
        assert_eq!(
            parse_duration("1.02:03:04.5"),
            Some(Duration::from_millis(((26 * 60 + 3) * 60 + 4) * 1000 + 500))
        );
        assert_eq!(parse_duration("garbage"), None);
    }
}
