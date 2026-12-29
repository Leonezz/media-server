//! Each syntax owns its assignments. Preserve unknown values with their
//! table identity and derive the forward and reverse mappings together.
/// A reserved code that was actually observed in its own table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserved<T> {
    pub(crate) raw: u8,
    table: std::marker::PhantomData<fn() -> T>,
}

impl<T> Reserved<T> {
    pub(crate) fn new(raw: u8) -> Self {
        Self {
            raw,
            table: std::marker::PhantomData,
        }
    }
}

impl<T> From<Reserved<T>> for u64 {
    fn from(v: Reserved<T>) -> Self {
        v.raw.into()
    }
}

// Use the same numeric assignments for construction, reverse mapping
// and the field reference table. A code outside these sets is forbidden.
macro_rules! codes {
    ($spec:path, $name:ident, $table:literal, $clause:literal, $width:literal, $field:literal, {
        $($key:literal => $variant:ident,)+
    } reserved [$($single:literal),*] [$($lo:literal ..= $hi:literal),*]) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(table = $table, spec = $spec, clause = $clause)]
        pub enum $name {
            $(
                #[inspect(value = $key)]
                $variant,
            )+
            #[inspect($(value = $single,)* $(range = $lo..=$hi,)* status = reserved)]
            Reserved(Reserved<Self>),
        }

        impl $name {
            pub(super) const BITS: u32 = $width;
        }

        impl TryFrom<u8> for $name {
            type Error = $crate::VideoError;
            fn try_from(code: u8) -> Result<Self, Self::Error> {
                match u16::from(code) {
                    $($key => Ok(Self::$variant),)+
                    $($single => Ok(Self::Reserved(Reserved::new(code))),)*
                    $($lo..=$hi => Ok(Self::Reserved(Reserved::new(code))),)*
                    _ => Err($crate::error::invalid($field, code)),
                }
            }
        }

        impl From<$name> for u8 {
            fn from(code: $name) -> u8 {
                match code {
                    $($name::$variant => $key,)+
                    $name::Reserved(v) => v.raw,
                }
            }
        }
    };
}

pub(crate) use codes;

// Normative Annex B tables are checked at constant evaluation.
pub(crate) const fn codebook<T: Copy, const N: usize>(
    codes: &[(&str, T)],
) -> wire_codec::VlcTable<T, N> {
    match wire_codec::VlcTable::try_new(codes) {
        Ok(book) => book,
        Err(_) => panic!("invalid MPEG video codebook"),
    }
}
