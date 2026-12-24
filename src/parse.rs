//! Splits a file into sections. In code a section is a function or type with the comment above it;
//! in a document it is the text under a heading.
use crate::text;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;
use tree_sitter::{Node, Parser};

#[derive(Default, Debug)]
pub struct Section {
    pub line: u32,
    /// The lines to read: from the comment above to the end.
    pub first: u32,
    pub last: u32,
    /// Trait this method implements, so it may be called without its name being near.
    pub implements: String,
    pub name: String,
    pub kind: &'static str,
    pub summary: String,
    pub weight: f64,
    pub terms: HashMap<String, f64>,
}

#[derive(Default, Debug)]
pub struct Parsed {
    pub sections: Vec<Section>,
    /// (name, kind, line) of every definition, including enum variants and fields.
    pub symbols: Vec<(String, &'static str, u32)>,
    /// name -> lines it appears on (comments and strings excluded where a real parser is used)
    pub mentions: HashMap<String, Vec<u32>>,
}

/// Tests repeat the words of what they test; the thing itself should come first.
const TEST_WEIGHT: f64 = 0.7;
pub const COMMIT: &str = "commit";
const DOC_SECTION_LINES: usize = 25;

impl Section {
    fn add(&mut self, text: &str, factor: f64) {
        text::words(text, |word, compound| {
            if word.len() <= 80 {
                *self.terms.entry(word).or_default() +=
                    if compound { factor * 1.5 } else { factor };
            }
        });
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn parse(path: &str, ext: &str, text: &str) -> Parsed {
    let mut parsed = match ext {
        "md" => document(text),
        "rs" | "py" => syntax_tree(ext, text).unwrap_or_else(|| by_regex(text)),
        _ => by_regex(text),
    };
    // File and directory names count a little for every section and a lot for the file itself.
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or("");
    let stem = file.rsplit_once('.').map_or(file, |x| x.0);
    let dir = parts.next().unwrap_or("");
    let is_test = path
        .split('/')
        .any(|p| matches!(p, "test" | "tests" | "benches" | "examples"))
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || stem.starts_with("test_");
    for s in &mut parsed.sections {
        s.add(stem, if s.kind == "file" { 6.0 } else { 2.0 });
        s.add(dir, 1.0);
        if is_test && ext != "md" {
            s.weight = s.weight.min(TEST_WEIGHT);
        }
    }
    if ext != "md" {
        parsed.symbols.push((stem.to_string(), "file", 1));
    }
    parsed
}

/// A commit message as a section of a file it touched.
pub fn commit(message: &str, files: usize) -> Section {
    let mut s = Section {
        line: 1,
        kind: COMMIT,
        summary: message.to_string(),
        weight: 1.0 / (files as f64).sqrt().max(1.0),
        ..Default::default()
    };
    s.add(message, 1.0);
    s
}

fn document(text: &str) -> Parsed {
    fn flush(
        parsed: &mut Parsed,
        title: &str,
        heading: &str,
        lines: (usize, usize),
        body: &mut Vec<&str>,
    ) {
        if !heading.is_empty() || body.iter().any(|l| !l.trim().is_empty()) {
            let mut s = Section {
                line: lines.0 as u32,
                first: lines.0 as u32,
                last: lines.1.max(lines.0) as u32,
                name: truncate(heading, 90),
                kind: "doc",
                weight: 1.0,
                ..Default::default()
            };
            s.add(title, 1.0);
            s.add(heading, 3.0);
            for line in body.iter() {
                s.add(line, 1.0);
            }
            s.summary = body
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            parsed.sections.push(s);
        }
        body.clear();
    }
    let mut parsed = Parsed::default();
    let (mut title, mut heading, mut start, mut body) = (String::new(), String::new(), 1, vec![]);
    for (i, line) in text.lines().enumerate() {
        let level = line.bytes().take_while(|b| *b == b'#').count();
        let is_heading = (1..=6).contains(&level) && line[level..].starts_with(' ');
        if is_heading || body.len() >= DOC_SECTION_LINES {
            flush(&mut parsed, &title, &heading, (start, i), &mut body);
            start = i + 1;
        }
        if is_heading {
            heading = line[level..].trim().to_string();
            if level == 1 {
                title = heading.clone();
            }
        } else {
            body.push(line);
        }
    }
    let end = text.lines().count();
    flush(&mut parsed, &title, &heading, (start, end), &mut body);
    parsed
}

// ---------- tree-sitter: Rust, Python ----------

struct Walker<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
    /// Lines that already belong to a section.
    covered: Vec<bool>,
    /// The trait of the `impl Trait for Type` being read.
    implementing: String,
    parsed: Parsed,
}

fn definition_kind(node_kind: &str) -> Option<&'static str> {
    Some(match node_kind {
        "function_item" | "function_definition" => "function",
        "function_signature_item" => "signature",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "union_item" => "union",
        "trait_item" => "trait",
        "const_item" | "static_item" => "const",
        "type_item" => "type",
        "macro_definition" => "macro",
        "class_definition" => "class",
        _ => return None,
    })
}

impl<'a> Walker<'a> {
    fn slice(&self, node: Node) -> &'a str {
        &self.text[node.byte_range()]
    }

