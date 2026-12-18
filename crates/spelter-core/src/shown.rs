//! How values read where a plan or a permission statement shows them.
//!
//! A placeholder stands for what is not shown: `<secret NAME>`, `<secret>`,
//! `<known after deploy>`, `<Resource.attribute>`, `<computed>`. Plain text
//! never reads as one. A plain string that holds a `<` is shown as
//! `<text ...>`, whole. Inside text joined to a placeholder, where a
//! wrapper would have no end, a plain `<` is written `<<`. So a single `<`
//! that does not start `<text ` always begins a placeholder, and two
//! values read the same only if they hold the same plain text and the
//! same placeholders in the same places.

/// A plain string, shown whole.
pub fn literal(text: &str) -> String {
    if text.contains('<') {
        format!("<text {text}>")
    } else {
        text.to_owned()
    }
}

/// A piece of plain text inside text joined to a placeholder.
pub fn joined(text: &str) -> String {
    text.replace('<', "<<")
}

/// A name inside a placeholder: as it is when it holds only letters,
/// digits, `_`, `-`, `/` and `:`, and quoted as JSON otherwise, so that no name can
/// close its placeholder or read as two names.
pub fn name(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | ':'));
    if plain {
        name.to_owned()
    } else {
        serde_json::Value::from(name).to_string()
    }
}

/// The secrets `names` at one place: `<secret A>`, `<secret A, B>`, or
/// `<secret>` for one that has no name.
pub fn secret<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<String> = names.into_iter().map(name).collect();
    if names.is_empty() {
        SECRET.to_owned()
    } else {
        format!("<secret {}>", names.join(", "))
    }
}

/// A reference to an attribute: `<Resource.path.to.it>`. A resource named
/// as a placeholder is, and referred to whole, is quoted.
pub fn reference<'a>(resource: &'a str, path: impl IntoIterator<Item = &'a str>) -> String {
    let mut parts: Vec<String> = std::iter::once(resource).chain(path).map(name).collect();
    if let [whole] = parts.as_mut_slice()
        && [SECRET, COMPUTED, VALUE].contains(&format!("<{whole}>").as_str())
    {
        *whole = serde_json::Value::from(whole.as_str()).to_string();
    }
    format!("<{}>", parts.join("."))
}

/// A secret that has no name.
pub const SECRET: &str = "<secret>";
/// What a function of the program computes.
pub const COMPUTED: &str = "<computed>";
/// A list or a map where text was expected.
pub const VALUE: &str = "<value>";

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Piece {
        Text(String),
        Secret(Vec<String>),
        Reference(Vec<String>),
        Fixed(&'static str),
    }

    const TEXTS: [&str; 16] = [
        "a",
        " ",
        "<",
        "<<",
        ">",
        "<secret>",
        "<secret A>",
        "<secret A, B>",
        "<secret \"A\">",
        "<text a>",
        "<text ",
        "<known after deploy>",
        "<Notes.arn>",
        "<computed>",
        "text ",
        "\"",
    ];
    const NAMES: [&str; 9] = ["A", "B", "A, B", "A>", "\"A\"", "text", "", "a/b", "a.b"];

    fn pieces() -> Vec<Piece> {
        let mut all: Vec<Piece> = TEXTS.iter().map(|t| Piece::Text((*t).to_owned())).collect();
        for a in NAMES {
            all.push(Piece::Secret(vec![a.to_owned()]));
            all.push(Piece::Reference(vec!["Notes".to_owned(), a.to_owned()]));
            for b in NAMES {
                if a < b {
                    all.push(Piece::Secret(vec![a.to_owned(), b.to_owned()]));
                }
            }
        }
        all.push(Piece::Secret(Vec::new()));
        all.push(Piece::Reference(vec!["text".to_owned()]));
        for whole in ["secret", "computed", "value", "Notes"] {
            all.push(Piece::Reference(vec![whole.to_owned()]));
        }
        all.push(Piece::Fixed(COMPUTED));
        all.push(Piece::Fixed(VALUE));
        all.push(Piece::Reference(
            ["Notes", "a", "b"].map(str::to_owned).to_vec(),
        ));
        all
    }

    fn merged(sequence: &[Piece]) -> Vec<Piece> {
        let mut out: Vec<Piece> = Vec::new();
        for piece in sequence {
            match (out.last_mut(), piece) {
                (Some(Piece::Text(before)), Piece::Text(more)) => before.push_str(more),
                _ => out.push(piece.clone()),
            }
        }
        out
    }

    fn render(sequence: &[Piece]) -> String {
        if let [Piece::Text(text)] = sequence {
            return literal(text);
        }
        sequence
            .iter()
            .map(|piece| match piece {
                Piece::Text(text) => joined(text),
                Piece::Secret(names) => secret(names.iter().map(String::as_str)),
                Piece::Reference(parts) => {
                    reference(&parts[0], parts[1..].iter().map(String::as_str))
                }
                Piece::Fixed(placeholder) => (*placeholder).to_owned(),
            })
            .collect()
    }

    #[test]
    fn two_values_read_the_same_only_if_they_are_the_same() {
        let pieces = pieces();
        let mut seen: BTreeMap<String, Vec<Piece>> = BTreeMap::new();
        let mut check = |sequence: Vec<Piece>| {
            let value = merged(&sequence);
            let shown = render(&value);
            if let Some(other) = seen.get(&shown) {
                assert_eq!(other, &value, "both read {shown:?}");
            } else {
                seen.insert(shown, value);
            }
        };
        for a in &pieces {
            check(vec![a.clone()]);
            for b in &pieces {
                check(vec![a.clone(), b.clone()]);
                for c in &pieces {
                    check(vec![a.clone(), b.clone(), c.clone()]);
                }
            }
        }
        assert!(seen.len() > 100_000, "{}", seen.len());
    }

    #[test]
    fn plain_text_never_reads_as_a_placeholder() {
        assert_eq!(literal("Bearer token"), "Bearer token");
        assert_eq!(literal("<secret A>"), "<text <secret A>>");
        assert_eq!(literal("Bearer <secret A>"), "<text Bearer <secret A>>");
        assert_eq!(
            literal("<known after deploy>"),
            "<text <known after deploy>>"
        );
        assert_eq!(
            joined("<secret B>") + &secret(["A"]),
            "<<secret B><secret A>"
        );
        assert_eq!(secret(["A", "B"]), "<secret A, B>");
        assert_eq!(secret(["A, B"]), "<secret \"A, B\">");
        assert_eq!(secret(["X>foo"]), "<secret \"X>foo\">");
        assert_eq!(secret(std::iter::empty()), "<secret>");
        assert_eq!(secret([""]), "<secret \"\">");
        assert_eq!(reference("secret", []), "<\"secret\">");
        assert_eq!(reference("secret", ["arn"]), "<secret.arn>");
        assert_eq!(reference("Notes", ["arn"]), "<Notes.arn>");
        assert_eq!(reference("Notes", ["a.b"]), "<Notes.\"a.b\">");
    }
}
