use std::fmt;

use wire_codec::{SpecRef, ValueInfo, ValueKey, ValueStatus};

/// https://www.iana.org/assignments/protocol-numbers/protocol-numbers.xhtml
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Protocol(u8);

impl Protocol {
    pub const TCP: Self = TCP::PROTOCOL;
    pub const UDP: Self = UDP::PROTOCOL;

    pub fn new(value: u8) -> Option<Self> {
        if is_registered(value) {
            return Some(Self(value));
        }
        None
    }

    pub const fn inner(&self) -> u8 {
        self.0
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(p) = from_protocol(*self) {
            write!(f, "{}({})", p.keyword, p.decimal)
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

impl fmt::Debug for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(p) = from_protocol(*self) {
            f.debug_struct("Protocol")
                .field("decimal", &p.decimal)
                .field("keyword", &p.keyword)
                .field("protocol_name", &p.protocol_name)
                .field("ipv6_extension_header", &p.ipv6_extension_header)
                .field("refs", &p.refs)
                .field("deprecated", &p.deprecated)
                .finish()
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolInfo {
    pub decimal: u8,
    pub protocol: Protocol,
    pub keyword: &'static str,
    pub protocol_name: &'static str,
    pub ipv6_extension_header: bool,
    pub refs: &'static [SpecRef],
    /// Original registry attribution when it is not a standard.
    pub registration_note: Option<&'static str>,
    pub deprecated: bool,
}

impl ProtocolInfo {
    pub const fn decimal(&self) -> u8 {
        self.decimal
    }

    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub const fn keyword(&self) -> &'static str {
        self.keyword
    }

    pub const fn protocol_name(&self) -> &'static str {
        self.protocol_name
    }
}

pub trait ProtocolNumberStatic {
    const DECIMAL: u8;
    const PROTOCOL: Protocol;
    const KEYWORD: &'static str;
    const PROTOCOL_NAME: &'static str;
    const IPV6_EXTENSION_HEADER: bool;
    const REFS: &'static [SpecRef];
    const DEPRECATED: bool;
}

pub fn is_registered(number: u8) -> bool {
    from_number(number).is_some()
}

pub fn from_number(number: u8) -> Option<&'static ProtocolInfo> {
    REGISTERED_PROTOCOLS
        .iter()
        .find(|item| item.decimal == number)
}

pub fn from_protocol(protocol: Protocol) -> Option<&'static ProtocolInfo> {
    from_number(protocol.0)
}

macro_rules! define_protocol_numbers {
    ($(($number:expr, $name:ident, $deprecated:expr, $protocol:expr, $ipv6:expr, $refs:expr $(, $note:literal)?)),* $(,)?) => {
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
                        .field("keyword", &stringify!($name))
                        .field("protocol_name", &$protocol)
                        .field("ipv6_extension_header", &$ipv6)
                        .field("deprecated", &$deprecated)
                        .field("refs", &Self::REFS)
                        .finish()
                }
            }

            impl ProtocolNumberStatic for $name {
                const DECIMAL: u8 = $number;
                const PROTOCOL: Protocol = Protocol($number);
                const KEYWORD: &'static str = stringify!($name);
                const PROTOCOL_NAME: &'static str = $protocol;
                const IPV6_EXTENSION_HEADER: bool = $ipv6;
                const REFS: &'static [SpecRef] = $refs;
                const DEPRECATED: bool = $deprecated;
            }
        )*

        pub const REGISTERED_PROTOCOLS: &[ProtocolInfo] = &[
            $(
                ProtocolInfo {
                    decimal: $number,
                    protocol: Protocol($number),
                    keyword: stringify!($name),
                    protocol_name: $protocol,
                    ipv6_extension_header: $ipv6,
                    refs: $refs,
                    registration_note: registration_note!($($note)?),
                    deprecated: $deprecated,
                },
            )*
        ];
    };
}

