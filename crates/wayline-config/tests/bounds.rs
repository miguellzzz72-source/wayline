//! REQ: OPS-005, CLU-003 — reading a configuration has a bounded depth, whatever its shape.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::path::Path;

use wayline_config::{Loader, MAX_LEVELS, MAX_NAME_PARTS, MAX_NESTING, TooDeep, check_depth};
use toml::de::{DeTable, DeValue};

/// A dotted name of `parts` parts.
fn name(part: &str, parts: usize) -> String {
    vec![part; parts].join(".")
}

/// The deepest text the limits allow: arrays of tables named by headers of up to the most parts,
/// then, under a name of the most parts, the most inline tables inside one another, each under a
/// name of the most parts.
fn deepest() -> String {
    let mut text = String::new();
    for parts in 1..=MAX_NAME_PARTS {
        let _ = writeln!(text, "[[{}]]", name("h", parts));
    }
    let open = format!("{{{}=", name("c", MAX_NAME_PARTS));
    let _ = writeln!(
        text,
        "{} = {}1{}",
        name("b", MAX_NAME_PARTS),
        open.repeat(MAX_NESTING),
        "}".repeat(MAX_NESTING)
    );
    text
}

/// How many tables and arrays deep a value goes.
fn levels(value: &DeValue<'_>) -> usize {
    match value {
        DeValue::Table(t) => 1 + levels_of(t),
        DeValue::Array(a) => 1 + a.iter().map(|v| levels(v.get_ref())).max().unwrap_or(0),
        _ => 0,
    }
}

fn levels_of(table: &DeTable<'_>) -> usize {
    table
        .iter()
        .map(|(_, v)| levels(v.get_ref()))
        .max()
        .unwrap_or(0)
}

/// REQ: OPS-005 — a name and a value at the limits are read; one more is refused, with the line.
#[test]
fn ops_005_the_limits_on_depth_are_exact() {
    let at = MAX_NAME_PARTS;
    for (text, over) in [
        (
            format!("{} = 1\n", name("a", at)),
            format!("{} = 1\n", name("a", at + 1)),
        ),
        (
            format!("[{}]\n", name("a", at)),
            format!("[{}]\n", name("a", at + 1)),
        ),
        (
            format!("[[{}]]\n", name("a", at)),
            format!("[[{}]]\n", name("a", at + 1)),
        ),
        (
            format!("x = {{ {} = 1 }}\n", name("a", at)),
            format!("x = {{ {} = 1 }}\n", name("a", at + 1)),
        ),
    ] {
        assert_eq!(check_depth(&text), Ok(()), "{text}");
        assert_eq!(check_depth(&over), Err(TooDeep::Name { line: 1 }), "{over}");
    }
    let arrays = |n: usize| format!("a = 1\nx = {}{}\n", "[".repeat(n), "]".repeat(n));
    let tables = |n: usize| format!("a = 1\nx = {}1{}\n", "{y=".repeat(n), "}".repeat(n));
    for nested in [arrays, tables] {
        assert_eq!(check_depth(&nested(MAX_NESTING)), Ok(()));
        assert_eq!(
            check_depth(&nested(MAX_NESTING + 1)),
            Err(TooDeep::Value { line: 2 })
        );
        // However far past the limit, closed or not: an answer, not a deeper reading.
        assert!(check_depth(&nested(200_000)).is_err());
    }
    assert!(check_depth(&"x = [".repeat(200_000)).is_err());
}

/// REQ: OPS-005 — only what the parser reads as structure counts: brackets and dots in strings,
/// comments and quoted names do not, nor do dots in numbers and times, or things side by side.
#[test]
fn ops_005_strings_comments_and_quoted_names_add_no_depth() {
    let dots = "a.".repeat(200);
    let open = "[{".repeat(200);
    for text in [
        format!("x = \"{open} {dots}\"\n"),
        format!("x = '{open} {dots}'\n"),
        format!("x = \"\"\"\n{open}\n[{dots}a]\n\"\"\"\n"),
        format!("x = '''\n{open}\n[{dots}a]\n'''\n"),
        format!("x = \"a \\\" {open}\"\ny = 1\n"),
        format!("# {open}\n# [{dots}a]\nx = 1 # {open} {dots}\n"),
        format!("\"{dots}a\" = 1\n'{dots}a'.b = 2\n[\"{dots}a\".c]\n"),
        format!("x = [{}]\n", vec!["1.5"; 500].join(", ")),
        format!("x = [{}]\n", vec!["[{ a.b = 1.5 }]"; 500].join(", ")),
        "x = 1979-05-27T07:32:00.999999-07:00\ny = -1.5e-3\n".repeat(50),
        (0..500).fold(String::new(), |mut all, i| {
            let _ = writeln!(all, "[[t{i}.u.v]]\nk.l.m = 1");
            all
        }),
    ] {
        let start: String = text.chars().take(60).collect();
        assert_eq!(check_depth(&text), Ok(()), "{start}");
    }
}

