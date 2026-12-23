use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Alarm, List, State, Statement, Value};

/// Goes through what an object can do with its storage.
pub struct Shelf(State);

pub const BOOKS: [&str; 2] = [
    "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT UNIQUE, cover, price);\nCREATE INDEX prices ON books (price)",
    include_str!("shelf.sql"),
];

#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "shown whole by the checks")]
struct Book {
    id: i64,
    title: String,
    cover: Option<Vec<u8>>,
    read: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Card {
    name: String,
    lent: Option<u32>,
}

#[durable::object]
impl durable::Object for Shelf {
    const CLASS: &'static str = "Shelf";
    const SCHEMA: &'static [&'static str] = &BOOKS;
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Shelf(state))
    }

    async fn alarm(&self, _: &(), alarm: Alarm) -> Result<()> {
        self.0.kv().put("rang", &alarm.retries)?;
        match alarm.scheduled > UNIX_EPOCH && alarm.retries < 1 {
            true => Err(spelter::Error::msg(
                "the shelf's alarm fails once on purpose",
            )),
            false => Ok(()),
        }
    }

    #[call]
    pub async fn rang(&self, _: &()) -> Result<Option<u32>> {
        self.0.kv().get("rang")
    }

    #[call]
    pub async fn books(&self, _: &()) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Title {
            title: String,
        }
        let titles = self.0.sql().query("SELECT title FROM books", &[])?;
        Ok(titles.into_iter().map(|book: Title| book.title).collect())
    }

    #[call]
    pub async fn add(&self, _: &(), title: String) -> Result<()> {
        let add = "INSERT INTO books (title) VALUES (?1)";
        self.0.sql().execute(add, &[title.into()]).map(drop)
    }

    #[call]
    pub async fn panic(&self, _: &()) -> Result<()> {
        self.0.transaction(|| {
            self.0.sql().execute("DELETE FROM books", &[])?;
            panic!("a transaction of Shelf panics on purpose")
        })
    }

    #[call]
    pub async fn wipe(&self, _: &()) -> Result<()> {
        self.0.kv().put("left", &1)?;
        self.0.set_alarm_in(Duration::from_secs(1000))?;
        self.0.delete_all().await
    }

    /// As if the first step was another when the object ran it, or a later
    /// program had one more.
    #[call]
    pub async fn ran(&self, _: &(), first: String, more: bool) -> Result<()> {
        let sql = self.0.sql();
        sql.execute(
            "UPDATE spelter_steps SET text = ?1 WHERE step = 1",
            &[first.into()],
        )?;
        if more {
            sql.execute("INSERT INTO spelter_steps (text) VALUES ('SELECT 1')", &[])?;
        }
        Ok(())
    }

    /// The first statement after all was deleted is in a transaction that is undone.
    #[call]
    pub async fn undone(&self, _: &()) -> Result<usize> {
        self.0.delete_all().await?;
        let undone = self.0.transaction(|| {
            self.0
                .sql()
                .execute("INSERT INTO books (title) VALUES ('Emma')", &[])?;
            Err::<(), _>(spelter::Error::msg("undone"))
        });
        assert!(undone.is_err());
        self.books(&()).await.map(|books| books.len())
    }

    #[call]
    pub async fn check(&self, _: &()) -> Result<String> {
        let (state, sql, kv) = (&self.0, self.0.sql(), self.0.kv());
        state.delete_all().await?;
        let mut said = vec![format!("{:?} {}", state.name(), state.id().len())];
        let mut say = |line: String| said.push(line);
        let add = "INSERT INTO books (title, cover, price) VALUES (?1, ?2, ?3)";
        let cover = Value::from(vec![1u8, 2, 255]);
        say(format!(
            "{}",
            sql.execute(add, &["Emma".into(), cover, 9.5.into()])?
        ));
        let bobby = "'); DROP TABLE books; --";
        say(format!(
            "{}",
            sql.execute(add, &[bobby.into(), Value::Null, true.into()])?
        ));
        let all = "SELECT id, title, cover, read FROM books ORDER BY id";
        say(format!("{:?}", sql.query::<Book>(all, &[])?));
        let kinds = "SELECT typeof(price) AS kind FROM books ORDER BY id";
        #[derive(Debug, Deserialize)]
        struct Kind {
            kind: String,
        }
        let kinds: Vec<Kind> = sql.query(kinds, &[])?;
        say(format!(
            "{:?}",
            kinds.iter().map(|k| &*k.kind).collect::<Vec<_>>()
        ));
        say(format!(
            "{}",
            sql.execute("UPDATE books SET read = 1", &[])?
        ));
        say(format!(
            "{}",
            sql.execute("CREATE TABLE more (n INTEGER)", &[])?
        ));
        let mut titles = Vec::new();
        let picked = Statement::unchecked(format!("SELECT * FROM {}", "books"));
        sql.each(picked, &[], |book: Book| {
            titles.push(book.title.len());
            Ok(())
        })?;
        say(format!("{titles:?} {}", sql.size() > 0));
        let refused =
            |error: Option<spelter::Error>| error.map(|e| e.to_string()).unwrap_or_default();
        say(refused(
            sql.execute(add, &["Emma".into(), Value::Null, Value::Null])
                .err(),
        ));
        say(refused(sql.execute(add, &["Few".into()]).err()));
        say(refused(
            sql.execute("INSERT INTO more VALUES (?1)", &[i64::MAX.into()])
                .err(),
        ));
        #[derive(Debug, Deserialize)]
        struct Big {
            #[serde(rename = "n")]
            _n: i64,
        }
        for (big, exact) in [
            (1i64 << 53, false),
            ((1 << 53) - 1, true),
            (1 - (1 << 53), true),
        ] {
            let there = sql.execute("INSERT INTO more VALUES (?1)", &[big.into()]);
            let again = sql.query::<Big>("SELECT n FROM more", &[]);
            assert_eq!((there.is_ok(), again.is_ok()), (exact, true));
            sql.execute("DELETE FROM more", &[])?;
        }
        say(format!(
            "{}",
            sql.query::<Big>("SELECT 9223372036854775807 AS n", &[])
                .is_err()
        ));

        let rounded = "SELECT 9007199254740993 AS n";
        say(format!(
            "{} {:?}",
            sql.query::<Big>(rounded, &[]).is_err(),
            sql.query::<serde_json::Value>(rounded, &[])?
        ));
        kv.put("card/ada", &0)?;
        for refused in [
            "PRAGMA user_version = 1",
            "SELECT key FROM _cf_KV",
            "SELECT sqlite_version() AS v",
            "CREATE TEMP TABLE passing (n)",
            "SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 UNION SELECT 6",
            "SELECT 'a' LIKE '123456789012345678901234567890123456789012345678901'",
            "SELECT nope FROM books",
        ] {
            let refused = sql.execute(refused, &[]).unwrap_err();
            say(format!("{refused} {:?}", refused.kind()));
        }
        say(format!("{}", sql.execute("BEGIN", &[]).is_err()));
        for half in [
            "INSERT INTO more VALUES (1); INSERT INTO more VALUES (?1); INSERT INTO less VALUES (2)",
            "INSERT INTO more VALUES (1); INSERT INTO less VALUES (?1)",
        ] {
            let half = sql.execute(half, &[1.into()]).unwrap_err();
            let left: Vec<Big> = sql.query("SELECT n FROM more", &[])?;
            say(format!("{half} {}", left.len()));
        }
        sql.execute("DELETE FROM more", &[])?;

        #[derive(Debug, serde::Deserialize)]
        struct Id(#[allow(dead_code)] u64);
        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Status {
            Ready,
        }
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Typed {
            id: Id,
            status: Status,
        }
        let typed = "SELECT 7 AS id, 'ready' AS status";
        say(format!("{:?}", sql.first::<Typed>(typed, &[])?));
        let unknown = "SELECT 7 AS id, 'lost' AS status";
        say(format!("{}", sql.first::<Typed>(unknown, &[]).is_err()));
        // What is left of a statement that is not read to its end.
        // https://sqlite.org/lang_returning.html
        let (four, one) = (
            "INSERT INTO more VALUES (1), (2), (3), (4) RETURNING n",
            "SELECT n FROM more ORDER BY n",
        );
        let taken = (sql.first::<Big>(four, &[])?, sql.first::<Big>(one, &[])?);
        let again = sql.first::<Big>(one, &[])?;
        let stopped = sql.each(one, &[], |_: Big| Err(spelter::Error::msg("enough")));
        let undone = state.transaction(|| {
            sql.first::<Big>(one, &[])?;
            sql.execute("DELETE FROM more", &[])?;
            Err::<(), _>(spelter::Error::msg("undone"))
        });
        say(format!(
            "{taken:?} {again:?} {} {} {}",
            refused(stopped.err()),
            refused(undone.err()),
            sql.query::<Big>(one, &[])?.len()
        ));
        sql.first::<Big>(one, &[])?;
        sql.execute("ALTER TABLE more ADD COLUMN m", &[])?;
        sql.first::<Big>(one, &[])?;
        say(format!("{}", sql.execute("DROP TABLE more", &[])?));

        let card = Card {
            name: "ada".into(),
            lent: None,
        };
        kv.put("card/ada", &card)?;
        kv.put(
            "card/bob",
            &Card {
                name: "bob".into(),
                lent: Some(2),
            },
        )?;
        kv.put("other", &u32::MAX)?;
        say(format!(
            "{} {:?}",
            kv.get::<Card>("card/ada")? == Some(card),
            kv.get::<u32>("other")?
        ));
        let last = kv.list::<Card>(List::prefix("card/").reverse().limit(1))?;
        say(format!(
            "{last:?} {}",
            kv.list::<serde_json::Value>(List::all().start("card/b"))?
                .len()
        ));
        say(format!("{} {}", kv.delete("other")?, kv.delete("other")?));
        let changes = || sql.query::<Big>("SELECT total_changes() AS n", &[]);
        let before = changes()?[0]._n;
        kv.put("card/ada", &kv.get::<Card>("card/ada")?)?;
        say(format!("{} changes with a key", changes()?[0]._n - before));

        let count = || sql.query::<Book>(all, &[]).map(|books| books.len());
        let undone = state.transaction(|| {
            sql.execute("DELETE FROM books", &[])?;
            kv.put("card/ada", &0)?;
            state.set_alarm_in(Duration::from_secs(1000))?;
            Err::<(), _>(spelter::Error::conflict("changed its mind"))
        });
        let undone = undone.unwrap_err();
        let alarm = state.alarm_time().await?;
        say(format!(
            "{undone} {:?} {} {} {alarm:?}",
            undone.kind(),
            count()?,
            kv.get::<Card>("card/ada")?.is_some()
        ));
        let kept = state.transaction(|| {
            sql.execute("DELETE FROM books WHERE id = 1", &[])?;
            let inner = state.transaction(|| {
                sql.execute("DELETE FROM books", &[])?;
                Err::<(), _>(spelter::Error::msg("inner"))
            });
            Ok(inner.is_err())
        });
        say(format!("{} {}", kept?, count()?));

        state.set_alarm_in(Duration::from_secs(1000))?;
        say(format!("{}", state.alarm_time().await?.is_some()));
        state.delete_all().await?;
        say(format!(
            "{} {:?} {:?}",
            count()?,
            kv.get::<Card>("card/bob")?,
            state.alarm_time().await?
        ));
        say(refused(state.set_alarm(UNIX_EPOCH).err()));
        let after = state.clone();
        state.wait_until(async move { after.kv().put("after", &true) })?;
        state.set_alarm_in(Duration::from_millis(1))?;
        Ok(said.join("\n"))
    }
}

/// The last step of its schema is wrong.
pub struct Flawed(State);

#[durable::object]
impl durable::Object for Flawed {
    const CLASS: &'static str = "Flawed";
    const SCHEMA: &'static [&'static str] = &[BOOKS[0], BOOKS[1], "CREATE TABLE half (a);\nSELEC"];
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Flawed(state))
    }

    #[call]
    pub async fn check(&self, _: &()) -> Result<String> {
        let count = || {
            let count = self.0.sql().execute("DELETE FROM books", &[]);
            count.map_err(|error| error.to_string())
        };
        let (first, second) = (count(), count());
        self.0.kv().put("works", &true)?;
        let works = self.0.kv().get::<bool>("works")?;
        Ok(format!("{first:?} {} {works:?}", first == second))
    }
}
