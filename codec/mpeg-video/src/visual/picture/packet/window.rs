//! Checkpoints for a single byte of a validated VOP. Keep an unfinished
//! packet until its alignment succeeds so the failing field is replayed.
//! Runs never cross the packet that owns their quantiser.
use super::{PacketContext, Picture, Progress, VideoPacket};
use crate::VideoResult;
use std::{collections::VecDeque, num::NonZeroU8, ops::Range};
use wire_codec::{BitCursor, BitGroupRange, ScopeTarget};

pub(in crate::visual) struct Window {
    pass: Pass,
    packets: Groups<()>,
    blocks: Groups<NonZeroU8>,
    stuffing: Groups<()>,
}

enum Pass {
    Measure(Option<usize>),
    Expand,
}

struct Groups<T> {
    start: usize,
    total: u32,
    runs: VecDeque<Run<T>>,
}

struct Run<T> {
    indices: Range<u32>,
    end: usize,
    progress: Progress,
    state: T,
}

fn position(b: &impl BitCursor, ctx: PacketContext<'_>) -> usize {
    let end = ctx.coded.macroblocks.end;
    end - b.available_bits_up_to(end)
}

impl<T> Groups<T> {
    fn new() -> Self {
        Self {
            start: 0,
            total: 0,
            runs: VecDeque::new(),
        }
    }

    fn enter(
        &mut self,
        pass: &Pass,
        b: &mut impl BitCursor,
        ctx: PacketContext<'_>,
        scope: impl ScopeTarget,
        index: u32,
    ) -> VideoResult<Option<Run<T>>> {
        let pos = position(b, ctx);
        if let Pass::Measure(_) = pass {
            self.start = pos;
            return Ok(None);
        }
        let Some(run) = self.runs.pop_front_if(|r| r.indices.start == index) else {
            return Ok(None);
        };
        let groups = BitGroupRange::try_new(run.indices.clone(), self.total)?;
        let bits = run
            .end
            .checked_sub(pos)
            .ok_or_else(|| crate::error::invalid("visual_page_offset", pos as u64))?;
        // All positions are bounded by the 64 MiB start-code limit.
        b.omitted_groups(scope, groups, bits as u32)?;
        Ok(Some(run))
    }

    // Return true only for a complete group outside the selected byte.
    fn finish(
        &mut self,
        focus: Option<usize>,
        end: usize,
        index: u32,
        progress: Progress,
        state: T,
        first: bool,
    ) -> bool {
        let selected = focus.map_or(index == 0, |byte| {
            self.start < end && self.start / 8 <= byte && byte <= (end - 1) / 8
        });
        if selected {
            return false;
        }
        if !first
            && let Some(last) = self.runs.back_mut()
            && last.indices.end == index
        {
            last.indices.end += 1;
            last.end = end;
            last.progress = progress;
            last.state = state;
        } else {
            self.runs.push_back(Run {
                indices: index..index + 1,
                end,
                progress,
                state,
            });
        }
        true
    }
}

impl Window {
    pub(in crate::visual::picture) fn new(focus: Option<usize>) -> Self {
        Self {
            pass: Pass::Measure(focus),
            packets: Groups::new(),
            blocks: Groups::new(),
            stuffing: Groups::new(),
        }
    }

    pub(in crate::visual::picture) fn expand(&mut self) {
        self.pass = Pass::Expand;
    }

    pub(super) fn packet(
        &mut self,
        b: &mut impl BitCursor,
        ctx: PacketContext<'_>,
        packet: u32,
    ) -> VideoResult<Option<(Progress, u32)>> {
        if matches!(self.pass, Pass::Measure(_)) {
            self.packets.total = packet + 1;
            self.blocks.total = ctx.layer.count();
        }
        Ok(self
            .packets
            .enter(&self.pass, b, ctx, Picture::F.video_packet, packet)?
            .map(|run| (run.progress, run.indices.end)))
    }

    pub(super) fn end_packet(
        &mut self,
        b: &impl BitCursor,
        ctx: PacketContext<'_>,
        packet: u32,
        start: u32,
        progress: Progress,
    ) {
        if let Pass::Measure(focus) = self.pass
            && self
                .packets
                .finish(focus, position(b, ctx), packet, progress, (), false)
        {
            // Folding this whole packet subsumes every run inside it.
            self.blocks.runs.retain(|run| run.indices.start < start);
            self.stuffing
                .runs
                .retain(|run| run.end <= self.packets.start);
        }
    }

    // Stuffing can account for tens of thousands of words before a
    // single macroblock. Keep only the runs in an expanded packet and
    // outside already folded macroblock ranges.
    pub(super) fn stuffing(
        &mut self,
        b: &mut impl BitCursor,
        ctx: PacketContext<'_>,
        index: usize,
    ) -> VideoResult<Option<Progress>> {
        Ok(self
            .stuffing
            .enter(
                &self.pass,
                b,
                ctx,
                VideoPacket::F.macroblock_stuffing,
                index as u32,
            )?
            .map(|run| run.progress))
    }

    pub(super) fn end_stuffing(
        &mut self,
        b: &impl BitCursor,
        ctx: PacketContext<'_>,
        first: usize,
        progress: Progress,
    ) {
        if let Pass::Measure(focus) = self.pass {
            // Bound by MAX_STUFFING and counted across the entire VOP.
            let index = progress.stuffing - 1;
            self.stuffing.total = progress.stuffing as u32;
            self.stuffing.finish(
                focus,
                position(b, ctx),
                index as u32,
                progress,
                (),
                index == first,
            );
        }
    }

    pub(super) fn block(
        &mut self,
        b: &mut impl BitCursor,
        ctx: PacketContext<'_>,
        index: u32,
    ) -> VideoResult<Option<(Progress, NonZeroU8)>> {
        Ok(self
            .blocks
            .enter(&self.pass, b, ctx, VideoPacket::F.macroblock, index)?
            .map(|run| (run.progress, run.state)))
    }

    pub(super) fn end_block(
        &mut self,
        b: &impl BitCursor,
        ctx: PacketContext<'_>,
        start: u32,
        progress: Progress,
        quant: NonZeroU8,
    ) {
        if let Pass::Measure(focus) = self.pass {
            let index = progress.next - 1;
            if self.blocks.finish(
                focus,
                position(b, ctx),
                index,
                progress,
                quant,
                index == start,
            ) {
                self.stuffing
                    .runs
                    .retain(|run| run.end <= self.blocks.start);
            }
        }
    }
}
