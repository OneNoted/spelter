use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter::{Artifact, Error, Result};

/// The files of a database's directory of migrations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Migrations {
    /// From the package.
    pub directory: String,
    /// The digest of each file, by its name.
    pub files: BTreeMap<String, String>,
}

pub(crate) struct Migration {
    pub name: String,
    sql: String,
}

pub(crate) const NAMES: &str = "CREATE TABLE IF NOT EXISTS d1_migrations(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL);";
pub(crate) const DIGESTS: &str =
    "CREATE TABLE IF NOT EXISTS spelter_migrations(name TEXT PRIMARY KEY, digest TEXT NOT NULL);";

pub(crate) struct Ran {
    pub names: BTreeSet<String>,
    digests: BTreeMap<String, String>,
}

impl Ran {
    pub(crate) fn of(names: &[Value], digests: &[Value]) -> Self {
        let text = |row: &Value, column: &str| row[column].as_str().map(str::to_owned);
        Ran {
            names: names.iter().filter_map(|row| text(row, "name")).collect(),
            digests: (digests.iter())
                .filter_map(|row| Some((text(row, "name")?, text(row, "digest")?)))
                .collect(),
        }
    }
}

const WORDS: [&str; 5] = ["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT", "RELEASE"];

impl Migration {
    fn digest(&self) -> String {
        Artifact::content_digest(self.sql.replace("\r\n", "\n"))
    }

    fn check(&self) -> std::result::Result<(), String> {
        let plain = |c: u8| c.is_ascii_alphanumeric() || b"._-".contains(&c);
        if !self.name.starts_with(|c: char| c.is_ascii_digit()) || !self.name.bytes().all(plain) {
            return Err(
                "needs a name that begins with its number and has only letters, digits, `.`, `_` and `-`, such as 0001_orders.sql".into(),
            );
        }
        let verbs = verbs(&self.sql);
        if verbs.is_empty() {
            return Err("holds no SQL statement".into());
        }
        match verbs.iter().find(|verb| WORDS.contains(&verb.as_str())) {
            Some(word) => Err(format!(
                "uses {word}. A migration is one transaction already: D1 runs all of the file or nothing of it. Leave {word} out"
            )),
            None => Ok(()),
        }
    }

    /// The file, and before it the row by which [Wrangler](https://developers.cloudflare.com/d1/reference/migrations/)
    /// knows that it ran, and the one by which Spelter knows what it was.
    pub(crate) fn recorded(&self) -> String {
        format!(
            "{NAMES}\nINSERT INTO d1_migrations (name) VALUES ('{}');\n{}\n{}",
            self.name,
            digests([(&self.name, &self.digest())]),
            self.sql
        )
    }
}

fn digests<'a>(files: impl IntoIterator<Item = (&'a String, &'a String)>) -> String {
    let files = files.into_iter();
    let rows: Vec<_> = files
        .map(|(name, digest)| format!("('{name}', '{digest}')"))
        .collect();
    format!(
        "{DIGESTS}\nINSERT OR REPLACE INTO spelter_migrations (name, digest) VALUES {};",
        rows.join(", ")
    )
}

fn verbs(sql: &str) -> Vec<String> {
    let mut verbs = Vec::new();
    let mut within = false;
    let mut rest = sql;
    while let Some(first) = rest.chars().next() {
        let through = |end: &str, from: usize| {
            let found = rest[from..].find(end);
            found.map_or(rest.len(), |at| from + at + end.len())
        };
        let word = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
        let (length, part) = match first {
            '-' if rest.starts_with("--") => (through("\n", 2), false),
            '/' if rest.starts_with("/*") => (through("*/", 2), false),
            '\'' | '"' | '`' => (through(first.encode_utf8(&mut [0; 4]), 1), true),
            '[' => (through("]", 1), true),
            _ if word != Some(0) => (word.unwrap_or(rest.len()), true),
            _ => (first.len_utf8(), first != ';' && !first.is_whitespace()),
        };
        if part && !within {
            verbs.push(rest[..length].to_uppercase());
        }
        within = part || within && first != ';';
        rest = &rest[length..];
    }
    verbs
}