    fn walk(&mut self, node: Node, scope: &str, in_test: bool) {
        let mut lead: Option<usize> = None; // first row of the comments / attributes right above
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        for child in children {
            let node_kind = child.kind();
            let row = child.start_position().row;
            if matches!(
                node_kind,
                "line_comment" | "block_comment" | "comment" | "attribute_item"
            ) {
                let about_file =
                    self.slice(child).starts_with("//!") || self.slice(child).starts_with("#!");
                if !about_file {
                    lead.get_or_insert(row);
                }
                continue;
            }
            let start = lead.take().unwrap_or(row);
            let comment = self.lines[start..row].join("\n");
            let in_test = in_test || comment.contains("#[test]") || comment.contains("cfg(test)");
            let name = child.child_by_field_name("name").map(|n| self.slice(n));
            if let (Some(kind), Some(name)) = (definition_kind(node_kind), name) {
                let line = row as u32 + 1;
                let end = child.end_position().row;
                self.parsed.symbols.push((name.to_string(), kind, line));
                // decorators belong to the definition they stand above
                let first = if node.kind() == "decorated_definition" {
                    node.start_position().row
                } else {
                    start
                };
                let mut s = Section {
                    line,
                    first: first as u32 + 1,
                    last: end as u32 + 1,
                    implements: self.implementing.clone(),
                    name: if scope.is_empty() {
                        name.to_string()
                    } else {
                        format!("{scope}::{name}")
                    },
                    kind,
                    weight: if in_test { TEST_WEIGHT } else { 1.0 },
                    summary: summarize(&comment),
                    ..Default::default()
                };
                s.add(name, 5.0);
                s.add(scope, 2.0);
                s.add(&comment, 2.5);
                if node_kind == "class_definition" {
                    // Methods are sections of their own; the class keeps its header and docstring.
                    s.add(&self.lines[row..=end.min(row + 6)].join("\n"), 1.0);
                    self.walk_body(child, name, in_test);
                } else {
                    s.add(self.slice(child), 1.0);
                    self.members(child);
                    if node_kind == "trait_item" {
                        self.walk_body(child, name, in_test);
                    }
                    self.covered[start..=end].fill(true);
                }
                self.covered[start..=row].fill(true);
                self.parsed.sections.push(s);
            } else if node_kind == "impl_item" {
                let target = child
                    .child_by_field_name("type")
                    .map_or("", |n| self.slice(n));
                self.covered[start..=row].fill(true);
                self.implementing = child
                    .child_by_field_name("trait")
                    .map_or("", |n| self.slice(n))
                    .split('<')
                    .next()
                    .and_then(|t| t.rsplit("::").next())
                    .unwrap_or("")
                    .to_string();
                self.walk_body(child, target.split('<').next().unwrap_or(""), in_test);
                self.implementing.clear();
            } else if node_kind == "mod_item" {
                self.walk_body(child, name.unwrap_or(""), in_test);
            } else if node_kind == "decorated_definition" {
                self.walk(child, scope, in_test);
            }
        }
    }

    fn walk_body(&mut self, node: Node, scope: &str, in_test: bool) {
        if let Some(body) = node.child_by_field_name("body") {
            self.walk(body, scope, in_test);
        }
    }

    /// Enum variants and fields have no section but can be found by name.
    fn members(&mut self, node: Node) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            let kind = match member.kind() {
                "enum_variant" => "variant",
                "field_declaration" => "field",
                _ => continue,
            };
            if let Some(name) = member.child_by_field_name("name") {
                self.parsed.symbols.push((
                    self.slice(name).to_string(),
                    kind,
                    member.start_position().row as u32 + 1,
                ));
            }
        }
    }

    fn mentions(&mut self, root: Node) {
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            if node.child_count() == 0 && node.kind().ends_with("identifier") {
                let name = self.slice(node);
                if name.len() >= 3 {
                    let line = node.start_position().row as u32 + 1;
                    let lines = self.parsed.mentions.entry(name.to_string()).or_default();
                    if lines.last() != Some(&line) {
                        lines.push(line);
                    }
                }
            }
            if cursor.goto_first_child() || cursor.goto_next_sibling() {
                continue;
            }
            loop {
                if !cursor.goto_parent() {
                    return;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }
}

/// First meaningful line of a comment.
fn summarize(comment: &str) -> String {
    comment
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(['/', '#', '*', '!', ' '])
                .trim_matches(['-', '=', ' '])
        })
        .find(|l| l.chars().filter(|c| c.is_alphabetic()).count() > 5 && !l.starts_with('['))
        .map_or(String::new(), |l| truncate(l, 140))
}