/// REQ: OPS-005 — anything the configuration's schema describes can be written within the limits,
/// as one dotted name or as one inline value, with room to spare.
#[test]
fn ops_005_the_limits_are_above_what_the_schema_can_hold() {
    /// The longest chain of key names, and the most tables and arrays inside one another.
    fn walk<'a>(
        node: &'a serde_json::Value,
        defs: &'a serde_json::Map<String, serde_json::Value>,
        seen: &mut Vec<&'a str>,
        (names, nesting): (usize, usize),
        most: &mut (usize, usize),
    ) {
        *most = (most.0.max(names), most.1.max(nesting));
        if let Some(to) = node["$ref"].as_str().and_then(|r| r.rsplit('/').next())
            && !seen.contains(&to)
        {
            seen.push(to);
            walk(&defs[to], defs, seen, (names, nesting), most);
            seen.pop();
        }
        for any in ["anyOf", "oneOf", "allOf"] {
            for sub in node[any].as_array().into_iter().flatten() {
                walk(sub, defs, seen, (names, nesting), most);
            }
        }
        let under = node["properties"]
            .as_object()
            .into_iter()
            .flat_map(serde_json::Map::values)
            .chain(Some(&node["additionalProperties"]).filter(|v| v.is_object()));
        for sub in under {
            walk(sub, defs, seen, (names + 1, nesting + 1), most);
        }
        if node["items"].is_object() {
            walk(&node["items"], defs, seen, (names, nesting + 1), most);
        }
    }
    let schema = serde_json::to_value(wayline_config::json_schema()).unwrap();
    let defs = schema["$defs"].as_object().unwrap();
    let mut most = (0, 0);
    walk(&schema, defs, &mut Vec::new(), (0, 0), &mut most);
    let (names, nesting) = most;
    assert!(
        names >= 4 && nesting >= 5,
        "the schema was not read: {most:?}"
    );
    assert!(names + 2 <= MAX_NAME_PARTS, "{names} names");
    assert!(nesting + 4 <= MAX_NESTING, "{nesting} deep");
}

/// REQ: OPS-005 — every TOML file that comes with the project is far inside the limits.
#[test]
fn ops_005_the_shipped_files_are_within_the_limits() {
    fn walk(dir: &Path, seen: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, seen);
            } else if path.extension().is_some_and(|e| e == "toml") {
                let text = std::fs::read_to_string(&path).unwrap();
                assert_eq!(check_depth(&text), Ok(()), "{}", path.display());
                let (tree, _) = DeTable::parse_recoverable(&text);
                // A sixth of what is allowed, at least.
                assert!(
                    levels_of(tree.get_ref()) < MAX_LEVELS / 6,
                    "{}",
                    path.display()
                );
                *seen += 1;
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut seen = 0;
    for dir in ["presets", "deploy", "docs", "bench", "crates"] {
        walk(&root.join(dir), &mut seen);
    }
    assert!(seen > 10, "only {seen} files found");
}