pub(crate) fn read(directory: &str) -> Result<Vec<Migration>> {
    let at = crate::local::package().join(directory);
    let entries = std::fs::read_dir(&at).map_err(|error| {
        Error::invalid(format!(
            "cannot read the migrations in {}: {error}. Name their directory by its path from the package",
            at.display()
        ))
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "sql") {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let file = Migration {
                name: name.into_owned(),
                sql: std::fs::read_to_string(&path)?,
            };
            file.check()
                .map_err(|why| Error::invalid(format!("{directory}/{} {why}", file.name)))?;
            files.push(file);
        }
    }
    if files.is_empty() {
        return Err(Error::invalid(format!(
            "{directory} holds no .sql file. Put the first migration in {directory}/0001_….sql"
        )));
    }
    let number = |name: &str| {
        let end = name.find(|c: char| !c.is_ascii_digit());
        name[..end.unwrap_or(name.len())].parse::<u128>().ok()
    };
    files.sort_by_cached_key(|file| (number(&file.name).unwrap_or(u128::MAX), file.name.clone()));
    Ok(files)
}

impl Migrations {
    pub(crate) fn of(directory: String) -> Result<Self> {
        let files = read(&directory)?;
        Ok(Migrations {
            files: (files.iter())
                .map(|file| (file.name.clone(), file.digest()))
                .collect(),
            directory,
        })
    }

    pub(crate) fn read(&self) -> Result<Vec<Migration>> {
        if Self::of(self.directory.clone())? != *self {
            return Err(Error::conflict(format!(
                "the migrations in {} changed since the plan. Plan again",
                self.directory
            )));
        }
        read(&self.directory)
    }

    pub(crate) fn keep(&self, ran: &Ran) -> Result<()> {
        for (name, digest) in &ran.digests {
            if self.files.get(name).is_some_and(|now| now != digest) {
                let file = format!("{}/{name}", self.directory);
                return Err(crate::refusal::changed(&file, "this database", "file"));
            }
        }
        Ok(())
    }

    pub(crate) fn take(&self, ran: &Ran) -> Option<String> {
        let theirs = ran.names.iter();
        let theirs = theirs.filter(|name| !ran.digests.contains_key(*name));
        let taken: Vec<_> = theirs
            .filter_map(|name| self.files.get_key_value(name))
            .collect();
        (!taken.is_empty()).then(|| digests(taken))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_is_known_by_its_first_word() {
        let trigger = "-- BEGIN;\nCREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET n = ';BEGIN'; DELETE FROM a; END;";
        assert_eq!(verbs(trigger), ["CREATE", "DELETE", "END"]);
        assert_eq!(
            verbs("/* ; */ select 1;;\n[a;b] \"c;\"\"d\" ;"),
            ["SELECT", "[A;B]"]
        );
        assert_eq!(
            verbs("insert into é values ('it''s; begin')\n;begin;"),
            ["INSERT", "BEGIN"]
        );
        assert!(verbs("-- nothing\n;/* open").is_empty());
    }

    #[test]
    fn a_file_d1_would_refuse_is_refused_by_its_name() {
        let why = |name: &str, sql: &str| {
            let (name, sql) = (name.to_owned(), sql.to_owned());
            Migration { name, sql }.check().err().unwrap_or_default()
        };
        assert_eq!(why("0001_a.sql", "CREATE TABLE a (n)"), "");
        assert!(why("a.sql", "SELECT 1").starts_with("needs a name"));
        assert!(why("1'); DROP.sql", "SELECT 1").starts_with("needs a name"));
        assert_eq!(why("1.sql", "-- later\n"), "holds no SQL statement");
        assert!(why("1.sql", "SELECT 1; savepoint a;").starts_with("uses SAVEPOINT."));
    }

    #[test]
    fn a_file_that_ran_stays_as_it_was() {
        let of = |files: &[(&str, &str)]| Migrations {
            directory: "migrations".into(),
            files: (files.iter())
                .map(|(name, digest)| (name.to_string(), digest.to_string()))
                .collect(),
        };
        let ran = Ran {
            names: BTreeSet::new(),
            digests: of(&[("1.sql", "a"), ("2.sql", "b")]).files,
        };
        let refused = of(&[("1.sql", "a"), ("2.sql", "c")])
            .keep(&ran)
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "migrations/2.sql was changed after this database ran it. Put it back as it was, and add another file for the change"
        );
        of(&[("1.sql", "a"), ("2.sql", "b"), ("3.sql", "c")])
            .keep(&ran)
            .unwrap();
        of(&[("1.sql", "a")]).keep(&ran).unwrap();
    }
}
