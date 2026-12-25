//! A question of the agent as a form for the keyboard. Its schema is flat:
//! text, numbers, yes or no, and one or several of a list.
use super::text::{clean, fit, line, rows};
use crossterm::event::KeyCode;
use poimen_domain::thread::fills;
use serde_json::{Map, Number, Value, json};

enum Kind {
    Text(String),
    Number(String),
    /// The values with their names, and those that are marked.
    List {
        options: Vec<(Value, String)>,
        marked: Vec<bool>,
        several: bool,
    },
}
struct Field {
    name: String,
    label: String,
    needed: bool,
    hint: String,
    schema: Value,
    kind: Kind,
}
pub(super) struct Form {
    fields: Vec<Field>,
    /// Where the cursor can be: a field and, in a list, its option. After them
    /// come "Send" and "Reject".
    stops: Vec<(usize, usize)>,
    pub at: usize,
    /// The view has to bring the cursor into sight.
    pub moved: bool,
}
#[derive(Debug, PartialEq)]
pub(super) enum Step {
    Stay,
    Send,
    Reject,
}

impl Form {
    /// `None` for something that is not in the schemas of today.
    pub fn new(schema: &Value) -> Option<Self> {
        let required = |name: &str| {
            let all = schema["required"].as_array().into_iter().flatten();
            all.filter_map(Value::as_str).any(|r| r == name)
        };
        let mut fields = vec![];
        for (name, field) in schema["properties"].as_object()? {
            let given = &field["default"];
            let kind = match field["type"].as_str()? {
                "boolean" => Kind::List {
                    options: vec![(true.into(), "Yes".into()), (false.into(), "No".into())],
                    marked: [true, false].map(|b| given == &json!(b)).into(),
                    several: false,
                },
                "string" => match options(field, "oneOf") {
                    Some(options) => Kind::List {
                        marked: options.iter().map(|(v, _)| v == given).collect(),
                        options,
                        several: false,
                    },
                    None => Kind::Text(line(given.as_str().unwrap_or_default())),
                },
                "integer" | "number" => {
                    let given = given.as_number().map(Number::to_string);
                    Kind::Number(given.unwrap_or_default())
                }
                "array" => {
                    let options = options(&field["items"], "anyOf")?;
                    let given = given.as_array().map_or(&[][..], |a| a);
                    Kind::List {
                        marked: options.iter().map(|(v, _)| given.contains(v)).collect(),
                        options,
                        several: true,
                    }
                }
                _ => return None,
            };
            let label = field["title"].as_str().unwrap_or(name);
            let needed = required(name);
            fields.push(Field {
                name: name.clone(),
                label: line(label) + if needed { " (required)" } else { "" },
                needed,
                hint: clean(field["description"].as_str().unwrap_or_default()),
                schema: field.clone(),
                kind,
            });
        }
        let stops = fields.iter().enumerate().flat_map(|(n, field)| {
            let options = match &field.kind {
                Kind::List { options, .. } => options.len(),
                _ => 1,
            };
            (0..options).map(move |option| (n, option))
        });
        Some(Self {
            stops: stops.collect(),
            fields,
            at: 0,
            moved: false,
        })
    }

    pub fn key(&mut self, code: KeyCode) -> Step {
        let last = self.stops.len() + 1;
        self.moved = true;
        let stop = self.stops.get(self.at).copied();
        let kind = stop.map(|(field, option)| (&mut self.fields[field].kind, option));
        match (code, kind) {
            (KeyCode::Down | KeyCode::Tab, _) => self.at = (self.at + 1).min(last),
            (KeyCode::Up | KeyCode::BackTab, _) => self.at = self.at.saturating_sub(1),
            (KeyCode::Enter, None) if self.at == last => return Step::Reject,
            (KeyCode::Enter, None) => return Step::Send,
            (KeyCode::Enter, Some(_)) => self.at += 1,
            (
                KeyCode::Char(' '),
                Some((
                    Kind::List {
                        marked, several, ..
                    },
                    option,
                )),
            ) => {
                let mark = !marked[option];
                if !*several {
                    marked.fill(false);
                }
                marked[option] = mark;
            }
            (KeyCode::Char(c), Some((Kind::Text(text) | Kind::Number(text), _))) => text.push(c),
            (KeyCode::Backspace, Some((Kind::Text(text) | Kind::Number(text), _))) => {
                text.pop();
            }
            _ => {}
        }
        Step::Stay
    }

    pub fn paste(&mut self, words: &str) {
        if let Some((field, _)) = self.stops.get(self.at)
            && let Kind::Text(text) | Kind::Number(text) = &mut self.fields[*field].kind
        {
            *text += line(words).trim();
        }
    }

    /// The answer, or what is wrong with it.
    pub fn content(&self) -> Result<Map<String, Value>, String> {
        let mut content = Map::new();
        for field in &self.fields {
            let value = match &field.kind {
                Kind::Text(text) if text.is_empty() => None,
                Kind::Text(text) => Some(text.clone().into()),
                Kind::Number(text) if text.trim().is_empty() => None,
                Kind::Number(text) => {
                    let number = text.trim().parse::<Number>();
                    let number = number.map_err(|_| format!("{}: not a number", field.label))?;
                    Some(Value::Number(number))
                }
                Kind::List {
                    options,
                    marked,
                    several,
                } => {
                    let all = options.iter().zip(marked).filter(|(_, marked)| **marked);
                    let mut all = all.map(|((value, _), _)| value.clone());
                    match several {
                        true => Some(all.collect::<Vec<_>>())
                            .filter(|a| !a.is_empty())
                            .map(Value::from),
                        false => all.next(),
                    }
                }
            };
            let Some(value) = value else {
                if field.needed {
                    return Err(format!("{} is missing", field.label));
                }
                continue;
            };
            let one = json!({ "properties": { &field.name: &field.schema } });
            let alone = Map::from_iter([(field.name.clone(), value.clone())]);
            if !fills(&one, &alone) {
                return Err(format!("{}: out of its limits", field.label));
            }
            content.insert(field.name.clone(), value);
        }
        Ok(content)
    }

