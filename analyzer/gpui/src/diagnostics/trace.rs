//! Only numeric fields of explicitly opted-in spans enter the recording.
//! Never visit ordinary logs, Debug payloads, source locations or thread names.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    thread,
    time::Instant,
};

use arc_swap::ArcSwapOption;
use tracing::{
    Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

use super::{Fields, Mark, Track};

#[derive(Clone, Default)]
pub(super) struct TraceLayer(pub Arc<ArcSwapOption<Sink>>);

pub(super) struct Sink {
    pub tx: SyncSender<Mark>,
    pub lost: AtomicU64,
}

// A span belongs to the capture in which it was opened. Its final close can
// happen on a different thread or after another recording has started.
struct OpenSpan {
    sink: Arc<Sink>,
    mark: Mark,
}

impl OpenSpan {
    fn finish(mut self) {
        self.mark.end = Some(Instant::now());
        if self.sink.tx.try_send(self.mark).is_err() {
            self.sink.lost.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.set(field.name(), value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_u64(field, u64::from(value));
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for TraceLayer {
    // The enclosing target filter owns which spans reach this method. A
    // per-layer filter alone can still allocate a registry entry when idle.
    fn enabled(&self, _: &tracing::Metadata<'_>, _: Context<'_, S>) -> bool {
        self.0.load().is_some()
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, cx: Context<'_, S>) {
        let Some(sink) = self.0.load_full() else {
            return;
        };
        let Some(span) = cx.span(id) else { return };
        let track = if attrs.metadata().target() == "analyzer::wait" {
            Track::Wait
        } else {
            Track::Thread(thread::current().id())
        };
        let mut mark = Mark::new(track, attrs.metadata().name(), Instant::now());
        attrs.record(&mut mark.fields);
        span.extensions_mut().insert(OpenSpan { sink, mark });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, cx: Context<'_, S>) {
        if let Some(span) = cx.span(id)
            && let Some(open) = span.extensions_mut().get_mut::<OpenSpan>()
        {
            values.record(&mut open.mark.fields);
        }
    }

    // The registry retains a parent while any child is alive. End synchronous
    // work on exit, even if it enqueued a job which is still outstanding.
    fn on_exit(&self, id: &Id, cx: Context<'_, S>) {
        if let Some(span) = cx.span(id)
            && let Some(open) = span.extensions_mut().remove::<OpenSpan>()
        {
            open.finish();
        }
    }

    // Waits are deliberately never entered. Their lifetime crosses executors.
    fn on_close(&self, id: Id, cx: Context<'_, S>) {
        if let Some(span) = cx.span(&id)
            && let Some(open) = span.extensions_mut().remove::<OpenSpan>()
            && open.mark.track == Track::Wait
        {
            open.finish();
        }
    }
}
