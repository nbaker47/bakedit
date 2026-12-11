//! Go template / Helm chart template scanner.
//!
//! Helm templates mix Go `text/template` actions (`{{ ... }}`, `{{- ... -}}`,
//! `{{/* ... */}}`) with YAML. Passing the raw file straight to `tree-sitter-yaml`
//! breaks YAML parsing whenever a template directive sits on its own line (`{{- if ... }}`)
//! or spans a mapping value.
//!
//! Instead, [`scan`] splits the source in a single linear pass into:
//!
//! * Highlight spans for every Go template action (comments, delimiters, keywords,
//!   functions, variables, field chains, strings, numbers, operators).
//! * The complementary byte [`Range`]s outside `{{ ... }}`, which the highlighter feeds to
//!   `tree-sitter-yaml` via `Parser::set_included_ranges` (and YAML in turn injects embedded
//!   languages such as Bash into `script: |` blocks, clipped to those same ranges).

use tree_sitter::{Point, Range};

use crate::capture::{self, CaptureId};
use crate::highlight::Collected;

/// Go `text/template` keywords.
const KEYWORDS: &[&str] = &[
    "if", "else", "end", "range", "with", "define", "template", "block", "nil", "break",
    "continue",
];

/// Well-known Go template, Helm, and Sprig built-in functions.
///
/// Any identifier in command position (right after `{{`, `|`, `(`, or a control keyword)
/// is also highlighted as a function; this table catches functions passed as arguments or
/// chained inside expressions.
const BUILTIN_FUNCTIONS: &[&str] = &[
    // Go text/template builtins
    "and",
    "call",
    "html",
    "index",
    "slice",
    "js",
    "len",
    "not",
    "or",
    "print",
    "printf",
    "println",
    "urlquery",
    "eq",
    "ne",
    "lt",
    "le",
    "gt",
    "ge",
    // Helm builtins
    "include",
    "tpl",
    "required",
    "lookup",
    "toYaml",
    "fromYaml",
    "fromYamlArray",
    "toJson",
    "fromJson",
    "fromJsonArray",
    "toToml",
    "fromToml",
    // Common Sprig functions
    "default",
    "empty",
    "coalesce",
    "all",
    "any",
    "compact",
    "mustCompact",
    "ternary",
    "indent",
    "nindent",
    "quote",
    "squote",
    "cat",
    "trim",
    "trimAll",
    "trimSuffix",
    "trimPrefix",
    "upper",
    "lower",
    "title",
    "untitle",
    "repeat",
    "substr",
    "nospace",
    "trunc",
    "abbrev",
    "replace",
    "plural",
    "snakecase",
    "camelcase",
    "kebabcase",
    "contains",
    "hasPrefix",
    "hasSuffix",
    "split",
    "splitList",
    "join",
    "sortAlpha",
    "regexMatch",
    "regexFind",
    "regexFindAll",
    "regexReplaceAll",
    "regexSplit",
    "b64enc",
    "b64dec",
    "sha1sum",
    "sha256sum",
    "adler32sum",
    "list",
    "first",
    "rest",
    "last",
    "initial",
    "append",
    "prepend",
    "concat",
    "reverse",
    "uniq",
    "without",
    "has",
    "dict",
    "get",
    "set",
    "unset",
    "hasKey",
    "pluck",
    "dig",
    "merge",
    "mustMerge",
    "mergeOverwrite",
    "mustMergeOverwrite",
    "keys",
    "pick",
    "omit",
    "values",
    "deepCopy",
    "toString",
    "toStrings",
    "int",
    "int64",
    "float64",
    "atoi",
    "add",
    "sub",
    "mul",
    "div",
    "mod",
    "max",
    "min",
    "until",
    "untilStep",
    "seq",
    "now",
    "date",
    "dateModify",
    "fail",
    "kindIs",
    "kindOf",
    "typeIs",
    "typeOf",
    "semver",
    "semverCompare",
    "genCA",
    "genSignedCert",
    "genSelfSignedCert",
    "derivePassword",
    "randAlphaNum",
    "randAlpha",
    "randNumeric",
];

/// Cached capture IDs used by the Helm scanner.
struct Captures {
    comment: Option<CaptureId>,
    keyword: Option<CaptureId>,
    boolean: Option<CaptureId>,
    function: Option<CaptureId>,
    operator: Option<CaptureId>,
    property: Option<CaptureId>,
    ty: Option<CaptureId>,
    variable: Option<CaptureId>,
    string: Option<CaptureId>,
    number: Option<CaptureId>,
    bracket: Option<CaptureId>,
}

impl Captures {
    fn new() -> Self {
        Self {
            comment: capture::intern("comment"),
            keyword: capture::intern("keyword"),
            boolean: capture::intern("boolean"),
            function: capture::intern("function"),
            operator: capture::intern("operator"),
            property: capture::intern("property"),
            ty: capture::intern("type"),
            variable: capture::intern("variable"),
            string: capture::intern("string"),
            number: capture::intern("number"),
            bracket: capture::intern("punctuation.bracket"),
        }
    }
}

