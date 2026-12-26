//! An enum whose variants have names on the wire, made from one list.

/// `text_enum!(Name, text_fn { Variant = "name", .. })` makes the enum, `NAMES` in the order of the variants, the
/// function from a variant to its name (`text_fn`) and `parse`, its opposite.
macro_rules! text_enum {
    ($(#[$m:meta])* $name:ident, $text:ident { $($var:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($var),+ }
        impl $name {
            pub const NAMES: [&'static str; [$($s),+].len()] = [$($s),+];
            pub fn $text(self) -> &'static str {
                match self { $($name::$var => $s),+ }
            }
            pub fn parse(t: &str) -> Option<$name> {
                match t { $($s => Some($name::$var),)+ _ => None }
            }
        }
    };
}
pub(crate) use text_enum;
