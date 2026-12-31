//! Proof that two pieces of code are the same program text: the same syntax tree with the same
//! words, whatever the spaces, line breaks and comments.
//!
//! Comparing words alone is not enough. `return` before a line break ends a JavaScript statement,
//! and `(1,)` is not `(1)` in Python. The tree tells those apart. Without a clean parse there is
//! no proof.

use crate::lang::Lang;
use std::ops::Range;
use tree_sitter::{Node, Parser, Tree};

pub(crate) struct Code<'t> {
    family: &'static str,
    text: &'t str,
    tree: Tree,
}

/// Words that a comment may address to a tool, which changes what the code does.
const DIRECTIVES: &[&str] = &[
    "go:",
    "+build",
    "type:",
    "@ts-",
    "eslint",
    "oxlint",
    "biome-",
    "noqa",
    "pragma",
    "pylint",
    "mypy",
    "ruff",
    "@jsx",
    "istanbul",
    "c8 ",
    "v8 ",
    "vitest",
    "jest-",
    "webpack",
    "@vite",
    "coding:",
    "coding=",
    "swiftlint",
    "swift-tools",
    "swift-format",
    "clang-",
    "NOLINT",
    "nolint",
    "ktlint",
    "sourceMappingURL",
    "shellcheck",
    "frozen_string",
    "fmt:",
    "yapf",
    "isort",
    "sourcery",
    "#!",
    "<reference",
    "SAFETY",
];

/// Whether `text` holds a comment that a tool may obey.
pub(crate) fn directs(text: &str) -> bool {
    DIRECTIVES.iter().any(|word| text.contains(word))
}

impl<'t> Code<'t> {
    /// None when the grammar finds an error, since nothing is proven about such a file.
    pub(crate) fn parse(lang: &'static Lang, text: &'t str) -> Option<Self> {
        let mut parser = Parser::new();
        parser.set_language(&lang.language()).ok()?;
        let tree = parser.parse(text, None)?;
        (!tree.root_node().has_error()).then_some(Code { family: lang.family, text, tree })
    }

    /// The code in `span` as a comparable text, comments and layout left out. `renamed` gives
    /// words another spelling.
    pub(crate) fn shape(&self, span: Range<usize>, renamed: &dyn Fn(&str) -> Option<String>) -> String {
        let mut out = String::new();
        let mut node = self.tree.root_node();
        // The narrowest node around the span.
        while let Some(inner) = {
            let mut cursor = node.walk();
            node.children(&mut cursor).find(|n| n.start_byte() <= span.start && span.end <= n.end_byte())
        } {
            node = inner;
        }
        self.write(node, &span, renamed, &mut out);
        out
    }

    pub(crate) fn whole(&self) -> String {
        self.shape(0..self.text.len(), &|_| None)
    }

