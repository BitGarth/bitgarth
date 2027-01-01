use std::borrow::Cow;
use std::io::{self, IsTerminal as _};

use reqwest::Method;
use serde_json::{Map, Value, json};

use super::files::{self, Policy};
use crate::args::ApiArgs;
use crate::context::{CliError, Context};
use crate::ui;

pub(super) fn run(context: &Context, args: ApiArgs) -> Result<(), CliError> {
    let method = Method::from_bytes(args.method.to_ascii_uppercase().as_bytes())
        .map_err(|_| CliError::Usage(format!("unsupported method {}", args.method)))?;
    let selector = args.query.as_deref().map(parse_query).transpose()?;
    let destination = args
        .output
        .as_deref()
        .map(|output| {
            files::destination(
                Some(output),
                || {
                    Ok(if selector.is_some() {
                        "response.txt"
                    } else {
                        "response.json"
                    }
                    .to_owned())
                },
                Policy::New,
            )
        })
        .transpose()?;
    let trimmed = args.path.trim().trim_start_matches('/');
    let trimmed = trimmed.strip_prefix("api/v1/").unwrap_or(trimmed);
    let (path, query) = trimmed.split_once('?').unwrap_or((trimmed, ""));
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let query: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let query: Vec<(&str, String)> = query
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect();
    let body = request_body(&args)?;

    let session = context.session()?;
    let response = session.call(method, &segments, &query, body.as_ref())?;
    if let Some(destination) = destination {
        destination
            .save(|out| write_response(out, &response, selector.as_deref(), false))
            .map_err(|error| {
                CliError::Failed(format!(
                    "The API request succeeded. Saving its response failed. {error}"
                ))
            })?;
        ui::success(&format!(
            "Saved {} · API response",
            destination.file.display()
        ));
        if context.json() {
            context.print_json(&json!({"file": destination.file.to_string_lossy()}))?;
        }
        return Ok(());
    }

    let mut out = io::stdout().lock();
    let terminal = out.is_terminal();
    Ok(write_response(
        &mut out,
        &response,
        selector.as_deref(),
        terminal,
    )?)
}

fn write_response(
    out: &mut impl io::Write,
    value: &Value,
    query: Option<&[Step<'_>]>,
    terminal: bool,
) -> io::Result<()> {
    let Some(steps) = query else {
        serde_json::to_writer_pretty(&mut *out, value)?;
        return writeln!(out);
    };
    for selected in select(value, steps) {
        match selected {
            Value::String(text) if terminal => writeln!(out, "{}", ui::terminal_text(text))?,
            Value::String(text) => writeln!(out, "{text}")?,
            other => writeln!(out, "{other}")?,
        }
    }
    Ok(())
}

fn request_body(args: &ApiArgs) -> Result<Option<Value>, CliError> {
    if let Some(input) = &args.input {
        let (source, text) = if input.as_os_str() == "-" {
            (Cow::Borrowed("stdin"), io::read_to_string(io::stdin()))
        } else {
            (input.to_string_lossy(), std::fs::read_to_string(input))
        };
        let text = text.map_err(|error| {
            let reason = if error.kind() == io::ErrorKind::InvalidData {
                "expected UTF-8 text".to_owned()
            } else {
                files::io_reason(&error)
            };
            CliError::Usage(format!(
                "Could not read the request body from {source}: {reason}"
            ))
        })?;
        return serde_json::from_str(&text).map(Some).map_err(|error| {
            CliError::Usage(format!(
                "Invalid JSON in the request body from {source} (line {} column {}).",
                error.line(),
                error.column()
            ))
        });
    }
    if args.fields.is_empty() && args.raw_fields.is_empty() {
        return Ok(None);
    }
    let mut body = Map::new();
    for field in &args.fields {
        let (key, value) = split_field(field)?;
        body.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    for field in &args.raw_fields {
        let (key, value) = split_field(field)?;
        let typed = serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()));
        body.insert(key.to_owned(), typed);
    }
    Ok(Some(Value::Object(body)))
}

fn split_field(field: &str) -> Result<(&str, &str), CliError> {
    field
        .split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .ok_or_else(|| {
            CliError::Usage("Fields must use key=value with a non-empty key.".to_owned())
        })
}

enum Step<'a> {
    Field(&'a str),
    Index(usize),
    Each,
}

/// A small jq-style selector: `.a.b`, `.list[2]`, `.list[].name`.
fn parse_query(filter: &str) -> Result<Vec<Step<'_>>, CliError> {
    let invalid = || {
        let filter = crate::ui::terminal_text(filter);
        CliError::Usage(format!(
            "unsupported --query \"{filter}\"; use paths like .wallets[0].label or .wallets[].id"
        ))
    };
    let path = filter.trim().strip_prefix('.').ok_or_else(invalid)?;
    let mut steps = Vec::new();
    if path.is_empty() {
        return Ok(steps);
    }
    for part in path.split('.') {
        let mut pieces = part.split('[');
        let name = pieces.next().ok_or_else(invalid)?;
        if part.is_empty() || name.contains(']') {
            return Err(invalid());
        }
        if !name.is_empty() {
            steps.push(Step::Field(name));
        }
        for index in pieces {
            let index = index.strip_suffix(']').ok_or_else(invalid)?;
            steps.push(if index.is_empty() {
                Step::Each
            } else {
                Step::Index(index.parse().map_err(|_| invalid())?)
            });
        }
    }
    Ok(steps)
}

fn select<'a>(value: &'a Value, steps: &[Step<'_>]) -> Vec<&'a Value> {
    let mut current = vec![value];
    for step in steps {
        current = match step {
            Step::Field(name) => current
                .into_iter()
                .filter_map(|value| value.get(*name))
                .collect(),
            Step::Index(index) => current
                .into_iter()
                .filter_map(|value| value.get(*index))
                .collect(),
            Step::Each => current
                .into_iter()
                .filter_map(Value::as_array)
                .flatten()
                .collect(),
        };
    }
    current
}

#[cfg(test)]
mod tests {
    use super::{parse_query, select};
    use crate::context::CliError;
    use serde_json::json;

    #[test]
    fn selects_fields_indexes_and_iterations() -> Result<(), CliError> {
        let value = json!({"wallets": [{"label": "A", "accounts": [1, 2]}, {"label": "B", "accounts": []}]});
        let selected = |filter| parse_query(filter).map(|steps| select(&value, &steps));
        assert_eq!(selected(".")?, vec![&value]);
        assert_eq!(selected(".wallets[1].label")?, vec![&json!("B")]);
        assert_eq!(
            selected(".wallets[].label")?,
            vec![&json!("A"), &json!("B")]
        );
        assert_eq!(
            selected(".wallets[0].accounts[]")?,
            vec![&json!(1), &json!(2)]
        );
        assert!(selected(".wallets[0].missing")?.is_empty());
        assert!(parse_query("wallets").is_err());
        assert!(parse_query(".wallets[x]").is_err());
        assert!(parse_query(".wallets[0").is_err());
        assert!(parse_query(".wallets]").is_err());
        assert!(parse_query(".wallets[[").is_err());
        Ok(())
    }
}
