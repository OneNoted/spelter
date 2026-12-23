//! D1 hands a Worker every number as a JavaScript number, both ways. A
//! bound integer is a number, which SQLite stores as `REAL` unless a
//! column's affinity says otherwise, and an integer past 2^53 is rounded;
//! a value read back is a number too, which reads as an `i64` when it is a
//! whole number within 2^53 and as an `f64` otherwise, as
//! `serde-wasm-bindgen` reads a number. Cloudflare's type table says a
//! number is stored as `REAL` or `INTEGER` and that integers are safe only
//! up to `Number.MAX_SAFE_INTEGER`
//! (<https://developers.cloudflare.com/d1/worker-api/#type-conversion>).
//! workerd [runs multiple statements](https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/workerd/util/sqlite.c++#L933-L939) in one call. It reports
//! [SQLite's message followed by its error code](https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/workerd/util/sqlite.c++#L175-L187).

use std::collections::BTreeMap;

use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::types::{Value as Sqlite, ValueRef};
use serde::de::{self, DeserializeOwned, IntoDeserializer, Unexpected, Visitor};

use super::Value;

// https://developers.cloudflare.com/d1/platform/limits/
pub(crate) fn open() -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::limits::Limit::*;
    let connection = rusqlite::Connection::open_in_memory()?;
    connection.set_limit(SQLITE_LIMIT_LENGTH, 2_000_000)?;
    connection.set_limit(SQLITE_LIMIT_SQL_LENGTH, 100_000)?;
    connection.set_limit(SQLITE_LIMIT_COLUMN, 100)?;
    connection.set_limit(SQLITE_LIMIT_VARIABLE_NUMBER, 100)?;
    Ok(connection)
}

const MAX_SAFE_INTEGER: f64 = ((1u64 << f64::MANTISSA_DIGITS) - 1) as f64;

fn bound(params: &[Value]) -> Vec<Sqlite> {
    params
        .iter()
        .map(|value| match value {
            Value::Null => Sqlite::Null,
            Value::Integer(n) => Sqlite::Real(*n as f64),
            Value::Real(n) => Sqlite::Real(*n),
            Value::Text(text) => Sqlite::Text(text.clone()),
            Value::Blob(bytes) => Sqlite::Blob(bytes.clone()),
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Of {
    D1,
    Object,
}

impl Of {
    fn says(self, message: String) -> spelter::Error {
        match self {
            Of::D1 => spelter::Error::msg(format!("D1_ERROR: {message}")),
            Of::Object => spelter::Error::invalid(message),
        }
    }

    fn refused(self, error: rusqlite::Error) -> spelter::Error {
        self.says(words(error))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Js {
    Null,
    Number(f64),
    String(String),
    Array(Vec<Js>),
    Object(Vec<(String, Js)>),
}

fn js(value: ValueRef<'_>) -> Js {
    match value {
        ValueRef::Null => Js::Null,
        ValueRef::Integer(n) => Js::Number(n as f64),
        ValueRef::Real(n) => Js::Number(n),
        ValueRef::Text(text) => Js::String(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(bytes) => {
            Js::Array(bytes.iter().map(|b| Js::Number(f64::from(*b))).collect())
        }
    }
}

fn whole(n: f64) -> Option<i64> {
    (n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER).then_some(n as i64)
}

type Error = de::value::Error;

impl<'de> de::Deserializer<'de> for Js {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Js::Null => visitor.visit_unit(),
            Js::Number(n) => match whole(n) {
                Some(n) => visitor.visit_i64(n),
                None => visitor.visit_f64(n),
            },
            Js::String(text) => visitor.visit_string(text),
            Js::Array(items) => {
                visitor.visit_seq(de::value::SeqDeserializer::new(items.into_iter()))
            }
            Js::Object(fields) => {
                visitor.visit_map(de::value::MapDeserializer::new(fields.into_iter()))
            }
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Js::Null => visitor.visit_none(),
            other => visitor.visit_some(other),
        }
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Js::Number(n) => visitor.visit_f64(n),
            other => de::Deserializer::deserialize_any(other, visitor),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_f64(visitor)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.integer(visitor)
    }
    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.integer(visitor)
    }
    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.integer(visitor)
    }
    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.integer(visitor)
    }
    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.unsigned(visitor)
    }
    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.unsigned(visitor)
    }
    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.unsigned(visitor)
    }
    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.unsigned(visitor)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        Err(self.unexpected(&visitor))
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Js::String(text) => visitor.visit_string(text),
            other => Err(other.unexpected(&visitor)),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self {
            Js::String(variant) => visitor.visit_enum(variant.into_deserializer()),
            other => Err(other.unexpected(&visitor)),
        }
    }

    serde::forward_to_deserialize_any! {
        i128 u128 char bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

impl Js {
    pub(crate) fn read<T: DeserializeOwned>(self) -> spelter::Result<T> {
        T::deserialize(self).map_err(|error| Of::Object.says(error.to_string()))
    }

    fn integer<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Js::Number(n) => match whole(n) {
                Some(n) => visitor.visit_i64(n),
                None => Err(de::Error::invalid_type(Unexpected::Float(n), &visitor)),
            },
            other => de::Deserializer::deserialize_any(other, visitor),
        }
    }

    fn unsigned<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if let Js::Number(n) = self
            && let Some(n) = whole(n)
            && n >= 0
        {
            return visitor.visit_u64(n as u64);
        }
        Err(self.unexpected(&visitor))
    }

    fn unexpected<'de, V: Visitor<'de>>(&self, visitor: &V) -> Error {
        let unexpected = match self {
            Js::Null => Unexpected::Unit,
            Js::Number(n) => Unexpected::Float(*n),
            Js::String(text) => Unexpected::Str(text),
            Js::Array(_) => Unexpected::Seq,
            Js::Object(_) => Unexpected::Map,
        };
        de::Error::invalid_type(unexpected, visitor)
    }
}

