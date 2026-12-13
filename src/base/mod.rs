mod expr;

use crate::{
    MAX_FILE_BYTES,
    error::Error,
    vault::{ScannedNote, Vault},
    yaml::{self, BASE_BYTES, FRONTMATTER_BYTES},
};
use expr::{Evaluator, Expr};
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
};

#[derive(Clone)]
pub struct Query {
    pub path: String,
    pub view: Option<String>,
    pub limit: usize,
    pub cursor: Option<String>,
    pub include_properties: bool,
}

#[derive(Serialize)]
pub struct QueryResult {
    base: String,
    view: String,
    rows: Vec<Row>,
    next_cursor: Option<String>,
    unsupported: Vec<String>,
    skipped: Skipped,
    index: IndexState,
}

#[derive(Serialize)]
struct Row {
    path: String,
    revision: String,
    values: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    properties: Option<Map<String, Value>>,
}

struct PendingRow {
    row: Row,
    sort: Vec<Value>,
}

#[derive(Serialize)]
struct Skipped {
    count: usize,
    paths: Vec<String>,
}

#[derive(Serialize)]
struct IndexState {
    state: &'static str,
    indexed_at: Option<u64>,
}

struct Definition {
    filters: Option<Filter>,
    formulas: BTreeMap<String, Result<Expr, String>>,
    views: Vec<View>,
    unsupported: BTreeSet<String>,
}

struct View {
    name: String,
    filters: Option<Filter>,
    order: Vec<String>,
    sort: Vec<Sort>,
    limit: Option<usize>,
    unsupported: BTreeSet<String>,
}

struct Sort {
    property: String,
    descending: bool,
}

enum Filter {
    Expression(Result<Expr, String>),
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
}

pub fn query(vault: &Vault, query: &Query) -> Result<QueryResult, Error> {
    if query.limit == 0 || query.limit > 500 {
        return Err(Error::BadRequest);
    }
    if !query.path.ends_with(".base") {
        return Err(Error::BadPath);
    }
    let base = vault.read(&query.path)?;
    let definition = Definition::parse(
        yaml::mapping(&base.content, BASE_BYTES).map_err(|_| Error::BadRequest)?,
    )?;
    let view = match &query.view {
        Some(name) => definition
            .views
            .iter()
            .find(|view| &view.name == name)
            .ok_or(Error::BadRequest)?,
        None => definition.views.first().ok_or(Error::BadRequest)?,
    };
    let mut unsupported = definition.unsupported.clone();
    unsupported.extend(view.unsupported.iter().cloned());
    let mut rows = Vec::new();
    let mut skipped = Skipped {
        count: 0,
        paths: Vec::new(),
    };
    vault.walk_notes(&mut |note| {
        let (properties, body) = match frontmatter(&note.note.content) {
            Ok(parsed) => parsed,
            Err(()) => {
                skipped.count += 1;
                if skipped.paths.len() < 20 {
                    skipped.paths.push(note.path);
                }
                return Ok(());
            }
        };
        let file = file_properties(&note, &properties, body);
        let mut row_unsupported = HashSet::new();
        let mut evaluator = Evaluator::new(
            &properties,
            &file,
            &definition.formulas,
            &mut row_unsupported,
        );
        if definition
            .filters
            .as_ref()
            .is_some_and(|filter| !filter.matches(&mut evaluator))
            || view
                .filters
                .as_ref()
                .is_some_and(|filter| !filter.matches(&mut evaluator))
        {
            drop(evaluator);
            unsupported.extend(row_unsupported);
            return Ok(());
        }
        let columns = if view.order.is_empty() {
            let mut columns = vec!["file.name".to_owned()];
            columns.extend(properties.keys().cloned());
            columns
        } else {
            view.order.clone()
        };
        let values = columns
            .into_iter()
            .map(|column| {
                let value = column_value(&column, &properties, &file, &mut evaluator);
                (column, value)
            })
            .collect();
        let sort = view
            .sort
            .iter()
            .map(|sort| column_value(&sort.property, &properties, &file, &mut evaluator))
            .collect();
        drop(evaluator);
        unsupported.extend(row_unsupported);
        rows.push(PendingRow {
            row: Row {
                path: note.path,
                revision: note.note.revision,
                values,
                properties: query.include_properties.then_some(properties),
            },
            sort,
        });
        Ok(())
    })?;
    rows.sort_by(|left, right| compare_rows(left, right, &view.sort));
    if let Some(limit) = view.limit {
        rows.truncate(limit);
    }
    let start = match &query.cursor {
        Some(cursor) => {
            let (sort_revision, path) = decode_cursor(cursor)?;
            rows.iter()
                .position(|row| {
                    row.row.path == path && cursor_sort_revision(&row.sort) == sort_revision
                })
                .map(|position| position + 1)
                .ok_or(Error::BadRequest)?
        }
        None => 0,
    };
    let end = (start + query.limit).min(rows.len());
    let next_cursor = (end < rows.len()).then(|| encode_cursor(&rows[end - 1]));
    let rows = rows
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|row| row.row)
        .collect();
    let result = QueryResult {
        base: query.path.clone(),
        view: view.name.clone(),
        rows,
        next_cursor,
        unsupported: unsupported.into_iter().collect(),
        skipped,
        index: IndexState {
            state: "scan",
            indexed_at: None,
        },
    };
    if serde_json::to_vec(&result)
        .map_err(|_| Error::Unavailable)?
        .len()
        > MAX_FILE_BYTES
    {
        return Err(Error::TooLarge);
    }
    Ok(result)
}

