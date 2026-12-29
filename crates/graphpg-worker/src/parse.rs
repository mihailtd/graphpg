//! Texts of common formats as JSON, for the `parse` step of workflows.

use crate::config::{FixedWidthColumn, ParseFormat};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{Map, Value};

const MAX_XML_DEPTH: usize = 100;

pub fn parse(format: &ParseFormat, text: &str) -> Result<Value, String> {
    match format {
        ParseFormat::Json {} => serde_json::from_str(text).map_err(|e| e.to_string()),
        ParseFormat::Csv { delimiter, header } => csv(text, *delimiter, *header),
        ParseFormat::Delimited {
            row_separator,
            separators,
            key_by_first,
        } => Ok(delimited(
            text,
            row_separator.as_deref(),
            separators,
            *key_by_first,
        )),
        ParseFormat::FixedWidth { columns } => Ok(fixed_width(text, columns)),
        ParseFormat::Xml { lists } => xml(text, lists),
    }
}

fn csv(text: &str, delimiter: char, header: bool) -> Result<Value, String> {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(u8::try_from(delimiter).map_err(|_| "the delimiter must be ASCII")?)
        .has_headers(header)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let names = if header {
        reader.headers().map_err(|e| e.to_string())?.clone()
    } else {
        csv::StringRecord::new()
    };
    reader
        .records()
        .map(|record| {
            let record = record.map_err(|e| e.to_string())?;
            Ok(if header {
                let named = names
                    .iter()
                    .zip(&record)
                    .map(|(name, value)| (name.to_string(), Value::from(value)));
                Value::Object(named.collect())
            } else {
                Value::Array(record.iter().map(Value::from).collect())
            })
        })
        .collect()
}

/// `text` split at each of `separators`, one inside the other.
fn split(text: &str, separators: &[String]) -> Value {
    match separators {
        [] => Value::from(text),
        [first, rest @ ..] => text
            .split(first.as_str())
            .map(|part| split(part, rest))
            .collect(),
    }
}

fn delimited(
    text: &str,
    row_separator: Option<&str>,
    separators: &[String],
    key_by_first: bool,
) -> Value {
    let lines;
    let text = match row_separator {
        Some(_) => text,
        None => {
            lines = text.replace("\r\n", "\n").replace('\r', "\n");
            &lines
        }
    };
    let rows = text
        .split(row_separator.unwrap_or("\n"))
        .map(|row| row.trim_matches(['\r', '\n']))
        .filter(|row| !row.is_empty());
    if !key_by_first {
        return rows.map(|row| split(row, separators)).collect();
    }
    let mut keyed = Map::new();
    for row in rows {
        let key = separators
            .first()
            .and_then(|separator| row.split(separator.as_str()).next())
            .unwrap_or(row);
        let list = keyed
            .entry(key.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = list {
            list.push(split(row, separators));
        }
    }
    keyed.into()
}

fn fixed_width(text: &str, columns: &[FixedWidthColumn]) -> Value {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            columns
                .iter()
                .map(|column| {
                    let value: String = line
                        .chars()
                        .skip(column.start.saturating_sub(1))
                        .take(column.length)
                        .collect();
                    (column.name.clone(), Value::from(value.trim()))
                })
                .collect::<Map<_, _>>()
        })
        .map(Value::from)
        .collect()
}

#[derive(Default)]
struct Element {
    name: String,
    children: Map<String, Value>,
    text: String,
}

impl Element {
    fn new(start: &BytesStart<'_>) -> Result<Self, String> {
        let mut element = Self {
            name: name(start.name().as_ref())?,
            ..Self::default()
        };
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|e| e.to_string())?;
            element.children.insert(
                format!("@{}", name(attribute.key.as_ref())?),
                Value::from(value.as_ref()),
            );
        }
        Ok(element)
    }

    fn into_value(mut self) -> Value {
        let text = self.text.trim();
        if self.children.is_empty() {
            return Value::from(text);
        }
        if !text.is_empty() {
            self.children.insert("#text".into(), Value::from(text));
        }
        self.children.into()
    }

    /// Adds a child: a second one of the same name makes a list.
    fn add(&mut self, child: Self, lists: &[String]) {
        let name = child.name.clone();
        let value = child.into_value();
        match self.children.get_mut(&name) {
            Some(Value::Array(list)) => list.push(value),
            Some(first) => *first = Value::Array(vec![first.take(), value]),
            None => {
                let value = if lists.contains(&name) {
                    Value::Array(vec![value])
                } else {
                    value
                };
                self.children.insert(name, value);
            }
        }
    }
}