fn syntax_tree(ext: &str, text: &str) -> Option<Parsed> {
    let mut parser = Parser::new();
    let language = if ext == "rs" {
        tree_sitter_rust::LANGUAGE.into()
    } else {
        tree_sitter_python::LANGUAGE.into()
    };
    parser.set_language(&language).ok()?;
    let tree = parser.parse(text, None)?;
    // tree-sitter counts rows by '\n'; splitting the same way keeps the numbers equal
    let lines: Vec<&str> = text.split('\n').collect();
    let mut w = Walker {
        text,
        covered: vec![false; lines.len()],
        lines,
        implementing: String::new(),
        parsed: Parsed::default(),
    };
    w.walk(tree.root_node(), "", false);
    w.mentions(tree.root_node());
    // What no definition covers: the header comment and top-level script code.
    let rest: Vec<&str> = w
        .lines
        .iter()
        .zip(&w.covered)
        .filter(|(_, covered)| !**covered)
        .map(|(l, _)| *l)
        .collect();
    let is_header = |line: &&&str| {
        let l = line.trim();
        l.is_empty()
            || l.starts_with("//")
            || l.starts_with('#')
            || l.starts_with("\"\"\"")
            || ext == "py" && !l.starts_with("import") && !l.starts_with("from")
    };
    let header = rest.iter().take_while(is_header).count().min(40);
    let (header, body) = rest.split_at(header);
    let mut s = Section {
        line: 1,
        first: 1,
        last: text.lines().count() as u32,
        kind: "file",
        weight: 1.0,
        ..Default::default()
    };
    s.add(&header.join("\n"), 2.5);
    s.add(
        &body
            .iter()
            .filter(|l| !l.trim_start().starts_with("use "))
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
        1.0,
    );
    s.summary = summarize(&header.join("\n").replace("\"\"\"", ""));
    w.parsed.sections.push(s);
    Some(w.parsed)
}

// ---------- regular expression: shaders, C family, scripts ----------

static DEFINITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^[ \t]*(?:(?:struct|class|enum|interface|cbuffer|tbuffer|namespace|function|def)\s+([A-Za-z_][\w-]*)|(?:(?:pub|public|private|protected|internal|export|async|inline|static|precise|const|virtual)\s+)*[A-Za-z_][\w<>:,\[\]]*[ \t&*]+([A-Za-z_]\w*)\s*\([^;{}]*\)\s*(?:const\s*)?(?::\s*\w+\s*)?\{|([A-Za-z_]\w*)\s*\(\)\s*\{)",
    )
    .expect("valid pattern")
});
const KEYWORDS: [&str; 9] = [
    "if", "for", "while", "switch", "return", "else", "do", "catch", "using",
];

/// The line (from 1) where the braces opened at `row` close; without braces, the last line with text before `end`.
fn closing_line(lines: &[&str], row: usize, end: usize) -> usize {
    let (mut depth, mut opened) = (0, false);
    for (i, line) in lines.iter().enumerate().skip(row) {
        let code = line.split("//").next().unwrap_or("");
        for c in code.chars() {
            match c {
                '{' => (depth, opened) = (depth + 1, true),
                '}' => depth -= 1,
                _ => {}
            }
        }
        if opened && depth <= 0 {
            return i + 1;
        }
        if !opened && i + 1 >= end {
            break;
        }
    }
    let text = lines[row..end].iter().rposition(|l| !l.trim().is_empty());
    row + text.unwrap_or(0) + 1
}

