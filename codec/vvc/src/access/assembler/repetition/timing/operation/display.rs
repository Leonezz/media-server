//! H.266 D.12.6 and H.274 Table 14. These constraints describe a display
//! model. They do not change picture output order, samples, or timestamps.
use super::{Schedule, Source, TimingOls, VvcHrdSublayer, VvcOperatingPoint};
use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit};
use codec_h26x::VvcFrameInfo;

impl Schedule<'_> {
    fn fixed(&self, htid: Option<u8>) -> Option<bool> {
        // §7.4.6.2. Only the general flag infers a missing within-CVS
        // flag. With no selection, require agreement across all rows.
        let rate = |row: &VvcHrdSublayer| {
            row.fixed_pic_rate_within_cvs_flag
                .or_else(|| row.fixed_pic_rate_general_flag.then_some(true))
        };
        if let Some(tid) = htid {
            return rate(VvcHrdSublayer::for_tid(self.rows, self.highest, tid)?);
        }
        let fixed = rate(self.rows.first()?)?;
        self.rows
            .iter()
            .all(|row| rate(row) == Some(fixed))
            .then_some(fixed)
    }
}

struct Frame<'a> {
    nal: &'a VvcNalUnit,
    periods: u16,
    output: bool,
}

pub(super) struct Display<'a> {
    ols: u16,
    fixed: bool,
    outputs: u64,
    pt: Option<u16>,
    covered: u64,
    frames: Vec<Frame<'a>>,
}

impl<'a> Display<'a> {
    pub(super) fn select(
        map: &TimingOls,
        cvs: u64,
        source: &Source<'_>,
        point: Option<VvcOperatingPoint>,
    ) -> Option<Self> {
        // A physical AU precedes optional external OLS/Htid selection.
        // The projected assemblers know the exact §8.1.1 selection.
        if point.is_none() && map.count() != 1 {
            return None;
        }
        let id = point.map_or(0, VvcOperatingPoint::ols_index);
        let ols = map.entries.as_ref().and_then(|v| v.get(usize::from(id)));
        let layers = ols.map_or(cvs, |o| o.layers);
        if layers != cvs {
            return None;
        }
        let schedule = map.schedule(layers, ols, Some(source))?;
        Some(Self {
            ols: id,
            fixed: schedule.fixed(point.map(VvcOperatingPoint::highest_tid))?,
            outputs: ols.map_or(layers, |o| o.outputs),
            pt: None,
            covered: 0,
            frames: Vec::new(),
        })
    }

    // A selected operation point binds this picture to exactly one PT.
    pub(super) fn output_periods(&self) -> Option<u16> {
        self.fixed.then(|| {
            self.pt
                .or_else(|| {
                    self.frames
                        .iter()
                        .filter(|f| f.output)
                        .map(|f| f.periods)
                        .min()
                })
                .unwrap_or(1)
        })
    }

    pub(super) fn picture_period(&mut self, ols: u16, minus1: u8) {
        if ols == self.ols {
            self.pt = Some(u16::from(minus1) + 1);
        }
    }

    pub(super) fn frame(
        &mut self,
        nal: &'a VvcNalUnit,
        frame: VvcFrameInfo,
        whole: u64,
    ) -> VvcCodecResult<()> {
        // D.2.2 already checks content agreement. At most one record
        // per present layer, even for repeated, overlapping wrappers.
        let new = whole & !self.covered;
        if new == 0 {
            return Ok(());
        }
        self.covered |= new;
        let periods = u16::from(frame.ffi_display_elemental_periods_minus1) + 1;
        if self.fixed {
            self.frames.push(Frame {
                nal,
                periods,
                output: new & self.outputs != 0,
            });
        } else if frame.ffi_top_field_first_flag.is_none() && periods != 1 {
            return Err(VvcCodecError::picture(
                "repeated frame at variable picture rate",
            ));
        }
        Ok(())
    }

    pub(super) fn check(&self, declared: u64) -> Result<(), (&'a VvcNalUnit, VvcCodecError)> {
        // C.1 permits external timing. Do not assume an interval when
        // PT is absent or has no bound BP layout.
        let Some(pt) = self.pt else { return Ok(()) };
        let mut shortest: Option<&Frame<'_>> = None;
        for frame in &self.frames {
            if !frame.periods.is_multiple_of(pt) {
                return Err((
                    frame.nal,
                    VvcCodecError::picture("frame period is not a multiple of the PT period"),
                ));
            }
            if frame.output && shortest.is_none_or(|prior| prior.periods > frame.periods) {
                shortest = Some(frame);
            }
        }
        // A field has no explicit duration. A subpicture-only FFI
        // does not establish a whole-picture duration either.
        if declared & self.outputs & !self.covered == 0
            && let Some(frame) = shortest
            && frame.periods != pt
        {
            return Err((
                frame.nal,
                VvcCodecError::picture("minimum output frame period differs from PT"),
            ));
        }
        Ok(())
    }
}