impl Definition {
    fn parse(mut map: Map<String, Value>) -> Result<Self, Error> {
        let filters = map.remove("filters").map(Filter::parse).transpose()?;
        let formulas = match map.remove("formulas") {
            None => BTreeMap::new(),
            Some(Value::Object(formulas)) => formulas
                .into_iter()
                .map(|(name, value)| {
                    let Value::String(expression) = value else {
                        return Err(Error::BadRequest);
                    };
                    Ok((name, expr::parse(&expression)))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(Error::BadRequest),
        };
        let views = match map.remove("views") {
            Some(Value::Array(views)) => views
                .into_iter()
                .map(View::parse)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(Error::BadRequest),
        };
        if views.is_empty() {
            return Err(Error::BadRequest);
        }
        let mut unsupported = BTreeSet::new();
        if map
            .get("summaries")
            .is_some_and(|value| !empty_value(value))
        {
            unsupported.insert("summaries".into());
        }
        if let Some(filters) = &filters {
            filters.collect_unsupported(&mut unsupported);
        }
        for (name, formula) in &formulas {
            match formula {
                Ok(formula) => {
                    expr::unsupported(formula, &mut unsupported);
                    let mut references = BTreeSet::new();
                    expr::formula_references(formula, &mut references);
                    for reference in references {
                        if !formulas.contains_key(&reference) {
                            unsupported
                                .insert(format!("formula.{name}:missing-reference:{reference}"));
                        }
                    }
                }
                Err(_) => {
                    unsupported.insert(format!("formula.{name}:syntax"));
                }
            }
        }
        unsupported.extend(
            formula_cycles(&formulas)
                .into_iter()
                .map(|name| format!("formula.{name}:cycle")),
        );
        Ok(Self {
            filters,
            formulas,
            views,
            unsupported,
        })
    }
}

impl View {
    fn parse(value: Value) -> Result<Self, Error> {
        let Value::Object(mut map) = value else {
            return Err(Error::BadRequest);
        };
        let name = map
            .remove("name")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or(Error::BadRequest)?;
        let filters = map.remove("filters").map(Filter::parse).transpose()?;
        let order = match map.remove("order") {
            None => Vec::new(),
            Some(Value::Array(order)) => order
                .into_iter()
                .map(|value| value.as_str().map(str::to_owned).ok_or(Error::BadRequest))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(Error::BadRequest),
        };
        let sort = match map.remove("sort") {
            None => Vec::new(),
            Some(Value::Array(sort)) => sort
                .into_iter()
                .map(Sort::parse)
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(Error::BadRequest),
        };
        let limit = match map.remove("limit") {
            None => None,
            Some(Value::Number(limit)) => Some(
                limit
                    .as_u64()
                    .and_then(|limit| usize::try_from(limit).ok())
                    .filter(|limit| *limit > 0)
                    .ok_or(Error::BadRequest)?,
            ),
            Some(_) => return Err(Error::BadRequest),
        };
        let mut unsupported = BTreeSet::new();
        if map.get("groupBy").is_some_and(|value| !empty_value(value)) {
            unsupported.insert("groupBy".into());
        }
        if map
            .get("summaries")
            .is_some_and(|value| !empty_value(value))
        {
            unsupported.insert("summaries".into());
        }
        if map
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| !matches!(kind, "table" | "list"))
        {
            unsupported.insert("view.type".into());
        }
        if let Some(filters) = &filters {
            filters.collect_unsupported(&mut unsupported);
        }
        Ok(Self {
            name,
            filters,
            order,
            sort,
            limit,
            unsupported,
        })
    }
}

impl Sort {
    fn parse(value: Value) -> Result<Self, Error> {
        match value {
            Value::String(property) => Ok(Self {
                descending: property.starts_with('-'),
                property: property.trim_start_matches('-').to_owned(),
            }),
            Value::Object(mut sort) => {
                let property = sort
                    .remove("property")
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .ok_or(Error::BadRequest)?;
                let descending = sort
                    .remove("direction")
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .is_some_and(|direction| direction.eq_ignore_ascii_case("desc"));
                Ok(Self {
                    property,
                    descending,
                })
            }
            _ => Err(Error::BadRequest),
        }
    }
}

impl Filter {
    fn parse(value: Value) -> Result<Self, Error> {
        match value {
            Value::String(expression) => Ok(Self::Expression(expr::parse(&expression))),
            Value::Array(filters) => Ok(Self::And(
                filters
                    .into_iter()
                    .map(Self::parse)
                    .collect::<Result<_, _>>()?,
            )),
            Value::Object(mut filter) => {
                let mut filters = Vec::new();
                if let Some(value) = filter.remove("and") {
                    let Value::Array(values) = value else {
                        return Err(Error::BadRequest);
                    };
                    filters.push(Self::And(
                        values
                            .into_iter()
                            .map(Self::parse)
                            .collect::<Result<_, _>>()?,
                    ));
                }
                if let Some(value) = filter.remove("or") {
                    let Value::Array(values) = value else {
                        return Err(Error::BadRequest);
                    };
                    filters.push(Self::Or(
                        values
                            .into_iter()
                            .map(Self::parse)
                            .collect::<Result<_, _>>()?,
                    ));
                }
                if let Some(value) = filter.remove("not") {
                    filters.push(Self::Not(Box::new(Self::parse(value)?)));
                }
                if filters.is_empty() || !filter.is_empty() {
                    return Err(Error::BadRequest);
                }
                Ok(if filters.len() == 1 {
                    filters.pop().unwrap()
                } else {
                    Self::And(filters)
                })
            }
            _ => Err(Error::BadRequest),
        }
    }

