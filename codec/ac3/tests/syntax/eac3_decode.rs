use bytes::Bytes;
use codec_ac3::{
    Ac3Error, Channel, Eac3Config, Eac3Frame, Eac3ProgramId,
    decode::{Decoder, Eac3Decoder, Eac3Selection},
};
use wire_codec::{BitWrite, SyntaxValue, WireDecode};

use super::{ENHANCED, coverage, field};

#[path = "eac3_coupling.rs"]
mod coupling;

#[path = "eac3_aht.rs"]
mod hybrid;

#[path = "eac3_transient.rs"]
mod transient;

#[path = "eac3_program.rs"]
mod program;

#[test]
fn syncframe_produces_real_samples_and_every_block_is_traceable() {
    let decoded = Decoder::new().decode_eac3(ENHANCED).unwrap();
    let report = Decoder::new().inspect_eac3(Bytes::from_static(ENHANCED));
    assert_eq!(report.parsed.unwrap(), decoded);
    assert_eq!(decoded.frame, Eac3Frame::decode_exact(ENHANCED).unwrap());
    assert_eq!(decoded.channels, [Channel::FrontCenter]);
    assert_eq!(decoded.samples.len(), 1536);
    assert_eq!(decoded.blocks.len(), 6);
    coverage(&report.tree, ENHANCED.len());
    field(
        &report.tree,
        "body.bits.audfrm.snroffststr",
        56,
        2,
        SyntaxValue::UInt(0),
    );
    for (i, block) in decoded.blocks.iter().enumerate() {
        let node = report
            .tree
            .find_by_path(&format!("body.bits.audblk[{i}]"))
            .unwrap();
        assert_eq!(
            node.span.wire_bits() as usize,
            block.end_bit - block.start_bit
        );
        if i > 0 {
            assert_eq!(block.start_bit, decoded.blocks[i - 1].end_bit);
        }
    }
    // Channel samples from an independent PCM decode of the first syncframe
    // in the repository fixture. Dither is implementation dependent.
    for (i, r) in [
        (256, 0.0006689),
        (398, -0.1247239),
        (540, 0.016368),
        (682, 0.122625),
        (1392, -0.0625063),
    ] {
        assert!(
            (decoded.samples[i] - r).abs() < 0.0008,
            "{i}: {}",
            decoded.samples[i]
        );
    }
    let rms = (decoded.samples.iter().map(|v| v * v).sum::<f32>() / 1536.).sqrt();
    assert!((rms - 0.080241).abs() < 0.0002, "{rms}");
}

#[test]
fn rejected_eac3_does_not_advance_overlap_or_change_channel_mode() {
    let mut decoder = Decoder::new();
    decoder.decode_eac3(ENHANCED).unwrap();
    let next = decoder.clone().decode_eac3(ENHANCED).unwrap();
    let mut crc = ENHANCED.to_vec();
    crc[255] ^= 1;
    assert!(matches!(
        decoder.decode_eac3(&crc),
        Err(Ac3Error::Crc { part: 2, .. })
    ));
    assert!(decoder.inspect_eac3(Bytes::from(crc)).parsed.is_err());
    assert!(decoder.decode_eac3(&[ENHANCED, ENHANCED].concat()).is_err());
    for i in 0..ENHANCED.len() {
        let cut = &ENHANCED[..i];
        assert!(decoder.decode_eac3(cut).is_err(), "{i}");
        let report = decoder.inspect_eac3(Bytes::copy_from_slice(cut));
        assert!(report.parsed.is_err(), "{i}");
        assert!(!report.tree.diagnostics.is_empty(), "{i}");
    }
    assert_eq!(decoder.decode_eac3(ENHANCED).unwrap(), next);
}

// A zero-allocation mono frame with all optional block controls present.
// No mantissas or dither. Each exponent triplet is the centered code 62.
// This exercises the four frame lengths without a reference encoder.
fn silent_frame(kind: u8, code: u8, snr: u64) -> Vec<u8> {
    silent_stream(kind, 0, code, snr, None)
}

