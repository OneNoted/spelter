//! Guess whether a source edit changed only Worker handler bodies or
//! `#[cfg(test)]` blocks, so local `dev` can serve the rebuilt module
//! before the native program has been rebuilt too.
//!
//! This is a hint and not a proof. It reads source text: it replaces every
//! eligible handler or test body with `{}` and asks that the rest of the
//! file be identical. It cannot see what a macro in a body expands to, or
//! every way a function is reached. So nothing depends on it being right:
//! the program is always rebuilt and run afterwards, and what it says
//! replaces what was served wherever the two differ. A wrong "yes" costs a
//! second reload a moment later, and a wrong "no" costs a slower one.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// The workspace's `.rs` files as they were at one moment: when the last
/// build that succeeded began, or when the one now starting begins.
#[derive(PartialEq, Eq)]
pub(super) struct Snapshot {
    files: BTreeMap<PathBuf, String>,
}

impl Snapshot {
    pub(super) fn capture<'a>(roots: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut files = BTreeMap::new();
        for root in roots {
            let src = root.join("src");
            if src.is_dir() {
                collect_rs(&src, &mut files);
            }
        }
        Self { files }
    }

    /// True if, between this snapshot and `next`, every difference in the
    /// source lies strictly inside an uncalled Worker handler body or a
    /// `#[cfg(test)]` block, and a `.rs` file that was already there is
    /// all that `changed` names.
    ///
    /// Both sides are snapshots, never the disk: the files can change
    /// again while a build runs, and a comparison with whatever is there
    /// afterwards would call the next edit no edit at all.
    pub(super) fn is_handler_only_to(&self, next: &Snapshot, changed: &[PathBuf]) -> bool {
        if changed.is_empty() {
            return false;
        }
        if self.files.len() != next.files.len() {
            return false;
        }
        for path in changed {
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                return false;
            }
            let (Some(old), Some(new)) = (self.find(path), next.find(path)) else {
                return false;
            };
            if !handler_only_diff(old, new) {
                return false;
            }
        }
        // What the watcher named is not trusted to be all that changed.
        self.files.iter().all(|(path, old)| {
            next.files
                .get(path)
                .is_some_and(|new| old == new || handler_only_diff(old, new))
        })
    }

    fn find(&self, path: &Path) -> Option<&str> {
        if let Some(text) = self.files.get(path) {
            return Some(text);
        }
        let canonical = path.canonicalize().ok()?;
        self.files.get(&canonical).map(String::as_str)
    }
}

fn collect_rs(dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let key = path.canonicalize().unwrap_or(path);
            out.insert(key, text);
        }
    }
}

struct Block {
    /// Byte range strictly inside `{ ... }`.
    body: Range<usize>,
    /// Function name for a handler block, or `None` for a `#[cfg(test)]` block.
    handler_name: Option<String>,
}

/// True if every difference between `old` and `new` lies strictly inside
/// Worker handler bodies (not called from non-test code) or `#[cfg(test)]`
/// blocks, without introducing `#[cfg` or macro file includes.
pub(super) fn handler_only_diff(old: &str, new: &str) -> bool {
    if old == new {
        return true;
    }
    let Some(old_blocks) = find_skippable_blocks(old) else {
        return false;
    };
    let Some(new_blocks) = find_skippable_blocks(new) else {
        return false;
    };
    if old_blocks.len() != new_blocks.len() {
        return false;
    }
    let old_skel = skeleton(old, &old_blocks);
    let new_skel = skeleton(new, &new_blocks);
    if old_skel != new_skel {
        return false;
    }
    for (ob, nb) in old_blocks.iter().zip(&new_blocks) {
        if ob.handler_name != nb.handler_name {
            return false;
        }
        let old_body = &old[ob.body.clone()];
        let new_body = &new[nb.body.clone()];
        if old_body == new_body {
            continue;
        }
        // Any conditional compilation change could make host and wasm diverge.
        if old_body.contains("#[cfg") || new_body.contains("#[cfg") {
            return false;
        }
        // A handler's body that holds anything but statements can change
        // what the program declares without being called: an attribute, an
        // item, a macro definition, an included file. A test block is not
        // compiled into the program at all.
        if ob.handler_name.is_some()
            && (more_than_statements(old_body) || more_than_statements(new_body))
        {
            return false;
        }
        // If a handler is called directly from non-test code (e.g. stack()),
        // its body can affect declarations.
        if let Some(name) = &ob.handler_name
            && has_direct_call(&old_skel, name)
        {
            return false;
        }
    }
    true
}