    fn collect_unsupported(&self, unsupported: &mut BTreeSet<String>) {
        match self {
            Self::Expression(Ok(expression)) => expr::unsupported(expression, unsupported),
            Self::Expression(Err(_)) => {
                unsupported.insert("filter:syntax".into());
            }
            Self::And(filters) | Self::Or(filters) => {
                for filter in filters {
                    filter.collect_unsupported(unsupported);
                }
            }
            Self::Not(filter) => filter.collect_unsupported(unsupported),
        }
    }

    fn matches(&self, evaluator: &mut Evaluator<'_>) -> bool {
        match self {
            Self::Expression(Ok(expression)) => evaluator.matches(expression),
            Self::Expression(Err(_)) => {
                evaluator.report("filter:syntax");
                false
            }
            Self::And(filters) => filters.iter().all(|filter| filter.matches(evaluator)),
            Self::Or(filters) => filters.iter().any(|filter| filter.matches(evaluator)),
            Self::Not(filter) => !filter.matches(evaluator),
        }
    }
}

fn formula_cycles(formulas: &BTreeMap<String, Result<Expr, String>>) -> BTreeSet<String> {
    fn visit(
        name: &str,
        formulas: &BTreeMap<String, Result<Expr, String>>,
        states: &mut HashMap<String, u8>,
        stack: &mut Vec<String>,
        cycles: &mut BTreeSet<String>,
    ) {
        match states.get(name) {
            Some(1) => {
                if let Some(start) = stack.iter().position(|item| item == name) {
                    cycles.extend(stack[start..].iter().cloned());
                }
                return;
            }
            Some(2) => return,
            _ => {}
        }
        states.insert(name.to_owned(), 1);
        stack.push(name.to_owned());
        if let Some(Ok(formula)) = formulas.get(name) {
            let mut references = BTreeSet::new();
            expr::formula_references(formula, &mut references);
            for reference in references {
                if formulas.contains_key(&reference) {
                    visit(&reference, formulas, states, stack, cycles);
                }
            }
        }
        stack.pop();
        states.insert(name.to_owned(), 2);
    }

    let mut states = HashMap::new();
    let mut stack = Vec::new();
    let mut cycles = BTreeSet::new();
    for name in formulas.keys() {
        visit(name, formulas, &mut states, &mut stack, &mut cycles);
    }
    cycles
}

fn column_value(
    column: &str,
    properties: &Map<String, Value>,
    file: &Map<String, Value>,
    evaluator: &mut Evaluator<'_>,
) -> Value {
    if let Some(name) = column.strip_prefix("formula.") {
        evaluator.formula(name)
    } else if let Some(name) = column.strip_prefix("file.") {
        file.get(name).cloned().unwrap_or(Value::Null)
    } else if let Some(name) = column.strip_prefix("note.") {
        properties.get(name).cloned().unwrap_or(Value::Null)
    } else {
        properties.get(column).cloned().unwrap_or(Value::Null)
    }
}

fn frontmatter(content: &str) -> Result<(Map<String, Value>, &str), ()> {
    let first_end = content.find('\n').map(|at| at + 1).unwrap_or(content.len());
    if content[..first_end].trim_end_matches(['\r', '\n']) != "---" {
        return Ok((Map::new(), content));
    }
    let mut offset = first_end;
    while offset < content.len() && offset - first_end <= FRONTMATTER_BYTES {
        let line_end = content[offset..]
            .find('\n')
            .map(|at| offset + at + 1)
            .unwrap_or(content.len());
        let line = content[offset..line_end].trim_end_matches(['\r', '\n']);
        if matches!(line, "---" | "...") {
            let yaml = &content[first_end..offset];
            let body = &content[line_end..];
            if yaml.trim().is_empty() {
                return Ok((Map::new(), body));
            }
            return yaml::mapping(yaml, FRONTMATTER_BYTES).map(|map| (map, body));
        }
        offset = line_end;
    }
    Err(())
}

fn file_properties(
    note: &ScannedNote,
    properties: &Map<String, Value>,
    body: &str,
) -> Map<String, Value> {
    let (folder, filename) = note.path.rsplit_once('/').unwrap_or(("", &note.path));
    let (name, extension) = filename.rsplit_once('.').unwrap_or((filename, ""));
    let mut tags = BTreeSet::new();
    if let Some(value) = properties.get("tags") {
        match value {
            Value::String(tag) => {
                tags.insert(tag.trim_start_matches('#').to_owned());
            }
            Value::Array(values) => {
                tags.extend(
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|tag| tag.trim_start_matches('#').to_owned()),
                );
            }
            _ => {}
        }
    }
    tags.extend(inline_tags(body));
    Map::from_iter([
        ("name".into(), Value::String(name.into())),
        ("path".into(), Value::String(note.path.clone())),
        ("folder".into(), Value::String(folder.into())),
        ("ext".into(), Value::String(extension.into())),
        ("size".into(), Value::from(note.size)),
        ("ctime".into(), Value::from(note.ctime)),
        ("mtime".into(), Value::from(note.mtime)),
        (
            "tags".into(),
            Value::Array(tags.into_iter().map(Value::String).collect()),
        ),
        (
            "links".into(),
            Value::Array(links(body).into_iter().map(Value::String).collect()),
        ),
    ])
}