impl<'de> IntoDeserializer<'de, Error> for Js {
    type Deserializer = Js;

    fn into_deserializer(self) -> Js {
        self
    }
}

fn refused(error: rusqlite::Error) -> spelter::Error {
    Of::D1.refused(error)
}

pub(crate) fn words(error: rusqlite::Error) -> String {
    use rusqlite::ffi;
    let code = |code: ffi::ErrorCode| match code {
        ffi::ErrorCode::ConstraintViolation => "SQLITE_CONSTRAINT",
        ffi::ErrorCode::TypeMismatch => "SQLITE_MISMATCH",
        ffi::ErrorCode::TooBig => "SQLITE_TOOBIG",
        ffi::ErrorCode::ReadOnly => "SQLITE_READONLY",
        ffi::ErrorCode::AuthorizationForStatementDenied => "SQLITE_AUTH",
        _ => "SQLITE_ERROR",
    };
    let extended = |extended: i32| match extended {
        ffi::SQLITE_CONSTRAINT_PRIMARYKEY => Some("SQLITE_CONSTRAINT_PRIMARYKEY"),
        ffi::SQLITE_CONSTRAINT_UNIQUE => Some("SQLITE_CONSTRAINT_UNIQUE"),
        ffi::SQLITE_CONSTRAINT_NOTNULL => Some("SQLITE_CONSTRAINT_NOTNULL"),
        ffi::SQLITE_CONSTRAINT_FOREIGNKEY => Some("SQLITE_CONSTRAINT_FOREIGNKEY"),
        ffi::SQLITE_CONSTRAINT_CHECK => Some("SQLITE_CONSTRAINT_CHECK"),
        _ => None,
    };
    match error {
        rusqlite::Error::SqlInputError {
            error, msg, offset, ..
        } => format!("{msg} at offset {offset}: {}", code(error.code)),
        rusqlite::Error::SqliteFailure(error, Some(message)) => {
            match extended(error.extended_code.into()) {
                Some(extended) => format!("{message}: {} (extended: {extended})", code(error.code)),
                None => format!("{message}: {}", code(error.code)),
            }
        }
        rusqlite::Error::InvalidParameterCount(..) => {
            "Wrong number of parameter bindings for SQL query.".to_owned()
        }
        other => other.to_string(),
    }
}