/// Whether a function body holds, as far as its text shows, anything
/// that is not a plain statement: an attribute, an item, a macro
/// definition or an included file. An item or attribute is looked for
/// where one is written, at the start of a line, so that a word in a
/// string in the middle of one does not count. It errs towards yes, which
/// costs only a slower reload.
fn more_than_statements(body: &str) -> bool {
    const MACROS: [&str; 4] = ["macro_rules!", "include!", "include_str!", "include_bytes!"];
    const ITEMS: [&str; 12] = [
        "use", "fn", "async fn", "impl", "struct", "enum", "trait", "static", "const", "mod",
        "type", "extern",
    ];
    MACROS.iter().any(|name| body.contains(name))
        || body.lines().any(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("pub ").map_or(line, str::trim_start);
            line.starts_with("#[")
                || line.starts_with("#![")
                || ITEMS.iter().any(|item| {
                    line.strip_prefix(item)
                        .is_some_and(|rest| rest.starts_with([' ', '\t', '<']))
                })
        })
}

fn skeleton(source: &str, blocks: &[Block]) -> String {
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for block in blocks {
        out.push_str(&source[cursor..block.body.start]);
        cursor = block.body.end;
    }
    out.push_str(&source[cursor..]);
    out
}

/// True if `skeleton` contains a call `name(`, bare or through a path such
/// as `self::name(`: not a method call, not part of a longer name, and not
/// the definition `fn name(`.
fn has_direct_call(skeleton: &str, name: &str) -> bool {
    let bytes = skeleton.as_bytes();
    let needle = format!("{name}(");
    let mut start = 0;
    while let Some(rel) = skeleton[start..].find(&needle) {
        let pos = start + rel;
        start = pos + 1;
        let before = skeleton[..pos].trim_end();
        if before.ends_with("fn")
            && !before[..before.len() - 2]
                .chars()
                .next_back()
                .is_some_and(is_ident)
        {
            continue;
        }
        let prev = pos.checked_sub(1).map(|i| bytes[i]);
        if prev == Some(b'.') || prev.is_some_and(|b| is_ident(b as char)) {
            continue;
        }
        return true;
    }
    false
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Scan top-level items in `source` and collect every `{ ... }` body belonging
/// to a `#[cfg(test)]` item or a Worker handler `async fn`. Returns `None` if
/// braces are unbalanced.
fn find_skippable_blocks(source: &str) -> Option<Vec<Block>> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: usize = 0;
    let mut item_start = 0;
    let mut blocks = Vec::new();
    let mut open_block: Option<(usize, Option<String>)> = None;

    while i < len {
        let b = bytes[i];
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut comment_depth = 1usize;
            while i + 1 < len && comment_depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth != 0 {
                return None;
            }
            continue;
        }
        // Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        if let Some(end) = skip_raw_string(bytes, i) {
            i = end;
            continue;
        }
        // Regular string literal
        if b == b'"' {
            i = skip_quoted(bytes, i)?;
            continue;
        }
        // Char or byte literal (avoid lifetimes like `'a` or `'static`)
        if b == b'\'' {
            if let Some(end) = skip_char_literal(bytes, i) {
                i = end;
                continue;
            }
            i += 1;
            continue;
        }

        if b == b'{' {
            if depth == 0 {
                let header = &source[item_start..i];
                if let Some(kind) = classify_skippable_header(header) {
                    open_block = Some((i + 1, kind));
                }
            }
            depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                if let Some((body_start, handler_name)) = open_block.take() {
                    blocks.push(Block {
                        body: body_start..i,
                        handler_name,
                    });
                }
                item_start = i + 1;
            }
            i += 1;
            continue;
        }
        if b == b';' && depth == 0 {
            item_start = i + 1;
        }
        i += 1;
    }

    if depth != 0 {
        return None;
    }
    Some(blocks)
}

