use std::fmt;

use serde::Serialize;
use serde::ser;

// serde_json writes a NaN or an infinity as null, which reads back as another value.
// https://github.com/serde-rs/json/blob/v1.0.157/src/ser.rs#L169-L180
// It writes Some(value) as the value alone and None as null, so Some(None) reads back as None.
// https://github.com/serde-rs/json/blob/v1.0.157/src/ser.rs#L271-L281
pub(crate) fn unwritable<T: Serialize + ?Sized>(value: &T) -> Option<&'static str> {
    match value.serialize(Probe) {
        Err(Probed::NotFinite) => Some("a number that is not finite, which JSON cannot carry"),
        Err(Probed::Collapsed) => Some(
            "Some of a value JSON writes as null, such as Some(None), which reads back as None",
        ),
        _ => None,
    }
}

struct Probe;

#[derive(Debug)]
enum Probed {
    NotFinite,
    Collapsed,
    Other,
}

impl fmt::Display for Probed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not written as it is")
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
        if value.serialize(Null).is_ok() {
            return Err(Probed::Collapsed);
        }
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

struct Null;

macro_rules! written {
    ($($method:ident($($argument:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $argument),*) -> Result<(), Probed> {
            Err(Probed::Other)
        })*
    };
}

macro_rules! compound {
    ($($method:ident($($argument:ty),*) -> $compound:ident),* $(,)?) => {
        $(fn $method(self, $(_: $argument),*) -> Result<Self::$compound, Probed> {
            Err(Probed::Other)
        })*
    };
}

impl ser::Serializer for Null {
    type Ok = ();
    type Error = Probed;
    type SerializeSeq = ser::Impossible<(), Probed>;
    type SerializeTuple = ser::Impossible<(), Probed>;
    type SerializeTupleStruct = ser::Impossible<(), Probed>;
    type SerializeTupleVariant = ser::Impossible<(), Probed>;
    type SerializeMap = ser::Impossible<(), Probed>;
    type SerializeStruct = ser::Impossible<(), Probed>;
    type SerializeStructVariant = ser::Impossible<(), Probed>;

    fine!(
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
    );

    written!(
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
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    compound!(
        serialize_seq(Option<usize>) -> SerializeSeq,
        serialize_tuple(usize) -> SerializeTuple,
        serialize_tuple_struct(&'static str, usize) -> SerializeTupleStruct,
        serialize_tuple_variant(&'static str, u32, &'static str, usize) -> SerializeTupleVariant,
        serialize_map(Option<usize>) -> SerializeMap,
        serialize_struct(&'static str, usize) -> SerializeStruct,
        serialize_struct_variant(&'static str, u32, &'static str, usize) -> SerializeStructVariant,
    );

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
        _: &T,
    ) -> Result<(), Probed> {
        Err(Probed::Other)
    }
}