/// Scan `text` for Go template actions (`{{ ... }}`), returning:
///
/// 1. Highlight spans for all template tokens (at `depth: 0`).
/// 2. The complementary byte [`Range`]s outside `{{ ... }}` for the host YAML parser.
pub(crate) fn scan(text: &str) -> (Vec<Collected>, Vec<Range>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let captures = Captures::new();
    let mut spans = Vec::new();
    let mut host_ranges = Vec::new();

    let mut pos = 0usize;
    let mut point = Point::new(0, 0);
    let mut host_start = 0usize;
    let mut host_start_point = Point::new(0, 0);

    while pos < len {
        if pos + 1 < len && bytes[pos] == b'{' && bytes[pos + 1] == b'{' {
            if pos > host_start {
                host_ranges.push(Range {
                    start_byte: host_start,
                    end_byte: pos,
                    start_point: host_start_point,
                    end_point: point,
                });
            }
            let action_start = pos;
            let action_end = find_action_end(bytes, action_start);
            highlight_action(text, action_start, action_end, &captures, &mut spans);
            point = advance_point(bytes, pos, action_end, point);
            pos = action_end;
            host_start = pos;
            host_start_point = point;
        } else {
            point = step_point(bytes[pos], point);
            pos += 1;
        }
    }

    if len > host_start {
        host_ranges.push(Range {
            start_byte: host_start,
            end_byte: len,
            start_point: host_start_point,
            end_point: point,
        });
    }

    (spans, host_ranges)
}

/// Advance a tree-sitter [`Point`] across a single byte.
#[inline]
fn step_point(b: u8, mut pt: Point) -> Point {
    if b == b'\n' {
        pt.row += 1;
        pt.column = 0;
    } else {
        pt.column += 1;
    }
    pt
}

/// Advance a tree-sitter [`Point`] from `from` to `to`.
fn advance_point(bytes: &[u8], from: usize, to: usize, mut pt: Point) -> Point {
    for &b in &bytes[from..to] {
        pt = step_point(b, pt);
    }
    pt
}

/// Find the byte offset immediately after the closing `}}` of the template action starting
/// at `start` (which points at `{{`). Respects comments (`/* ... */`), quoted strings, and
/// raw backtick strings. If unclosed, returns `bytes.len()`.
fn find_action_end(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 2;
    if i < len && bytes[i] == b'-' {
        i += 1;
    }
    // Skip whitespace to check for a Go template comment `{{/* ... */}}` or `{{- /* ... */ -}}`.
    let mut k = i;
    while k < len && matches!(bytes[k], b' ' | b'\t' | b'\r' | b'\n') {
        k += 1;
    }
    if k + 1 < len && bytes[k] == b'/' && bytes[k + 1] == b'*' {
        k += 2;
        while k + 1 < len {
            if bytes[k] == b'*' && bytes[k + 1] == b'/' {
                k += 2;
                while k < len && matches!(bytes[k], b' ' | b'\t' | b'\r' | b'\n') {
                    k += 1;
                }
                if k < len && bytes[k] == b'-' {
                    k += 1;
                }
                if k + 1 < len && bytes[k] == b'}' && bytes[k + 1] == b'}' {
                    return k + 2;
                }
                return k;
            }
            k += 1;
        }
        return len;
    }

    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'`' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'`' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'\'' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'}' if i + 1 < len && bytes[i + 1] == b'}' => {
                return i + 2;
            }
            _ => i += 1,
        }
    }
    len
}

fn push(spans: &mut Vec<Collected>, start: usize, end: usize, capture: Option<CaptureId>) {
    if start < end {
        if let Some(capture) = capture {
            spans.push(Collected {
                start: start as u32,
                end: end as u32,
                depth: 0,
                capture,
            });
        }
    }
}

