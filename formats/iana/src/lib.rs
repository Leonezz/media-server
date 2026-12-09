pub mod address_family;
pub mod errors;
pub mod media_types;
pub mod protocol_numbers;
pub mod rtp_parameters;

#[macro_export]
macro_rules! rfc_url {
    ($rfc:ident) => {
        concat!(
            "[",
            stringify!($rfc),
            "]",
            "(https://www.rfc-editor.org/rfc/",
            stringify!($rfc),
            ".html)"
        )
    };
    ($rfc:ident, $($rest:ident),+ $(,)?) => {
        concat!(
            rfc_url!($rfc),
            ", ",
            rfc_url!($($rest),+)
        )
    };
}