fn silent_stream(kind: u8, id: u8, code: u8, snr: u64, map: Option<u16>) -> Vec<u8> {
    let n = [1, 2, 3, 6][usize::from(code)];
    super::metadata_frame(kind, id, code, 1, |b| {
        if kind == 1 {
            b.write_bit(map.is_some());
            if let Some(bits) = map {
                b.write_bits(16, bits.into()).unwrap();
            }
        }
        b.write_bits(2, 0).unwrap(); // no mixing or production metadata
        if kind == 0 && n < 6 {
            b.write_bit(true);
        } // convsync
        if kind == 2 {
            if n < 6 {
                b.write_bit(false);
            } else {
                b.write_bits(6, 0).unwrap();
            }
        }
        b.write_bit(false); // no additional BSI
        if n == 6 {
            b.write_bits(2, 0).unwrap();
        } // frame exponent table, no AHT
        b.write_bits(2, snr).unwrap();
        b.write_bits(8, 0x7e).unwrap();
        if n == 6 {
            b.write_bits(5, 0).unwrap(); // D15, then five reuses
        } else {
            b.write_bits(2, 3).unwrap(); // D45
            for _ in 1..n {
                b.write_bits(2, 0).unwrap();
            }
        }
        if kind == 0 {
            if n < 6 {
                b.write_bit(false);
            } else {
                b.write_bits(5, 0).unwrap();
            }
        }
        if snr == 0 {
            b.write_bits(10, 0).unwrap();
        }
        if n > 1 {
            b.write_bit(false);
        }
        for i in 0..n {
            b.write_bits(4, 0).unwrap(); // long, no dither, unity gain, no SPX
            if i == 0 {
                b.write_bits(6, 0).unwrap(); // 73 bins
                b.write_bits(4, 12).unwrap();
                for _ in 0..if n == 6 { 24 } else { 6 } {
                    b.write_bits(7, 62).unwrap();
                }
                b.write_bits(2, 0).unwrap();
            }
            b.write_bit(i == 0);
            if i == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            if snr != 0 {
                if i == 0 {
                    b.write_bits(10, 0).unwrap();
                } else {
                    b.write_bit(false);
                }
            }
            b.write_bit(true);
            b.write_bits(3, 3).unwrap();
            if kind == 0 {
                b.write_bit(false);
            }
            b.write_bits(2, 0).unwrap(); // no delta or skip
        }
    })
}

// Six independent-exponent blocks. Maximum frame SNR makes all 49
// original bins 16-bit mantissas. Only the SPX source (25..49) has energy.
fn spectral_frame(attenuation: Option<u8>, blend: u64, joined: bool) -> Vec<u8> {
    super::sized_frame(1536, 0, 0, 3, 1, |b| {
        b.write_bits(3, 0).unwrap(); // no metadata or additional BSI
        b.write_bits(4, 0b1000).unwrap(); // block exponents, no AHT, frame SNR
        b.write_bits(8, 0x7e | u64::from(attenuation.is_some()))
            .unwrap();
        b.write_bits(12, 3 << 10).unwrap(); // D45, then five reuses
        b.write_bits(5, 0).unwrap(); // converter
        b.write_bits(10, 1023).unwrap();
        if let Some(code) = attenuation {
            b.write_bit(true);
            b.write_bits(5, code.into()).unwrap();
        }
        b.write_bit(false); // no block start table
        for block in 0..6 {
            b.write_bits(3, 0).unwrap(); // long, no dither or DRC
            if block == 0 {
                b.write_bit(true);
                b.write_bits(2, u64::from(joined)).unwrap();
                b.write_bits(6, 0).unwrap(); // synthesize 49..85
                b.write_bit(joined);
                if joined {
                    b.write_bits(2, 3).unwrap();
                }
                b.write_bits(5, blend).unwrap();
                b.write_bits(2, 0).unwrap();
                for band in 0..if joined { 1 } else { 3 } {
                    b.write_bits(4, 4).unwrap();
                    b.write_bits(2, band).unwrap();
                }
                b.write_bits(4, 3).unwrap();
                for _ in 0..4 {
                    b.write_bits(7, 62).unwrap();
                }
                b.write_bits(2, 0).unwrap();
            } else {
                b.write_bits(2, 0).unwrap(); // retain strategy and coordinates
            }
            b.write_bit(block == 0);
            if block == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            b.write_bits(4, 0b1011).unwrap();
            b.write_bits(3, 0).unwrap(); // converter SNR, delta, skip
            for bin in 0..49 {
                let value = if bin < 25 {
                    0
                } else {
                    ((block * 173 + bin * 53 + 321) % 1601) - 800
                };
                b.write_bits(16, u64::from(value as u16)).unwrap();
            }
        }
    })
}

