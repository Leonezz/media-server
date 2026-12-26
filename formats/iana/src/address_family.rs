use std::{
    fmt,
    net::{IpAddr, SocketAddr},
};

use wire_codec::{SpecRef, ValueInfo, ValueKey, ValueStatus};

// https://www.iana.org/assignments/address-family-numbers/address-family-numbers.xhtml
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AddressFamily(u16);

impl AddressFamily {
    pub const IPV4: Self = IPv4::ADDRESS_FAMILY;
    pub const IPV6: Self = IPv6::ADDRESS_FAMILY;

    pub fn new(value: u16) -> Option<Self> {
        if is_registered(value) {
            return Some(Self(value));
        }
        None
    }

    pub const fn inner(&self) -> u16 {
        self.0
    }

    /// Construct an `AddressFamily` directly from a wire value without rejecting
    /// unregistered numbers, so higher layers can return protocol-specific errors
    /// (e.g., RFC 6156 `440 Address Family not Supported`).
    pub const fn from_wire(value: u16) -> Self {
        Self(value)
    }
}

impl fmt::Display for AddressFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(a) = from_address_family(*self) {
            write!(f, "{}({})", a.name, a.decimal)
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

impl fmt::Debug for AddressFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(a) = from_address_family(*self) {
            f.debug_struct("AddressFamily")
                .field("decimal", &a.decimal)
                .field("name", &a.name)
                .field("description", &a.description)
                .field("refs", &a.refs)
                .finish()
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressFamilyInfo {
    pub decimal: u16,
    pub address_family: AddressFamily,
    pub name: &'static str,
    pub description: &'static str,
    pub refs: &'static [SpecRef],
    /// Original registry attribution when it is not a standard.
    pub registration_note: Option<&'static str>,
}

pub trait AddressFamilyStatic {
    const DECIMAL: u16;
    const ADDRESS_FAMILY: AddressFamily;
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    const REFS: &'static [SpecRef];
}

pub fn is_registered(number: u16) -> bool {
    from_number(number).is_some()
}

pub fn from_number(number: u16) -> Option<&'static AddressFamilyInfo> {
    REGISTERED_ADDRESS_FAMILIES
        .iter()
        .find(|item| item.decimal == number)
}

pub fn from_address_family(address_family: AddressFamily) -> Option<&'static AddressFamilyInfo> {
    from_number(address_family.0)
}

pub fn for_address(addr: &SocketAddr) -> AddressFamily {
    for_ip_address(&addr.ip())
}

pub fn for_ip_address(ip_addr: &IpAddr) -> AddressFamily {
    match ip_addr {
        IpAddr::V4(_) => IPv4::ADDRESS_FAMILY,
        IpAddr::V6(_) => IPv6::ADDRESS_FAMILY,
    }
}

macro_rules! define_address_families {
    ($(($number:expr, $name:ident, $description:expr, $refs:expr $(, $note:literal)?)),* $(,)?) => {
        $(
            #[allow(non_camel_case_types)]
            pub struct $name;

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "{}({})", stringify!($name), $number)
                }
            }

            impl fmt::Debug for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.debug_struct(stringify!($name))
                        .field("decimal", &$number)
                        .field("description", &$description)
                        .field("refs", &Self::REFS)
                        .finish()
                }
            }

            impl AddressFamilyStatic for $name {
                const DECIMAL: u16 = $number;
                const ADDRESS_FAMILY: AddressFamily = AddressFamily($number);
                const NAME: &'static str = stringify!($name);
                const DESCRIPTION: &'static str = $description;
                const REFS: &'static [SpecRef] = $refs;
            }
        )*

        pub const REGISTERED_ADDRESS_FAMILIES: &[AddressFamilyInfo] = &[
            $(
                AddressFamilyInfo {
                    decimal: $number,
                    address_family: AddressFamily($number),
                    name: stringify!($name),
                    description: $description,
                    refs: $refs,
                    registration_note: registration_note!($($note)?),
                },
            )*
        ];
    };
}

