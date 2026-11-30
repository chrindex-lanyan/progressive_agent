use super::{ToolError, format_err, present};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(super) const MAX_WRITE: usize = 8 * 1024 * 1024;
pub(super) const MAX_SPEC: usize = 256 * 1024;
pub(super) const MAX_OPS: usize = 128;

const MAX_TEXT: usize = 16 * 1024;
const MAX_PDF_PAGES: usize = 10_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WriteArgs {
    pub path: String,
    pub format: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_sha256: Option<String>,
    pub operations: Vec<Value>,
}

impl WriteArgs {
    pub(super) fn validate(&self) -> Result<(), ToolError> {
        if !matches!(self.format.as_str(), "docx" | "xlsx" | "pptx" | "pdf") {
            return Err(format_err("unsupported_document_format"));
        }
        if self.path.is_empty()
            || self
                .source
                .as_ref()
                .is_some_and(|source| source.is_empty() || source == &self.path)
            || self.source.is_some() != self.expected_sha256.is_some()
            || (self.format == "pdf" && self.source.is_none())
            || !(1..=MAX_OPS).contains(&self.operations.len())
        {
            return Err(format_err("invalid_document_write"));
        }
        if self.expected_sha256.as_ref().is_some_and(|value| {
            value.len() != 64
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(format_err("invalid_document_hash"));
        }
        if !self
            .operations
            .iter()
            .all(|operation| valid_operation(&self.format, operation))
        {
            return Err(format_err("invalid_document_write"));
        }
        // A slice writer bounds serialization even for a large table.
        let mut spec = vec![0; MAX_SPEC];
        serde_json::to_writer(spec.as_mut_slice(), &self.operations)
            .map_err(|_| format_err("document_write_spec_too_large"))
    }
}

fn closed_fields(object: &Map<String, Value>, required: &[&str], optional: Option<&str>) -> bool {
    // The dispatch already checked the required "op" field.
    let optional_fields = usize::from(optional.is_some_and(|key| object.contains_key(key)));
    object.len() == 1 + required.len() + optional_fields
        && required.iter().all(|key| object.contains_key(*key))
}

fn valid_operation(format: &str, operation: &Value) -> bool {
    let Some(object) = operation.as_object() else {
        return false;
    };
    let Some(op) = object.get("op").and_then(Value::as_str) else {
        return false;
    };
    let fields = |required: &[&str]| closed_fields(object, required, None);
    match (format, op) {
        ("docx", "append_paragraph") => {
            closed_fields(object, &["text"], Some("style"))
                && valid_text(&object["text"])
                && object.get("style").is_none_or(|style| {
                    matches!(
                        style.as_str(),
                        Some("Normal" | "Title" | "Heading 1" | "Heading 2" | "Heading 3")
                    )
                })
        }
        ("docx", "append_table") => fields(&["rows"]) && valid_table(&object["rows"]),
        ("docx", "replace_paragraph") => {
            fields(&["index", "text"])
                && valid_index(&object["index"], 10_000)
                && valid_text(&object["text"])
        }
        ("docx", "set_table_cell") => {
            fields(&["index", "row", "column", "text"])
                && valid_index(&object["index"], 10_000)
                && valid_index(&object["row"], 64)
                && valid_index(&object["column"], 64)
                && valid_text(&object["text"])
        }
        ("xlsx", "add_sheet") => fields(&["name"]) && valid_sheet_name(&object["name"]),
        ("xlsx", "rename_sheet") => {
            fields(&["sheet", "name"])
                && valid_index(&object["sheet"], 100)
                && valid_sheet_name(&object["name"])
        }
        ("xlsx", "set_cell") => {
            fields(&["sheet", "row", "column", "value"])
                && valid_cell_coordinates(object)
                && valid_cell_value(&object["value"])
        }
        ("xlsx", "set_formula") => {
            fields(&["sheet", "row", "column", "formula"])
                && valid_cell_coordinates(object)
                && object["formula"]
                    .as_str()
                    .is_some_and(|formula| formula.starts_with('=') && valid_string(formula))
        }
        ("pptx", "add_slide") => {
            fields(&["title", "text"])
                && valid_text(&object["title"])
                && valid_text(&object["text"])
        }
        ("pptx", "replace_text") => {
            fields(&["slide", "shape", "text"])
                && valid_index(&object["slide"], 10_000)
                && valid_index(&object["shape"], u64::from(u32::MAX))
                && valid_text(&object["text"])
        }
        ("pdf", "select_pages") => fields(&["pages"]) && valid_pdf_pages(&object["pages"]),
        ("pdf", "rotate_pages") => {
            fields(&["pages", "degrees"])
                && valid_pdf_pages(&object["pages"])
                && matches!(object["degrees"].as_u64(), Some(90 | 180 | 270))
        }
        _ => false,
    }
}

fn valid_pdf_pages(value: &Value) -> bool {
    let Some(pages) = value.as_array() else {
        return false;
    };
    if !(1..=MAX_PDF_PAGES).contains(&pages.len()) {
        return false;
    }
    let mut seen = [false; MAX_PDF_PAGES];
    pages.iter().all(|page| {
        let Some(page) = page
            .as_u64()
            .filter(|page| (1..=MAX_PDF_PAGES as u64).contains(page))
        else {
            return false;
        };
        !std::mem::replace(&mut seen[page as usize - 1], true)
    })
}

fn valid_index(value: &Value, max: u64) -> bool {
    value
        .as_u64()
        .is_some_and(|index| (1..=max).contains(&index))
}

fn valid_string(text: &str) -> bool {
    text.len() <= MAX_TEXT
        && text.chars().all(|ch| {
            matches!(
                ch,
                '\t' | '\n' | '\r'
                    | '\u{20}'..='\u{d7ff}'
                    | '\u{e000}'..='\u{fffd}'
                    | '\u{10000}'..='\u{10ffff}'
            )
        })
}

fn valid_text(value: &Value) -> bool {
    value.as_str().is_some_and(valid_string)
}

fn valid_table(value: &Value) -> bool {
    let Some(rows) = value.as_array() else {
        return false;
    };
    if !(1..=64).contains(&rows.len()) {
        return false;
    }
    let Some(first) = rows[0].as_array() else {
        return false;
    };
    (1..=64).contains(&first.len())
        && rows.iter().all(|row| {
            row.as_array()
                .is_some_and(|cells| cells.len() == first.len() && cells.iter().all(valid_text))
        })
}

fn valid_sheet_name(value: &Value) -> bool {
    value.as_str().is_some_and(|name| {
        !name.is_empty()
            && name.chars().count() <= 31
            && !name.contains(['[', ']', ':', '*', '?', '/', '\\'])
            && !name.starts_with('\'')
            && !name.ends_with('\'')
            && valid_string(name)
    })
}

fn valid_cell_coordinates(object: &Map<String, Value>) -> bool {
    valid_index(&object["sheet"], 100)
        && valid_index(&object["row"], 1_048_576)
        && valid_index(&object["column"], 16_384)
}

fn valid_cell_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) => true,
        Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
        Value::String(text) => valid_string(text),
        Value::Array(_) | Value::Object(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(format: &str, operations: Value) -> Value {
        json!({"path": "output", "format": format, "operations": operations})
    }

    #[test]
    fn document_write_accepts_typed_operations_in_each_format() {
        for (format, operations) in [
            (
                "docx",
                json!([
                    {"op":"append_paragraph","text":"A\t段落\n","style":"Heading 3"},
                    {"op":"append_table","rows":[["a", "b"], ["c", "d"]]}
                ]),
            ),
            (
                "xlsx",
                json!([
                    {"op":"rename_sheet","sheet":100,"name":"数据"},
                    {"op":"set_cell","sheet":1,"row":1048576,"column":16384,"value":null},
                    {"op":"set_cell","sheet":1,"row":1,"column":1,"value":2.5},
                    {"op":"set_formula","sheet":1,"row":2,"column":1,"formula":"=SUM(A1:A2)"}
                ]),
            ),
            (
                "pptx",
                json!([
                    {"op":"add_slide","title":"Title","text":""},
                    {"op":"replace_text","slide":10000,"shape":u32::MAX,"text":"Updated"}
                ]),
            ),
        ] {
            let mut input = args(format, operations);
            input["source"] = json!("source");
            input["expected_sha256"] = json!("a".repeat(64));
            serde_json::from_value::<WriteArgs>(input)
                .unwrap()
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn document_write_rejects_wrong_shapes_values_and_ranges() {
        for (format, operation) in [
            (
                "docx",
                json!({"op":"append_paragraph","text":"x","style":null}),
            ),
            ("docx", json!({"op":"append_paragraph","text":"bad\u{0b}"})),
            (
                "docx",
                json!({"op":"append_paragraph","text":"段".repeat(MAX_TEXT / 3 + 1)}),
            ),
            (
                "docx",
                json!({"op":"append_table","rows":[["x"], ["x", "y"]]}),
            ),
            ("xlsx", json!({"op":"add_sheet","name":"x[y]"})),
            (
                "xlsx",
                json!({"op":"set_cell","sheet":1,"row":1,"column":1}),
            ),
            (
                "xlsx",
                json!({"op":"set_cell","sheet":1,"row":1,"column":1,"value":[]}),
            ),
            (
                "xlsx",
                json!({"op":"set_formula","sheet":1,"row":1,"column":16385,"formula":"=1"}),
            ),
            (
                "xlsx",
                json!({"op":"set_formula","sheet":1,"row":1,"column":1,"formula":"SUM(A1)"}),
            ),
            (
                "pptx",
                json!({"op":"replace_text","slide":1,"shape":u64::from(u32::MAX) + 1,"text":"x"}),
            ),
            (
                "pptx",
                json!({"op":"add_slide","title":"x","text":"y","layout":0}),
            ),
            ("pptx", json!({"op":"append_paragraph","text":"x"})),
        ] {
            let args: WriteArgs = serde_json::from_value(args(format, json!([operation]))).unwrap();
            assert!(args.validate().is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn pdf_write_requires_a_versioned_source_and_unique_bounded_page_indices() {
        let mut args: WriteArgs = serde_json::from_value(args(
            "pdf",
            json!([
                {"op":"select_pages","pages":[10000,1,2]},
                {"op":"rotate_pages","pages":[1,3],"degrees":90},
                {"op":"rotate_pages","pages":[2],"degrees":180},
                {"op":"rotate_pages","pages":[3],"degrees":270}
            ]),
        ))
        .unwrap();
        assert!(args.validate().is_err());
        args.source = Some("source.pdf".into());
        assert!(args.validate().is_err());
        args.expected_sha256 = Some("a".repeat(64));
        args.validate().unwrap();

        args.operations = vec![json!({
            "op":"select_pages","pages":(1..=MAX_PDF_PAGES).collect::<Vec<_>>()
        })];
        args.validate().unwrap();
        for operation in [
            json!({"op":"select_pages"}),
            json!({"op":"select_pages","pages":[]}),
            json!({"op":"select_pages","pages":[1,1]}),
            json!({"op":"select_pages","pages":[0]}),
            json!({"op":"select_pages","pages":[10001]}),
            json!({"op":"select_pages","pages":[1.0]}),
            json!({"op":"select_pages","pages":[true]}),
            json!({"op":"select_pages","pages":[1],"degrees":90}),
            json!({"op":"select_pages","pages":vec![1; MAX_PDF_PAGES + 1]}),
            json!({"op":"rotate_pages","pages":[1,1],"degrees":90}),
            json!({"op":"rotate_pages","pages":[1],"degrees":0}),
            json!({"op":"rotate_pages","pages":[1],"degrees":360}),
            json!({"op":"rotate_pages","pages":[1],"degrees":90.0}),
            json!({"op":"rotate_pages","pages":[1]}),
            json!({"op":"append_paragraph","text":"office-only"}),
        ] {
            args.operations = vec![operation];
            assert!(args.validate().is_err(), "accepted {args:?}");
        }
        args.format = "docx".into();
        args.operations = vec![json!({"op":"select_pages","pages":[1]})];
        assert!(args.validate().is_err());
    }

    #[test]
    fn document_write_checks_source_pair_and_spec_limits() {
        let operation = json!({"op":"append_paragraph","text":"x"});
        let input = args("docx", json!([operation]));
        for key in ["source", "expected_sha256", "extra"] {
            let mut input = input.clone();
            input[key] = Value::Null;
            assert!(serde_json::from_value::<WriteArgs>(input).is_err());
        }

        let mut args: WriteArgs = serde_json::from_value(input).unwrap();
        args.source = Some("source".into());
        assert!(args.validate().is_err());
        args.expected_sha256 = Some("A".repeat(64));
        assert!(args.validate().is_err());
        args.expected_sha256 = Some("a".repeat(64));
        args.source = Some(args.path.clone());
        assert!(args.validate().is_err());
        args.source = Some("source".into());

        args.operations = vec![operation; MAX_OPS + 1];
        assert!(args.validate().is_err());
        args.operations = vec![json!({"op":"append_paragraph","text":"x".repeat(MAX_TEXT)}); 16];
        assert_eq!(
            args.validate().unwrap_err().code,
            "document_write_spec_too_large"
        );
    }
}