fn inline_tags(body: &str) -> BTreeSet<String> {
    let chars = body.char_indices().collect::<Vec<_>>();
    let mut tags = BTreeSet::new();
    for (index, &(at, ch)) in chars.iter().enumerate() {
        if ch != '#' || index > 0 && !chars[index - 1].1.is_whitespace() {
            continue;
        }
        let start = at + 1;
        let mut end = start;
        for &(_, ch) in &chars[index + 1..] {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/') {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        if end > start {
            tags.insert(body[start..end].to_owned());
        }
    }
    tags
}

fn links(body: &str) -> BTreeSet<String> {
    let mut links = BTreeSet::new();
    let mut rest = body;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else { break };
        let target = rest[..end].split(['|', '#']).next().unwrap_or("").trim();
        if !target.is_empty() {
            links.insert(target.to_owned());
        }
        rest = &rest[end + 2..];
    }
    rest = body;
    while let Some(start) = rest.find("](") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find(')') else { break };
        let target = rest[..end].trim();
        if !target.is_empty() {
            links.insert(target.to_owned());
        }
        rest = &rest[end + 1..];
    }
    links
}

fn compare_rows(left: &PendingRow, right: &PendingRow, sort: &[Sort]) -> Ordering {
    for (index, sort) in sort.iter().enumerate() {
        let ordering = compare_value(&left.sort[index], &right.sort[index]);
        if ordering != Ordering::Equal {
            return if sort.descending {
                ordering.reverse()
            } else {
                ordering
            };
        }
    }
    left.row.path.cmp(&right.row.path)
}

