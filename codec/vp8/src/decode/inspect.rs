//! Decoder-owned facts retained only for a requested frame. The caller
//! supplies opaque picture identities for reference tracking.
use super::{Dequant, FrameBuf, modes::MbInfo};
use std::sync::Arc;

type Slots<Id> = [Option<Id>; 3];

pub struct Block {
    pub mb: MbInfo,
    pub skip: Option<bool>,
    pub partition: Option<u8>,
    pub level: u8,
}

pub struct Samples {
    pub raw: Vec<[i16; 400]>,
    pub before: FrameBuf,
    pub references: [Arc<FrameBuf>; 3],
    pub filtered: Option<Arc<FrameBuf>>,
}

pub struct Capture<Id> {
    pub origin: Id,
    detail: bool,
    pub coded_width: u32,
    pub coded_height: u32,
    pub version: u8,
    pub filter: bool,
    pub simple: bool,
    pub sharpness: u8,
    pub segmentation: bool,
    pub quant: [Dequant; 4],
    pub prior: Slots<Id>,
    pub next: Slots<Id>,
    pub blocks: Vec<Block>,
    pub samples: Option<Samples>,
}

impl<Id: Copy> Capture<Id> {
    pub(super) fn new(origin: Id, detail: bool) -> Self {
        Self {
            origin,
            detail,
            coded_width: 0,
            coded_height: 0,
            version: 0,
            filter: false,
            simple: false,
            sharpness: 0,
            segmentation: false,
            quant: Default::default(),
            prior: [None; 3],
            next: [None; 3],
            blocks: Vec::new(),
            samples: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin(
        &mut self,
        cols: usize,
        rows: usize,
        version: u8,
        filter: bool,
        simple: bool,
        sharpness: u8,
        segmentation: bool,
        quant: [Dequant; 4],
        prior: Slots<Id>,
        references: [Arc<FrameBuf>; 3],
    ) {
        self.coded_width = (cols * 16) as u32;
        self.coded_height = (rows * 16) as u32;
        self.version = version;
        self.filter = filter;
        self.simple = simple;
        self.sharpness = sharpness;
        self.segmentation = segmentation;
        self.quant = quant;
        self.prior = prior;
        let count = rows * cols;
        self.blocks.reserve_exact(count);
        // Three source pictures, the reconstructed and filtered planes, and
        // 25 coefficient blocks per macroblock. Keep the map over budget.
        const MAX_SAMPLE_BYTES: usize = 64 * 1024 * 1024;
        if self.detail && count <= MAX_SAMPLE_BYTES / (5 * 384 + size_of::<[i16; 400]>()) {
            self.samples = Some(Samples {
                raw: Vec::with_capacity(count),
                before: FrameBuf::new(cols, rows),
                references,
                filtered: None,
            });
        }
    }

    pub(super) fn tokens(&mut self) -> Option<&mut [i16; 400]> {
        let samples = self.samples.as_mut()?;
        samples.raw.push([0; 400]);
        samples.raw.last_mut()
    }

    pub(super) fn block(
        &mut self,
        mb: MbInfo,
        skip: Option<bool>,
        partition: Option<u8>,
        level: u8,
    ) {
        self.blocks.push(Block {
            mb,
            skip,
            partition,
            level,
        });
    }

    pub(super) fn before_filter(&mut self, frame: &FrameBuf, row: usize) {
        let Some(samples) = &mut self.samples else {
            return;
        };
        let dst = &mut samples.before;
        for (from, to, step) in [
            (&frame.y, &mut dst.y, 16),
            (&frame.u, &mut dst.u, 8),
            (&frame.v, &mut dst.v, 8),
        ] {
            let range = row * step * from.w..(row + 1) * step * from.w;
            to.data[range.clone()].copy_from_slice(&from.data[range]);
        }
    }

    pub(super) fn finish(&mut self, next: Slots<Id>, filtered: Arc<FrameBuf>) {
        self.next = next;
        if let Some(samples) = &mut self.samples {
            samples.filtered = Some(filtered);
        }
    }
}

#[test]
fn sample_budget_preserves_macroblock_decisions() {
    let mut capture = Capture::new(0, true);
    capture.begin(
        240,
        135,
        0,
        false,
        false,
        0,
        false,
        Default::default(),
        [None; 3],
        Default::default(),
    );
    assert!(capture.tokens().is_none());
    capture.block(MbInfo::default(), None, None, 0);
    assert_eq!(capture.blocks.len(), 1);
    assert!(capture.samples.is_none());
}
