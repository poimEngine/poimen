//! The raw source is authoritative. Graph commands patch the parsed document and
//! must round-trip to the requested Flow before entering the shared undo history.
use poimen_config::Config;
use poimen_config::patterns::{self, ResolvedPattern};
use poimen_domain::flow::{Flow, MAX_DOCUMENT_BYTES};
use std::{collections::VecDeque, ops::Range, sync::Arc};
use toml_edit::{ArrayOfTables, Document, DocumentMut, Item, Table, TableLike};

#[derive(Clone)]
struct Version {
    source: Arc<str>,
    graph: Arc<Flow>,
    cursor: usize,
    error: Option<String>,
}

#[derive(Clone)]
pub struct Draft {
    pub base: Arc<str>,
    pub file_base: Option<String>,
    version: Version,
    undo: VecDeque<Version>,
    redo: Vec<Version>,
}

impl Draft {
    pub fn open(p: &ResolvedPattern) -> Result<Self, String> {
        let file_base = p
            .path
            .as_deref()
            .map(patterns::read_pattern_source)
            .transpose()?;
        Self::from_file(p, file_base)
    }

    pub(super) fn from_file(
        p: &ResolvedPattern,
        file_base: Option<String>,
    ) -> Result<Self, String> {
        let source: Arc<str> = match (&p.path, &file_base) {
            (Some(path), Some(text)) if path.extension().is_some_and(|e| e == "toml") => {
                if patterns::parse_toml_unchecked(text)? != p.flow {
                    return Err("Pattern changed while opening. Reopen the library.".into());
                }
                text.as_str().into()
            }
            (Some(path), Some(text)) if path.extension().is_some_and(|e| e == "json") => {
                if Flow::from_json_unchecked(text.as_bytes())? != p.flow {
                    return Err("Pattern changed while opening. Reopen the library.".into());
                }
                patterns::preview_toml(&p.flow)?.into()
            }
            _ => patterns::preview_toml(&p.flow)?.into(),
        };
        Ok(Self {
            base: source.clone(),
            file_base,
            version: Version {
                source,
                graph: Arc::new(p.flow.clone()),
                cursor: 0,
                error: None,
            },
            undo: VecDeque::new(),
            redo: Vec::new(),
        })
    }

    pub(super) fn restore(
        &mut self,
        source: String,
        preview: Flow,
        cursor: usize,
        config: &Config,
    ) -> Result<(), String> {
        let cursor = source.floor_char_boundary(cursor.min(source.len()));
        self.edit(source, cursor, config)?;
        if self.version.error.is_some() {
            self.version.graph = Arc::new(preview);
        }
        Ok(())
    }

    pub fn source(&self) -> &str {
        &self.version.source
    }
    pub fn graph(&self) -> &Flow {
        &self.version.graph
    }
    pub fn cursor(&self) -> usize {
        self.version.cursor
    }
    pub fn set_cursor(&mut self, offset: usize) {
        self.version.cursor = self
            .source()
            .floor_char_boundary(offset.min(self.source().len()));
    }
    pub fn error(&self) -> Option<&str> {
        self.version.error.as_deref()
    }
    pub fn dirty(&self) -> bool {
        self.base != self.version.source
    }

    fn record(&mut self, next: Version) {
        self.undo
            .push_back(std::mem::replace(&mut self.version, next));
        self.redo.clear();
        // Bound retained history even when a document approaches the maximum.
        while self.undo.len() > 128
            || self.undo.iter().map(|v| v.source.len()).sum::<usize>() > 8 * MAX_DOCUMENT_BYTES
        {
            self.undo.pop_front();
        }
    }

    pub fn edit(&mut self, source: String, cursor: usize, config: &Config) -> Result<(), String> {
        if source.len() > MAX_DOCUMENT_BYTES {
            return Err("Draft exceeds 1 MiB".into());
        }
        let parsed = toml::from_str::<Flow>(&source)
            .map_err(|e| {
                let pos = e.span().map_or(cursor, |s| s.start);
                format!("line {}: {}", line_number(&source, pos), e.message())
            })
            .and_then(|flow| {
                if let Some(err) = patterns::validate_flow_with_config(&flow, config)
                    .into_iter()
                    .find(|d| d.is_error())
                {
                    let line = field_span(&source, &err.path)
                        .map(|s| format!("line {}: ", line_number(&source, s.start)))
                        .unwrap_or_default();
                    Err(format!("{line}{}: {}", err.path, err.message))
                } else {
                    Ok(flow)
                }
            });
        let (graph, error) = match parsed {
            Ok(flow) => (Arc::new(flow), None),
            Err(error) => (self.version.graph.clone(), Some(error)),
        };
        self.record(Version {
            source: source.into(),
            graph,
            cursor,
            error,
        });
        Ok(())
    }