// Independent stereo writer for the low SPX subbands. An optional second
// block reuses the coupling strategy and all exponent sets.
fn stereo_spectral_frame(begin: u64, coupling: Option<u64>, change: Option<u64>) -> Vec<u8> {
    let two = change.is_some();
    super::sized_frame(320, 0, 0, u8::from(two), 2, |b| {
        b.write_bits(6, 0b001000).unwrap(); // no metadata, frame SNR
        b.write_bits(8, 0x7e).unwrap();
        b.write_bit(coupling.is_some());
        if two {
            b.write_bit(false); // cplstre[1]
        }
        let spectra = if coupling.is_some() { 3 } else { 2 };
        for _ in 0..spectra {
            b.write_bits(2, 3).unwrap(); // D45
        }
        if two {
            b.write_bits(2 * spectra, 0).unwrap();
        }
        b.write_bit(false); // no converter exponents
        b.write_bits(10, 1023).unwrap();
        if two {
            b.write_bit(false); // no block start table
        }
        for (index, start) in std::iter::once(begin).chain(change).enumerate() {
            b.write_bits(5, 0).unwrap(); // long blocks, no dither or DRC
            if index > 0 {
                b.write_bit(true); // new SPX strategy
            }
            b.write_bits(5, 0b111_00).unwrap(); // both channels, copy from bin 25
            b.write_bits(3, start).unwrap();
            b.write_bits(4, 0b010_0).unwrap(); // ends at bin 109
            for ch in 0..2 {
                if index > 0 {
                    b.write_bit(true); // new coordinates
                }
                b.write_bits(7, 0b11111_00).unwrap();
                for band in 0..5 - start {
                    b.write_bits(4, 4).unwrap();
                    b.write_bits(2, (ch + band) % 4).unwrap();
                }
            }
            if index > 0 {
                b.write_bit(false); // retain rematrix flags when uncoupled
                break; // the new seam is incompatible with the reused strategy
            }
            if let Some(low) = coupling {
                // SPX supplies the upper boundary. No cplendf precedes
                // the band structure flag, even for a single subband.
                b.write_bits(2, 0).unwrap();
                b.write_bits(4, low).unwrap();
                b.write_bit(false);
                for _ in 0..2 {
                    b.write_bits(2, 0).unwrap();
                    for _ in 0..=begin {
                        b.write_bits(8, 0x20).unwrap();
                    }
                }
                b.write_bits(2, 0b10).unwrap();
                b.write_bits(4, 2).unwrap();
                for _ in 0..=begin {
                    b.write_bits(7, 62).unwrap();
                }
            } else {
                b.write_bits(3, 0b101).unwrap();
            }
            let seam = 49 + 12 * begin;
            let base = if coupling.is_some() { 37 } else { seam };
            for _ in 0..2 {
                b.write_bits(4, 4).unwrap();
                for _ in 0..(base - 1) / 12 {
                    b.write_bits(7, 62).unwrap();
                }
                b.write_bits(2, 0).unwrap();
            }
            b.write_bits(12, 0b1_10_01_01_10_111).unwrap();
            b.write_bits(if coupling.is_some() { 10 } else { 4 }, 0)
                .unwrap();
            for k in 0..base + seam {
                let value = (k * 91 % 1201) as i32 - 600;
                b.write_bits(16, u64::from(value as u16)).unwrap();
            }
        }
    })
}

#[test]
fn stereo_extension_starts_at_the_implicit_coupling_end_after_rematrix() {
    let frame = stereo_spectral_frame(2, Some(0), None);
    let decoded = Decoder::new().decode_eac3(&frame).unwrap();
    let report = Decoder::new().inspect_eac3(Bytes::copy_from_slice(&frame));
    assert_eq!(report.parsed.unwrap(), decoded);
    coverage(&report.tree, frame.len());
    let block = &decoded.blocks[0];
    assert_eq!(block.rematrix, [true, false, false, false]);
    let shared = &block.coupling.as_ref().unwrap().spectrum;
    assert_eq!(shared.start_bin..shared.end_bin, 37..73);
    for ch in &block.channels {
        assert!(ch.coupling.is_some());
        assert_eq!(ch.spectrum.end_bin, 37);
        let bands = &ch.spectral_extension.as_ref().unwrap().bands;
        assert_eq!(bands[0].bins.start..bands[2].bins.end, 73..109);
    }
    // Interleaved FFmpeg f32le reference for independently packed syntax.
    for (i, expected) in [
        (61, -0.0003041175),
        (128, -0.0005915650),
        (231, 0.0016495311),
        (365, -0.0170220453),
        (509, 0.0006474223),
    ] {
        assert!((f64::from(decoded.samples[i]) - expected).abs() < 0.0000001);
    }
}

#[test]
fn the_lowest_extension_restricts_coupling_and_stereo_rematrix_flags() {
    for low in [None, Some(0)] {
        let frame = stereo_spectral_frame(0, low, None);
        let decoded = Decoder::new().decode_eac3(&frame).unwrap();
        let report = Decoder::new().inspect_eac3(Bytes::copy_from_slice(&frame));
        assert_eq!(report.parsed.unwrap(), decoded);
        coverage(&report.tree, frame.len());
        let block = &decoded.blocks[0];
        if let Some(shared) = &block.coupling {
            assert_eq!(low, Some(0));
            assert_eq!(shared.band_ends, [49]);
            assert_eq!(shared.spectrum.start_bin, 37);
            assert!((f64::from(decoded.samples[365]) - 0.0010752575).abs() < 0.0000001);
        } else {
            assert_eq!(low, None);
            assert_eq!(block.rematrix, [true, false, true, false]);
            assert!(block.channels.iter().all(|ch| ch.spectrum.end_bin == 49));
        }
    }
}