define_protocol_numbers!(
    (
        0,
        HOPOPT,
        false,
        "IPv6 Hop-by-Hop Option",
        true,
        refs!(RFC8200)
    ),
    (
        1,
        ICMP,
        false,
        "Internet Control Message",
        false,
        refs!(RFC792)
    ),
    (
        2,
        IGMP,
        false,
        "Internet Group Management",
        false,
        refs!(RFC1112)
    ),
    (3, GGP, false, "Gateway-to-Gateway", false, refs!(RFC823)),
    (4, IPv4, false, "IPv4 encapsulation", false, refs!(RFC2003)),
    (5, ST, false, "Stream", false, refs!(RFC1190, RFC1819)),
    (6, TCP, false, "Transmission Control", false, refs!(RFC9293)),
    (
        7,
        CBT,
        false,
        "CBT",
        false,
        &[],
        "[Tony Ballardie](mailto:A.Ballardie&cs.ucl.ac.uk)"
    ),
    (
        8,
        EGP,
        false,
        "Exterior Gateway Protocol",
        false,
        refs!(RFC888),
        "[David Mills](mailto:Mills&huey.udel.edu)"
    ),
    (
        9,
        IGP,
        false,
        "any private interior gateway (used by Cisco for their IGRP)",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (
        10,
        BBN_RCC_MON,
        false,
        "BBN RCC Monitoring",
        false,
        &[],
        "[Steve Chipman](mailto:Chipman&f.bbn.com)"
    ),
    (
        11,
        NVP_II,
        false,
        "Network Voice Protocol",
        false,
        refs!(RFC741),
        "[Steve Casner](mailto:casner&isi.edu)"
    ),
    (
        12,
        PUP,
        false,
        "PUP",
        false,
        &[],
        "[Boggs, D., J. Shoch, E. Taft, and R. Metcalfe, \"PUP: An Internetwork Architecture\", XEROX Palo Alto Research Center, CSL-79-10, July 1979; also in IEEE Transactions on Communication, Volume COM-28, Number 4, April 1980.][[XEROX]]"
    ),
    (
        13,
        ARGUS,
        true,
        "ARGUS",
        false,
        &[],
        "[Robert W. Scheifler](mailto:rscheifler&comcast.net)"
    ),
    (
        14,
        EMCON,
        false,
        "EMCON",
        false,
        &[],
        "[Bich Nguyen](mailto:bitnguyen&gmail.com)"
    ),
    (
        15,
        XNET,
        false,
        "Cross Net Debugger",
        false,
        &[],
        "[Haverty, J., \"XNET Formats for Internet Protocol Version 4\", IEN 158, October 1980.][Jack Haverty](mailto:jhaverty&oracle.com)"
    ),
    (
        16,
        CHAOS,
        false,
        "Chaos",
        false,
        &[],
        "[J. Noel Chiappa](mailto:JNC&xx.lcs.mit.edu)"
    ),
    (
        17,
        UDP,
        false,
        "User Datagram",
        false,
        refs!(RFC768),
        "[Jon Postel](mailto:postel&isi.edu)"
    ),
    (
        18,
        MUX,
        false,
        "Multiplexing",
        false,
        &[],
        "[Cohen, D. and J. Postel, \"Multiplexing Protocol\", IEN 90, USC/Information Sciences Institute, May 1979.][Jon Postel](mailto:postel&isi.edu)"
    ),
    (
        19,
        DCN_MEAS,
        false,
        "DCN Measurement Subsystems",
        false,
        &[],
        "[David Mills](mailto:Mills&huey.udel.edu)"
    ),
    (
        20,
        HMP,
        false,
        "Host Monitoring",
        false,
        refs!(RFC869),
        "[Bob Hinden](mailto:bob.hinden&gmail.com)"
    ),
    (
        21,
        PRM,
        false,
        "Packet Radio Measurement",
        false,
        &[],
        "[Zaw-Sing Su](mailto:ZSu&tsca.istc.sri.)"
    ),
    (
        22,
        XNS_IDP,
        false,
        "XEROX NS IDP",
        false,
        &[],
        "[\"The Ethernet, A Local Area Network: Data Link Layer and Physical Layer Specification\", \
    AA-K759B-TK, Digital Equipment Corporation, Maynard, MA. \
    Also as: \"The Ethernet - A Local Area Network\", Version 1.0, Digital Equipment Corporation, \
    Intel Corporation, Xerox Corporation, September 1980. \
    And: \"The Ethernet, A Local Area Network: Data Link Layer and Physical Layer Specifications\", \
    Digital, Intel and Xerox, November 1982. \
    And: XEROX, \"The Ethernet, A Local Area Network: Data Link Layer and Physical Layer Specification\", \
    X3T51/80-50, Xerox Corporation, Stamford, CT., October 1980.][[XEROX]]"
    ),
    (
        23,
        TRUNK_1,
        false,
        "Trunk-1",
        false,
        &[],
        "[Barry Boehm](mailto:boehm&arpa.mil)"
    ),
    (
        24,
        TRUNK_2,
        false,
        "Trunk-2",
        false,
        &[],
        "[Barry Boehm](mailto:boehm&arpa.mil)"
    ),
    (
        25,
        LEAF_1,
        false,
        "Leaf-1",
        false,
        &[],
        "[Barry Boehm](mailto:boehm&arpa.mil)"
    ),
    (
        26,
        LEAF_2,
        false,
        "Leaf-2",
        false,
        &[],
        "[Barry Boehm](mailto:boehm&arpa.mil)"
    ),
    (
        27,
        RDP,
        false,
        "Reliable Data Protocol",
        false,
        refs!(RFC908),
        "[Bob Hinden](mailto:bob.hinden&gmail.com)"
    ),
    (
        28,
        IRTP,
        false,
        "Internet Reliable Transaction",
        false,
        refs!(RFC938),
        "[Trudy Miller](mailto:Trudy&acc.com)"
    ),
    (
        29,
        ISO_TP4,
        false,
        "ISO Transport Protocol Class 4",
        false,
        refs!(RFC905),
        "[Robert Cole](mailto:robert&CS.UCL.AC.UK)"
    ),
    (
        30,
        NETBLT,
        false,
        "Bulk Data Transfer Protocol",
        false,
        refs!(RFC969),
        "[David Clark](mailto:ddc&lcs.mit.edu)"
    ),
    (
        31,
        MFE_NSP,
        false,
        "MFE Network Services Protocol",
        false,
        &[],
        "[Shuttleworth, B., \"A Documentary of MFENet, a National Computer Network\", \
    UCRL-52317, Lawrence Livermore Labs, Livermore, California, June 1977.]\
    [Barry Howard](mailto:Howard&nmfecc.llnl.gov)"
    ),
    (
        32,
        MERIT_INP,
        false,
        "MERIT Internodal Protocol",
        false,
        &[],
        "[Hans-Werner Braun](mailto:HWB&mcr.umich.edu)"
    ),
    (
        33,
        DCCP,
        false,
        "Datagram Congestion Control Protocol",
        false,
        refs!(RFC4340)
    ),
    (
        34,
        PC3,
        false,
        "Third Party Connect Protocol",
        false,
        &[],
        "[Stuart A. Friedberg](mailto:stuart&cs.wisc.edu)"
    ),
    (
        35,
        IDPR,
        false,
        "Inter-Domain Policy Routing Protocol",
        false,
        &[],
        "[Martha Steenstrup](mailto:MSteenst&bbn.com)"
    ),
    (
        36,
        XTP,
        false,
        "XTP",
        false,
        &[],
        "[Greg Chesson](mailto:Greg&sgi.com)"
    ),
    (
        37,
        DDP,
        false,
        "Datagram Delivery Protocol",
        false,
        &[],
        "[Wesley Craig](mailto:Wesley.Craig&terminator.cc.umich.edu)"
    ),
    (
        38,
        IDPR_CMTP,
        false,
        "IDPR Control Message Transport Proto",
        false,
        &[],
        "[Martha Steenstrup](mailto:MSteenst&bbn.com)"
    ),
    (
        39,
        TPPP,
        false,
        "TP++ Transport Protocol",
        false,
        &[],
        "[Dirk Fromhein](mailto:df&watershed.com)"
    ),
    (
        40,
        IL,
        false,
        "IL Transport Protocol",
        false,
        &[],
        "[Dave Presotto](mailto:presotto&plan9.att.com)"
    ),
    (41, IPv6, false, "IPv6 encapsulation", false, refs!(RFC2473)),
    (
        42,
        SDRP,
        false,
        "Source Demand Routing Protocol",
        false,
        &[],
        "[Deborah Estrin](mailto:estrin&usc.edu)"
    ),
    (
        43,
        IPv6_Route,
        false,
        "Routing Header for IPv6",
        true,
        &[],
        "[Steve Deering](mailto:deering&parc.xerox.com)"
    ),
    (
        44,
        IPv6_Frag,
        false,
        "Fragment Header for IPv6",
        true,
        &[],
        "[Steve Deering](mailto:deering&parc.xerox.com)"
    ),
    (
        45,
        IDRP,
        false,
        "Inter-Domain Routing Protocol",
        false,
        &[],
        "[Sue Hares](mailto:skh&merit.edu)"
    ),
    (
        46,
        RSVP,
        false,
        "Reservation Protocol",
        false,
        refs!(RFC2205, RFC3209),
        "[Bob Braden](mailto:braden&isi.edu)"
    ),
    (
        47,
        GRE,
        false,
        "Generic Routing Encapsulation",
        false,
        refs!(RFC2784),
        "[Tony Li](mailto:tony.li&tony.li)"
    ),
    (
        48,
        DSR,
        false,
        "Dynamic Source Routing Protocol",
        false,
        refs!(RFC4728)
    ),
    (49, BNA, false, "BNA", false, &[], "[Gary Salamon]"),
    (
        50,
        ESP,
        false,
        "Encap Security Payload",
        true,
        refs!(RFC4303)
    ),
    (51, AH, false, "Authentication Header", true, refs!(RFC4302)),
    (
        52,
        I_NLSP,
        false,
        "Integrated Net Layer Security TUBA",
        false,
        &[],
        "[K. Robert Glenn](mailto:glenn&osi.ncsl.nist.gov)"
    ),
    (
        53,
        SWIPE,
        true,
        "IP with Encryption",
        false,
        &[],
        "[John Ioannidis](mailto:ji&tla.org)"
    ),
    (
        54,
        NARP,
        false,
        "NBMA Address Resolution Protocol",
        false,
        refs!(RFC1735)
    ),
    (
        55,
        Min_IPv4,
        false,
        "Minimal IPv4 Encapsulation",
        false,
        refs!(RFC2004),
        "[Charlie Perkins](mailto:perk&watson.ibm.com)"
    ),
    (
        56,
        TLSP,
        false,
        "Transport Layer Security Protocol using Kryptonet key management",
        false,
        &[],
        "[Christer Oberg](mailto:chg&bull.se)"
    ),
    (
        57,
        SKIP,
        false,
        "SKIP",
        false,
        &[],
        "[Tom Markson](mailto:markson&osmosys.ingog.com)"
    ),
    (58, IPv6_ICMP, false, "ICMP for IPv6", false, refs!(RFC8200)),
    (
        59,
        IPv6_NoNxt,
        false,
        "No Next Header for IPv6",
        false,
        refs!(RFC8200)
    ),
    (
        60,
        IPv6_Opts,
        false,
        "Destination Options for IPv6",
        true,
        refs!(RFC8200)
    ),
    (
        61,
        HOST_INTERNAL,
        false,
        "any host internal protocol",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (
        62,
        CFTP,
        false,
        "CFTP",
        false,
        &[],
        "[Forsdick, H., \"CFTP\", Network Message, Bolt Beranek and Newman, January 1982.]\
    [Harry Forsdick](mailto:Forsdick&bbn.com)"
    ),
    (
        63,
        LOCAL_NETWORK,
        false,
        "any local network",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (
        64,
        SAT_EXPAK,
        false,
        "SATNET and Backroom EXPAK",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (65, KRYPTOLAN, false, "Kryptolan", false, &[], "[Paul Liu]"),
    (
        66,
        RVD,
        false,
        "MIT Remote Virtual Disk Protocol",
        false,
        &[],
        "[Michael Greenwald](mailto:Greenwald&scrc-stony-brook.symbolics.com)"
    ),
    (
        67,
        IPPC,
        false,
        "Internet Pluribus Packet Core",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        68,
        DISTRIBUTED_FILE_SYSTEM,
        false,
        "any distributed file system",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (
        69,
        SAT_MON,
        false,
        "SATNET Monitoring",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        70,
        VISA,
        false,
        "VISA Protocol",
        false,
        &[],
        "[Gene Tsudik](mailto:tsudik&usc.edu)"
    ),
    (
        71,
        IPCV,
        false,
        "Internet Packet Core Utility",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        72,
        CPNX,
        false,
        "Computer Protocol Network Executive",
        false,
        &[],
        "[David Mittnacht]"
    ),
    (
        73,
        CPHB,
        false,
        "Computer Protocol Heart Beat",
        false,
        &[],
        "[David Mittnacht]"
    ),
    (
        74,
        WSN,
        false,
        "Wang Span Network",
        false,
        &[],
        "[Victor Dafoulas]"
    ),
    (
        75,
        PVP,
        false,
        "Packet Video Protocol",
        false,
        &[],
        "[Steve Casner](mailto:casner&isi.edu)"
    ),
    (
        76,
        BR_SAT_MON,
        false,
        "Backroom SATNET Monitoring",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        77,
        SUN_ND,
        false,
        "SUN ND PROTOCOL-Temporary",
        false,
        &[],
        "[William Melohn](mailto:Melohn&sun.com)"
    ),
    (
        78,
        WB_MON,
        false,
        "WIDEBAND Monitoring",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        79,
        WB_EXPAK,
        false,
        "WIDEBAND EXPAK",
        false,
        &[],
        "[Steven Blumenthal](mailto:BLUMENTHAL&vax.bbn.com)"
    ),
    (
        80,
        ISO_IP,
        false,
        "ISO Internet Protocol",
        false,
        &[],
        "[Marshall T. Rose](mailto:mrose&dbc.mtview.ca.us)"
    ),
    (
        81,
        VMTP,
        false,
        "VMTP",
        false,
        &[],
        "[Dave Cheriton](mailto:cheriton&pescadero.stanford.edu)"
    ),
    (
        82,
        SECURE_VMTP,
        false,
        "SECURE-VMTP",
        false,
        &[],
        "[Dave Cheriton](mailto:cheriton&pescadero.stanford.edu)"
    ),
    (83, VINES, false, "VINES", false, &[], "[Brian Horn]"),
    (
        84,
        IPTM,
        false,
        "Internet Protocol Traffic Manager",
        false,
        &[],
        "[Jim Stevens](mailto:jasteven&rockwellcollins.com),\
    note: Until March 2023, value 84 was also assigned to TTP (Transaction Transport Protocol)."
    ),
    (
        85,
        NSFNET_IGP,
        false,
        "NSFNET-IGP",
        false,
        &[],
        "[Hans-Werner Braun](mailto:HWB&mcr.umich.edu)"
    ),
    (
        86,
        DGP,
        false,
        "Dissimilar Gateway Protocol",
        false,
        &[],
        "[M/A-COM Government Systems, \"Dissimilar Gateway Protocol Specification, Draft Version\", \
    Contract no. CS901145, November 16, 1987.][Mike_Little]"
    ),
    (
        87,
        TCF,
        false,
        "TCF",
        false,
        &[],
        "[Guillermo A. Loyola](mailto:LOYOLA&ibm.com)"
    ),
    (88, EIGRP, false, "EIGRP", false, refs!(RFC7868)),
    (
        89,
        OSPFIGP,
        false,
        "OSPFIGP",
        false,
        refs!(RFC1583, RFC2328, RFC5340),
        "[John Moy](mailto:jmoy&proteon.com)"
    ),
    (
        90,
        Sprite_RPC,
        false,
        "Sprite RPC Protocol",
        false,
        &[],
        "[Welch, B., \"The Sprite Remote Procedure Call System\", \
    Technical Report, UCB/Computer Science Dept., 86/302, University of California at Berkeley, June 1986.][Bruce Willins]"
    ),
    (
        91,
        LARP,
        false,
        "Locus Address Resolution Protocol",
        false,
        &[],
        "[Brian Horn]"
    ),
    (
        92,
        MTP,
        false,
        "Multicast Transport Protocol",
        false,
        &[],
        "[Susie Armstrong](mailto:Armstrong.wbst128&xerox.com)"
    ),
    (
        93,
        AX_25,
        false,
        "AX.25 Frames",
        false,
        &[],
        "[Brian Kantor](mailto:brian&ucsd.edu)"
    ),
    (
        94,
        IPIP,
        false,
        "IP-within-IP Encapsulation Protocol",
        false,
        &[],
        "[John Ioannidis](mailto:ji&tla.org)"
    ),
    (
        95,
        MICP,
        true,
        "Mobile Internetworking Control Pro.",
        false,
        &[],
        "[John Ioannidis](mailto:ji&tla.org)"
    ),
    (
        96,
        SCC_SP,
        false,
        "Semaphore Communications Sec. Pro.",
        false,
        &[],
        "[Howard Hart](mailto:hch&hybrid.com)"
    ),
    (
        97,
        ETHERIP,
        false,
        "Ethernet-within-IP Encapsulation",
        false,
        refs!(RFC3378)
    ),
    (
        98,
        ENCAP,
        false,
        "Encapsulation Header",
        false,
        refs!(RFC1241),
        "[Robert Woodburn](mailto:woody&cseic.saic.com)"
    ),
    (
        99,
        PRIVATE_ENCRYPTION_SCHEME,
        false,
        "any private encryption scheme",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (100, GMTP, false, "GMTP", false, &[], "[[RXB5]]"),
    (
        101,
        IFMP,
        false,
        "Ipsilon Flow Management Protocol",
        false,
        &[],
        "[Bob Hinden](mailto:bob.hinden&gmail.com),[November 1995, 1997.]"
    ),
    (
        102,
        PNNI,
        false,
        "PNNI over IP",
        false,
        &[],
        "[Ross Callon](mailto:rcallon&baynetworks.com)"
    ),
    (
        103,
        PIM,
        false,
        "Protocol Independent Multicast",
        false,
        refs!(RFC7761),
        "[Dino Farinacci](mailto:dino&cisco.com)"
    ),
    (
        104,
        ARIS,
        false,
        "ARIS",
        false,
        &[],
        "[Nancy Feldman](mailto:nkf&vnet.ibm.com)"
    ),
    (
        105,
        SCPS,
        false,
        "SCPS",
        false,
        &[],
        "[Robert Durst](mailto:durst&mitre.org)"
    ),
    (
        106,
        QNX,
        false,
        "QNX",
        false,
        &[],
        "[Michael Hunter](mailto:mphunter&qnx.com)"
    ),
    (
        107,
        A_N,
        false,
        "Active Networks",
        false,
        &[],
        "[Bob Braden](mailto:braden&isi.edu)"
    ),
    (
        108,
        IPComp,
        false,
        "IP Payload Compression Protocol",
        false,
        refs!(RFC2393)
    ),
    (
        109,
        SNP,
        false,
        "Sitara Networks Protocol",
        false,
        &[],
        "[Manickam R. Sridhar](mailto:msridhar&sitaranetworks.com)"
    ),
    (
        110,
        Compaq_Peer,
        false,
        "Compaq Peer Protocol",
        false,
        &[],
        "[Victor Volpe](mailto:vvolpe&smtp.microcom.com)"
    ),
    (
        111,
        IPX_in_IP,
        false,
        "IPX in IP",
        false,
        &[],
        "[CJ Lee](mailto:cj_lee&novell.com)"
    ),
    (
        112,
        VRRP,
        false,
        "Virtual Router Redundancy Protocol",
        false,
        refs!(RFC9568)
    ),
    (
        113,
        PGM,
        false,
        "PGM Reliable Transport Protocol",
        false,
        &[],
        "[Tony Speakman](mailto:speakman&cisco.com)"
    ),
    (
        114,
        ZERO_HOP_PROTOCOL,
        false,
        "any 0-hop protocol",
        false,
        &[],
        "[Internet Assigned Numbers Authority](mailto:iana&iana.org)"
    ),
    (
        115,
        L2TP,
        false,
        "Layer Two Tunneling Protocol",
        false,
        refs!(RFC3931),
        "[Bernard Aboba](mailto:bernarda&microsoft.com)"
    ),
    (
        116,
        DDX,
        false,
        "D-II Data Exchange (DDX)",
        false,
        &[],
        "[John Worley](mailto:worley&milehigh.net)"
    ),
    (
        117,
        IATP,
        false,
        "Interactive Agent Transfer Protocol",
        false,
        &[],
        "[John Murphy](mailto:john.m.murphy&mci.com)"
    ),
    (
        118,
        STP,
        false,
        "Schedule Transfer Protocol",
        false,
        &[],
        "[Jean-Michel Pittet](mailto:jmp&gandalf.engr.sgi.com)"
    ),
    (
        119,
        SRP,
        false,
        "SpectraLink Radio Protocol",
        false,
        &[],
        "[Mark Hamilton](mailto:mah&spectralink.com)"
    ),
    (
        120,
        UTI,
        false,
        "UTI",
        false,
        &[],
        "[Peter Lothberg](mailto:roll&stupi.se)"
    ),
    (
        121,
        SMP,
        false,
        "Simple Message Protocol",
        false,
        &[],
        "[Leif Ekblad](mailto:leif&rdos.net)"
    ),
    (
        122,
        SM,
        true,
        "Simple Multicast Protocol",
        false,
        refs!(SIMPLE_MULTICAST_03),
        "[Jon Crowcroft](mailto:jon&cs.ucl.ac.uk)"
    ),
    (
        123,
        PTP,
        false,
        "Performance Transparency Protocol",
        false,
        &[],
        "[Michael Welzl](mailto:michael&tk.uni-linz.ac.at)"
    ),
    (
        124,
        ISIS_over_IPv4,
        false,
        "",
        false,
        &[],
        "[Tony Przygienda](mailto:prz&siara.com)"
    ),
    (
        125,
        FIRE,
        false,
        "",
        false,
        &[],
        "[Criag Partridge](mailto:craig&bbn.com)"
    ),
    (
        126,
        CRTP,
        false,
        "Combat Radio Transport Protocol",
        false,
        &[],
        "[Robert Sautter](mailto:rsautter&acdnj.itt.com)"
    ),
    (
        127,
        CRUDP,
        false,
        "Combat Radio User Datagram",
        false,
        &[],
        "[Robert Sautter](mailto:rsautter&acdnj.itt.com)"
    ),
    (
        128,
        SSCOPMCE,
        false,
        "",
        false,
        &[],
        "[Kurt Waber](mailto:kurt.waber&swisscom.com)"
    ),
    (129, IPLT, false, "", false, &[], "[[Hollbach]]"),
    (
        130,
        SPS,
        false,
        "Secure Packet Shield",
        false,
        &[],
        "[Bill McIntosh](mailto:BMcIntosh&fortresstech.com)"
    ),
    (
        131,
        PIPE,
        false,
        "Private IP Encapsulation within IP",
        false,
        &[],
        "[Bernhard Petri](mailto:bernhard.petri&siemens.com)"
    ),
    (
        132,
        SCTP,
        false,
        "Stream Control Transmission Protocol",
        false,
        &[],
        "[Randall R. Stewart](mailto:rrs&lakerest.net)"
    ),
    (
        133,
        FC,
        false,
        "Fibre Channel",
        false,
        refs!(RFC6172),
        "[Murali Rajagopal](mailto:murali&gadzoox.com)"
    ),
    (134, RSVP_E2E_IGNORE, false, "", false, refs!(RFC3175)),
    (135, Mobility_Header, false, "", true, refs!(RFC6275)),
    (136, UDPLite, false, "", false, refs!(RFC3828)),
    (137, MPLS_in_IP, false, "", false, refs!(RFC4023)),
    (138, manet, false, "MANET Protocols", false, refs!(RFC5498)),
    (
        139,
        HIP,
        false,
        "Host Identity Protocol",
        true,
        refs!(RFC7401)
    ),
    (140, Shim6, false, "Shim6 Protocol", true, refs!(RFC5533)),
    (
        141,
        WESP,
        false,
        "Wrapped Encapsulating Security Payload",
        false,
        refs!(RFC5840)
    ),
    (
        142,
        ROHC,
        false,
        "Robust Header Compression",
        false,
        refs!(RFC5858)
    ),
    (143, Ethernet, false, "Ethernet", false, refs!(RFC8986)),
    (
        144,
        AGGFRAG,
        false,
        "AGGFRAG encapsulation payload for ESP",
        false,
        refs!(RFC9347)
    ),
    (
        145,
        NSH,
        false,
        "Network Service Header",
        false,
        refs!(RFC9491)
    ),
    (
        146,
        Homa,
        false,
        "Homa",
        false,
        &[],
        "[HomaModule],\
[John Ousterhout](mailto:john.ousterhout&gmail.com)"
    ),
    (
        147,
        BIT_EMU,
        false,
        "Bit-stream Emulation",
        true,
        refs!(RFC9801)
    ),
);

inspect_registry!(
    Protocol,
    "iana.protocol_number",
    IANA_PROTOCOL_NUMBERS,
    REGISTERED_PROTOCOLS,
    |row| ValueInfo {
        key: ValueKey::Exact(row.decimal as u64),
        label: row.keyword,
        summary: Some(row.protocol_name),
        status: if row.deprecated {
            ValueStatus::Deprecated
        } else {
            ValueStatus::Assigned
        },
        refs: row.refs,
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tcp_and_udp_lookup() {
        assert_eq!(Protocol::TCP.inner(), 6);
        assert_eq!(Protocol::UDP.inner(), 17);
        assert_eq!(Protocol::new(17), Some(UDP::PROTOCOL));
        assert_eq!(from_number(17).unwrap().keyword, "UDP");
        assert_eq!(from_number(6).unwrap().keyword, "TCP");
    }
}
