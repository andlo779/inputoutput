//! Tools the model can use (OpenAI function calling).
//!
//! Each tool is described like in the Model Context Protocol (MCP): a
//! name, a description for the model and its input as JSON Schema; that
//! turns into an OpenAI `tools` entry. The model asks for a tool with a
//! tool call, inputoutput runs it and sends the result back as a `tool`
//! message, and the model continues (see `chat::Session::send`).
//!
//! All tools here only read information, so they run without asking.

use jiff::ZonedDateTime;
use serde_json::{Value, json};

use crate::client::ToolCall;

/// A tool the model can use.
pub struct Tool {
    /// The name the model uses (`snake_case`, as in MCP and OpenAI).
    pub name: &'static str,
    /// What the user sees when it runs, e.g. "checked the date and time".
    pub label: &'static str,
    /// When and why the model should use it.
    pub description: &'static str,
    /// The input, as JSON Schema.
    input_schema: fn() -> Value,
    /// Runs the tool on its (already parsed) arguments.
    run: fn(&Value) -> Result<Value, String>,
}

/// All tools, offered to every model that supports tools.
pub const TOOLS: &[Tool] = &[Tool {
    name: "get_current_datetime",
    label: "checked the date and time",
    description: "Get the user's current local date, weekday, time and time zone. \
                  Use it for anything that depends on today's date or the current \
                  time, like days until a date, someone's age, or what day it is.",
    input_schema: no_input,
    run: |_| Ok(datetime(&ZonedDateTime::now())),
}];

fn no_input() -> Value {
    json!({"type": "object", "properties": {}})
}

/// The tools as OpenAI `tools` entries.
pub fn definitions() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": (t.input_schema)(),
                }
            })
        })
        .collect()
}

/// What running a tool call gave: the label to show and the result for
/// the model (JSON text; failures are reported to the model too, so it
/// can explain or try differently).
pub struct Outcome {
    pub label: String,
    pub result: String,
}

pub fn run(call: &ToolCall) -> Outcome {
    let name = call.function.name.as_str();
    let Some(tool) = TOOLS.iter().find(|t| t.name == name) else {
        return Outcome {
            label: format!("tried an unknown tool \"{name}\""),
            result: json!({"error": format!("there is no tool named \"{name}\"")}).to_string(),
        };
    };
    let result = match serde_json::from_str::<Value>(&call.function.arguments) {
        Ok(args) => (tool.run)(&args),
        Err(e) => Err(format!("the arguments are not valid JSON: {e}")),
    };
    Outcome {
        label: tool.label.to_string(),
        result: match result {
            Ok(value) => value.to_string(),
            Err(e) => json!({"error": e}).to_string(),
        },
    }
}

/// The date-time tool's answer for `now`.
fn datetime(now: &ZonedDateTime) -> Value {
    let zone = now.time_zone();
    json!({
        "date": now.strftime("%Y-%m-%d").to_string(),
        "weekday": now.strftime("%A").to_string(),
        "time": now.strftime("%H:%M").to_string(),
        "time_zone": zone.iana_name().unwrap_or("local"),
        "utc_offset": now.strftime("%:z").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::FunctionCall;

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }

    #[test]
    fn datetime_in_the_users_zone() {
        let now: ZonedDateTime = "2026-12-16T14:30:05[Europe/Stockholm]".parse().unwrap();
        assert_eq!(
            datetime(&now),
            json!({
                "date": "2026-12-16",
                "weekday": "Wednesday",
                "time": "14:30",
                "time_zone": "Europe/Stockholm",
                "utc_offset": "+01:00",
            })
        );
    }

    #[test]
    fn definitions_follow_openai_function_calling() {
        let defs = definitions();
        assert_eq!(defs.len(), TOOLS.len());
        assert_eq!(defs[0]["type"], "function");
        assert_eq!(defs[0]["function"]["name"], "get_current_datetime");
        assert_eq!(defs[0]["function"]["parameters"]["type"], "object");
        assert!(defs[0]["function"]["description"].as_str().unwrap().len() > 20);
    }

    #[test]
    fn running_tools() {
        let done = run(&call("get_current_datetime", "{}"));
        assert_eq!(done.label, "checked the date and time");
        let result: Value = serde_json::from_str(&done.result).unwrap();
        assert!(result["date"].as_str().unwrap().len() == 10, "{result}");

        // Mistakes go back to the model as errors.
        let unknown = run(&call("launch_rockets", "{}"));
        assert!(
            unknown.result.contains("no tool named"),
            "{}",
            unknown.result
        );
        let bad = run(&call("get_current_datetime", "{oops"));
        assert!(bad.result.contains("not valid JSON"), "{}", bad.result);
    }
}