define_address_families!(
    (1, IPv4, "IP (IP version 4)", &[]),
    (2, IPv6, "IP6 (IP version 6)", &[]),
    (3, NSAP, "NSAP", &[]),
    (4, HDLC, "HDLC (8-bit multidrop)", &[]),
    (5, BBN_1822, "BBN 1822", &[]),
    (
        6,
        A_802,
        "802 (includes all 802 media plus Ethernet \"canonical format\")",
        &[]
    ),
    (7, E_163, "E.163", &[]),
    (8, E_164, "E.164 (SMDS, Frame Relay, ATM)", &[]),
    (9, F_69, "F.69 (Telex)", &[]),
    (10, X_121, "X.121 (X.25, Frame Relay)", &[]),
    (11, IPX, "IPX", &[]),
    (12, Appletalk, "Appletalk", &[]),
    (13, DecnetIV, "Decnet IV", &[]),
    (14, BanyanVines, "Banyan Vines", &[]),
    (
        15,
        E_164_NSAP,
        "E.164 with NSAP format subaddress",
        &[],
        "[ATM Forum UNI 3.1. October 1995.][Andy Malis](mailto:agmalis&gmail.com)"
    ),
    (16, DNS, "DNS (Domain Name System)", &[]),
    (
        17,
        DistinguishedName,
        "Distinguished Name",
        &[],
        "[Charles Lynn](mailto:clynn&bbn.com)"
    ),
    (
        18,
        ASNumber,
        "AS Number",
        &[],
        "[Charles Lynn](mailto:clynn&bbn.com)"
    ),
    (
        19,
        XTP_IPv4,
        "XTP over IP version 4",
        &[],
        "[Mike Saul](mailto:mike&nentat.com)"
    ),
    (
        20,
        XTP_IPv6,
        "XTP over IP version 6",
        &[],
        "[Mike Saul](mailto:mike&nentat.com)"
    ),
    (
        21,
        XTP_NATIVE,
        "XTP native mode XTP",
        &[],
        "[Mike Saul](mailto:mike&nentat.com)"
    ),
    (
        22,
        FCWWPN,
        "Fibre Channel World-Wide Port Name",
        &[],
        "[Mark Bakke](mailto:mbakke&cisco.com)"
    ),
    (
        23,
        FCWWNN,
        "Fibre Channel World-Wide Node Name",
        &[],
        "[Mark Bakke](mailto:mbakke&cisco.com)"
    ),
    (
        24,
        GWID,
        "GWID",
        &[],
        "[Subra Hegde](mailto:subrah&cisco.com)"
    ),
    (
        25,
        AFI,
        "AFI for L2VPN information",
        refs!(RFC4761, RFC4762)
    ),
    (
        26,
        MPLS_TP_EI,
        "MPLS-TP Section Endpoint Identifier",
        refs!(RFC7212)
    ),
    (
        27,
        MPLS_TP_LSP_EI,
        "MPLS-TP LSP Endpoint Identifier",
        refs!(RFC7212)
    ),
    (
        28,
        MPLS_TP_PEI,
        "MPLS-TP Pseudowire Endpoint Identifier",
        refs!(RFC7212)
    ),
    (
        29,
        MP_IPv4,
        "MT IP: Multi-Topology IP version 4",
        refs!(RFC7307)
    ),
    (
        30,
        MT_IPv6,
        "MT IPv6: Multi-Topology IP version 6",
        refs!(RFC7307)
    ),
    (31, BGP_SFC, "BGP SFC", refs!(RFC9015)),
    (
        16384,
        EIGRP_COMMON,
        "EIGRP Common Service Family",
        &[],
        "[Donnie Savage](mailto:dsavage&cisco.com)"
    ),
    (
        16385,
        EIGRP_IPv4,
        "EIGRP IPv4 Service Family",
        &[],
        "[Donnie Savage](mailto:dsavage&cisco.com)"
    ),
    (
        16386,
        EIGRP_IPv6,
        "EIGRP IPv6 Service Family",
        &[],
        "[Donnie Savage](mailto:dsavage&cisco.com)"
    ),
    (
        16387,
        LCAF,
        "LISP Canonical Address Format (LCAF)",
        &[],
        "[David Meyer](mailto:dmm&1-4-5.net)"
    ),
    (16388, BGP_LS, "BGP-LS", refs!(RFC9552)),
    (16389, MAC_48, "48-bit MAC", refs!(RFC7042)),
    (16390, MAC_64, "64-bit MAC", refs!(RFC7042)),
    (16391, OUI, "OUI", refs!(RFC7961)),
    (16392, MAC_24, "MAC/24", refs!(RFC7961)),
    (16393, MAC_40, "MAC/40", refs!(RFC7961)),
    (16394, IPv6_64, "IPv6/64", refs!(RFC7961)),
    (16395, RBPI, "RBridge Port ID", refs!(RFC7961)),
    (16396, TRILL, "TRILL Nickname", refs!(RFC7455)),
    (
        16397,
        UUID,
        "Universally Unique Identifier (UUID)",
        &[],
        "[Nischal Sheth](mailto:nischal.sheth&gmail.com)"
    ),
    (16398, RPAFI, "Routing Policy AFI", refs!(RPD_02)),
    (16399, MPLS, "MPLS Namespaces", refs!(MPLS_NAMESPACES_03)),
);

inspect_registry!(
    AddressFamily,
    "iana.address_family",
    IANA_ADDRESS_FAMILIES,
    REGISTERED_ADDRESS_FAMILIES,
    |row| ValueInfo {
        key: ValueKey::Exact(row.decimal as u64),
        label: row.name,
        summary: Some(row.description),
        status: ValueStatus::Assigned,
        refs: row.refs,
    }
);