fn by_regex(text: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let lines: Vec<&str> = text.lines().collect();
    let mut found: Vec<(usize, usize, &str)> = vec![]; // (row of the comment above, row, name)
    let (mut counted, mut row) = (0, 0);
    for m in DEFINITION.captures_iter(text) {
        let Some(name) = m.get(1).or(m.get(2)).or(m.get(3)) else {
            continue;
        };
        if KEYWORDS.contains(&name.as_str()) {
            continue;
        }
        row += text[counted..name.start()].matches('\n').count();
        counted = name.start();
        let mut lead = row;
        while lead > 0
            && ["//", "*", "/*", "#"]
                .iter()
                .any(|p| lines[lead - 1].trim_start().starts_with(p))
        {
            lead -= 1;
        }
        parsed
            .symbols
            .push((name.as_str().to_string(), "definition", row as u32 + 1));
        found.push((lead, row, name.as_str()));
    }
    let header = found.first().map_or(lines.len(), |f| f.0).min(lines.len());
    let mut s = Section {
        line: 1,
        first: 1,
        last: lines.len() as u32,
        kind: "file",
        weight: 1.0,
        ..Default::default()
    };
    s.add(&lines[..header].join("\n"), 1.5);
    s.summary = summarize(&lines[..header.min(30)].join("\n"));
    parsed.sections.push(s);
    for (i, (lead, row, name)) in found.iter().enumerate() {
        let end = found
            .get(i + 1)
            .map_or(lines.len(), |f| f.0)
            .max(row + 1)
            .min(lines.len());
        let comment = lines[*lead..*row].join("\n");
        let mut s = Section {
            line: *row as u32 + 1,
            first: *lead as u32 + 1,
            last: closing_line(&lines, *row, end) as u32,
            name: name.to_string(),
            kind: "definition",
            weight: 1.0,
            summary: summarize(&comment),
            ..Default::default()
        };
        s.add(name, 5.0);
        s.add(&comment, 2.5);
        s.add(&lines[*row..end].join("\n"), 1.0);
        parsed.sections.push(s);
    }
    for (i, line) in lines.iter().enumerate() {
        for name in text::identifiers(line)
            .filter(|n| n.len() >= 3 && !n.starts_with(|c: char| c.is_ascii_digit()))
        {
            let at = parsed.mentions.entry(name.to_string()).or_default();
            if at.last() != Some(&(i as u32 + 1)) {
                at.push(i as u32 + 1);
            }
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST: &str = "//! Writes packets.\nuse std::io;\n\n/// Writes the player's look.\n#[inline]\npub fn write(a: u8) {}\n\npub enum Request {\n    GameInput,\n}\n\nimpl Table {\n    fn handle(&self) { write(1); }\n}\n\n#[cfg(test)]\nmod t {\n    #[test]\n    fn tries() { write(2); }\n}\n";

    #[test]
    fn rust_sections_symbols_mentions() {
        let p = parse("src/packet.rs", "rs", RUST);
        let write = p.sections.iter().find(|s| s.name == "write").unwrap();
        assert_eq!(
            (write.line, write.summary.as_str()),
            (6, "Writes the player's look.")
        );
        assert!(write.terms.contains_key("look") && write.terms.contains_key("packet"));
        assert!(p.symbols.contains(&("GameInput".into(), "variant", 9)));
        assert!(p.symbols.contains(&("packet".into(), "file", 1)));
        assert!(p.sections.iter().any(|s| s.name == "Table::handle"));
        assert!(
            p.sections
                .iter()
                .find(|s| s.name == "t::tries")
                .unwrap()
                .weight
                < 1.0
        );
        assert_eq!(p.mentions["write"], [6, 13, 19]);
        assert_eq!(p.sections.last().unwrap().summary, "Writes packets.");
    }

    #[test]
    fn python_class_and_function() {
        let p = parse(
            "a/place.py",
            "py",
            "\"\"\"Places.\"\"\"\nimport os\n\nclass Place:\n    def build(self):\n        pass\n\n@d\ndef main():\n    pass\n",
        );
        let names: Vec<_> = p.sections.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"Place::build") && names.contains(&"Place") && names.contains(&"main"),
            "{names:?}"
        );
    }

    #[test]
    fn shader_and_document() {
        let p = parse(
            "s/sky.hlsl",
            "hlsl",
            "cbuffer C : register(b0) {\n};\n// fog density\nfloat3 FogAmount(float x)\n{\n  if (x > 0) { return x; }\n}\n",
        );
        assert!(
            p.symbols.iter().any(|s| s.0 == "FogAmount" && s.2 == 4),
            "{:?}",
            p.symbols
        );
        assert!(!p.symbols.iter().any(|s| s.0 == "if"));
        let p = parse(
            "p/PLAN.md",
            "md",
            "# Cedar\nintro\n## Light\nmorning, 28 degrees\n",
        );
        assert_eq!(p.sections[1].line, 3);
        assert!(
            p.sections[1].terms.contains_key("cedar")
                && p.sections[1].terms.contains_key("morning")
        );
    }

    #[test]
    fn broken_or_empty_files_do_not_panic() {
        for ext in ["rs", "py", "hlsl", "md"] {
            parse("x", ext, "");
            parse("x", ext, "fn (((\r\n}}} \u{feff} ğ impl { fn");
        }
    }
}
