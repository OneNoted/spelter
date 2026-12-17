//! What a production Worker is given, as its code records it and as the
//! plan reviewed it.
//!
//! The code's own record is the section `spelter.bindings.v1`, which
//! `#[derive(Bindings)]` writes into the WebAssembly the module was
//! compiled to: for each struct of bindings, its fields and their types.
//! The publisher reads it from the module it is about to release and
//! compares it with the record the reviewed release holds, struct by
//! struct, before it names the bindings the module wants. A module that
//! wants a binding the review lacks is refused there.
use std::collections::BTreeMap;

use crate::Binding;
use serde::{Deserialize, Serialize};
use spelter::{Error, Result};
use wasmparser::Validator;

/// The structs of bindings a reviewed Worker's handler is given, from its
/// own down to every struct inside it: for each, its fields as the derive
/// records them, and what each field is.
pub(crate) type Record = BTreeMap<String, Vec<RecordField>>;

/// One field of a struct of bindings: its name and type as the derive
/// records them, and either the struct it holds or the binding it is
/// given and that binding's kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordField {
    pub field: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Field {
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Contract {
    pub handler: String,
    pub fields: Vec<Field>,
}

impl Contract {
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::invalid("malformed Worker binding contract");
        let (handler, rows) = text.split_once('\n').ok_or_else(invalid)?;
        if !handler.contains("::") || handler.chars().any(char::is_control) || !text.ends_with('\n')
        {
            return Err(invalid());
        }
        let mut fields = BTreeMap::new();
        for row in rows.lines() {
            let (name, kind) = row.split_once('=').ok_or_else(invalid)?;
            if name.is_empty()
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                || kind.is_empty()
                || !kind.bytes().all(|c| c.is_ascii_alphanumeric())
                || fields.insert(name, kind).is_some()
            {
                return Err(invalid());
            }
        }
        if fields.values().filter(|kind| **kind == "Ai").count() > 1 {
            return Err(Error::invalid(
                "declare a single Workers AI binding per Worker",
            ));
        }
        Ok(Self {
            handler: handler.into(),
            fields: fields
                .into_iter()
                .map(|(name, kind)| Field {
                    name: name.into(),
                    kind: kind.into(),
                })
                .collect(),
        })
    }

    /// What the module wants: the binding of every field the module's own
    /// record lists for the reviewed handler, all the way down, named and
    /// of the kind the reviewed record gives it. The caller checks that
    /// against the reviewed contract, `declared`.
    ///
    /// Every struct the review describes must be in the module with
    /// exactly the reviewed fields and types. A field the module has and
    /// the review lacks is a binding the plan did not grant.
    pub(crate) fn required(wasm: &[u8], declared: &Self, reviewed: &Record) -> Result<Self> {
        Validator::new()
            .validate_all(wasm)
            .map_err(|_| Error::invalid("malformed Worker module"))?;
        let compiled = crate::build::compiled_fields(wasm)?;
        let mut fields = Vec::new();
        wanted(&compiled, reviewed, &declared.handler, &mut fields)?;
        fields.sort_by(|a: &Field, b| a.name.cmp(&b.name));
        fields.dedup();
        if let Some(unlisted) = fields
            .iter()
            .find(|field| !declared.fields.iter().any(|d| d.name == field.name))
        {
            return Err(Error::invalid(format!(
                "the module wants the binding {}, which the reviewed plan does not grant",
                unlisted.name
            )));
        }
        Ok(Self {
            handler: declared.handler.clone(),
            fields,
        })
    }

    pub fn check(&self, native: &Self) -> Result<()> {
        if self.handler != native.handler {
            return Err(Error::invalid(
                "the built Worker is a different handler from the one declared",
            ));
        }
        if self.fields != native.fields {
            let describe = |fields: &[Field]| {
                fields
                    .iter()
                    .map(|f| format!("{} ({})", f.name, f.kind))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(Error::invalid(format!(
                "Worker bindings differ for {}. Wasm requires [{}], native declares [{}]",
                self.handler,
                describe(&self.fields),
                describe(&native.fields)
            )));
        }
        Ok(())
    }

    pub fn validate(&self, bindings: &BTreeMap<String, Binding>) -> Result<()> {
        for field in &self.fields {
            let Some(value) = bindings.get(&field.name) else {
                return Err(Error::invalid(format!(
                    "missing Worker binding {}",
                    field.name
                )));
            };
            if !matches_kind(value, &field.kind) {
                return Err(Error::invalid(format!(
                    "expected {} for Worker binding {}",
                    field.kind, field.name
                )));
            }
        }
        if bindings.len() != self.fields.len() {
            return Err(Error::invalid(
                "the upload supplies an undeclared Worker binding",
            ));
        }
        Ok(())
    }
}

/// The bindings of the struct `name` and every struct inside it, as the
/// module's record `compiled` has them, once each struct matches the
/// reviewed record.
fn wanted(
    compiled: &BTreeMap<String, Vec<(String, String)>>,
    reviewed: &Record,
    name: &str,
    into: &mut Vec<Field>,
) -> Result<()> {
    let review = reviewed.get(name).ok_or_else(|| {
        Error::invalid(format!(
            "the reviewed release does not describe the struct of bindings {name}"
        ))
    })?;
    let built = compiled.get(name).ok_or_else(|| {
        Error::invalid(format!(
            "the module was not compiled with {name}, the struct of bindings the plan reviewed"
        ))
    })?;
    let expected: Vec<(String, String)> = review
        .iter()
        .map(|field| (field.field.clone(), field.ty.clone()))
        .collect();
    if built != &expected {
        let describe = |fields: &mut dyn Iterator<Item = &(String, String)>| {
            fields
                .map(|(field, ty)| format!("{field}: {ty}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let extra = describe(&mut built.iter().filter(|field| !expected.contains(field)));
        let missing = describe(&mut expected.iter().filter(|field| !built.contains(field)));
        return Err(Error::invalid(format!(
            "the module's {name} differs from the reviewed one: it wants [{extra}], which the reviewed plan does not grant, and lacks [{missing}]"
        )));
    }
    for field in review {
        match (&field.nested, &field.binding, &field.kind) {
            (Some(nested), None, None) => wanted(compiled, reviewed, nested, into)?,
            (None, Some(binding), Some(kind)) => into.push(Field {
                name: binding.clone(),
                kind: kind.clone(),
            }),
            _ => {
                return Err(Error::invalid(format!(
                    "the reviewed field {name}.{} is neither a struct nor a binding",
                    field.field
                )));
            }
        }
    }
    Ok(())
}

fn matches_kind(value: &Binding, kind: &str) -> bool {
    match value {
        Binding::Ai {} => kind == "Ai",
        Binding::AiSearch { .. } => kind == "AiSearch",
        Binding::Vectorize { .. } => kind == "Vectorize",
        Binding::PlainText { text } => match kind {
            "String" => true,
            "bool" => text.parse::<bool>().is_ok(),
            "i8" => text.parse::<i8>().is_ok(),
            "i16" => text.parse::<i16>().is_ok(),
            "i32" => text.parse::<i32>().is_ok(),
            "i64" => text.parse::<i64>().is_ok(),
            "u8" => text.parse::<u8>().is_ok(),
            "u16" => text.parse::<u16>().is_ok(),
            "u32" => text.parse::<u32>().is_ok(),
            "u64" => text.parse::<u64>().is_ok(),
            _ => false,
        },
        Binding::D1 { .. } => kind == "D1",
        Binding::KvNamespace { .. } => kind == "Kv",
        Binding::R2Bucket { .. } => kind == "Bucket",
        Binding::Queue { .. } => kind == "Queue",
        Binding::Service { .. } => kind == "Service",
        Binding::SecretsStoreSecret { .. } => kind == "Secret",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(fields: &[(&str, &str, &str)]) -> Record {
        Record::from([(
            "test::App".to_owned(),
            fields
                .iter()
                .map(|(field, ty, binding)| RecordField {
                    field: (*field).into(),
                    ty: (*ty).into(),
                    nested: None,
                    binding: Some((*binding).into()),
                    kind: Some(if *binding == "N" { "u8" } else { "bool" }.into()),
                })
                .collect(),
        )])
    }

    #[test]
    fn the_module_s_own_record_names_what_it_wants() {
        let declared = Contract::parse("test::App\nN=u8\nT=bool\n").unwrap();
        let reviewed = record(&[("n", "Var < N >", "N"), ("t", "Var < T >", "T")]);
        let module = crate::build::record_module("test::App\nn=Var < N >\nt=Var < T >\n\0");
        let required = Contract::required(&module, &declared, &reviewed).unwrap();
        required.check(&declared).unwrap();
        for wrong in [
            // A field the review lacks: a binding the plan did not grant.
            "test::App\nn=Var < N >\nt=Var < T >\nextra=Var < Extra >\n\0",
            // A field whose type changed, and so its binding.
            "test::App\nn=Var < N >\nt=Var < Other >\n\0",
            // A field the module no longer has.
            "test::App\nn=Var < N >\n\0",
            // Another handler.
            "test::Other\nn=Var < N >\nt=Var < T >\n\0",
        ] {
            let module = crate::build::record_module(wrong);
            assert!(
                Contract::required(&module, &declared, &reviewed).is_err(),
                "{wrong:?}"
            );
        }
        let error = Contract::required(
            &crate::build::record_module(
                "test::App\nn=Var < N >\nt=Var < T >\nextra=Var < Extra >\n\0",
            ),
            &declared,
            &reviewed,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("extra: Var < Extra >"),
            "{error}"
        );
        // A kind the reviewed contract does not give the binding.
        let mut retyped = reviewed.clone();
        retyped.get_mut("test::App").unwrap()[0].kind = Some("String".into());
        let module = crate::build::record_module("test::App\nn=Var < N >\nt=Var < T >\n\0");
        let required = Contract::required(&module, &declared, &retyped).unwrap();
        assert!(required.check(&declared).is_err());
        // A binding the reviewed contract does not list is refused too.
        let unlisted = record(&[("n", "Var < N >", "N"), ("t", "Var < T >", "EXTRA")]);
        assert!(Contract::required(&module_of(&unlisted), &declared, &unlisted).is_err());
        assert!(Contract::required(b"test::App\nN=u8\n", &declared, &reviewed).is_err());
    }

    fn module_of(record: &Record) -> Vec<u8> {
        let mut text = String::new();
        for (name, fields) in record {
            text.push_str(name);
            text.push('\n');
            for field in fields {
                text.push_str(&format!("{}={}\n", field.field, field.ty));
            }
            text.push('\0');
        }
        crate::build::record_module(&text)
    }

    #[test]
    fn refuses_extras_type_confusion_and_overflow_without_echoing_values() {
        let contract = Contract::parse("test::App\nN=u8\n").unwrap();
        let mut env = BTreeMap::new();
        assert!(contract.validate(&env).is_err());
        for text in ["256", "-1", "do-not-echo"] {
            env.insert("N".to_owned(), Binding::PlainText { text: text.into() });
            assert!(
                !contract
                    .validate(&env)
                    .unwrap_err()
                    .to_string()
                    .contains(text)
            );
        }
        env.insert(
            "N".into(),
            Binding::Queue {
                queue_name: "queue".into(),
            },
        );
        assert!(contract.validate(&env).is_err());
        env.insert("N".into(), Binding::PlainText { text: "255".into() });
        contract.validate(&env).unwrap();
        env.insert(
            "EXTRA".into(),
            Binding::D1 {
                database_id: "extra".into(),
            },
        );
        assert!(contract.validate(&env).is_err());
    }
}
