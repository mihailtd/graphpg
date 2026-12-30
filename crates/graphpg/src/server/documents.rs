//! Parsing and validating the text of operations, for every API that takes one (`/graphql`,
//! WebSocket, `/export`, `/mcp`).
//!
//! - [`ServerState::parse_document`] is the only way from a text to a document, so the
//!   allow-list of persisted queries covers all of them.
//! - A text with mistakes is answered with what is wrong and where. The answer is bounded: the
//!   compiler's report quotes whole lines, once per mistake, so that a text on one long line
//!   would grow quadratically (36 KB with 3,000 unknown fields: 217 MB).
use super::http::ServerState;
use super::persisted::Rejection;
use apollo_compiler::diagnostic::Color;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::validation::{DiagnosticList, Valid};
use apollo_compiler::{ExecutableDocument, Schema};
use axum::http::StatusCode;
use std::sync::Arc;

/// Mistakes reported in full; the others are counted.
const MAX_MISTAKES: usize = 20;
/// Longest line of a report, in characters. Longer ones are cut around the mistake.
const MAX_LINE: usize = 240;
/// Characters kept before the mistake in a line that is cut.
const LINE_BEFORE: usize = 80;
/// Names proposed for an unknown one.
const MAX_SUGGESTIONS: usize = 3;

/// The code of a text that does not parse or does not fit the schema.
pub(crate) const VALIDATION_FAILED: &str = "GRAPHQL_VALIDATION_FAILED";

/// Who wrote the text of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Sent by a client: the allow-list applies.
    Client,
    /// Written by graphpg (the tools of `@mcp` functions), or exempt by configuration.
    Trusted,
}

impl ServerState {
    /// The validated document of `text`, from the cache when it was seen before. `suggest`
    /// proposes names of the schema for unknown ones.
    pub(crate) fn parse_document(
        &self,
        text: &str,
        origin: Origin,
        suggest: bool,
    ) -> Result<Arc<Valid<ExecutableDocument>>, Rejection> {
        if origin == Origin::Client {
            if let Some(persisted) = &self.persisted {
                if !persisted.allows_text(text) {
                    return Err(Rejection::not_allowed());
                }
            }
        }
        let cached = self.cache.document(text);
        crate::telemetry::metrics().cache("document", cached.is_some());
        if let Some(doc) = cached {
            return Ok(doc);
        }
        let schema = self.current_schema();
        let doc = tracing::info_span!("graphql.parse")
            .in_scope(|| {
                ExecutableDocument::parse_and_validate(&schema, text, "request.graphql")
                    .map_err(|err| describe(&err.errors, suggest.then_some(&*schema)))
            })
            .map_err(|message| Rejection {
                status: StatusCode::BAD_REQUEST,
                code: VALIDATION_FAILED,
                message,
            })?;
        let doc = Arc::new(doc);
        self.cache.store_document(text, doc.clone());
        Ok(doc)
    }
}

/// The report of `mistakes`, with names of `schema` that may have been meant.
fn describe(mistakes: &DiagnosticList, schema: Option<&Valid<Schema>>) -> String {
    let mut text = String::new();
    for mistake in mistakes.iter().take(MAX_MISTAKES) {
        let mut report = mistake.to_report(Color::Never);
        if let Some(schema) = schema {
            let names = suggestions(
                schema,
                mistake.error.unstable_error_name(),
                &mistake.error.to_string(),
            );
            if !names.is_empty() {
                let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
                report.with_help(format!("Did you mean {}?", names.join(" or ")));
            }
        }
        let column = mistake.line_column_range().map_or(1, |r| r.start.column);
        let report = report.into_string();
        // A report quotes one place after another, each below a line with `─[ file:line:column ]`
        let mut place: Vec<&str> = Vec::new();
        for line in report.lines() {
            if line.contains("─[ ") {
                push_place(&mut text, &place, column);
                place.clear();
            }
            place.push(line);
        }
        push_place(&mut text, &place, column);
    }
    if mistakes.len() > MAX_MISTAKES {
        text.push_str(&format!(
            "... and {} more mistakes: correct these first\n",
            mistakes.len() - MAX_MISTAKES
        ));
    }
    text
}

/// Adds the `lines` about one place of a text, cut around `column` when one of them is long: all
/// at the same place, so that what points to the mistake still does.
fn push_place(text: &mut String, lines: &[&str], column: usize) {
    // More bytes than characters, never fewer
    let is_long = |line: &&str| line.len() > MAX_LINE && line.chars().nth(MAX_LINE).is_some();
    let cut = lines.iter().any(is_long);
    for line in lines {
        // `  12 │ ` stands before the quoted text
        let gutter = line.chars().take(16).position(|c| c == '│');
        let (kept, skipped) = match gutter {
            Some(at) if cut => (at + 2, (column - 1).saturating_sub(LINE_BEFORE)),
            _ => (0, 0),
        };
        text.extend(line.chars().take(kept));
        if cut {
            let mut rest = line.chars().skip(kept + skipped);
            text.extend(rest.by_ref().take(MAX_LINE));
            if rest.next().is_some() {
                text.push('…');
            }
        } else {
            text.push_str(line);
        }
        text.push('\n');
    }
}