    fn write(&self, root: Node<'_>, span: &Range<usize>, renamed: &dyn Fn(&str) -> Option<String>, out: &mut String) {
        enum Step<'n> {
            Open(Node<'n>),
            Close,
        }
        let mut todo = vec![Step::Open(root)];
        while let Some(step) = todo.pop() {
            let node = match step {
                Step::Open(node) => node,
                Step::Close => {
                    out.push('\u{1d}');
                    continue;
                }
            };
            if node.end_byte() <= span.start || span.end <= node.start_byte() && node.start_byte() != node.end_byte() {
                continue;
            }
            let kind = node.kind();
            if kind.contains("comment") || self.optional(node) {
                continue;
            }
            let text = &self.text[node.byte_range()];
            out.push_str(&node.kind_id().to_string());
            out.push('\u{1f}');
            // Layout counts inside text, and a preprocessor line ends where its line ends.
            let interpolated = || {
                let mut cursor = node.walk();
                node.named_children(&mut cursor).any(|n| n.kind().contains("substitution") || n.kind().contains("interpolation"))
            };
            let verbatim = ["string", "char_literal", "character", "rune", "heredoc", "regex", "jsx_text", "raw_text", "preproc"]
                .iter()
                .any(|word| kind.contains(word))
                || node.child_count() == 0;
            if verbatim && (node.child_count() == 0 || !interpolated() || kind.contains("preproc")) {
                let plain = text.len() >= 2 && self.family == "js" && kind == "string" && !text.contains('\\');
                let inner = if plain { &text[1..text.len() - 1] } else { text };
                if plain && !inner.contains(['"', '\'']) {
                    out.push_str(inner);
                } else {
                    out.push_str(&renamed(text).unwrap_or_else(|| text.to_string()));
                }
                out.push('\u{1e}');
                continue;
            }
            if verbatim || kind.contains("template") {
                // The parts between the substitutions: some grammars give them no node.
                let mut at = node.start_byte();
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    out.push_str(&self.text[at..child.start_byte()]);
                    out.push('\u{1c}');
                    at = child.end_byte();
                }
                out.push_str(&self.text[at..node.end_byte()]);
            }
            todo.push(Step::Close);
            todo.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)).map(Step::Open));
        }
    }

    /// Punctuation that the tree already implies: a comma before a closing bracket, and in
    /// JavaScript the `;` that ends a statement.
    fn optional(&self, node: Node<'_>) -> bool {
        if node.child_count() != 0 || node.is_named() {
            return false;
        }
        let Some(parent) = node.parent() else { return false };
        match node.kind() {
            "," => {
                let mut after = node.next_sibling();
                while after.is_some_and(|n| n.kind().contains("comment")) {
                    after = after.and_then(|n| n.next_sibling());
                }
                parent.kind() != "token_tree"
                    && after.is_some_and(|n| matches!(n.kind(), ")" | "]" | "}" | ">"))
                    && node
                        .prev_named_sibling()
                        .is_some_and(|n| !n.kind().contains("comment") && node.prev_sibling().is_some_and(|p| p.id() == n.id()))
            }
            ";" => {
                self.family == "js"
                    && node.next_sibling().is_none()
                    && [
                        "expression_statement",
                        "return_statement",
                        "import_statement",
                        "export_statement",
                        "lexical_declaration",
                        "variable_declaration",
                        "throw_statement",
                    ]
                    .contains(&parent.kind())
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(path: &str, a: &str, b: &str) -> bool {
        let lang = crate::lang::for_path(path).unwrap();
        let shape = |text: &str| Code::parse(lang, text).map(|c| c.whole());
        let (a, b) = (shape(a), shape(b));
        a.is_some() && a == b
    }

    #[test]
    fn layout_and_comments_do_not_count() {
        assert!(same("a.ts", "const a = f(1, 'x')\n", "// note\nconst a = f(\n  1,\n  \"x\",\n);\n"));
        assert!(same("a.rs", "fn a() { b(1, 2) }\n", "fn a() {\n    // why\n    b(\n        1,\n        2,\n    )\n}\n"));
        assert!(same("a.py", "def a():\n    return [1, 2]\n", "def a():\n    return [\n        1,\n        2,\n    ]\n"));
        assert!(same("a.go", "package a\nfunc b() { c() }\n", "package a\n\nfunc b() {\n\tc()\n}\n"));
    }

    #[test]
    fn the_same_words_in_another_program_differ() {
        assert!(!same("a.js", "function a() { return\nb }\n", "function a() { return b }\n"));
        assert!(!same("a.py", "a = (1,)\n", "a = (1)\n"));
        assert!(!same("a.rs", "fn a() { b((1,)) }\n", "fn a() { b((1)) }\n"));
        assert!(!same("a.py", "if a:\n    b()\n    c()\n", "if a:\n    b()\nc()\n"));
        assert!(!same("a.js", "a = [1,,]\n", "a = [1,]\n"));
        assert!(!same("a.ts", "const a = 1\n", "let a = 1\n"));
        assert!(!same("a.js", "a = b ? c : d\n", "a = b ? d : c\n"));
    }

    #[test]
    fn spaces_inside_text_count() {
        for (path, a, b) in [
            ("a.js", "a = ' '\n", "a = '  '\n"),
            ("a.js", "a = `${b} ${c}`\n", "a = `${b}  ${c}`\n"),
            ("a.js", "a = 'b'\n", "a = `b`\n"),
            ("a.tsx", "const a = <p>b c</p>\n", "const a = <p>b  c</p>\n"),
            ("a.py", "a = ' '\n", "a = '  '\n"),
            ("a.py", "a = f'{b} {c}'\n", "a = f'{b}  {c}'\n"),
            ("a.rs", "const A: &str = \" \";\n", "const A: &str = \"  \";\n"),
            ("a.go", "package a\nvar b = ` `\n", "package a\nvar b = `  `\n"),
            ("a.swift", "let a = \" \"\n", "let a = \"  \"\n"),
            ("a.kt", "val a = \" \"\n", "val a = \"  \"\n"),
            ("a.java", "class A { String b = \" \"; }\n", "class A { String b = \"  \"; }\n"),
        ] {
            assert!(!same(path, a, b), "{path}: {a}");
        }
    }

    #[test]
    fn broken_code_proves_nothing() {
        assert!(!same("a.rs", "fn a( {\n", "fn a( {\n"));
    }
}
