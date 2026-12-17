//! A descriptor is emitted by the same derive that decodes the environment.
//! Read it from the pinned upload, never from a second build or a sidecar.
use std::{collections::BTreeMap, path::Path};

use crate::Binding;
use serde::Serialize;
use spelter::{Artifact, Error, Result};
use wasmparser::{Parser, Payload, Validator};

pub(crate) const SECTION: &str = "spelter.worker.v1";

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

    pub fn read(modules: &Artifact) -> Result<Self> {
        let files = modules.read_dir()?;
        let wasm = files
            .get(Path::new("index_bg.wasm"))
            .ok_or_else(|| Error::invalid("missing index_bg.wasm"))?;
        Self::from_wasm(wasm)
    }

    pub(crate) fn from_wasm(wasm: &[u8]) -> Result<Self> {
        Validator::new()
            .validate_all(wasm)
            .map_err(|_| Error::invalid("malformed Worker module"))?;
        let mut contract = None;
        for payload in Parser::new(0).parse_all(wasm) {
            if let Payload::CustomSection(section) =
                payload.map_err(|_| Error::invalid("malformed Worker module"))?
                && section.name() == SECTION
            {
                if contract.is_some() {
                    return Err(Error::invalid("multiple Worker binding contracts"));
                }
                let text = std::str::from_utf8(section.data())
                    .map_err(|_| Error::invalid("invalid Worker contract encoding"))?;
                contract = Some(Self::parse(text)?);
            }
        }
        contract.ok_or_else(|| {
            Error::invalid("missing Worker binding contract. Build the Website with its own build")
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
pub(crate) fn module(contracts: &[&str]) -> Vec<u8> {
    let mut module = wasm_encoder::Module::new();
    for contract in contracts {
        module.section(&wasm_encoder::CustomSection {
            name: SECTION.into(),
            data: contract.as_bytes().into(),
        });
    }
    module.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_one_unambiguous_section_in_any_field_order() {
        let native = Contract::parse("test::App\nN=u8\nT=bool\n").unwrap();
        let wasm = Contract::from_wasm(&module(&["test::App\nT=bool\nN=u8\n"])).unwrap();
        wasm.check(&native).unwrap();
        for missing in [
            module(&[]),
            module(&["test::App\n", "test::App\n"]),
            module(&["test::App\nN=u8\nN=bool\n"]),
            module(&["test::App\nN=u8"]),
            module(&["test::App\nother::App\n"]),
            b"test::App\nN=u8\nT=bool\n".to_vec(),
        ] {
            assert!(Contract::from_wasm(&missing).is_err());
        }
        for mismatch in [
            "test::Other\nN=u8\nT=bool\n",
            "test::App\nN=i8\nT=bool\n",
            "test::App\nN=u8\n",
        ] {
            assert!(
                Contract::from_wasm(&module(&[mismatch]))
                    .unwrap()
                    .check(&native)
                    .is_err()
            );
        }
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
