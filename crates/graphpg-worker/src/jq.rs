//! jq expressions of workflows, run in this process by `jaq`.
//!
//! They come from the configuration, but work on data from anywhere. So there is no access to the
//! environment (secrets), to standard error or to `halt`, and JSON inside a text may only be nested
//! as deep as `serde_json` allows: `jaq` reads it recursively and would overflow the stack.

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{data, native, Bind, Compiler, Ctx, Error as JqError, Vars};
use jaq_json::{read, Val};
use serde_json::Value;

type Data = data::JustLut<Val>;

const MAX_DEPTH: usize = 128;
const EXCLUDED: [&str; 7] = [
    "env",
    "halt",
    "halt_error",
    "stderr",
    "stderr_empty",
    "debug",
    "debug_empty",
];

pub struct Program(jaq_core::Filter<Data>);

impl Program {
    pub fn compile(code: &str) -> Result<Self, String> {
        if code.trim().is_empty() {
            return Err("it is empty".to_string());
        }
        let defs = jaq_core::defs()
            .chain(jaq_std::defs())
            .chain(jaq_json::defs())
            .filter(|def| !EXCLUDED.contains(&def.name));
        let fromjson: native::Filter<jaq_core::RunPtr<Data>> =
            ("fromjson", Box::new([]) as Box<[Bind]>, |cv| {
                let text = match cv.1.try_as_utf8_bytes_owned() {
                    Ok(text) => text,
                    Err(err) => return Box::new(std::iter::once(Err(err.into()))),
                };
                if depth(&text) > MAX_DEPTH {
                    let err = JqError::str("cannot parse JSON: it is nested too deep");
                    return Box::new(std::iter::once(Err(err.into())));
                }
                let mut values = Vec::new();
                for value in read::parse_many(&text) {
                    match value {
                        Ok(value) => values.push(Ok(value)),
                        // The reader would repeat the error forever
                        Err(err) => {
                            let err = JqError::str(format!("cannot parse JSON: {err}"));
                            values.push(Err(err.into()));
                            break;
                        }
                    }
                }
                Box::new(values.into_iter())
            });
        let funs = jaq_core::funs()
            .chain(jaq_std::funs())
            .chain(jaq_json::funs())
            .filter(|(name, ..)| !EXCLUDED.contains(name) && *name != "fromjson")
            .chain([native::run::<Data>(fromjson)]);
        let arena = Arena::default();
        let modules = Loader::new(defs)
            .load(&arena, File { code, path: () })
            .map_err(|_| "it is not a valid jq expression".to_string())?;
        Compiler::default()
            .with_funs(funs)
            .compile(modules)
            .map(Self)
            .map_err(|errors| {
                let unknown: Vec<String> = errors
                    .iter()
                    .flat_map(|(_, errors)| errors)
                    .map(|(name, kind)| format!("unknown {} `{name}`", kind.as_str()))
                    .collect();
                unknown.join(", ")
            })
    }

    /// The one value the expression makes of `input`.
    pub fn run(&self, input: &Value) -> Result<Value, String> {
        let input =
            read::parse_single(input.to_string().as_bytes()).map_err(|err| err.to_string())?;
        let ctx = Ctx::<Data>::new(&self.0.lut, Vars::new([]));
        let mut outputs = self.0.id.run((ctx, input));
        let first = outputs
            .next()
            .ok_or("the expression has no result; use `null` or `[...]` for none")?;
        let value = first.map_err(|exn| {
            exn.get_err()
                .map_or_else(|_| "the expression was aborted".into(), |e| e.to_string())
        })?;
        if outputs.next().is_some() {
            return Err("the expression has several results; put it in `[...]` for a list".into());
        }
        serde_json::from_str(&value.to_string())
            .map_err(|err| format!("the result is not valid JSON: {err}"))
    }
}

/// How deep the brackets of `json` are nested, at most.
fn depth(json: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for byte in json {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'[' | b'{' if !in_string => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' if !in_string => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(code: &str, input: Value) -> Result<Value, String> {
        Program::compile(code)?.run(&input)
    }

    #[test]
    fn maps_json() {
        let input = json!({"payload": {"id": 7, "names": ["a", "b"], "born": "19800131", "big": 9007199254740993u64}});
        assert_eq!(
            eval(
                r#".payload | {id: "x-\(.id)", names: [.names[] | {name: ascii_upcase}], big,
                   born: (.born | "\(.[0:4])-\(.[4:6])-\(.[6:8])")}"#,
                input
            ),
            Ok(
                json!({"id": "x-7", "names": [{"name": "A"}, {"name": "B"}], "big": 9007199254740993u64, "born": "1980-01-31"})
            )
        );
        assert_eq!(eval("\"[1]\" | fromjson | .[0]", json!(null)), Ok(json!(1)));
        assert_eq!(eval("\"1.5\" | tonumber", json!(null)), Ok(json!(1.5)));
        for bad in ["many", "", "1 x", "[1", "{\"a\""] {
            assert!(eval("tonumber", json!(bad)).is_err(), "{bad}");
            assert!(
                eval("[fromjson] | length > 0", json!(bad)) != Ok(json!(true)),
                "{bad}"
            );
        }
    }

    #[test]
    fn needs_exactly_one_result() {
        assert!(eval(".[]", json!([1, 2])).unwrap_err().contains("several"));
        assert!(eval("empty", json!(1)).unwrap_err().contains("no result"));
        assert!(eval(".a", json!([1])).is_err());
    }

    #[test]
    fn cannot_reach_the_process() {
        for code in ["env", "$ENV", "halt", "halt(1)", "debug", "stderr", "input"] {
            assert!(eval(code, json!(null)).is_err(), "{code}");
        }
        assert!(Program::compile("env").is_err());
        assert!(Program::compile("nope(1)").err().unwrap().contains("nope"));
        assert!(Program::compile(". |").is_err());
    }

    #[test]
    fn deep_json_is_an_error_not_a_crash() {
        let deep = "[".repeat(1_000_000);
        assert!(eval("fromjson", json!(deep)).is_err());
        assert!(eval("tonumber", json!(deep)).is_err());
        assert_eq!(depth(br#"{"a": "[[[\"[", "b": [1]}"#), 2);
    }
}