/// In [workerd's multi-statement mode](https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/workerd/util/sqlite.c++#L933-L939), only the last statement can take parameters.
fn each<T>(
    connection: &rusqlite::Connection,
    of: Of,
    sql: &str,
    params: &[Value],
    mut run: impl FnMut(&mut rusqlite::Statement<'_>, &[Sqlite]) -> rusqlite::Result<T>,
) -> spelter::Result<Vec<T>> {
    let refused = |error| of.refused(error);
    let mut call = || {
        let params = bound(params);
        let mut results = Vec::new();
        let mut took_parameters = false;
        let mut statements = rusqlite::Batch::new(connection, sql);
        while let Some(mut statement) = statements.next().map_err(|mut error| {
            if !results.is_empty()
                && let rusqlite::Error::SqlInputError { offset, sql, .. } = &mut error
            {
                *offset -= (sql.len() - sql.trim_start().len()) as i32;
            }
            refused(error)
        })? {
            let wanted = statement.parameter_count();
            took_parameters = wanted > 0;
            if took_parameters && !matches!(statements.next(), Ok(None)) {
                return Err(of.says(
                    "When executing multiple SQL statements in a single call, only the last statement can have parameters.".to_owned(),
                ));
            }
            let given: &[Sqlite] = if took_parameters { &params } else { &[] };
            if given.len() != wanted {
                return Err(refused(rusqlite::Error::InvalidParameterCount(
                    given.len(),
                    wanted,
                )));
            }
            results.push(run(&mut statement, given).map_err(refused)?);
        }
        if !took_parameters && !params.is_empty() {
            return Err(refused(rusqlite::Error::InvalidParameterCount(
                params.len(),
                0,
            )));
        }
        Ok(results)
    };
    match of {
        Of::D1 => all_or_nothing(connection, call),
        Of::Object => call(),
    }
}

fn all_or_nothing<T>(
    connection: &rusqlite::Connection,
    call: impl FnOnce() -> spelter::Result<T>,
) -> spelter::Result<T> {
    connection
        .execute_batch("SAVEPOINT spelter_call")
        .map_err(refused)?;
    let result = call();
    let savepoint_gone = connection.is_autocommit();
    let end = match &result {
        Ok(_) => "RELEASE spelter_call",
        Err(_) if savepoint_gone => return result,
        Err(_) => "ROLLBACK TO spelter_call; RELEASE spelter_call",
    };
    connection.execute_batch(end).map_err(refused)?;
    result
}

#[cfg(feature = "testing")]
pub(super) fn migrate(
    connection: &mut rusqlite::Connection,
    files: &[super::migrations::Migration],
) -> spelter::Result<()> {
    use rusqlite::limits::Limit::SQLITE_LIMIT_SQL_LENGTH;
    let longest = connection.limit(SQLITE_LIMIT_SQL_LENGTH).map_err(refused)?;
    connection
        .set_limit(SQLITE_LIMIT_SQL_LENGTH, i32::MAX)
        .map_err(refused)?;
    for file in files {
        let transaction = connection.transaction().map_err(refused)?;
        transaction
            .execute_batch(&file.recorded())
            .map_err(|error| refused(error).context(format!("the migration {}", file.name)))?;
        transaction.commit().map_err(refused)?;
    }
    connection
        .set_limit(SQLITE_LIMIT_SQL_LENGTH, longest)
        .map_err(refused)?;
    Ok(())
}

#[cfg(feature = "testing")]
pub(super) fn execute(
    connection: &rusqlite::Connection,
    sql: &str,
    params: &[Value],
) -> spelter::Result<u64> {
    let changed = each(connection, Of::D1, sql, params, |statement, params| {
        let before = connection.total_changes();
        let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
        while rows.next()?.is_some() {}
        Ok(connection.total_changes() - before)
    })?;
    Ok(changed.into_iter().sum())
}

pub(crate) fn query<T: DeserializeOwned>(
    connection: &rusqlite::Connection,
    sql: &str,
    params: &[Value],
) -> spelter::Result<Vec<T>> {
    (rows(connection, Of::D1, sql, params)?.into_iter())
        .map(|row| T::deserialize(row).map_err(|error| spelter::Error::msg(error.to_string())))
        .collect()
}

pub(crate) fn rows(
    connection: &rusqlite::Connection,
    of: Of,
    sql: &str,
    params: &[Value],
) -> spelter::Result<Vec<Js>> {
    let mut sets = each(connection, of, sql, params, |statement, params| {
        let mut columns = BTreeMap::new();
        for (index, name) in statement.column_names().enumerate() {
            columns.entry(name.to_owned()).or_insert((index, index)).1 = index;
        }
        let mut columns: Vec<_> = columns.into_iter().collect();
        // https://tc39.es/ecma262/#sec-ordinaryownpropertykeys
        columns.sort_by_key(|(name, (first, _))| {
            let numeric = name
                .parse::<u32>()
                .ok()
                .filter(|n| *n != u32::MAX && n.to_string() == *name);
            (numeric.unwrap_or(u32::MAX), *first)
        });
        let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let mut object = Vec::with_capacity(columns.len());
            for (name, (_, index)) in &columns {
                object.push((name.clone(), js(row.get_ref(*index)?)));
            }
            Ok(Js::Object(object))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })?;
    Ok(sets.pop().unwrap_or_default())
}