fn skip_quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if matches!(bytes[i], b'b' | b'c') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'r' {
        return None;
    }
    // Must not be part of an identifier like `bar"..."`
    if start > 0 && is_ident(bytes[start - 1] as char) {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes
                && i + 1 + matched < bytes.len()
                && bytes[i + 1 + matched] == b'#'
            {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    None
}

fn skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut i = start + 2;
        while i < len && i <= start + 10 {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    // Single char literal `'x'` (UTF-8 char up to 4 bytes)
    let rest = std::str::from_utf8(&bytes[start + 1..len.min(start + 6)]).ok()?;
    let ch = rest.chars().next()?;
    let end = start + 1 + ch.len_utf8();
    (end < len && bytes[end] == b'\'').then_some(end + 1)
}

/// Returns:
/// - `Some(None)` for a `#[cfg(test)]` item
/// - `Some(Some(fn_name))` for a Worker handler `async fn`
/// - `None` for any other top-level item
fn classify_skippable_header(header: &str) -> Option<Option<String>> {
    let stripped = strip_comments(header);
    let trimmed = stripped.trim();
    if trimmed.contains("#[cfg(test)]") {
        return Some(None);
    }
    // Find `async fn <name>(<params>)`
    let fn_pos = find_keyword(trimmed, "async")?;
    let after_async = trimmed[fn_pos + "async".len()..].trim_start();
    let after_fn = after_async.strip_prefix("fn")?;
    if !after_fn.starts_with(char::is_whitespace) {
        return None;
    }
    let after_fn = after_fn.trim_start();
    let name_len = after_fn.chars().take_while(|&c| is_ident(c)).count();
    if name_len == 0 {
        return None;
    }
    let name = &after_fn[..name_len];
    if matches!(name, "main" | "stack") {
        return None;
    }
    let rest = after_fn[name_len..].trim_start();
    // Skip optional generic parameters `<...>`
    let rest = if rest.starts_with('<') {
        skip_balanced(rest, '<', '>')?.trim_start()
    } else {
        rest
    };
    if !rest.starts_with('(') {
        return None;
    }
    let close = matching_delimiter(rest, '(', ')')?;
    let params = &rest[1..close];
    let second = second_param(params)?;
    let is_worker_event = second.contains("Request")
        || second.contains("Batch<")
        || second.contains("Batch <")
        || second.contains("Tick");
    is_worker_event.then(|| Some(name.to_owned()))
}

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for line in s.lines() {
        let code = line.split("//").next().unwrap_or("");
        out.push_str(code);
        out.push('\n');
    }
    out
}

fn find_keyword(s: &str, keyword: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(rel) = s[start..].find(keyword) {
        let pos = start + rel;
        let end = pos + keyword.len();
        let before_ok = pos == 0 || !s[..pos].chars().next_back().is_some_and(is_ident);
        let after_ok = end == s.len() || !s[end..].chars().next().is_some_and(is_ident);
        if before_ok && after_ok {
            return Some(pos);
        }
        start = pos + 1;
    }
    None
}