/// Tokenize one Go template action `text[start..end]` and append its highlight spans.
fn highlight_action(
    text: &str,
    start: usize,
    end: usize,
    c: &Captures,
    spans: &mut Vec<Collected>,
) {
    let bytes = text.as_bytes();
    if end - start < 2 {
        return;
    }

    // Opening delimiter: `{{` or `{{-`
    let mut inner_start = start + 2;
    if inner_start < end && bytes[inner_start] == b'-' {
        inner_start += 1;
    }

    // Closing delimiter: `}}` or `-}}`
    let mut inner_end = end;
    if inner_end >= inner_start + 2
        && bytes[inner_end - 2] == b'}'
        && bytes[inner_end - 1] == b'}'
    {
        inner_end -= 2;
        if inner_end > inner_start && bytes[inner_end - 1] == b'-' {
            inner_end -= 1;
        }
    }

    // Comment action: `{{/* ... */}}` or `{{- /* ... */ -}}`
    let trimmed = text[inner_start..inner_end].trim_start();
    if trimmed.starts_with("/*") {
        push(spans, start, end, c.comment);
        return;
    }

    push(spans, start, inner_start, c.operator);

    let mut i = inner_start;
    // Track whether the next bare identifier is in command/function position.
    let mut expect_command = true;

    while i < inner_end {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Double-quoted string
        if b == b'"' {
            let s = i;
            i += 1;
            while i < inner_end {
                if bytes[i] == b'\\' && i + 1 < inner_end {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            push(spans, s, i, c.string);
            expect_command = false;
            continue;
        }

        // Raw backtick string
        if b == b'`' {
            let s = i;
            i += 1;
            while i < inner_end {
                if bytes[i] == b'`' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push(spans, s, i, c.string);
            expect_command = false;
            continue;
        }

        // Rune literal
        if b == b'\'' {
            let s = i;
            i += 1;
            while i < inner_end {
                if bytes[i] == b'\\' && i + 1 < inner_end {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            push(spans, s, i, c.string);
            expect_command = false;
            continue;
        }

        // Pipeline operator or assignment (`|`, `:=`, `=`, `,`)
        if b == b'|' {
            push(spans, i, i + 1, c.operator);
            i += 1;
            expect_command = true;
            continue;
        }
        if b == b':' && i + 1 < inner_end && bytes[i + 1] == b'=' {
            push(spans, i, i + 2, c.operator);
            i += 2;
            expect_command = true;
            continue;
        }
        if b == b'=' {
            push(spans, i, i + 1, c.operator);
            i += 1;
            expect_command = true;
            continue;
        }
        if b == b',' {
            push(spans, i, i + 1, c.operator);
            i += 1;
            continue;
        }

        // Parentheses
        if b == b'(' {
            push(spans, i, i + 1, c.bracket);
            i += 1;
            expect_command = true;
            continue;
        }
        if b == b')' {
            push(spans, i, i + 1, c.bracket);
            i += 1;
            expect_command = false;
            continue;
        }

        // Variable (`$`, `$foo`, `$ctx.Values.bar`)
        if b == b'$' {
            let s = i;
            i += 1;
            while i < inner_end && is_ident_continue(bytes[i]) {
                i += 1;
            }
            push(spans, s, i, c.ty);
            i = scan_field_chain(bytes, i, inner_end, c, spans, false);
            expect_command = false;
            continue;
        }

        // Field chain (`.`, `.Values.image.tag`, `.Release.Name`)
        if b == b'.' {
            let next = scan_field_chain(bytes, i, inner_end, c, spans, true);
            if next == i {
                // Lone `.` (current context)
                push(spans, i, i + 1, c.ty);
                i += 1;
            } else {
                i = next;
            }
            expect_command = false;
            continue;
        }

        // Number literal (including signed numbers like `-1`)
        if b.is_ascii_digit()
            || ((b == b'-' || b == b'+') && i + 1 < inner_end && bytes[i + 1].is_ascii_digit())
        {
            let s = i;
            i += 1;
            while i < inner_end
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            push(spans, s, i, c.number);
            expect_command = false;
            continue;
        }

        // Identifier: keyword, boolean, builtin/command function, or variable
        if is_ident_start(b) {
            let s = i;
            i += 1;
            while i < inner_end && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let word = &text[s..i];
            if KEYWORDS.contains(&word) {
                push(spans, s, i, c.keyword);
                expect_command = matches!(word, "if" | "else" | "range" | "with");
            } else if word == "true" || word == "false" {
                push(spans, s, i, c.boolean);
                expect_command = false;
            } else if expect_command || BUILTIN_FUNCTIONS.contains(&word) {
                push(spans, s, i, c.function);
                expect_command = false;
            } else {
                push(spans, s, i, c.variable);
                expect_command = false;
            }
            continue;
        }

        i += 1;
    }

    if inner_end < end {
        push(spans, inner_end, end, c.operator);
    }
}

/// Scan `.Field1.Field2...` starting at `pos` (where `bytes[pos] == b'.'`).
/// Returns the new byte offset (equal to `pos` if `pos` is a lone `.`).
fn scan_field_chain(
    bytes: &[u8],
    mut pos: usize,
    limit: usize,
    c: &Captures,
    spans: &mut Vec<Collected>,
    highlight_root_as_type: bool,
) -> usize {
    let mut first = true;
    while pos < limit && bytes[pos] == b'.' {
        let field_start = pos + 1;
        if field_start >= limit || !is_ident_start(bytes[field_start]) {
            break;
        }
        let mut field_end = field_start + 1;
        while field_end < limit && is_ident_continue(bytes[field_end]) {
            field_end += 1;
        }
        push(spans, pos, field_start, c.operator);
        let cap = if first && highlight_root_as_type {
            c.ty
        } else {
            c.property
        };
        push(spans, field_start, field_end, cap);
        pos = field_end;
        first = false;
    }
    pos
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