    pub fn patch(&mut self, flow: &Flow) -> Result<(), String> {
        if self.graph() == flow {
            return Ok(());
        }
        let parse = |text: &str| text.parse::<DocumentMut>().map_err(|e| e.to_string());
        let mut doc = parse(self.source())?;
        let before = parse(&patterns::preview_toml(self.graph())?)?;
        let after = parse(&patterns::preview_toml(flow)?)?;
        merge_table(doc.as_table_mut(), before.as_table(), after.as_table());
        let source = doc.to_string();
        if patterns::parse_toml_unchecked(&source)? != *flow {
            return Err(
                "Could not preserve this TOML representation. Edit the source directly.".into(),
            );
        }
        self.record(Version {
            graph: Arc::new(flow.clone()),
            source: source.into(),
            cursor: 0,
            error: None,
        });
        Ok(())
    }

    pub fn history(&mut self, redo: bool) {
        if redo {
            if let Some(next) = self.redo.pop() {
                self.undo
                    .push_back(std::mem::replace(&mut self.version, next));
            }
        } else if let Some(prev) = self.undo.pop_back() {
            self.redo.push(std::mem::replace(&mut self.version, prev));
        }
    }
}

fn line_number(source: &str, pos: usize) -> usize {
    1 + source.as_bytes()[..pos.min(source.len())]
        .iter()
        .filter(|c| **c == b'\n')
        .count()
}

/// Resolve typed diagnostic paths such as nodes[3].inputs[0].format.
pub fn field_span(source: &str, path: &str) -> Option<Range<usize>> {
    let doc = Document::parse(source).ok()?;
    let mut item = doc.as_item();
    for segment in path.split('.') {
        if let Some((field, index)) = segment.split_once('[') {
            item = item
                .get(field)?
                .get(index.strip_suffix(']')?.parse::<usize>().ok()?)?;
        } else {
            item = item.get(segment)?;
        }
    }
    item.span()
}

fn merge_table(target: &mut dyn TableLike, old: &Table, new: &Table) {
    for (key, _) in old.iter() {
        if !new.contains_key(key) {
            target.remove(key);
        }
    }
    for (key, value) in new.iter() {
        let prev = old.get(key);
        if prev.is_some_and(|p| p.to_string() == value.to_string()) {
            continue;
        }
        if let Some(dest) = target.get_mut(key) {
            if let (Some(dst), Some(before), Some(after)) = (
                dest.as_table_like_mut(),
                prev.and_then(Item::as_table),
                value.as_table(),
            ) {
                merge_table(dst, before, after);
                continue;
            }
            if let (Some(before), Some(after)) = (
                prev.and_then(Item::as_array_of_tables),
                value.as_array_of_tables(),
            ) {
                if let Some(dst) = dest.as_array_of_tables_mut() {
                    merge_rows(key, dst, before, after);
                    continue;
                }
                if let Some(array) = dest.as_array_mut() {
                    let mut rows = array.clone();
                    rows.clear();
                    for (i, next) in after.iter().enumerate() {
                        if let Some(j) = previous_row(key, before, after.len(), i, next)
                            && let Some(mut inline) = array
                                .get(j)
                                .and_then(toml_edit::Value::as_inline_table)
                                .cloned()
                        {
                            merge_table(&mut inline, before.get(j).unwrap(), next);
                            rows.push_formatted(toml_edit::Value::InlineTable(inline));
                        } else {
                            rows.push(next.clone().into_inline_table());
                        }
                    }
                    *array = rows;
                    continue;
                }
            }
            let mut replacement = value.clone();
            if let (Some(from), Some(to)) = (dest.as_value(), replacement.as_value_mut()) {
                *to.decor_mut() = from.decor().clone();
            }
            *dest = replacement;
        } else {
            target.insert(key, value.clone());
        }
    }
}

fn previous_row(
    key: &str,
    old: &ArrayOfTables,
    new_len: usize,
    i: usize,
    next: &Table,
) -> Option<usize> {
    let keys: &[&str] = match key {
        "nodes" | "notes" => &["id"],
        "topics" | "inputs" | "outputs" => &["name"],
        "edges" => &["from", "to", "input"],
        "relations" => &[
            "kind",
            "from",
            "to",
            "input",
            "output",
            "request_output",
            "reply_output",
        ],
        _ => &[],
    };
    old.iter()
        .position(|row| {
            !keys.is_empty()
                && keys.iter().all(|k| {
                    row.get(k).and_then(Item::as_str) == next.get(k).and_then(Item::as_str)
                })
        })
        .or_else(|| (old.len() == new_len).then_some(i))
}

fn merge_rows(key: &str, target: &mut ArrayOfTables, old: &ArrayOfTables, new: &ArrayOfTables) {
    let mut rows = ArrayOfTables::new();
    for (i, next) in new.iter().enumerate() {
        let previous_index = previous_row(key, old, new.len(), i, next);
        if let Some(j) = previous_index
            && let (Some(original), Some(previous)) = (target.get(j), old.get(j))
        {
            let mut row = original.clone();
            merge_table(&mut row, previous, next);
            rows.push(row);
        } else {
            rows.push(next.clone());
        }
    }
    *target = rows;
}