fn compare_value(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Number(left), Value::Number(right)) => left
            .as_f64()
            .partial_cmp(&right.as_f64())
            .unwrap_or(Ordering::Equal),
        (Value::String(left), Value::String(right)) => left.cmp(right),
        (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
        _ => kind(left)
            .cmp(&kind(right))
            .then_with(|| left.to_string().cmp(&right.to_string())),
    }
}

fn kind(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 2,
        Value::String(_) => 3,
        Value::Array(_) => 4,
        Value::Object(_) => 5,
    }
}

fn encode_cursor(row: &PendingRow) -> String {
    let path = row
        .row
        .path
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{}:{path}", cursor_sort_revision(&row.sort))
}

fn cursor_sort_revision(sort: &[Value]) -> String {
    crate::vault::revision(&serde_json::to_vec(sort).expect("JSON values serialize"))
}

fn decode_cursor(cursor: &str) -> Result<(String, String), Error> {
    let (sort_revision, path) = cursor.split_once(':').ok_or(Error::BadRequest)?;
    if sort_revision.len() != 64
        || !sort_revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || path.len() > 2048
        || !path.len().is_multiple_of(2)
    {
        return Err(Error::BadRequest);
    }
    let bytes = (0..path.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&path[at..at + 2], 16).map_err(|_| Error::BadRequest))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        sort_revision.to_owned(),
        String::from_utf8(bytes).map_err(|_| Error::BadRequest)?,
    ))
}

fn empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_tags_and_links() {
        let content = "---\ntitle: Example\ntags: [paper]\n---\n# Heading [[People/Alice]] [site](https://example.com) #inline/tag";
        let (properties, body) = frontmatter(content).unwrap();
        assert_eq!(properties["title"], "Example");
        let note = ScannedNote {
            path: "Sources/example.md".into(),
            note: crate::vault::Note {
                content: content.into(),
                revision: crate::vault::revision(content.as_bytes()),
            },
            size: content.len() as u64,
            ctime: 0,
            mtime: 0,
        };
        let file = file_properties(&note, &properties, body);
        assert_eq!(file["name"], "example");
        assert_eq!(file["tags"], serde_json::json!(["inline/tag", "paper"]));
        assert_eq!(
            file["links"],
            serde_json::json!(["People/Alice", "https://example.com"])
        );
    }

    #[test]
    fn reports_unsupported_formulas_without_rows() {
        let definition = Definition::parse(
            yaml::mapping(
                "formulas:\n  dated: today()\n  broken: '1 +'\n  first: formula.second\n  second: formula.first\nviews:\n  - name: All\n",
                BASE_BYTES,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(definition.unsupported.contains("function:today"));
        assert!(definition.unsupported.contains("formula.broken:syntax"));
        assert!(definition.unsupported.contains("formula.first:cycle"));
        assert!(definition.unsupported.contains("formula.second:cycle"));
    }

    #[test]
    fn cursor_round_trips() {
        let row = PendingRow {
            row: Row {
                path: "Sources/@smith 2023.md".into(),
                revision: "0".repeat(64),
                values: Map::new(),
                properties: None,
            },
            sort: vec![Value::from(2023)],
        };
        let (sort_revision, path) = decode_cursor(&encode_cursor(&row)).unwrap();
        assert_eq!(path, row.row.path);
        assert_eq!(sort_revision, cursor_sort_revision(&row.sort));
        assert!(decode_cursor("xyz").is_err());
    }
}