#[test]
fn extension_conflicts_are_rejected_at_the_signalled_boundary() {
    use wire_codec::NodeStatus;
    let valid = stereo_spectral_frame(2, Some(0), None);
    let mut decoder = Decoder::new();
    let mut uninterrupted = Decoder::new();
    assert_eq!(
        decoder.decode_eac3(&valid).unwrap(),
        uninterrupted.decode_eac3(&valid).unwrap()
    );
    for (frame, block, field, path, value, width) in [
        (
            stereo_spectral_frame(0, Some(1), None),
            0,
            "cplbegf",
            "coupling.cplbegf",
            1,
            4,
        ),
        (
            stereo_spectral_frame(2, Some(0), Some(0)),
            1,
            "spxbegf",
            "spxbegf",
            0,
            3,
        ),
    ] {
        Eac3Frame::decode_exact(&frame[..])
            .unwrap()
            .validate_crc()
            .unwrap();
        let error = decoder.decode_eac3(&frame).unwrap_err();
        let report = decoder.inspect_eac3(frame.into());
        for err in [error, report.parsed.unwrap_err()] {
            assert!(
                matches!(err, Ac3Error::Block { block:b, field:f, value:v } if b==block && f==field && v==value),
                "{err:?}"
            );
        }
        let node = report
            .tree
            .find_by_path(&format!("body.bits.audblk[{block}].{path}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.wire_bits(), width);
        assert!(report.tree.diagnostics.iter().any(|d| d.span == node.span));
    }
    assert_eq!(
        decoder.decode_eac3(&valid).unwrap(),
        uninterrupted.decode_eac3(&valid).unwrap()
    );
}

#[test]
fn extension_cannot_reuse_exponents_across_an_independent_bandwidth_change() {
    let frame = stereo_spectral_frame(0, None, Some(1));
    let error = Decoder::new().decode_eac3(&frame).unwrap_err();
    let report = Decoder::new().inspect_eac3(frame.into());
    for err in [error, report.parsed.unwrap_err()] {
        assert!(
            matches!(
                err,
                Ac3Error::Block {
                    block: 1,
                    field: "chexpstr",
                    value: 0
                }
            ),
            "{err:?}"
        );
    }
}

#[test]
fn spectral_extension_moves_between_stereo_slots_and_restarts_coordinates() {
    let frame = super::sized_frame(128, 0, 0, 1, 2, |b| {
        b.write_bits(6, 0b001000).unwrap(); // independent stereo, no metadata
        b.write_bits(8, 0x7e).unwrap();
        b.write_bits(2, 0).unwrap(); // no coupling in either block
        b.write_bits(8, 0xff).unwrap(); // both channels transmit new D45 sets
        b.write_bits(12, 0).unwrap(); // no converter exponents, minimum SNR, no block offsets
        for active in 0..2 {
            b.write_bits(5, 0).unwrap();
            if active != 0 {
                b.write_bit(true); // replace SPX strategy
            }
            b.write_bit(true);
            b.write_bits(2, if active == 0 { 0b10 } else { 0b01 })
                .unwrap();
            b.write_bits(9, 0).unwrap(); // 49..85, default bands
            // First participation implies new coordinates, without spxcoe.
            b.write_bits(7, 0b11111_00).unwrap();
            for mantissa in 0..3 {
                b.write_bits(4, 15).unwrap();
                b.write_bits(2, mantissa).unwrap();
            }
            if active == 0 {
                b.write_bits(3, 0).unwrap(); // rematrix flags
            } else {
                b.write_bit(false);
            }
            b.write_bits(6, 0).unwrap(); // only the ordinary channel has chbwcod
            for ch in 0..2 {
                b.write_bits(4, 12).unwrap();
                for _ in 0..if active == ch { 4 } else { 6 } {
                    b.write_bits(7, 62).unwrap();
                }
                b.write_bits(2, 0).unwrap();
            }
            b.write_bit(active == 0);
            if active == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            b.write_bits(4, 0).unwrap(); // default fast gains, no converter SNR, delta or skip
        }
    });
    let decoded = Decoder::new().decode_eac3(&frame).unwrap();
    let report = Decoder::new().inspect_eac3(Bytes::copy_from_slice(&frame));
    assert_eq!(report.parsed.unwrap(), decoded);
    coverage(&report.tree, frame.len());
    for (active, block) in decoded.blocks.iter().enumerate() {
        let extended = &block.channels[active];
        assert_eq!(extended.spectrum.end_bin, 49);
        let info = extended.spectral_extension.as_ref().unwrap();
        assert_eq!(
            info.bands.iter().map(|b| b.gain).collect::<Vec<_>>(),
            [0., 1. / 4096., 2. / 4096.]
        );
        let direct = &block.channels[1 - active];
        assert_eq!(direct.spectrum.end_bin, 73);
        assert!(direct.spectral_extension.is_none());
    }
}

#[test]
fn spectral_extension_matches_independent_pcm_and_traces_reused_coordinates() {
    // FFmpeg f32le, consecutive copies of each frame. With spxblnd=31 the
    // noise weight is exactly zero even in the last band of these fixtures.
    for (attenuation, joined, reference) in [
        (
            None,
            false,
            [
                -0.0105794705,
                0.0186759103,
                -0.0030391861,
                -0.0127838394,
                -0.0184898041,
            ],
        ),
        (
            Some(14),
            false,
            [
                -0.0016786817,
                -0.0000001789,
                -0.0021304912,
                -0.0179037023,
                -0.0120735345,
            ],
        ),
        (
            None,
            true,
            [
                -0.0081940452,
                0.0161212664,
                0.0022872163,
                0.0280051567,
                -0.0485523865,
            ],
        ),
    ] {
        let frame = spectral_frame(attenuation, 31, joined);
        let mut decoder = Decoder::new();
        let first = decoder.decode_eac3(&frame).unwrap();
        let second = decoder.decode_eac3(&frame).unwrap();
        let report = Decoder::new().inspect_eac3(Bytes::copy_from_slice(&frame));
        assert_eq!(report.parsed.unwrap(), first);
        coverage(&report.tree, frame.len());
        for (i, expected) in [167, 256, 704, 1411, 1536].into_iter().zip(reference) {
            let value = if i < 1536 {
                first.samples[i]
            } else {
                second.samples[0]
            };
            assert!(
                (f64::from(value) - expected).abs() < 0.000002,
                "{attenuation:?} {joined} #{i}: {value} vs {expected}"
            );
        }
        let extension = first.blocks[0].channels[0]
            .spectral_extension
            .as_ref()
            .unwrap();
        assert_eq!(extension.copy_start, if joined { 37 } else { 25 });
        assert_eq!(extension.attenuation_code, attenuation);
        assert_eq!(extension.bands.len(), if joined { 1 } else { 3 });
        assert_eq!(extension.bands[0].gain, 1.);
        assert!(extension.bands.iter().all(|band| band.noise_fraction == 0.));
        assert_eq!(extension.bands[0].bins.start, 49);
        assert_eq!(extension.bands.last().unwrap().bins.end, 85);
        for block in &first.blocks {
            let channel = &block.channels[0];
            assert_eq!(channel.spectrum.end_bin, 49);
            assert_eq!(channel.spectrum.mantissa_bits, 49 * 16);
            assert_eq!(channel.spectral_extension.as_ref(), Some(extension));
        }
        if let Some(code) = attenuation {
            assert_eq!(extension.sources, [93..99, 104..113, 113..138]);
            field(
                &report.tree,
                "body.bits.audfrm.attenuation[0].spxattencod",
                94,
                5,
                SyntaxValue::UInt(code.into()),
            );
        } else if !joined {
            assert_eq!(extension.sources, [98..107, 107..132]);
            field(
                &report.tree,
                "body.bits.audblk[0].spxbegf",
                100,
                3,
                SyntaxValue::UInt(0),
            );
            field(
                &report.tree,
                "body.bits.audblk[0].spx_coordinates[0].spxblnd",
                107,
                5,
                SyntaxValue::UInt(31),
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpxUpdate {
    Inherit,
    Restart,
    MissingCoordinates,
    Overlap,
    Empty,
}

fn changing_spectral_frame(change: SpxUpdate) -> Vec<u8> {
    super::sized_frame(128, 0, 0, 2, 1, |b| {
        b.write_bits(4, 0b0010).unwrap(); // no metadata, conversion sync
        b.write_bits(10, 0x7e).unwrap();
        b.write_bits(6, 0b11_11_11).unwrap(); // three independent D45 sets
        b.write_bits(12, 0).unwrap(); // no converter exponents, zero SNR, no block table
        for i in 0..3 {
            b.write_bits(3, 0).unwrap();
            let off = change == SpxUpdate::Restart && i == 1;
            let update = i != 2 || change == SpxUpdate::Restart;
            if i != 0 {
                b.write_bit(update);
            }
            if update {
                b.write_bit(!off);
                if !off {
                    b.write_bits(2, if change == SpxUpdate::Overlap { 2 } else { 0 })
                        .unwrap();
                    b.write_bits(3, if change == SpxUpdate::Empty { 3 } else { 0 })
                        .unwrap();
                    b.write_bits(3, 0).unwrap();
                    let explicit = i == 0 || change == SpxUpdate::MissingCoordinates;
                    b.write_bit(explicit);
                    if explicit {
                        b.write_bits(2, if i == 0 { 3 } else { 0 }).unwrap();
                    }
                }
            }
            if off {
                b.write_bits(6, 0).unwrap(); // ordinary 73-bin independent channel
            } else {
                if i != 0 && change != SpxUpdate::Restart {
                    b.write_bit(i == 2); // spxcoe
                }
                if i != 1 {
                    b.write_bits(5, if i == 0 { 31 } else { 8 }).unwrap();
                    b.write_bits(8, 0b00_0100_00).unwrap(); // one merged band
                }
            }
            b.write_bits(4, 12).unwrap();
            for _ in 0..if off { 6 } else { 4 } {
                b.write_bits(7, 62).unwrap();
            }
            b.write_bits(2, 0).unwrap();
            b.write_bit(i == 0);
            if i == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            b.write_bits(7, 0b1011_000).unwrap();
        }
    })
}

#[test]
fn spectral_extension_reuses_joins_and_resets_coordinates_on_reentry() {
    for change in [SpxUpdate::Inherit, SpxUpdate::Restart] {
        let data = changing_spectral_frame(change);
        let report = Decoder::new().inspect_eac3(Bytes::copy_from_slice(&data));
        let decoded = Decoder::new().decode_eac3(&data).unwrap();
        assert_eq!(report.parsed.unwrap(), decoded);
        coverage(&report.tree, data.len());
        assert!(decoded.samples.iter().all(|&x| x == 0.));
        let control = |i: usize| decoded.blocks[i].channels[0].spectral_extension.as_ref();
        let first = control(0).unwrap();
        assert_eq!(first.bands.len(), 1);
        let last = control(2).unwrap();
        assert_eq!(last.bands[0].bins, 49..85);
        assert_eq!(last.blend_code, 8);
        assert_eq!(last.sources.len(), 4);
        // The two explicit join bits are owned by block zero even after
        // disabling and re-enabling this channel's spectral extension.
        for origin in &first.sources[1..3] {
            assert!(last.sources.contains(origin));
        }
        if change == SpxUpdate::Inherit {
            let middle = control(1).unwrap();
            assert_eq!(middle.blend_code, 31);
            assert!(middle.sources.contains(first.sources.last().unwrap()));
        } else {
            assert!(control(1).is_none());
            assert_eq!(decoded.blocks[1].channels[0].spectrum.end_bin, 73);
        }
    }
}

#[test]
fn spectral_extension_errors_stay_on_the_control_and_leave_history_untouched() {
    use wire_codec::NodeStatus;
    let valid = spectral_frame(None, 13, false);
    let mut decoder = Decoder::new();
    let initial = decoder.decode_eac3(&valid).unwrap();
    let mut uninterrupted = Decoder::new();
    assert_eq!(uninterrupted.decode_eac3(&valid).unwrap(), initial);
    let control = initial.blocks[0].channels[0]
        .spectral_extension
        .as_ref()
        .unwrap();
    assert!((control.bands[0].noise_fraction - (55. / 85. - 13. / 32.)).abs() < 1e-6);
    for (change, block, field, path) in [
        (SpxUpdate::Overlap, 0, "spxbegf", "spxbegf"),
        (SpxUpdate::Empty, 0, "spxendf", "spxendf"),
        (
            SpxUpdate::MissingCoordinates,
            1,
            "spxcoe",
            "spx_coordinates[0].spxcoe",
        ),
    ] {
        let data = changing_spectral_frame(change);
        Eac3Frame::decode_exact(&data[..])
            .unwrap()
            .validate_crc()
            .unwrap();
        let error = decoder.decode_eac3(&data).unwrap_err();
        let report = decoder.inspect_eac3(data.into());
        for err in [error, report.parsed.unwrap_err()] {
            assert!(
                matches!(err, Ac3Error::Block {block:b, field:f,..} if b==block && f==field),
                "{err:?}"
            );
        }
        let node = report
            .tree
            .find_by_path(&format!("body.bits.audblk[{block}].{path}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert!(report.tree.diagnostics.iter().any(|d| d.span == node.span));
    }
    for n in [12, 13, 16, 19, valid.len() - 1] {
        assert!(decoder.decode_eac3(&valid[..n]).is_err());
        assert!(
            decoder
                .inspect_eac3(Bytes::copy_from_slice(&valid[..n]))
                .parsed
                .is_err()
        );
    }
    assert_eq!(
        decoder.decode_eac3(&valid).unwrap(),
        uninterrupted.decode_eac3(&valid).unwrap()
    );
}

#[test]
fn spectral_extension_packet_sources_include_the_preceding_syncframe_once() {
    let first = silent_frame(0, 2, 0);
    let second = changing_spectral_frame(SpxUpdate::Inherit);
    let mut packet = first.clone();
    packet.extend_from_slice(&second);
    let local = Decoder::new().decode_eac3(&second).unwrap();
    let mut decoder = Eac3Decoder::new(Eac3Selection::default());
    let report =
        decoder.inspect_with_options(Bytes::from(packet.clone()), None, Default::default());
    let output = report.parsed.unwrap();
    assert_eq!(
        output,
        Eac3Decoder::new(Eac3Selection::default())
            .decode(&packet, None)
            .unwrap()
    );
    for (a, b) in output.frames[1].blocks.iter().zip(&local.blocks) {
        let origins = |block: &codec_ac3::decode::BlockInfo| {
            block.channels[0]
                .spectral_extension
                .as_ref()
                .unwrap()
                .sources
                .clone()
        };
        let offset = first.len() * 8;
        assert_eq!(
            origins(a),
            origins(b)
                .into_iter()
                .map(|r| r.start + offset..r.end + offset)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn independent_and_converted_use_actual_block_count_and_all_snr_modes() {
    let mut decoder = Decoder::new();
    let mut traced = Decoder::new();
    for kind in [0, 2] {
        for snr in 0..3 {
            for (code, n) in [(0, 1), (1, 2), (2, 3), (3, 6)] {
                let data = silent_frame(kind, code, snr);
                let raw = Bytes::from(data);
                let out = decoder.decode_eac3(&raw).unwrap();
                let r = traced.inspect_eac3(raw.clone());
                assert_eq!(r.parsed.unwrap(), out);
                coverage(&r.tree, raw.len());
                assert_eq!(out.blocks.len(), n);
                assert_eq!(out.samples, vec![0.; n * 256]);
                for (index, block) in out.blocks.iter().enumerate() {
                    let ch = &block.channels[0];
                    assert!(!ch.block_switch && !ch.dither);
                    assert_eq!(ch.spectrum.fast_gain_code, 3);
                    assert_eq!(ch.spectrum.exponents, vec![12; 73]);
                    let initial = if n == 6 { 1 } else { 3 };
                    assert_eq!(
                        ch.spectrum.exponent_strategy,
                        if index == 0 { initial } else { 0 }
                    );
                }
            }
        }
    }
}

fn transient_frame() -> Vec<u8> {
    super::metadata_frame(0, 0, 3, 1, |b| {
        b.write_bits(3, 0).unwrap();
        b.write_bits(5, 1).unwrap(); // no AHT, frame SNR, transient processing
        b.write_bits(27, 0).unwrap(); // flags, exponent strategies, SNR
        b.write_bit(true); // chintransproc
    })
}

#[test]
fn unsupported_tools_and_reserved_strategies_have_distinct_failures() {
    use codec_ac3::Eac3Feature;
    use wire_codec::{BitPos, NodeStatus};
    let reserved = silent_frame(0, 3, 3);
    let r = Decoder::new().inspect_eac3(Bytes::from(reserved));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::InvalidField {
            field: "snroffststr",
            value: 3,
            ..
        })
    ));
    let node = r.tree.find_by_path("body.bits.audfrm.snroffststr").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 56));

    for (kind, id, feature) in [
        (1, 0, Eac3Feature::DependentSubstream),
        (0, 1, Eac3Feature::AdditionalService),
    ] {
        let data = super::metadata_frame(kind, id, 3, 1, |b| b.write_bits(4, 0).unwrap());
        let header = Eac3Frame::decode_exact(&data[..]).unwrap();
        header.validate_crc().unwrap();
        let result = Decoder::new().decode_eac3(&data);
        assert!(matches!(result,Err(Ac3Error::UnsupportedEac3(v)) if v==feature));
    }

    let r = Decoder::new().inspect_eac3(Bytes::from(transient_frame()));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::UnsupportedEac3(Eac3Feature::TransientLookbehind))
    ));
    assert_eq!(
        r.tree
            .find_by_path("body.bits.audfrm.transient[0].transprocloc")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn first_block_reuse_is_rejected_at_the_strategy_not_the_mantissas() {
    use wire_codec::{BitPos, NodeStatus};
    let mut data = silent_frame(0, 0, 0);
    // numblkscod = 0: four BSI flags after compre, then ten audfrm bits.
    let bit = 32 + 19 + 4 + 10;
    data[bit / 8] &= !(0xc0 >> (bit % 8));
    let r = Decoder::new().inspect_eac3(Bytes::from(data));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::Block {
            block: 0,
            field: "chexpstr",
            value: 0
        })
    ));
    let node = r
        .tree
        .find_by_path("body.bits.audfrm.exponents[0].channel[0].chexpstr")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, bit));
}

