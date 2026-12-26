//! The field tables' types. Each record's table sits beside its parser, which refuses the keys it does not list;
//! `schema` renders the same table. The feed records' parsers are in `bold-helper-core`: their tables are in `schema`.

use crate::json::Value;

#[derive(Clone, Copy)]
pub(crate) enum Ty {
    Str,
    Int,
    Bool,
    Any,
    /// A JSON object with free keys.
    Map,
    IntConst(i64),
    /// A string from a closed list, taken from the Rust enum (`Src::NAMES`).
    Enum(&'static [&'static str]),
    VerbEnum,
    ExitEnum,
    StrArray,
    IntArray,
    Object(&'static Rec),
    ArrayOf(&'static Rec),
    /// A pattern-constrained string.
    Pattern(&'static str),
}

pub(crate) struct Field {
    pub(crate) name: &'static str,
    pub(crate) ty: Ty,
    pub(crate) required: bool,
    pub(crate) nullable: bool,
    pub(crate) doc: &'static str,
}

/// A key that must be there.
pub(crate) const fn req(name: &'static str, ty: Ty, doc: &'static str) -> Field {
    Field {
        name,
        ty,
        required: true,
        nullable: false,
        doc,
    }
}

/// A key that may be absent.
pub(crate) const fn opt(name: &'static str, ty: Ty, doc: &'static str) -> Field {
    Field {
        required: false,
        ..req(name, ty, doc)
    }
}

impl Field {
    /// Its value may be null.
    pub(crate) const fn nullable(self) -> Field {
        Field {
            nullable: true,
            ..self
        }
    }
}

pub struct Rec {
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    /// Do unknown keys pass? A reader of events and envelopes ignores them; a request does not.
    pub(crate) open: bool,
    pub(crate) fields: &'static [Field],
}

impl Rec {
    /// The keys of the object `v` that the record has no field for, in the object's order.
    pub fn unknown_keys<'v>(&'v self, v: &'v Value) -> impl Iterator<Item = &'v str> {
        let keys = v.as_obj().into_iter().flatten().map(|(k, _)| k.as_str());
        keys.filter(|k| !self.fields.iter().any(|f| f.name == *k))
    }
}
