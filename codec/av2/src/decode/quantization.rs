//! Verify the quantizers actually used for reconstruction and refresh.
use super::{Av2CodedFrame, DecodeError};
use crate::seq::Av2SequenceTransformQuantEntropyConfig as Modes;

pub(super) fn verify(frame: &Av2CodedFrame, raw: &rav2d::Picture) -> Result<(), DecodeError> {
    let info = frame.info();
    if info.tools.is_none() && info.tip_filter.is_none() {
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