/// REQ: OPS-005 — whatever a text holds, TOML or not, one that is accepted gives a tree of at most
/// `MAX_LEVELS` levels under its own table (the parser builds a tree from a text with errors too,
/// before it reports them).
#[test]
fn ops_005_an_accepted_text_gives_no_deeper_tree_than_the_limit() {
    let long = name("k", MAX_NAME_PARTS);
    let half = name("m", MAX_NAME_PARTS / 2);
    let pieces: Vec<String> = [
        format!("{{{long}="),
        format!("{{ {half} = "),
        format!("{long} = "),
        format!(" {half} "),
        format!("[{long}]\n"),
        format!("[[{long}]]\n"),
        format!("[[{half}]]\n"),
        format!("[{half}"),
    ]
    .into_iter()
    .chain(
        [
            "{", "{", "{", "}", "}", "[", "[", "]", "[[", "]]", "=", "==", ",", ".", "a", " ",
            "\n", "\"s\"", "\"", "'", "#", "1",
        ]
        .map(str::to_owned),
    )
    .collect();
    // A fixed sequence of choices (xorshift), so a failure repeats.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % below as u64).unwrap()
    };
    let (mut accepted, mut most) = (0, 0);
    for _ in 0..6_000 {
        let mut text = String::new();
        for _ in 0..next(60) {
            text.push_str(&pieces[next(pieces.len())]);
        }
        if check_depth(&text).is_err() {
            continue;
        }
        accepted += 1;
        let (tree, _) = DeTable::parse_recoverable(&text);
        let deep = levels_of(tree.get_ref());
        assert!(deep <= MAX_LEVELS, "{deep} levels from {text:?}");
        most = most.max(deep);
    }
    assert!(accepted > 1_000, "only {accepted} accepted");
    assert!(most > 2 * MAX_NAME_PARTS, "the deepest tried was {most}");
    // And the deepest that can be written on purpose.
    let text = deepest();
    assert_eq!(check_depth(&text), Ok(()));
    let (tree, errors) = DeTable::parse_recoverable(&text);
    assert!(errors.is_empty(), "{errors:?}");
    let deep = levels_of(tree.get_ref());
    assert!(
        (MAX_LEVELS - 2 * MAX_NAME_PARTS..=MAX_LEVELS).contains(&deep),
        "{deep}"
    );
}

/// REQ: OPS-005 — the deepest text the limits allow is read on half the stack a worker thread has:
/// parsed, merged, read by serde, written out as JSON and freed.
#[test]
fn ops_005_the_deepest_accepted_text_fits_half_a_worker_stack() {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let text = deepest();
            // A second shape: tables only, so that two layers of it merge all the way down.
            let open = format!("{{{}=", name("c", MAX_NAME_PARTS));
            let tables = format!(
                "[{}]\n{} = {}1{}\n",
                name("h", MAX_NAME_PARTS),
                name("b", MAX_NAME_PARTS),
                open.repeat(MAX_NESTING),
                "}".repeat(MAX_NESTING)
            );
            for text in [text, tables] {
                // Not a configuration: the loader reads and merges all of it, then says so.
                let loaded = Loader::new()
                    .toml_str("one", text.clone())
                    .toml_str("two", text.clone())
                    .env(Vec::<(String, String)>::new())
                    .load();
                assert!(loaded.is_err());
                let table: toml::Table = text.parse().unwrap();
                let again: toml::Table = wayline_config::deserialize_table(table.clone()).unwrap();
                assert_eq!(table, again);
                let json = serde_json::to_value(&table).unwrap();
                drop(json.to_string());
                drop(toml::to_string(&again).unwrap());
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// `levels` inline tables, each opened under a key of `parts` dotted names, as the value of `x`.
fn nested(levels: usize, parts: usize) -> String {
    let open = format!("{{{}=", vec!["a"; parts].join("."));
    format!("{}1{}", open.repeat(levels), "}".repeat(levels))
}

/// What loading says, on a thread with the stack a worker thread has.
fn refusal(loader: impl FnOnce() -> Loader + Send + 'static) -> String {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let errors = loader().load().expect_err("refused");
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap()
        .join()
        .expect("the load ends with an answer")
}

/// REQ: OPS-005, CLU-003 — a file whose tables are nested beyond the limit is an ordinary error.
#[test]
fn ops_005_a_file_nested_beyond_the_limit_is_an_error() {
    for (levels, parts) in [(40, 78), (79, 79)] {
        let said = refusal(move || {
            Loader::new()
                .toml_str("t.toml", format!("x={}\n", nested(levels, parts)))
                .env(Vec::<(String, String)>::new())
        });
        assert!(said.contains("t.toml") && said.contains("nested"), "{said}");
    }
}

/// REQ: OPS-005 — the same for a list given in an environment variable.
#[test]
fn ops_005_an_environment_list_nested_beyond_the_limit_is_an_error() {
    let value = format!("[{}]", nested(40, 78));
    let said = refusal(move || Loader::new().env([("WAYLINE_ACCESS_ALLOWED_NETWORKS", value)]));
    assert!(
        said.contains("WAYLINE_ACCESS_ALLOWED_NETWORKS") && said.contains("nested"),
        "{said}"
    );
}