/// Names of the schema close to the unknown one of a mistake, best first. The mistake is told
/// by its message, which names what is unknown and where in backticks.
fn suggestions(schema: &Schema, kind: Option<&str>, message: &str) -> Vec<String> {
    let mut quoted = message.split('`').skip(1).step_by(2);
    let (Some(first), second) = (quoted.next(), quoted.next()) else {
        return Vec::new();
    };
    match kind {
        // type `Note` does not have a field `ownr`
        Some("UndefinedField") => match (schema.types.get(first), second) {
            (Some(ExtendedType::Object(t)), Some(name)) => closest(name, t.fields.keys()),
            (Some(ExtendedType::Interface(t)), Some(name)) => closest(name, t.fields.keys()),
            _ => Vec::new(),
        },
        // the argument `wher` is not supported by `Query.notes`
        Some("UndefinedArgument") => {
            let field = second
                .and_then(|at| at.split_once('.'))
                .and_then(|(ty, field)| schema.type_field(ty, field).ok());
            field.map_or_else(Vec::new, |f| {
                closest(first, f.arguments.iter().map(|a| &a.name))
            })
        }
        // field `ownr` does not exist on `NoteFilter`
        Some("UndefinedInputValue") => match second.and_then(|ty| schema.types.get(ty)) {
            Some(ExtendedType::InputObject(t)) => closest(first, t.fields.keys()),
            _ => Vec::new(),
        },
        // value `ASCC` does not exist on `OrderDirection`
        Some("UndefinedEnumValue") => match second.and_then(|ty| schema.types.get(ty)) {
            Some(ExtendedType::Enum(t)) => closest(first, t.values.keys()),
            _ => Vec::new(),
        },
        // cannot find type `NoteFiltr` in this document
        Some("UndefinedDefinition") => closest(first, schema.types.keys()),
        Some("UndefinedTypeInInlineFragmentTypeCondition") => closest(first, schema.types.keys()),
        _ => Vec::new(),
    }
}

/// The names like `wanted`: a typo away, or one containing the other.
fn closest<N: AsRef<str>>(wanted: &str, names: impl Iterator<Item = N>) -> Vec<String> {
    // Not worth comparing, and slow
    if wanted.len() > 100 {
        return Vec::new();
    }
    let wanted = wanted.to_lowercase();
    let mut scored: Vec<(f64, String)> = names
        .filter(|name| !name.as_ref().starts_with("__"))
        .filter_map(|name| {
            let name = name.as_ref();
            let lower = name.to_lowercase();
            let mut score = strsim::normalized_damerau_levenshtein(&wanted, &lower);
            let shorter = wanted.len().min(lower.len());
            if shorter >= 3 && (lower.contains(&wanted) || wanted.contains(&lower)) {
                score = score.max(0.6);
            }
            (score >= 0.6).then(|| (score, name.to_string()))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(MAX_SUGGESTIONS);
    scored.into_iter().map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Valid<Schema> {
        Schema::parse_and_validate(
            "type Query { notes(filter: NoteFilter, first: Int): [Note!]! }
             type Note { id: ID! owner: String body: String state: State }
             enum State { OPEN CLOSED }
             input NoteFilter { owner: String state: State }",
            "schema.graphql",
        )
        .unwrap()
    }

    fn answer(query: &str, suggest: bool) -> String {
        let schema = schema();
        let err = ExecutableDocument::parse_and_validate(&schema, query, "request.graphql")
            .expect_err("the query is wrong");
        describe(&err.errors, suggest.then_some(&schema))
    }

    #[test]
    fn a_mistake_is_shown_where_it_is() {
        let query = "{ notes { id ownr boddy } }";
        let schema = schema();
        let err =
            ExecutableDocument::parse_and_validate(&schema, query, "request.graphql").unwrap_err();
        // Nothing is lost of a short query's report
        assert_eq!(describe(&err.errors, None), err.to_string());
        assert!(!answer(query, false).contains("Did you mean"));
        let answer = answer(query, true);
        assert!(answer.contains("Did you mean `owner`?"), "{answer}");
        assert!(answer.contains("Did you mean `body`?"), "{answer}");
    }

    #[test]
    fn names_are_suggested_for_everything_a_query_names() {
        for (query, expected) in [
            ("{ note { id } }", "`notes`"),
            ("{ notes(filtr: {}) { id } }", "`filter`"),
            ("{ notes(filter: {ownerr: \"a\"}) { id } }", "`owner`"),
            ("{ notes(filter: {state: CLOSD}) { id } }", "`CLOSED`"),
            (
                "query($f: NoteFiltr) { notes(filter: $f) { id } }",
                "`NoteFilter`",
            ),
            ("{ notes { ... on Notes { id } } }", "`Note`"),
        ] {
            let answer = answer(query, true);
            let wanted = format!("Did you mean {expected}");
            assert!(answer.contains(&wanted), "{query}: {answer}");
        }
        assert!(!answer("{ notes { zzzzzz } }", true).contains("Did you mean"));
    }

    #[test]
    fn many_mistakes_on_a_long_line_stay_short() {
        let query = format!("{{ notes {{ {} ownr }} }}", "nosuchfield ".repeat(20_000));
        let answer = answer(&query, true);
        assert!(answer.len() < 40_000, "{} bytes", answer.len());
        assert!(
            answer.contains(" more mistakes: correct these first"),
            "{answer}"
        );
    }

    #[test]
    fn a_long_line_is_cut_around_the_mistake() {
        let query = format!(
            "{{ notes {{ {} ownr {} }} }}",
            "id ".repeat(5000),
            "id ".repeat(5000)
        );
        let answer = answer(&query, true);
        assert!(answer.len() < 3000, "{} bytes", answer.len());
        let lines: Vec<&str> = answer.lines().collect();
        let quoted = lines.iter().position(|l| l.contains("ownr id")).unwrap();
        let at = |line: &str, what: &str| line.split(what).next().unwrap().chars().count();
        // The mark is still below the name
        let name = at(lines[quoted], "ownr");
        let mark = at(lines[quoted + 1], "┬");
        assert!((name..name + 4).contains(&mark), "{answer}");
        assert!(answer.contains("Did you mean `owner`?"), "{answer}");
        assert!(answer.contains("field `ownr` selected here"), "{answer}");
    }
}