fn name(bytes: impl AsRef<[u8]>) -> Result<String, String> {
    String::from_utf8(bytes.as_ref().to_vec()).map_err(|e| e.to_string())
}

fn xml(text: &str, lists: &[String]) -> Result<Value, String> {
    let mut reader = Reader::from_str(text.trim_start_matches('\u{feff}'));
    // The first is the document itself
    let mut open = vec![Element::default()];
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("{e} (at byte {})", reader.error_position()))?;
        let current = open.last_mut().ok_or("unexpected end tag")?;
        match event {
            Event::Start(start) => {
                if open.len() > MAX_XML_DEPTH {
                    return Err(format!("more than {MAX_XML_DEPTH} elements in each other"));
                }
                open.push(Element::new(&start)?);
            }
            Event::Empty(start) => current.add(Element::new(&start)?, lists),
            Event::End(_) => {
                let element = open.pop().ok_or("unexpected end tag")?;
                open.last_mut()
                    .ok_or("unexpected end tag")?
                    .add(element, lists);
            }
            Event::Text(text) => current
                .text
                .push_str(&text.xml_content(XmlVersion::Implicit1_0)),
            Event::CData(text) => current
                .text
                .push_str(&text.xml_content(XmlVersion::Implicit1_0)),
            // Only the entities XML itself defines: a document cannot bring its own
            Event::GeneralRef(entity) => {
                let resolved = match entity.resolve_char_ref().map_err(|e| e.to_string())? {
                    Some(char) => char,
                    None => match &*entity.xml_content(XmlVersion::Implicit1_0) {
                        "lt" => '<',
                        "gt" => '>',
                        "amp" => '&',
                        "apos" => '\'',
                        "quot" => '"',
                        _ => return Err("unknown entity".into()),
                    },
                };
                current.text.push(resolved);
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
        }
    }
    let document = open.pop().ok_or("unexpected end tag")?;
    if !open.is_empty() {
        return Err(format!("`{}` is not closed", document.name));
    }
    if document.children.is_empty() {
        return Err("there is no element".into());
    }
    Ok(document.children.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn separators(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn csv_with_and_without_header() {
        let text = "\u{feff}id;name\r\n1;\"Ann; \"\"A\"\"\"\r\n2;Bob\r\n";
        assert_eq!(
            csv(text, ';', true),
            Ok(json!([{"id": "1", "name": "Ann; \"A\""}, {"id": "2", "name": "Bob"}]))
        );
        assert_eq!(
            csv("1,2\n3,4", ',', false),
            Ok(json!([["1", "2"], ["3", "4"]]))
        );
        assert!(csv("a,b\n1,2,3", ',', true).is_err());
    }

    #[test]
    fn delimited_rows() {
        // Any line ending, as many levels as there are separators
        assert_eq!(
            delimited("H|1\rI|x^y|z\r\nI||\n", None, &separators(&["|"]), true),
            json!({"H": [["H", "1"]], "I": [["I", "x^y", "z"], ["I", "", ""]]})
        );
        assert_eq!(
            delimited("A*1:2~\nB*3~", Some("~"), &separators(&["*", ":"]), false),
            json!([[["A"], ["1", "2"]], [["B"], ["3"]]])
        );
    }

    #[test]
    fn fixed_width_lines() {
        let column = |name: &str, start, length| FixedWidthColumn {
            name: name.into(),
            start,
            length,
        };
        assert_eq!(
            fixed_width(
                "001Zoë  9\n002Bo\n\n",
                &[column("id", 1, 3), column("name", 4, 5), column("n", 9, 1)]
            ),
            json!([{"id": "001", "name": "Zoë", "n": "9"}, {"id": "002", "name": "Bo", "n": ""}])
        );
    }

    #[test]
    fn xml_elements() {
        let text = r#"<?xml version="1.0"?><!-- c --><order id="7"><item>a &amp; b</item><item>&#65;<![CDATA[<x>]]></item><note/><who lang="en"> Ann </who></order>"#;
        assert_eq!(
            xml(text, &["note".into()]),
            Ok(json!({"order": {
                "@id": "7", "item": ["a & b", "A<x>"], "note": [""],
                "who": {"@lang": "en", "#text": "Ann"}
            }}))
        );
    }

    #[test]
    fn bad_xml_is_an_error() {
        let bomb = r#"<!DOCTYPE a [<!ENTITY x "xx">]><a>&x;</a>"#;
        for text in [
            "",
            "text",
            "<a>",
            "<a></b>",
            "</a>",
            "<a b=1/>",
            bomb,
            &"<a>".repeat(200_000),
        ] {
            assert!(xml(text, &[]).is_err(), "{}", &text[..text.len().min(40)]);
        }
    }
}
