pub mod reader;
pub mod writer;

use wire_codec::WireSchema;
///
/// In encrypted FLV files, the AdditionalHeader object shall be present,
/// and shall include the Encryption Header object.
/// The AdditionalHeader object shall be carried in a SCRIPTDATA tag named |AdditionalHeader.
/// (Note the vertical bar ('|') in the name.)
/// The object should be present at the beginning of the FLV,
/// with timestamp 0, immediately after the onMetaData ScriptData tag.
/// This gives the FLV decoder access to the encryption metadata before it encounters any encrypted tags.
///
/// In script tag:
/// "|AdditionalHeader": {
///   "Encryption": {
///     "Version": number,
///     "Method": string,
///     "Flags": number,
///     "Params": {
///       "Version": number,
///       "EncryptionAlgorithm": string,
///       "EncryptionParams": {
///         "KeyLength": number
///       }
///       "KeyInfo": {
///         "SubType": "FlashAccessv2",
///         "Data": {
///           Metadata: string
///         }
///       }
///     }
///     (if Version == 1)"SigFormat": string,
///     (if Version == 1)"Signature": string,
///   }
/// }
#[derive(Debug)]
pub struct EncryptionHeader {
    /// Version of Encryption Header.
    /// Shall be 1 or 2, indicating the version of the encryption format.
    /// 1 = FMRMS v1.x products.
    /// 2 = Flash Access 2.0 products.
    /// Contents protected using either version are in existence,
    /// so applications shall be able to consume both versions of the content.
    _version: f64,
    /// Encryption method. Shall be ‘Standard’
    _method: String,
    /// Encryption flags. Shall be 0.
    _flags: f64,
    /// Parameters for encryption method 'Standard'
    _params: StandardEncodingParametersObject,
    // IF version == 1
    _signature_params: Option<SignatureParams>,
}

#[derive(Debug)]
pub struct SignatureParams {
    _sig_format: Option<String>,
    _signature: Option<String>,
}

#[derive(Debug)]
pub struct StandardEncodingParametersObject {
    /// Version. Shall be 1.
    _version: f64,
    /// The encryption algorithm.
    /// Shall be ‘AES-CBC’, which specifies that the encryption used is ‘AESCBC’ with padding as per RFC 2630.
    _encryption_algorithm: String,
    _encryption_params: AESCBSEncryptionParamsObject,
    _key_info: KeyInformationObject,
}

/// This structure contains parameters specific to the encryption algorithm, in this case AES-CBC_128.
#[derive(Debug)]
pub struct AESCBSEncryptionParamsObject {
    /// Key length for the encryption algorithm in bytes. Shall be 16 (i.e. 128 bits)
    _key_length: f64,
}

#[derive(Debug)]
pub struct KeyInformationObject {
    /// IF EncryptionHeader.Version == 1
    ///   ‘APS’ = (Adobe Policy Server) An online key agreement negotiation protocol
    /// ELSE
    ///   ‘FlashAccessv2’ = An online key retrieval protocol
    /// APS should NOT be used
    _sub_type: String,
    _data: FlashAccessV2Object,
}

#[derive(Debug)]
pub struct FlashAccessV2Object {
    /// Base 64 encoded metadata used by the DRM client to retrieve the decryption key.
    _meta_data: String,
}

wire_codec::value_table! {
    FilterName, "flv.filter_name", media_standards::FLV_10_1, "Annex F.3.1",
    [
        (Text(EncryptionTagHeader::ENCRYPTION), Assigned, "Encryption", "Full-packet encryption with a per-packet initialization vector."),
        (Text(EncryptionTagHeader::SELECTIVE_ENCRYPTION), Assigned, "SE", "Selective encryption with a per-packet EncryptedAU flag."),
    ]
}

/// Encryption tag header naming the pre-processing filter and parameter length.
#[derive(Debug, WireSchema)]
#[wire(
    name = "encryption_tag_header",
    spec = media_standards::FLV_10_1,
    syntax = "Annex F.3.1"
)]
#[wire_scope(
    amf_filter_name,
    doc = "AMF 0 string identifying the applied filter (Encryption or SE).",
    syntax = "Annex F.3.1",
    reference(spec = media_standards::AMF0, clause = "2", role = syntax)
)]
#[wire_computed(
    filter_name,
    values = FilterName,
    doc = "Derived UTF-8 filter name extracted from amf_filter_name (Encryption for full-packet AES-CBC or SE for selective encryption).",
    semantics = "Annex F.3.1"
)]
pub struct EncryptionTagHeader {
    /// Number of filters applied to the packet.
    #[wire(domain = Fixed, constraint = "Annex F.3.1", note = "Shall be 1.")]
    num_filters: u8,
    /// Name of the filter.
    /// IF EncryptionHeader.Version == 1
    ///   ‘Encryption’
    /// ELSE
    ///   ‘SE’
    /// SE stands for Selective Encryption.
    #[wire(skip)]
    pub filter_name: String,
    /// Byte length of the following FilterParams structure.
    #[wire(unit = "bytes", quantity = PayloadBytes, syntax = "Annex F.3.1")]
    pub length: u32,
}

impl EncryptionTagHeader {
    pub(super) const ENCRYPTION: &'static str = "Encryption";
    pub(super) const SELECTIVE_ENCRYPTION: &'static str = "SE";
}

use either::Either;

#[derive(Debug)]
pub struct FilterParams {
    /// Parameters specific to the filter.
    /// IF FilterName = ‘Encryption’
    ///   EncryptionFilterParams
    /// IF FilterName = ‘SE’
    ///   SelectiveEncryptionFilterParams
    /// "FilterParams"
    pub filter_params: Either<EncryptionFilterParams, SelectiveEncryptionFilterParams>,
}

/// Filter parameters for version 1 full-packet AES-CBC encryption (`FilterName == "Encryption"`).
#[derive(Debug, WireSchema)]
#[wire(
    name = "encryption_filter_params",
    spec = media_standards::FLV_10_1,
    syntax = "Annex F.3.2"
)]
pub struct EncryptionFilterParams {
    /// 16-byte initialization vector for AES-CBC-128 decryption.
    #[wire(domain = Bytes, note = "Fixed 16-byte AES-CBC initialization vector.")]
    iv: [u8; 16],
}

/// Filter parameters for version 2 selective AES-CBC encryption (`FilterName == "SE"`).
#[derive(Debug, WireSchema)]
#[wire(
    name = "selective_encryption_filter_params",
    spec = media_standards::FLV_10_1,
    syntax = "Annex F.3.2"
)]
#[wire_transient(
    encrypted_au,
    domain = Flag,
    doc = "Bit 7 selects an encrypted packet (0x80) or a clear packet (0x00). Bits 6..0 are reserved.",
    constraint = "Annex F.3.2",
    note = "Reserved low 7 bits shall be zero; the 16-byte IV follows only when bit 7 is 1."
)]
pub struct SelectiveEncryptionFilterParams {
    // Selective Encryption indicator shows if the packet is encrypted.
    // 0 = packet is not encrypted
    // 1 = packet is encrypted.
    // "EncryptedAU"
    // encrypted_au: bool,
    // F EncryptedAU == 1
    // Only present if the packet is encrypted.
    /// 16-byte AES-CBC-128 initialization vector present only when EncryptedAU is 1.
    #[wire(hex, domain = Bytes, note = "Present only when EncryptedAU (bit 7) is set.")]
    iv: Option<[u8; 16]>,
}