#[test]
fn changing_codec_on_a_shared_decoder_resets_only_after_success() {
    let mut decoder = Decoder::new();
    decoder.decode_eac3(ENHANCED).unwrap();
    let mut bad = super::MONO.to_vec();
    bad[126] ^= 0x40;
    let mut uninterrupted = decoder.clone();
    assert!(decoder.decode(&bad).is_err());
    assert_eq!(
        decoder.decode_eac3(ENHANCED).unwrap(),
        uninterrupted.decode_eac3(ENHANCED).unwrap()
    );
    assert_eq!(
        decoder.decode(super::MONO).unwrap(),
        Decoder::new().decode(super::MONO).unwrap()
    );
    assert_eq!(
        decoder.decode_eac3(ENHANCED).unwrap(),
        Decoder::new().decode_eac3(ENHANCED).unwrap()
    );
}

#[test]
fn decoding_primary_keeps_each_crc_seed_and_skips_additional_programmes() {
    let dependent = super::metadata_frame(1, 0, 3, 1, |_| {});
    let additional = super::metadata_frame(0, 1, 3, 1, |_| {});
    let input = Bytes::from([ENHANCED, &dependent, &additional].concat());
    let reference = Decoder::new().decode_eac3(ENHANCED).unwrap();
    let mut decoder = Eac3Decoder::new(Eac3Selection::default());
    let output = decoder.decode(&input, None).unwrap();
    let mut pcm_decoder = Eac3Decoder::new(Eac3Selection::default());
    let pcm = pcm_decoder.decode_pcm(&input, None).unwrap();
    assert_eq!(pcm.header, output.packet);
    assert_eq!(pcm.channels, output.channels);
    assert_eq!(pcm.samples, output.samples);
    let mut damaged = input.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(matches!(
        pcm_decoder.decode_pcm(&damaged, None),
        Err(Ac3Error::Crc { .. })
    ));
    assert_eq!(
        pcm_decoder.decode(ENHANCED, None).unwrap(),
        decoder.clone().decode(ENHANCED, None).unwrap()
    );
    assert_eq!(output.samples, reference.samples);
    assert_eq!(output.channels, reference.channels);
    assert_eq!(output.frames.len(), 1);
    assert_eq!(output.frames[0].blocks, reference.blocks);
    assert_eq!(output.packet.frames().len(), 3);
    let r = Eac3Decoder::new(Eac3Selection::default()).inspect_with_options(
        input.clone(),
        None,
        Default::default(),
    );
    assert_eq!(r.parsed.unwrap(), output);
    coverage(&r.tree, input.len());
    assert!(
        r.tree
            .find_by_path("substreams.frame[0].syncframe.body.bits.audblk[0]")
            .is_some()
    );
    assert!(
        r.tree
            .find_by_path("substreams.frame[1].syncframe.body.bits.audblk[0]")
            .is_none()
    );
    field(
        &r.tree,
        "substreams.frame[2].syncframe.header.codes.substreamid",
        (ENHANCED.len() + 64) * 8 + 18,
        3,
        SyntaxValue::UInt(1),
    );

    let expected = decoder.clone().decode(ENHANCED, None).unwrap();
    let mut bad = input.to_vec();
    *bad.last_mut().unwrap() ^= 1;
    assert!(matches!(
        decoder.decode(&bad, None),
        Err(Ac3Error::Crc { .. })
    ));
    assert!(
        decoder
            .inspect_with_options(Bytes::from(bad), None, Default::default())
            .parsed
            .is_err()
    );
    assert!(
        decoder
            .decode(&[ENHANCED, ENHANCED].concat(), None)
            .is_err()
    );
    assert_eq!(decoder.decode(ENHANCED, None).unwrap(), expected);
}