fn matching_delimiter(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn skip_balanced(s: &str, open: char, close: char) -> Option<&str> {
    let end = matching_delimiter(s, open, close)?;
    Some(&s[end + close.len_utf8()..])
}

fn second_param(params: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut split = None;
    for (idx, ch) in params.char_indices() {
        match ch {
            '(' | '[' | '<' | '{' => depth += 1,
            ')' | ']' | '>' | '}' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                if split.is_none() {
                    split = Some(idx);
                } else {
                    // Trailing comma is fine; a third parameter is not a Worker handler.
                    let tail = params[idx + 1..].trim();
                    if !tail.is_empty() {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    let idx = split?;
    let second = params[idx + 1..].trim().trim_end_matches(',').trim();
    (!second.is_empty()).then_some(second)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STARTER: &str = include_str!("../../../cargo-spelter/templates/worker.rs");
    const EDGE: &str = include_str!("../../../../examples/edge/src/lib.rs");

    #[test]
    fn starter_handler_and_test_edits_skip_native() {
        let edited = STARTER.replace("Hello from Rust", "revision-001");
        assert!(handler_only_diff(STARTER, &edited));
    }

    #[test]
    fn edge_handler_edits_skip_native() {
        let edited = EDGE.replace(
            "{changes} changes, {nightly} nightly runs",
            "revision-001: {changes} changes, {nightly} nightly runs",
        );
        assert!(handler_only_diff(EDGE, &edited));
        let edited_consume = EDGE.replace("log!(\"{key} changed\")", "log!(\"v2 {key}\")");
        assert!(handler_only_diff(EDGE, &edited_consume));
        let edited_cron = EDGE.replace("log!(\"{notes} notes", "log!(\"v2 {notes} notes");
        assert!(handler_only_diff(EDGE, &edited_cron));
    }

    #[test]
    fn declarations_vars_bindings_cfg_and_syntax_errors_rebuild_native() {
        // Syntax error at end of file
        let broken = format!("{STARTER}\nconst BROKEN: &str = ;\n");
        assert!(!handler_only_diff(STARTER, &broken));

        // Stack declaration edit
        let renamed = STARTER.replace("Worker::new(\"Site\")", "Worker::new(\"App\")");
        assert!(!handler_only_diff(STARTER, &renamed));

        // Bindings struct edit with #[cfg(target_arch = "wasm32")]
        let mismatch = EDGE.replace(
            "history: d1::Sql<History>,",
            "history: d1::Sql<History>,\n#[cfg(target_arch = \"wasm32\")]\nextra: kv::Store<Notes>,",
        );
        assert!(!handler_only_diff(EDGE, &mismatch));

        // #[cfg(...)] introduced inside a handler body
        let cfg_in_body = STARTER.replace(
            "Ok(Response::ok(\"Hello from Rust\"))",
            "#[cfg(target_arch = \"wasm32\")] let x = \"a\"; Ok(Response::ok(x))",
        );
        assert!(!handler_only_diff(STARTER, &cfg_in_body));

        // Unbalanced brace inside handler body
        let unbalanced = STARTER.replace(
            "Ok(Response::ok(\"Hello from Rust\"))",
            "} const X: u32 = 1; fn f() {",
        );
        assert!(!handler_only_diff(STARTER, &unbalanced));

        // vars! edit
        let with_vars = "vars! { pub Enabled: bool = false; }\nasync fn fetch(_: &(), _: Request) -> Result<Response> { Ok(Response::ok(\"a\")) }\n";
        let edited_vars = with_vars.replace("false", "true");
        assert!(!handler_only_diff(with_vars, &edited_vars));
    }

    #[test]
    fn raw_strings_with_braces_and_helper_called_by_stack() {
        let with_raw = "async fn fetch(_: &(), _: Request) -> Result<Response> { let s = r#\"{\"a\": 1}\"#; Ok(Response::ok(s)) }\n";
        let edited_raw = with_raw.replace("{\"a\": 1}", "{\"a\": 2}");
        assert!(handler_only_diff(with_raw, &edited_raw));

        // A helper function that stack() calls must never skip native rebuild.
        let helper = "async fn helper(_: &(), _: Request) -> Result<Response> { Ok(Response::ok(\"a\")) }\nasync fn stack(cx: Scope) { helper(&(), Request::get(\"/\")).await; }\n";
        let edited_helper = helper.replace("\"a\"", "\"b\"");
        assert!(!handler_only_diff(helper, &edited_helper));
    }

    /// The cases a review got past the scan. Each changes what the program
    /// declares, or may, and must not be taken for an edit to handler code.
    #[test]
    fn what_a_body_holds_beyond_statements_and_calls_through_a_path_rebuild_first() {
        let handler = |body: &str| {
            format!("async fn fetch(_: &(), _: Request) -> Result<Response> {{ {body} }}")
        };
        let plain = handler("Ok(Response::ok(\"a\"))");
        assert!(handler_only_diff(
            &plain,
            &handler("Ok(Response::ok(\"b\"))")
        ));
        for body in [
            "#![cfg(feature = \"x\")] Ok(Response::ok(\"a\"))",
            "impl Default for Settings { fn default() -> Self { Settings } } Ok(Response::ok(\"a\"))",
            "#[macro_export] macro_rules! site { () => {} } Ok(Response::ok(\"a\"))",
            "macro_rules! site { () => {} } Ok(Response::ok(\"a\"))",
            "static COUNT: u8 = 0; Ok(Response::ok(\"a\"))",
            "let page = include_str!(\"page.html\"); Ok(Response::ok(page))",
            "fn helper() {} Ok(Response::ok(\"a\"))",
        ] {
            assert!(!handler_only_diff(&plain, &handler(body)), "{body}");
            assert!(!handler_only_diff(&handler(body), &plain), "{body}");
        }

        // A function with a handler's shape that the program calls through
        // a path builds what the program declares.
        let called = |limit: u8| {
            format!(
                "async fn site(cx: &Scope, limits: RequestLimits) -> Result<()> {{ cx.limit({limit}); Ok(()) }}\n\
                 async fn stack(cx: Scope) -> Result<()> {{ self::site(&cx, RequestLimits).await }}"
            )
        };
        assert!(!handler_only_diff(&called(1), &called(2)));
    }

    /// Not every `async fn` is a handler: only one whose second parameter
    /// is an event a Worker receives. The entry points never are.
    #[test]
    fn only_a_function_that_takes_a_worker_event_is_a_handler() {
        let edit = |header: &str, a: &str, b: &str| {
            handler_only_diff(
                &format!("{header} {{ {a} }}"),
                &format!("{header} {{ {b} }}"),
            )
        };
        assert!(edit(
            "async fn fetch(_: &(), _: Request) -> R",
            "one()",
            "two()"
        ));
        assert!(edit(
            "async fn consume(_: &(), _: Batch<Jobs>) -> R",
            "one()",
            "two()"
        ));
        assert!(!edit(
            "async fn build(cx: &Scope, name: String) -> R",
            "one()",
            "two()"
        ));
        assert!(!edit("async fn helper(cx: &Scope) -> R", "one()", "two()"));
        assert!(!edit("fn fetch(_: &(), _: Request) -> R", "one()", "two()"));
        assert!(!edit(
            "async fn stack(cx: Scope, _: Request) -> R",
            "one()",
            "two()"
        ));
        assert!(!edit(
            "async fn main(cx: Scope, _: Request) -> R",
            "one()",
            "two()"
        ));
    }

    /// The same blocks must be there before and after, under the same
    /// names: an edit that adds, removes or renames a handler is not one
    /// to a handler's body.
    #[test]
    fn a_handler_added_removed_or_renamed_rebuilds_first() {
        let one = "async fn fetch(_: &(), _: Request) -> R { one() }";
        let two = "async fn fetch(_: &(), _: Request) -> R { one() }\n\
                   async fn other(_: &(), _: Request) -> R { one() }";
        let renamed = "async fn serve(_: &(), _: Request) -> R { two() }";
        assert!(!handler_only_diff(one, two));
        assert!(!handler_only_diff(two, one));
        assert!(!handler_only_diff(one, renamed));
    }

    /// The comparison is between two snapshots. A file that changed again
    /// after the second was taken must not make the first edit look like
    /// no edit, which is what reading the disk afterwards did.
    #[test]
    fn an_edit_is_judged_between_two_snapshots_and_never_against_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let file = src.join("lib.rs");
        let program = |enabled: bool, answer: &str| {
            format!(
                "vars! {{ pub Enabled: bool = {enabled}; }}\nasync fn fetch(_: &(), _: Request) -> R {{ {answer} }}\n"
            )
        };
        std::fs::write(&file, program(true, "one()")).unwrap();
        let built = Snapshot::capture([dir.path()]);
        let changed = [file.canonicalize().unwrap()];

        // A handler's body alone.
        std::fs::write(&file, program(true, "two()")).unwrap();
        let handler = Snapshot::capture([dir.path()]);
        assert!(built.is_handler_only_to(&handler, &changed));

        // The program and the handler together, as one edit.
        std::fs::write(&file, program(false, "three()")).unwrap();
        let both = Snapshot::capture([dir.path()]);
        assert!(!built.is_handler_only_to(&both, &changed));
        // The file moving on afterwards changes neither answer.
        std::fs::write(&file, program(true, "one()")).unwrap();
        assert!(built.is_handler_only_to(&handler, &changed));
        assert!(!built.is_handler_only_to(&both, &changed));

        // A change the watcher did not name still counts.
        let other = src.join("other.rs");
        std::fs::write(&other, "pub fn declared() {}\n").unwrap();
        let before = Snapshot::capture([dir.path()]);
        std::fs::write(&other, "pub fn declared_more() {}\n").unwrap();
        std::fs::write(&file, program(true, "two()")).unwrap();
        let after = Snapshot::capture([dir.path()]);
        assert!(!before.is_handler_only_to(&after, &changed));
        // A file added or removed is never an edit to a handler's body.
        std::fs::remove_file(&other).unwrap();
        let fewer = Snapshot::capture([dir.path()]);
        assert!(!after.is_handler_only_to(&fewer, &changed));
        // Two snapshots of an unchanged tree are equal, and of a changed
        // one are not.
        assert!(fewer == Snapshot::capture([dir.path()]));
        assert!(after != fewer);
    }
}
