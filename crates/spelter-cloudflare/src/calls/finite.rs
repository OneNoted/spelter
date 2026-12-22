use std::fmt;

use serde::Serialize;
use serde::ser;

// serde_json writes a NaN or an infinity as null, which reads back as another value.
// https://github.com/serde-rs/json/blob/v1.0.157/src/ser.rs#L169-L180
pub(crate) fn finite<T: Serialize + ?Sized>(value: &T) -> bool {
    !matches!(value.serialize(Probe), Err(Probed::NotFinite))
}

struct Probe;

#[derive(Debug)]
enum Probed {
    NotFinite,
    Other,
}

impl fmt::Display for Probed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not finite")
    }
}

impl std::error::Error for Probed {}

impl ser::Error for Probed {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Probed::Other
    }
}

fn float(finite: bool) -> Result<(), Probed> {
    finite.then_some(()).ok_or(Probed::NotFinite)
}

macro_rules! fine {
    ($($method:ident($($argument:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $argument),*) -> Result<(), Probed> {
            Ok(())
        })*
    };
}

impl ser::Serializer for Probe {
    type Ok = ();
    type Error = Probed;
    type SerializeSeq = Probe;
    type SerializeTuple = Probe;
    type SerializeTupleStruct = Probe;
    type SerializeTupleVariant = Probe;
    type SerializeMap = Probe;
    type SerializeStruct = Probe;
    type SerializeStructVariant = Probe;

    fine!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    fn serialize_f32(self, value: f32) -> Result<(), Probed> {
        float(value.is_finite())
    }

    fn serialize_f64(self, value: f64) -> Result<(), Probed> {
        float(value.is_finite())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Probed> {
        value.serialize(self)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Probed> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        value: &T,
    ) -> Result<(), Probed> {
        value.serialize(self)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_tuple(self, _: usize) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Probe, Probed> {
        Ok(self)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Probe, Probed> {
        Ok(self)
    }
}

macro_rules! each {
    ($($compound:ident :: $method:ident($($key:ty)?)),* $(,)?) => {
        $(impl ser::$compound for Probe {
            type Ok = ();
            type Error = Probed;

            fn $method<T: Serialize + ?Sized>(&mut self, $(_: $key,)? value: &T) -> Result<(), Probed> {
                value.serialize(Probe)
            }

            fn end(self) -> Result<(), Probed> {
                Ok(())
            }
        })*
    };
}

each!(
    SerializeSeq::serialize_element(),
    SerializeTuple::serialize_element(),
    SerializeTupleStruct::serialize_field(),
    SerializeTupleVariant::serialize_field(),
    SerializeStruct::serialize_field(&'static str),
    SerializeStructVariant::serialize_field(&'static str),
);

impl ser::SerializeMap for Probe {
    type Ok = ();
    type Error = Probed;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Probed> {
        key.serialize(Probe)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Probed> {
        value.serialize(Probe)
    }

    fn end(self) -> Result<(), Probed> {
        Ok(())
    }
}