#[test]
fn decoding_multiple_short_syncframes_commits_only_the_complete_packet() {
    for (code, n) in [(0, 6), (1, 3), (2, 2), (3, 1)] {
        let single = silent_frame(0, code, 0);
        let input = Bytes::from(single.repeat(n));
        let mut decoder = Eac3Decoder::new(Eac3Selection::default());
        decoder.decode(ENHANCED, None).unwrap();
        let mut per_frame = Decoder::new();
        per_frame.decode_eac3(ENHANCED).unwrap();
        let mut traced = decoder.clone();
        let expected: Vec<f32> = (0..n)
            .flat_map(|_| per_frame.decode_eac3(&single).unwrap().samples)
            .collect();
        let mut bad = input.to_vec();
        *bad.last_mut().unwrap() ^= 1;
        assert!(decoder.decode(&bad, None).is_err());
        assert!(
            decoder
                .inspect_with_options(Bytes::from(bad), None, Default::default())
                .parsed
                .is_err()
        );
        let actual = decoder.decode(&input, None).unwrap();
        assert_eq!(actual.samples, expected);
        assert_eq!(actual.samples.len(), 1536);
        assert_eq!(actual.frames.len(), n);
        assert_eq!(actual.packet.blocks(), 6);
        let r = traced.inspect_with_options(input.clone(), None, Default::default());
        assert_eq!(r.parsed.unwrap(), actual);
        coverage(&r.tree, input.len());
        for (i, block) in actual.frames.iter().flat_map(|f| &f.blocks).enumerate() {
            let frame = i * n / 6;
            let local = i % (6 / n);
            let node = r
                .tree
                .find_by_path(&format!(
                    "substreams.frame[{frame}].syncframe.body.bits.audblk[{local}]"
                ))
                .unwrap();
            assert_eq!(
                node.span.start,
                wire_codec::BitPos::new((block.start_bit / 8) as u32, (block.start_bit % 8) as u8)
            );
            assert_eq!(
                node.span.wire_bits() as usize,
                block.end_bit - block.start_bit
            );
        }
        assert_eq!(
            decoder.decode(ENHANCED, None).unwrap().samples,
            per_frame.decode_eac3(ENHANCED).unwrap().samples
        );
    }
}
