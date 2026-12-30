//! Verify the quantizers actually used for reconstruction and refresh.
use super::{Av2CodedFrame, DecodeError};
use crate::{
    frame::Av2MatrixLevels,
    seq::{Av2ChromaFormat, Av2SequenceTransformQuantEntropyConfig as Modes},
};

fn levels(set: &Av2MatrixLevels) -> [u8; 3] {
    let u = set.qm_u.unwrap_or(set.qm_y);
    [set.qm_y, u, set.qm_v.unwrap_or(u)]
}

/// §7.3.8.9 was resolved while assembling the frame. Carry just those
/// definitions into reconstruction, so resets, layer changes and external
/// updates never depend on a second history in the backend.
pub(super) fn packet(frame: &Av2CodedFrame, bytes: Vec<u8>) -> Result<rav2d::Data, DecodeError> {
    let mut data = rav2d::Data::wrap(bytes);
    let Some(tools) = frame.info().tools.as_ref() else {
        return Ok(data);
    };
    let mono = frame.config().syntax().prefix.chroma_format_idc == Av2ChromaFormat::Monochrome;
    for level in frame.quantization_matrix_levels() {
        let Some(matrix) = frame.quantization_matrix(level) else {
            continue;
        };
        for plane in 0..if mono { 1 } else { 3 } {
            if tools
                .segments
                .matrices
                .iter()
                .any(|set| levels(set)[usize::from(plane)] == level)
            {
                data.set_quantizer_matrix(level, plane, |size, row, col| {
                    matrix.weight(plane, size, row, col)
                })?;
            }
        }
    }
    Ok(data)
}

pub(super) fn verify(frame: &Av2CodedFrame, raw: &rav2d::Picture) -> Result<(), DecodeError> {
    let info = frame.info();
    if info.tools.is_none() && info.tip_filter.is_none() && !info.inactive() {
        return Ok(());
    }
    let seq = raw
        .seq_hdr
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let hdr = raw
        .frame_hdr
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let syntax = frame.config().syntax();
    let modes = &syntax.sequence_transform_quant_entropy_config;
    let q = &hdr.quant;
    // §7.23 stores raw chroma AC deltas, including on unfiltered TIPs.
    // §7.16 adds the sequence offset once, after signed averaging.
    if Some(q.yac) != info.base_q_idx()
        || Some([q.uac_delta, q.vac_delta]) != info.delta_q_uv_ac()
        || i16::from(seq.base_uvac_dq) != Modes::base_delta(modes.base_uv_ac_delta_q)
        || seq.tip_explicit_qp != syntax.sequence_inter_config.enable_tip_explicit_qp
    {
        return Err(DecodeError::InconsistentPicture);
    }
    if let Some(tools) = &info.tools {
        let expected = info.quantization.ok_or(DecodeError::InconsistentPicture)?;
        let segments = &tools.segments;
        let qm = &q.qm;
        if (qm.enabled == 0) != segments.matrices.is_empty()
            || usize::from(qm.num) != segments.matrices.len()
            || qm.index.get(..segments.qm_index.len()) != Some(segments.qm_index.as_slice())
        {
            return Err(DecodeError::InconsistentPicture);
        }
        for (i, set) in segments.matrices.iter().enumerate() {
            let [y, u, v] = levels(set);
            if qm.y[i] != y
                || (syntax.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome
                    && (qm.u[i] != u || qm.v[i] != v))
            {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        if q.effective_deltas(seq) != expected.effective_deltas(modes).map(i32::from)
            || (hdr.delta.q.present != 0).then_some(hdr.delta.q.res_log2)
                != tools.segments.delta_q_res
            || (hdr.all_lossless != 0) != tools.segments.coded_lossless()
        {
            return Err(DecodeError::InconsistentPicture);
        }
    }
    Ok(())
}

#[test]
fn a_backend_cannot_refresh_a_different_tip_quantizer() {
    use std::sync::Arc;
    let units =
        super::assembled_units(include_bytes!("../../tests/data/avm-tip-chroma-deltas.obu"));
    let frame = &units[5].frames()[0];
    let mut hdr = rav2d::FrameHeader::default();
    hdr.quant.yac = frame.info().base_q_idx().unwrap();
    [hdr.quant.uac_delta, hdr.quant.vac_delta] = frame.info().delta_q_uv_ac().unwrap();
    let mut raw = rav2d::Picture::default();
    raw.frame_hdr = Some(Arc::new(hdr));
    raw.seq_hdr = Some(Arc::new(rav2d::SequenceHeader::default()));
    verify(frame, &raw).unwrap();

    let reject = |raw: &rav2d::Picture| {
        assert!(matches!(
            verify(frame, raw),
            Err(DecodeError::InconsistentPicture)
        ));
    };
    let q = &mut Arc::make_mut(raw.frame_hdr.as_mut().unwrap()).quant;
    q.vac_delta = 0;
    reject(&raw);
    let q = &mut Arc::make_mut(raw.frame_hdr.as_mut().unwrap()).quant;
    q.vac_delta = -43;
    q.yac += 1;
    reject(&raw);
    Arc::make_mut(raw.frame_hdr.as_mut().unwrap()).quant.yac -= 1;
    Arc::make_mut(raw.seq_hdr.as_mut().unwrap()).base_uvac_dq = -1;
    reject(&raw);
}

#[test]
fn matrix_packets_are_independent_across_decoder_thread_counts() {
    use super::{annex_b, assembled_units, backend_picture};
    use crate::obu::{Av2ObuStream, Av2ObuType};
    use std::sync::Arc;
    use wire_codec::WireDecode;

    let stream = assembled_units(include_bytes!("../../tests/data/avm-qm-planes-8.obu"));
    let frame = &stream[0].frames()[0];
    let input = annex_b(&stream[0], 0, frame, Default::default()).unwrap();
    let records = Av2ObuStream::decode_exact(input.as_slice()).unwrap();
    assert!(
        records
            .obus
            .iter()
            .all(|o| o.header().obu_type != Av2ObuType::QuantizationMatrix)
    );
    let custom = packet(frame, input.clone()).unwrap();
    let builtin = rav2d::Data::wrap(input);
    let render = |n_threads, data| {
        let mut decoder = rav2d::Decoder::open(&rav2d::Settings {
            n_threads,
            max_frame_delay: 1,
            ..Default::default()
        })
        .unwrap();
        let mut raw = backend_picture(&mut decoder, frame, data, None).unwrap();
        verify(frame, &raw).unwrap();
        let bytes: Vec<u8> = (0..3)
            .flat_map(|p| raw.plane_rows_bytes(p).flatten().copied())
            .collect();
        let hdr = Arc::make_mut(raw.frame_hdr.as_mut().unwrap());
        hdr.quant.qm.v[0] = 13;
        assert!(matches!(
            verify(frame, &raw),
            Err(DecodeError::InconsistentPicture)
        ));
        let hdr = Arc::make_mut(raw.frame_hdr.as_mut().unwrap());
        hdr.quant.qm.v[0] = 12;
        hdr.quant.qm.index[0] = None;
        assert!(matches!(
            verify(frame, &raw),
            Err(DecodeError::InconsistentPicture)
        ));
        bytes
    };
    // Exercise a separate decoder on each thread. The native backend
    // currently fuses entropy and reconstruction even with n_threads > 1.
    std::thread::scope(|s| {
        let single = s.spawn(|| render(1, custom.clone()));
        let multi = s.spawn(|| render(4, custom.clone()));
        let plain = render(4, builtin);
        let custom = single.join().unwrap();
        assert_eq!(custom, multi.join().unwrap());
        assert_ne!(custom, plain);
    });
}