    /// Its rows, whether each one is a label, and the row of the cursor.
    pub fn rows(&self, columns: usize) -> (Vec<(String, bool)>, usize) {
        let mut out = vec![];
        let mut cursor = 0;
        let mut stop = 0;
        let mark = |stop: usize| if stop == self.at { "> " } else { "  " };
        for field in &self.fields {
            let all = rows(&field.label, columns).into_iter();
            out.extend(all.map(|r| (field.label[r].to_owned(), true)));
            if !field.hint.is_empty() {
                let all = rows(&field.hint, columns).into_iter();
                out.extend(all.map(|r| (field.hint[r].to_owned(), false)));
            }
            let entries = match &field.kind {
                // The end is what matters while writing.
                Kind::Text(text) | Kind::Number(text) => {
                    let here = if stop == self.at { "_" } else { "" };
                    let text = format!("{text}{here}");
                    let all = rows(&text, columns.saturating_sub(4).max(1));
                    vec![format!(": {}", &text[all[all.len() - 1].clone()])]
                }
                Kind::List {
                    options,
                    marked,
                    several,
                } => {
                    let all = options.iter().zip(marked);
                    let all = all.map(|((_, name), marked)| match (several, marked) {
                        (true, true) => format!("[x] {name}"),
                        (true, false) => format!("[ ] {name}"),
                        (false, true) => format!("(x) {name}"),
                        (false, false) => format!("( ) {name}"),
                    });
                    all.collect()
                }
            };
            for entry in entries {
                if stop == self.at {
                    cursor = out.len();
                }
                out.push((fit(&(mark(stop).to_owned() + &entry), columns), false));
                stop += 1;
            }
            out.push((String::new(), false));
        }
        for name in ["Send", "Reject, only this time"] {
            if stop == self.at {
                cursor = out.len();
            }
            out.push((fit(&format!("{}[{name}]", mark(stop)), columns), false));
            stop += 1;
        }
        (out, cursor)
    }
}

/// The list of a field, if it has one.
fn options(field: &Value, titled: &str) -> Option<Vec<(Value, String)>> {
    let named = |o: &Value| {
        let value = o["const"].clone();
        let name = o["title"].as_str().or(value.as_str());
        let name = line(name.unwrap_or_default());
        (value, name)
    };
    if let Some(all) = field[titled].as_array() {
        return Some(all.iter().map(named).collect());
    }
    let all = field["enum"].as_array()?.iter();
    let name = |v: &Value| (v.clone(), line(v.as_str().unwrap_or_default()));
    Some(all.map(name).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> Form {
        Form::new(&json!({
            "type": "object",
            "required": ["a", "e"],
            "properties": {
                "a": {"type": "string", "title": "Name\u{1b}[2J", "maxLength": 3},
                "b": {"type": "integer", "minimum": 1, "default": 7},
                "c": {"type": "boolean"},
                "d": {"type": "array", "maxItems": 1, "items": {"anyOf": [
                    {"const": "x", "title": "Ex"}, {"const": "y", "title": "Why"}]}},
                "e": {"type": "string", "enum": ["red", "blue"], "default": "red"},
            },
        }))
        .unwrap()
    }
    fn press(form: &mut Form, keys: &str) -> Step {
        let mut last = Step::Stay;
        for c in keys.chars() {
            assert_eq!(last, Step::Stay);
            last = form.key(match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                '<' => KeyCode::Backspace,
                c => KeyCode::Char(c),
            });
        }
        last
    }

    #[test]
    fn a_form_is_filled_with_the_keyboard() {
        let mut form = form();
        assert!(form.content().unwrap_err().contains("is missing"));
        // Name, number, yes, no, x, y, red, blue, and the end.
        let step = press(&mut form, "o k\t<12\t \t\t \t\t\t \t\n");
        assert_eq!(step, Step::Send);
        let want = json!({"a": "o k", "b": 12, "c": true, "d": ["x"], "e": "blue"});
        assert_eq!(Value::from(form.content().unwrap()), want);
        let (rows, cursor) = form.rows(40);
        assert_eq!(rows[cursor].0, "> [Send]");
        let all: String = rows.iter().map(|(r, _)| format!("{r}\n")).collect();
        assert!(all.contains("Name [2J (required)\n  : o k\n"), "{all}");
        assert!(all.contains("( ) red\n  (x) blue"), "{all}");
        assert_eq!(press(&mut form, "\t\n"), Step::Reject);
    }

    #[test]
    fn a_wrong_value_says_where_it_is() {
        let wrong = |keys: &str| {
            let mut form = form();
            press(&mut form, keys);
            form.content().unwrap_err()
        };
        assert!(wrong("long").starts_with("Name [2J (required): out of"));
        assert_eq!(wrong("a\t<x"), "b: not a number");
        assert_eq!(wrong("a\t<0"), "b: out of its limits");
        assert_eq!(wrong("a\t\t\t\t \t "), "d: out of its limits");
        // A mark goes away with the same key.
        assert_eq!(wrong("a\t\t\t\t\t\t "), "e (required) is missing");
        let mut long = form();
        long.paste(&"word ".repeat(40));
        assert!(long.rows(20).0.iter().all(|(r, _)| r.len() <= 20));
        assert!(Form::new(&json!({"properties": {"a": {"type": "object"}}})).is_none());
        assert!(Form::new(&json!({"properties": {}})).is_some());
    }
}
