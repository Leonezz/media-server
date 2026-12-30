# YAMS Analyzer Architecture

The CLI (`yams-probe`) and the desktop workbench (`yams-analyzer`) share one model for
recordings and live captures. Both read an **analysis snapshot**. The workbench adds
per-tab state, background jobs and interactive views.

For an example of how those layers fit together, [watch the 36-second product film](https://yams.zhuwenq.cc/en/#analyzer)
or open the [train clip](../landing/media/analyzer/train-passage.mp4?raw=1) and go to record **453**.
The [worked example](../docs/reference.md#analyzer) follows the same selection through
decoder references, timestamps, the H.264 syntax tree, audio and an MP4 export.

## Crate boundaries

The imports column lists direct production dependencies within `analyzer/`,
omitting the common `analyzer-` prefix. Platform and feature gates apply.

| Crate | Imports | Responsibility and entry point |
| --- | --- | --- |
| [`analyzer-core`](core/src/lib.rs) | — | Publish immutable sessions, index records and byte ranges, evaluate queries and navigate across layers. |
| [`analyzer-inputs`](inputs/src/lib.rs) | `core` | Assemble recording readers, track analyzers, inspectors, diagnostic rules and clip writers. |
| [`analyzer-live`](live/src/capture.rs) | `core`, `inputs` | Own protocol clients and the capture inbox. Join transport events to media and publish snapshots on demand. |
| [`analyzer-playback`](playback/src/lib.rs) | `core` | Define decoder and display interfaces, decoded media and probe results. |
| [`analyzer-display-source`](display-source/src/lib.rs) | `core`, `inputs`, `playback` | Resolve a display request to an indexed sample and a bounded replay in decode order. |
| [`analyzer-videotoolbox`](videotoolbox/src/lib.rs) | `core`, `display-source`, `playback` on macOS | Own the VideoToolbox session, verify picture identity and convert surfaces with Metal. |
| [`analyzer-gstreamer`](gstreamer/src/lib.rs) | `core`, `display-source`, `playback` with `hardware` | Run a hardware decoder pipeline for one batch and match its outputs to indexed pictures. |
| [`analyzer-decode`](decode/src/lib.rs) | `core`, `inputs`, `playback` | Supply video and audio decoders and their sample probes. |
| [`analyzer-app`](app/src/engine.rs) | `core`, `playback` | Own the headless workspace, per-tab interaction state and projections. Express work as effects. |
| [`analyzer-runtime`](runtime/src/lib.rs) | `app`, `core`, `playback` | Prepare sessions, poll captures, run decode, audio window and thumbnail jobs, and write exports with caller-supplied services. |
| [`analyzer-gpui`](gpui/src/main.rs) | `app`, `core`, `decode`, `inputs`, `live`, `playback`, `runtime`, optionally `videotoolbox` or `gstreamer` | Install playback providers, schedule work and render the workspace in GPUI. |
| [`analyzer-cli`](cli/src/main.rs) | `core`, `inputs`, `live`, optionally `app`, `playback`, `decode`, `runtime` and `tui` | Discover registered capabilities, query indexed entities, diagnose, inspect and extract recordings. Follow live revisions, run plans and translate selections to CLI requests. |
| [`analyzer-tui`](tui/src/lib.rs) | `app`, `core`, `inputs`, `live`, `playback`, `runtime` | Bind the workspace to a terminal and own its input, background jobs and screen lifetime. |

The optional `tui` feature installs the interactive subcommand. Terminal input
edits and row previews are local. Committing a selection submits a workspace
command, so a location, its history and marks stay with the recording. File
indexing publishes at most one replaceable prefix. The host cancels and joins
the worker on shutdown and restores the screen before reporting an error.

The terminal borrows capture and analysis services from the same crates as
the desktop. Pinning a live selection leaves publications enabled. Freezing
holds the visible snapshot while the collector still enforces its budgets.
Final publications drain on EOF, stop or failure, even for a hidden tab.
The session owns bit offsets, video components and audio channels, so marks
and history can restore the exact selection. Decode and replay jobs validate
their source and selection before publishing.

The terminal requests a reproduction from the CLI via a typed callback. The
CLI validates arguments and read-only plans against its own command grammar.
Only the text explicitly selected for printing leaves the alternate screen.
An export holds a snapshot and a destination until the user sees and confirms
the plan. The writer refuses existing targets. Closing the workspace cancels
unconfirmed work and joins any confirmed write.

A reader supplies records and their byte ranges. [Track analyzers](core/src/analysis.rs)
attach optional views to a stable codec ID. A session without a matching analyzer
still exposes the track, its records and the original bytes. Playback is selected
separately, so picture history and audio timing can be inspected without decoding.

The CLI enumerates the installed readers, local manifest dispatch table,
live drivers and track bindings. Each advertised codec is checked against
the playback providers independently. Track checks apply the input's own
constraints. A record can be a configuration, a media sample or metadata.
Only a media sample can proceed to decode verification. The catalog and
Stream Doctor use the same eligibility check. A decoder can still reject
a particular sample or report partial evidence.

Codec crates own bitstream grammar, parameter sets, picture boundaries and
reference rules. [Decoder adapters](decode/src/lib.rs) connect reconstruction
to session records. The CLI and headless app can inspect a stream without
linking a reconstruction backend. The CLI's optional `deep-analysis` feature
installs the decoder bundle. Both hosts use [the same cancellable page read](playback/src/providers.rs)
to reconstruct and mount contextual syntax. A probe request can reuse a decoded
unit for several layers of one immutable snapshot. Each graft resolves the unit
again because node IDs are local to the current tree. For indexed field paths,
the CLI can use a visible arithmetic group's schema to request a folded
sibling in another page. Each partition is checked independently, even when
another partition already has the requested index. An explicit byte focus
takes precedence. Replays count against the same per-request read budget.

Video decoders declare their probe model on the installed provider. The CLI
reads reference-list candidates from the index and asks the same bounded
reference scanner as the desktop for measured usage. A scan distinguishes a
display event from its producing picture, including hidden pictures. The
motion grid can replay recursive component dependencies. Picture-slot
providers expose native regions and direct sample inputs. Preview values
remain separate from native samples. File publication goes through core's
atomic writer. The CLI rejects existing paths, including concurrent creates,
while the desktop save dialog permits confirmed replacement.

Audio sample probes use untrimmed access-unit coordinates and return the
physical bit ranges retained by each provider. The context worker owns
timeline clipping, rounding, contiguous measurements and display bin
boundaries. A centered display can shift at EOF. A fixed CLI WAV interval
requires full coverage in one format epoch and never fills gaps. The package
workflow builds a decoder-enabled probe independently of the server and
client. Default source builds retain lightweight dependency checks.

The CLI's read-only plan binds one immutable session for the lifetime of a
batch or a JSON-lines connection. Structured arguments go through the same
Clap definitions, selection validation and analysis functions as individual
commands. The host alone opens the input and chooses output. Plans admit
neither new inputs nor file destinations. Decode cursors and syntax nodes
remain local to each query. A failed query cannot replace the snapshot or
consume a later request's response.

## Composition contract

Compose a host from independent capabilities. A protocol, a container, a codec,
a decoder and an analysis view can each be added or omitted independently.
Only the composition roots choose the installed implementations. Production
dependencies of `core`, `playback`, `app` and `runtime` must stay free of concrete
protocol clients, format readers, codecs and decoders. A stable ID identifies
a capability. Its presence alone says nothing about sample validity, the
availability of another capability or the lifecycle of an instance.

| Boundary | Owner | Contract |
| --- | --- | --- |
| Transport | [Live driver](live/src/capture/drivers.rs) | Own the connection and cancellation. Deliver transport events, media and correlation keys to the capture. |
| Recording | [Format reader](core/src/detect.rs) and media adapter | Validate the declared combination. Publish track identity, configuration history, clocks, discontinuities, access units and ordered source fragments. Preserve unknown tracks and intelligible metadata. |
| Syntax | `formats/*` and `codec/*` | Use the same Wire Inspect grammar for normal reads and tracing. The session mounts reports at their actual input offsets. Transformed input keeps its own coordinate space. |
| Index | [Track analyzers](core/src/analysis.rs) | Select by codec ID, keep state per track and configuration epoch, publish timing, relationships and views from verified facts. Opening a file requires no PCM or pixel reconstruction. |
| Reconstruction | [Playback providers](playback/src/providers.rs) | Advertise supported operations separately from indexing. A worker owns decoder history. Requests for a single record may replay bounded prerequisites. Publish evidence only for the requested record. |
| Presentation | [Stage contributors](gpui/src/presenters/contributor.rs) and [app projections](app/src/projection/mod.rs) | Bind views to capabilities. Share selection, source navigation, job state and generic plots. Providers supply domain-specific regions, relationships, measurements and units. |

A [video binding](inputs/src/video/mod.rs) or [audio binding](inputs/src/audio.rs)
groups access-unit indexing, syntax and preview constraints under one identity.
The reader owns the legal combinations, framing, time and configuration changes.
A [track producer](inputs/src/ingest/presentation.rs) keeps codec state local
to one track. An input can reconstruct a hidden picture, trigger a redisplay or
contain several pictures. [Picture flow](app/src/projection/picture_flow.rs)
keeps the trigger and the original coded units separately addressable.

For AVC in MP4 and Matroska, [pair complementary fields](inputs/src/index/video/fields.rs)
on the same track before publishing a complete picture. The first sample owns
the display. Both retain their physical timing and byte ranges. A query into
either field budgets replay through the last record of the action. The
[presentation timeline](app/src/projection/presentation.rs) combines adjacent
or overlapping field intervals when both durations are known.

Install providers and [view contributors](gpui/src/presenters/registry.rs) at the
host boundary. Duplicate identities fail registration. An additional codec using
existing views requires no branches in shared queries, selection, scheduling or
rendering. Expanding syntax or selecting a sample requests its evidence. When a
provider is absent the original record, bytes and diagnostics remain accessible.

The index reports whether the active descriptions meet the input bundle's preview
constraints. The [installed playback set](playback/src/providers.rs) checks that
fact and the provider for the track's media kind and codec. The overview and track
details share this decision. An empty host can inspect the same snapshot as a
workbench with decoders. Neither host changes the indexed facts.

Exercise an [empty host and independently installed capabilities](core/tests/host.rs)
alongside each end-to-end reader test. Test the same codec in different inputs
and different codecs in one input. Check the dependency graph with playback
disabled, index without a decoder, reject unsupported combinations explicitly,
and verify that cancellation or a late result cannot replace another selection.

The timeline illustrates the boundary between **facts**, **projections** and **layout**.
`core` stores a frame's timestamp and packet links. `app` derives a timeline item with
a duration, category and selection anchor. `gpui` decides how wide to draw the item
and whether it intersects the viewport. A zoom or scroll change stays local to the UI.

The arrows below show **runtime data flow**. The CLI reads a snapshot directly.
The workbench receives a [`PreparedSession`](app/src/session_state.rs), which packages
the snapshot with optional precomputed timeline and filter results.

```mermaid
flowchart TD
    file["File or bytes"] --> ingest["Format ingester"]
    client["Client callbacks"] --> live["Live accumulator"]
    ingest --> draft["IngestDraft"]
    live --> draft
    draft --> builder["SessionBuilder + StreamDoctor + SessionIndex"]
    builder --> snapshot["AnalysisSession"]
    snapshot --> cli["CLI report, inspection or extraction"]
    snapshot --> prepared["PreparedSession"]
    prepared --> tab["WorkspaceEngine / SessionState"]
    tab --> view["Overview / Timing / Bitstream / Video / Audio"]
    tab -->|DecodeFrame| job["DecodeQueue + video decoder"]
    job -->|DecodeSummary| tab
    job -->|Pixels, block map and reference usage when available| cache["GPUI display cache"]
    cache --> view
    tab -->|Selected record or bounded window| audio["Audio worker"]
    audio -->|PCM, channel layout and optional evidence| view
    tab -->|Expand a field| inspect["Wire Inspect and optional unit reader"]
    inspect -->|Syntax and source ranges| view
```

## From bytes to queryable facts

1. **Ingest.** [`Inputs::open_file` and `from_bytes`](inputs/src/model.rs) wrap input in a
   [`ByteSource`](core/src/source.rs) and detect its `InputFormat`. [`ingest_source`](inputs/src/ingest/mod.rs)
   dispatches to a format reader. Its mutable `IngestDraft` contains tracks, frames, timing,
   sub-units, packets and signaling. Live capture grows the same draft across publications.
   The FLV reader keeps its offset-indexed state in `ContainerConfigs`. Tag and HTTP
   inspection use `flv_config_at` to recover the configuration at the original offset.
   Both FLV and enhanced video keep the original three composition-time bytes for
   re-encoding. The wire cursor traces a signed 24-bit field. The frame index adds
   the signed millisecond offset to DTS so the tree, presentation lanes and time
   lookup agree even when PTS precedes DTS.
   The [Matroska reader](inputs/src/ingest/matroska.rs) inventories elements and
   tracks before indexing blocks. Each packet in a lace has its own source
   range and configuration. A block's signed PTS may precede zero and supplies
   no DTS. The [block clock](inputs/src/ingest/matroska/time.rs) uses audio
   sample counts to locate successive packets and carries fractional
   nanoseconds across boundaries. BlockDuration supplies the end of the block.
   A packet with no known clock can use a share of the declared duration.
   Visibility flags affect presentation only. Opus priming and end padding
   constrain playback windows while the decoder retains its packet history.
   The [Ogg reader](inputs/src/ingest/ogg.rs) checks each physical page
   before routing fragments by serial number. One stream owns the unfinished
   packet, header phase and granule clock. A chain starts a new track.
   Inspection and playback gather only that packet's original byte ranges,
   even when other streams occupy intervening pages.
   MP4 and Matroska preserve ProRes and E-AC-3 track descriptions. The
   [MP4 writer](inputs/src/export/mp4.rs) checks each selected entry before
   writing a clip. ProRes remains file-only. An E-AC-3 track needs a usable
   configuration and complete access units accepted by the MP4 adapter.
2. **Publish.** [`SessionBuilder`](inputs/src/builder.rs) consumes a recording with `finish` or
   publishes successive live revisions with `snapshot_appended`. [`StreamDoctor`](inputs/src/doctor.rs)
   checks frames and packets. The builder links issues to the related entities and builds or
   extends [`SessionIndex`](inputs/src/index.rs) for time, byte offset, track configuration,
   keyframe and issue lookups. Readers retain an immutable `Arc<AnalysisSession>` in the workbench.
3. **Inspect on demand.** [`resolve_lineage`](core/src/lineage.rs) starts at an `EntityAnchor`
   such as a frame, packet or issue. It groups related nodes into a `LineageStack` with one
   `LineageSlot` per layer and siblings within a layer. A fragmented frame can have several
   transport siblings. [`inspect_lineage_node`](core/src/inspect.rs) dispatches to the relevant
   wire or text inspector. The resulting `InspectView` pairs a `SyntaxTree` with the exact
   `raw_bytes` its bit spans address.
4. **Query.** [`FilterExpr`](core/src/filter.rs) evaluates against candidate frames.
   [`FieldRegistry`](core/src/schema.rs) describes and evaluates `frame.*`, `track.kind`,
   `track.id` and `packet.count`. A path such as `syntax.nal_unit_type` inspects the candidate’s
   lineage. An unqualified path must identify a unique field. Use
   `syntax.unit[1].nal_unit_type` to select a particular unit when a record contains several.

### Field definitions and decision evidence

The CLI, TUI and desktop ask [`FieldExplanation`](core/src/inspect/explanation.rs)
for the declaring schema, applicable value entry and versioned citations. A
quantity is explicit grammar metadata. The same name, unit or numeric value
does not establish a relationship. Only the reader can bind a record to a
configuration. A citation alone says nothing about which checks ran.

- [`StateHistory`](core/src/context.rs) records accepted, repeated, replaced
  and rejected declarations. A binding is appended only when a consumer
  reads the value. The FLV reader tracks AVC and HEVC sample prefix widths
  independently of decoder readiness. A fallback has no declaration record.
  Reverse lookups use immutable lists of actual consumers. Inspecting a
  declaration follows its `before.origin` once to fingerprint the previous
  effective input, even across rejected attempts. Inspecting a sample follows
  only the binding and the last rejection relevant to that read.
- The collector freezes [admission costs and the first rejection](core/src/capture.rs)
  under the same lock as the accepted batch. Publication and indexing happen
  after that lock is released. A terminal update can advance the revision even
  when no new bytes were accepted. The boundary carries no raw event data.
- [`EvidenceFields`](core/src/evidence/fields.rs) follows typed diagnostic
  inputs and the reader's `RecordSyntax` handles. It reuses matching views,
  inspecting only missing direct dependencies on demand. It retains evidence
  for missing or ambiguous fields and hashes only inspected media records.
  Record fingerprints do not identify an entire input or transport session.
  A length shortfall needs a complete prefix and a bounded payload.
  [`LengthRead`](core/src/inspect/explanation.rs) resolves either endpoint
  of a recorded `LengthBound` within its own tree. A failed child may have
  consumed a fraction of a fully available slice. Only `ShortBy` establishes
  that the parent could not supply the declared bytes. Filtering a page
  preserves the other endpoint, while cropping it out of the tree drops the pair.
  Wire coverage is independent and uses verified intersections in receive order.
  Decode order uses the two records compared by the rule, even with audio
  or configuration changes interleaved. The FLV reader also records any
  nanosecond modifier and the preceding access units that advance a sample's
  clock inside a tag. A composition offset receives a presentation clock
  only when the reader identified the exact input field for that record.
  Neither check diagnoses network loss.

### Reading a WireTap archive

[`yam_client --tap-out`](../yam_client/src/tap.rs) records a bounded set of
[typed summaries](../stream-types/src/tap_archive.rs) as JSONL. Each protocol
client has one session ID and role. A pipe can have a pull session and several
push sessions, each with its own counters. The writer assigns `event_seq` in
enqueue order across all sessions. Timestamps and adjacent rows establish no
causal links.

[`TapArchive`](core/src/tap_archive.rs) owns the immutable records and indexes.
It bounds each line before decoding, checks the version and continuous sequence
from one, and requires a newline to commit even the last row. Limits on bytes,
rows, sessions and links apply to the entire input before any page is returned.
Failures report positions without quoting decoder input. The SHA-256 digest
identifies the exact file. A tap session ID is scoped to that file and separate
from a workspace tab. The archive contains no payload from which to construct
an `AnalysisSession`, `MediaFrame` or `PacketId`.

[`yams-probe tap`](cli/src/tap.rs) filters by session and optionally by the
original frame sequence, unit, event or RTP negotiation before pagination. The index preserves
the order and multiplicity of contributing units while listing a referencing
event once per unit. Queue links use the driver's trigger and subject roles.
A replay retains the frame sequence and receives a new submission number.
The reader pairs each submission with at most one outcome in that session,
then resolves lineage across the whole archive, including late observations.
Missing or ambiguous lineage stays explicit even after a successful flush.
The report distinguishes producer coverage from missing references and scopes
`--require-complete` to the requested page.

### RTP negotiation and receive decisions

SDP selection retains the original media, format and attribute positions as
it chooses the primary mapping and any RTX association. The client gives the
remote description a negotiation ID and reports the validated configuration
only after installing the receiver. Each receive decision carries its own
negotiation ID and track key. A receiver can reset its reorder window without
changing the negotiation. Reconnecting may reuse the same track key and PT.

The [session index](inputs/src/ingest/rtp.rs) links the signaling record and
transport events inside one snapshot. A decision without a negotiation ID
stays unbound. Missing or conflicting definitions remain visible. The
reverse query uses the original event order and includes commits before the
first packet, even for a silent track. Live inspection keeps only canonical
codec names in the index. The archive projects the codec to its media kind,
uses event sequence numbers and rejects conflicting definitions on import.
Neither lookup reconstructs a match from raw SDP, a nearby packet or an SSRC.

### Identity, byte ranges and time

- **Identity.** Each builder assigns one `SourceId` to all its snapshots. A revision
  identifies one publication of that source. Dense entity IDs index records within the source.
  A `SessionId` identifies a workspace tab. Two recordings can both have a `FrameId(0)`.
  A `FrameId` selects an encoded record. The [presentation index](core/src/presentation.rs)
  links samples, configurations, decode actions, pictures and display events. A display
  can reuse an earlier picture. Its trigger locates the bytes that requested display,
  and its picture leads back to the record that produced the image.
  For [AVC field pairs](inputs/src/index/video/fields.rs) in two container
  samples, the first record starts reconstruction and supplies the display
  time. The second retains its own byte ranges, clock and any in-band
  configuration action. The AVC tracker checks the SPS at each slice. Use
  `reconstruction_record` for a slice and `continuation_of` for a record
  that solely completes an earlier picture. Reference scans count the pair
  once. A hidden reconstruction still has its own dependencies.
  For HEVC, the [picture index](inputs/src/index/references.rs) selects the PPS
  at the first base-layer slice. The [track summary](inputs/src/index/video.rs)
  and native reconstruction use that same snapshot. An externally supplied
  base layer limits preview even if a later picture is self-contained.
  Enhancement-only samples keep their physical records and contribute no
  base-layer presentation.
- **Packet links.** `MediaFrame.packet_ids` covers fragmentation. In the reverse direction,
  `PacketRecord::all_frame_ids()` yields `frame_id` and `extra_frame_ids` to cover aggregation.
  Use [`frame_spans`](core/src/index.rs) for original byte ranges. A single enclosing range
  can include unrelated packets. `ByteBacking::StreamSlice` retains outer and layer ranges,
  while `Reassembled` carries logical bytes and their contributing source ranges.
  For fragmented input the reader can lend [complete units](core/src/analysis.rs)
  to the track analyzer for one record. Configuration order and physical offsets
  are independent. A failed assembly keeps the packet links and blocks decoding
  of the incomplete unit.
  AVC thumbnail checks, decoding and slice inspection share
  [`avc_units`](inputs/src/video/nal.rs). Each NAL carries the snapshot from
  immediately before it and the backing of its coded bytes. A deep page must
  match its indexed unit's ordered fragments. Prediction offsets count only
  those bytes. A synthesized FU-A header does not create an indexed unit.
- **RTP receive decisions.** A tap unit identifies the observed input, including
  an RTX packet before decapsulation. The reorder owner records admission,
  late arrivals and duplicates. Rejected auxiliary traffic (padding,
  repairs and telephone events) has its own admission result. It cannot
  replace the primary source or advance the sequence high-water mark.
  A sequence gap or a repaired detector entry
  carries no guarantee of frame assembly. Only contributors retained by the
  depacketizer establish packet-to-frame links. Late links are published in
  a new snapshot. Unknown contributors never share a timestamp-based guess.
- **Local delivery.** The capture sink queues a media record synchronously
  inside `start_send`. The subsequent submission event can refer only to
  that accepted frame. The driver supplies the original frame sequence and
  a distinct submission number for every replay. Only a matching flush
  observation closes the link. Missing events stay unknown, even on close.
  During teardown the driver calls only `WireTap::try_on_flush_cancelled`.
  Each wrapper must forward this opt-in hook without waiting for a lock
  or capacity. A busy recorder can omit the receipt.
  Transport queries expose the step and records link back to its event IDs.
  A live queue decision has its own transport event. Its trigger can be an
  offer, a deadline or a track operation. The action can target an older
  frame, including a cached header scheduled again after recovery.
  `live_queue_events(frame_seq)` looks up both roles even for inputs that
  never reached the sink. The [probe](cli/src/query.rs) uses that index
  before pagination for `query transport --queue-frame-seq N` or
  `queue_frame_seq` in a capture plan. The key is the driver's input
  sequence. A single input can have no record or several after replay.
  [`related_frames_with_roles`](../stream-types/src/delivery.rs) supplies
  `queue_role` as `trigger`, `subject` or `trigger_and_subject`. The last
  case produces one link for that decision.
  Admission charges the decision and each distinct
  frame link together. Repeating the same decision for an event ID leaves
  both indexes unchanged. A conflicting decision is rejected before the
  transport row is published. Equal decisions with different event IDs
  remain separate observations. Readers leave missing decisions unknown
  and never infer eviction from a missing submission.
- **AVC and HEVC Annex B.** Each parameter set has its own entry. An AUD immediately before
  a slice shares its picture. An intervening parameter set leaves the AUD independently
  selectable. [Sample export](inputs/src/export.rs) retains the selected picture's prefix
  and the parameter sets needed for decoding. The first resolved picture supplies
  the track's visible dimensions. Trailing zero bytes belong to the packet.
- **AVC and HEVC in MPEG-TS.** The [demuxer](../adapters/mpegts/src/demux/parameters.rs)
  records parameter decisions in PES order, including PES packets without a picture.
  The [TS index](inputs/src/index/parameters/mpegts.rs) binds those decisions to the
  original NAL fragments. Standalone parameters have untimed records. A synthesized
  configuration refers to the contributing units only when the demuxer includes
  them in the delivered configuration. A slice can therefore use a PPS from an
  earlier PES and a newer SPS with the same ID as its predecessor.
  The sink determines delivery order. Once a pending delivery has a PID, only
  that PID waits for its missing packets. A skipped picture's parameter updates
  reach the next delivered picture through the demuxer's predecessor links.
  They keep their original packet identities and manifest epochs. A live snapshot
  counts unresolved deliveries even before a record ID exists. A late packet can
  complete a later snapshot without changing an earlier one.
  A missing update breaks the known chain of owners at the first omitted NAL.
  Queries retain confirmed uses before that point and report partial coverage.
  Reference pictures follow the selected video PID's continuity independently
  of the parameter table. Losing a continuation packet can break a reference
  even when the damaged PES produces no picture.
- **Physical units and pictures.** The [elementary readers](inputs/src/ingest/elementary.rs)
  retain one untimed record per VVC Annex B NAL or length-prefixed AV2 OBU.
  Assembly binds a picture to the source units and parameter records it used.
  A picture may span records and a record may contribute to several pictures.
  Raw export copies the selected units without adding configuration records.
- **VVC layer selection and output.** The [Annex B projection](inputs/src/ingest/elementary/vvc_projection.rs)
  applies an explicit [`InputOptions`](inputs/src/model.rs) selection or resolves
  the operating point from OPI and VPS defaults. Both `yams-probe` and the
  [desktop launcher](gpui/src/main.rs) accept `--vvc-operating-point OLS:HTID`
  for local VVC Annex B recordings. A retry retains the launch selection.
  Opening different files restores the default reader. Validate both the OLS
  index and the temporal limit against the stream. The OLS index and
  the NAL layer ID can differ. Each coded video sequence can change the
  selection. Extraction respects its temporal limit. `VvcProjection`
  records exclusions and rewrites for replay while inspection retains the
  original NALs. The [timing index](../codec/vvc/src/access/inspection.rs)
  attaches an unambiguous buffering period layout to each original picture
  timing payload by RBSP offset. Inspecting a rewritten nested message uses
  its input coordinates. A missing layout leaves the payload opaque. TS and
  RTP capture bind the same context to the reassembled input NAL.
  For an OLS with several decoded layers,
  [layered assembly](../codec/vvc/src/output/layered.rs) commits one access unit
  at a time. Each picture unit has its own record and parameter origins. Layer
  histories share the VPS buffer limits. Inter-layer references retain the
  source layer, picture order count and resampling geometry even when the
  reference layer is never displayed. [Layered replay](decode/src/elementary/vvc_layered.rs)
  decodes every required picture in the access unit before publishing any of
  its results. A failed picture invalidates the group. Its position identifies
  the original record, including failures in a hidden reference layer.
  With multiple direct reference layers, a single 4:2:0 B slice can use
  unscaled pictures in the same access unit. History-based merge and
  deblocking compare both layer and POC. Spatial AMVP uses the POC test
  from H.266 §8.5.2.10. Reconstruction and subblock projection query the
  same affine predictor before applying motion vector differences.
  The selected collocated slot identifies a specific layer. In a mixed
  reference list, a second direct layer can require resampling even when
  the collocated picture itself matches the current geometry. Temporal
  prediction still uses the original motion grid from the selected slot.
  If every active
  reference of that source is short-term, none supplies eligible motion for
  an inter-layer-only request. A long-term reference cannot be discarded by
  this test, even when its POC matches that of another layer.
  For an unscaled collocated picture with a single slice of resolved
  long-term or inter-layer references, the native path checks the original
  slots, POCs and long-term marks before using the field. An inter-layer-only
  source has no symmetric short-term pair, so enabling SMVD on that source
  does not introduce a coded `sym_mvd_flag` (§8.3.5). Subblock motion
  may vary across the CU even when the selected slots stay the same.
  [`VvcOutputOrder`](../codec/vvc/src/output.rs) consumes committed access units,
  derives signed picture order counts, binds each slice's short- and long-term
  L0/L1 entries and maintains the decoded picture buffer (DPB). Its reorder
  and latency limits govern display events. HRD timing and PTS remain separate.
  The HRD clock checks removal intervals as access units arrive. Output
  intervals are checked at DPB release, including delayed releases at EOB.
  An interval error points back to the original picture timing SEI. With a
  bound low-delay VCL schedule, the byte that proves a CPB overflow may
  arrive much later than the affected interval. The diagnostic identifies
  the NAL containing that byte.
  A change of operating point can hand pending pictures to the next sequence.
  The first picture unit decides whether to release or discard them. Layer
  and reference state start afresh. A gap or a failed assembly cancels the handoff.
  An end-of-bitstream NAL drains pending output. An end-of-sequence NAL or a
  physical file boundary alone leaves unproved displays pending.
  The [field pairing check](../codec/vvc/src/output/fields.rs) follows actual
  output within each coded layer video sequence. A queued picture carries
  the original frame-field SEI location through reordering. When one nested
  message covers several layers, the diagnostic points at its source NAL
  even if a different layer fails later. Subpicture-only information cannot
  establish a whole-picture pairing.
  [DRAP and EDRAP](../codec/vvc/src/output/drap.rs) constrain active
  same-layer references in decoding and output order. The order engine
  tracks EDRAP IDs per associated IRAP and checks dependencies of the
  listed pictures. `VvcOrderSignal` identifies the original field-pairing
  or dependent RAP SEI, including messages carried by another layer.
- **VVC containers and capture.** MP4 and Matroska retain opaque VVC samples,
  timing and configuration bytes. The project lacks the ISO/IEC 14496-15:2024
  text needed to implement the MP4 binding. The [MPEG-TS reader](inputs/src/ingest/mpegts/vvc.rs)
  links a picture to individual PES and TS packet fragments across PES boundaries.
  For a temporal subset on a separate PID, the logical track uses the base PID.
  Each record retains the physical PID and the effective configuration generation.
  A continuity failure on a subset invalidates the affected reconstruction chain.
  For RTSP, the RFC 9328 receiver restores decoding order within the negotiated
  DON and byte limits. [Demuxed video](inputs/src/video/demuxed.rs) associates
  the access unit with its contributing RTP packets. NAL offsets belong to the
  reconstructed media. Only in-band parameters have physical spans there.
  Changed PPS or suffix APS records preserve the origins of unchanged sets.
  The assembler commits adjacency with the picture. A gap followed by identical
  SDP configuration cannot revive earlier byte locations.
- **AV2 assembly and output.** [Frame syntax](../codec/av2/src/frame/info.rs)
  binds prediction, quantization, segmentation, transform and filter parameters
  to a tile layout. Continuation tile groups retain their own byte ranges.
  A temporal unit can contain multiple coded pictures and a picture can refresh
  multiple slots. [`Av2OutputOrder`](../codec/av2/src/assembly/output.rs)
  keeps one queue per logical stream. The first MSDO maps existing physical
  X histories to their declared stream indices, even for absent pictures.
  Subsequent X changes preserve these logical queues.
  In a recording that starts partway through a stream, each extended layer
  can join at its own access point. Replay includes earlier waiting units
  for their global declarations, even when several units share an IVF record.
  A diagnostic picture with missing history cannot start another stream.
  Temporal dependencies control which reference slots are visible. The unwrapped order hint and embedded layer ID
  determine output order within that queue. One action can release several
  implicit displays. Show-existing
  frame (SEF) creates a display of an earlier producer without adding a picture.
  Missing history, conflicting order or an unsupported dependency breaks
  inference. Only a proven sequence boundary can release outstanding pictures
  at a transition. End of input alone does not flush the queue.
- **AV2 operating points.** `--av2-operating-point X:OPS:INDEX` selects an
  explicit point in AV2 Annex B, AV02 IVF or an AV2 MP4 recording. X=31 addresses the
  global set. The [selector](../codec/av2/src/assembly/selection.rs) follows
  the active OPS declarations and maintains its own reference history.
  [Indexing](inputs/src/ingest/elementary/av2_projection.rs) keeps physical
  OBU IDs and snapshots for inspecting every original frame, including those
  skipped for playback. Each selected group identifies the declaring OBU
  and the source boundary needed for replay. A cold seek processes intervening
  parameter updates even if an entire temporal unit supplied no selected frame.
  MP4 binds separate histories for each track and sample description. External
  parameter sets retain their physical configuration offsets. Every sample
  advances the original history before filtering, including samples that supply
  no pictures to the operating point. A change of entry hands off pending
  displays at the first retained instruction without carrying parameters or
  reference pictures into the new entry.
  The presentation graph and decoder consume the same selected instructions.
  The [planner](inputs/src/export/plan.rs) requires all records for source
  export and copies every layer. [Explicit Annex B export](inputs/src/export/av2.rs)
  accepts a complete OBU or AV02 IVF source or one clear MP4 video track.
  With an explicit operating point, both cuts must follow physical temporal
  unit boundaries, including the OBUs of discarded layers. Replay starts
  from empty reference and display state. Only the real end of the source
  or selected video track can release pending pictures. The planner never
  moves the start back to a keyframe. Restore MP4 declarations from the active
  physical sample entry and check embedded opacity against the original
  display links. Compare each retained picture's metadata with the original
  since another layer can cancel a declaration. Reassemble the selected
  OBUs independently and check references and every display release,
  including releases triggered at the cut and at end of stream,
  before writing.
  For a paired MP4 the source writer
  streams the initialization and media sources in that order, including
  original boxes and samples omitted from playback.
- **Complete AV2 recordings.** For AV2 Annex B, AV02 IVF or AV2 MP4,
  `--av2-complete-stream` selects [explicit finalization](inputs/src/ingest/elementary.rs).
  Validate the last temporal unit, reference history and pending timecodes
  before draining all logical streams in output order. Mark each appended
  display with [`DisplayRelease::EndOfBitstream`](core/src/presentation.rs).
  [MP4 indexing](inputs/src/ingest/mp4/av2.rs) accounts for all declared
  samples on every AV2 track. [Pairing](inputs/src/indexing.rs) an initialization
  file with a media segment uses the same reader and options as a single
  file. Each byte keeps its offset in its original file. An excluded sample
  has no reference uses. Replay checks continuity and consumes its syntax
  on the way to the next selected picture. A continuous description change carries
  pending outputs across parameter banks. Finalization happens only once
  per track, after the last media extent, including for fragmented files.
  Navigation uses each track's last coded instruction as an anchor. Playback selects
  the display even when the anchor also produced that picture. This preserves
  the original clock association without inventing a record or a timestamp.
  A successful index still requires a separate pixel decode for verification.
- **AV2 metadata.** The [frame index](inputs/src/ingest/elementary/av2_metadata.rs)
  links active metadata, updates and cancellations to the actual OBU and
  group index. A partially specified timecode can inherit hours, minutes
  and seconds from three different declarations. The original payload ranges
  stay in the source file. The index retains those origins and resolved
  timecode without copying the payloads into each frame.
- **AV2 record boundaries.** IVF with FourCC `AV02` may carry several temporal
  units per record. Its clock belongs to the record. `IVF_AV2_TEMPORAL_POINT`
  identifies conflicting presentation times by their original byte offsets.
  Compare intervals in IVF ticks only when both records identify a single
  temporal unit and the display clock and reference access point are known.
  Missing timing evidence leaves the interval unknown. [MP4 input](inputs/src/ingest/mp4/av2.rs)
  follows the [experimental AV2-ISOBMFF binding](../docs/reference.md#av2-isobmff)
  at draft `5e2d7a3`. Each sample supplies one temporal unit. Operating point
  selection limits the temporal point check to selected pictures. Composition
  offsets still describe the physical samples. Each sample's active
  description supplies either external sequence headers (`av02` / `av2C`) or
  capability limits for in-band headers (`au02` / `au2C`). Keep configuration
  offsets separate from sample offsets. An implicit display uses the producing
  sample's composition time. Keep each sample's [SAP mapping](../adapters/mp4/src/inventory/visual/sap.rs)
  in its original table or fragment order even when trafs are reordered by
  decode time. The assembled TU determines the active layer and operating
  point identifiers. Missing media still permits structural diagnostics.
  SAP membership alone never establishes a closed random access point.
  [MP4 clip export](inputs/src/export/mp4.rs)
  preserves each validated description and reuses the original sample bytes.
  The first video sample and a transition to a different declaration must
  both be closed random access points. An in-band update within a declaration
  is checked against the same entry's limits.
  When a sample requires file-only layer semantics, the [file validator](../adapters/mp4/src/mux/av2/remux/file.rs)
  replays the entire selection from its key. This preserves earlier typed
  configurations and references for later deltas under the same entry.
  It validates each stream's references, the physical sample description and
  source and target clocks before any file is created. In-band opacity stays
  in the original sample. Out-of-band embedded opacity cannot be written
  with the current ISOBMFF edition. Linked tracks use the pair validator.
  A continuous description change transfers only the pending producer IDs.
  A new coded multistream video sequence releases all pending pictures.
  Otherwise each stream with an unchanged allocation releases its own
  pending pictures at its next closed-loop key, even in a later sample.
  Neither references nor parameters cross entries. A gap cancels the transfer.
  Oversized samples retain their inspected syntax with a diagnostic.
  For flat MP4, export planning checks positive decode steps and the final
  composition offset range using the [writer's clock](../adapters/mp4/src/mux/timing.rs).
  Rounding uses the actual clip origin after any rewind. An edit can exclude
  a sample from presentation while its bytes still supply a required reference
  or release an earlier picture. The CLI's `extract --av2-annex-b` target and
  the desktop export dialog use the [adapter extractor](../adapters/mp4/src/demux/annex_b.rs)
  for a consecutive range from one clear sample entry. That stream carries
  neither MP4 timestamps nor an associated alpha track. Planning checks the
  entire range before creating a destination and rejects any required visual
  association that the output would lose.
- **Per-sample geometry.** The [visual group index](../adapters/mp4/src/inventory/visual.rs)
  resolves track and fragment descriptions before clipping. A delayed display
  carries its producer's sample mapping. An explicit redisplay carries the
  mapping of its instruction. Default preview, thumbnails and scans check the
  final display selected for that record. Explicit picture requests check the
  coded sample. Keep the physical alpha link available even if the pair cannot
  be composited. [Flat MP4 export](../adapters/mp4/src/mux/visual.rs) rebuilds
  the runs and description indices for the selected range.
- **AV2 component inspection.** The [direct-layer lookup](inputs/src/ingest/mod.rs)
  binds the sample entry's colour and channel declarations to the physical X
  and M layers of the output instruction. The [binding](../adapters/mp4/src/demux/annex_b/layers.rs)
  follows the first MSDO even when a property cannot be used on that sample.
  If the table omits the old X, its numeric label cannot select another
  stream in the same description. Preserve unrelated layers, coded
  colour tags and raw sample values. Unused, auxiliary or fourth-colour
  components in a colour image disallow RGB conversion even when a matrix
  coefficient is available. [Pixel probes](playback/src/frame.rs) expose an
  optional RGB value. Interactive views fall back to plane P0 and identify
  channels by plane index. RGB exports and thumbnails require a mapping.
  A verified
  monochrome alpha or depth image can be selected separately. An invalid
  track association still blocks decoding.
- **Embedded AV2 opacity.** The [layer resolver](../adapters/mp4/src/av2/embedded.rs)
  follows the direct colour layer and matching auxiliary layers through stream
  renumbering. Each sample binds its output instructions to physical OBU IDs.
  The presentation index keeps auxiliary occurrences available for inspection
  and excludes them from default playback. Resolve each occurrence through
  its own clock instruction. An explicit redisplay can release an earlier
  picture whose opacity belongs to another sample. A missing or ambiguous
  match prevents compositing. Raw picture selection remains independent.
- **AV2 alpha tracks.** The [association resolver](inputs/src/ingest/mp4/alpha.rs)
  retains the physical auxiliary track and checks its `auxv` handler, `cdsc`
  link and single alpha channel in `pixi`. A valid pair has one selectable
  colour presentation. The [pair timeline](../adapters/mp4/src/av2/pair.rs)
  checks the two decode clocks, then matches releases in presentation order.
  Their producer and release records can differ on each track. A time selection
  includes both release instructions. Preview replays the two histories
  independently and attaches the matching opacity plane. MP4 export keeps both
  sample sequences, their separate composition offsets and the shared edit.
  A broken link or a missing match cannot silently turn the picture opaque.
- **VVC auxiliary displays and depth.** The [metadata history](inputs/src/ingest/elementary/vvc_metadata.rs)
  binds scalability and depth declarations to the original NAL unit and
  RBSP payload offset. An OLS projection captures this history before
  extraction can promote a nested message or discard its carrier. A depth
  update replaces the entire declaration for its layer. Other layers keep
  their own values across sparse access units until a new sequence starts.
  Picture and display queries follow the producer. An SDI auxiliary role
  keeps the picture individually addressable and out of default playback.
  A role alone provides no compositing instructions.
- **VVC object metadata.** Freeze the original SEI locations when parsing
  the access unit. Apply annotated region and object mask changes when the
  DPB releases the picture, in output order. Attach the result to its producer
  even if a later unit or end-of-stream triggered output. The paginated
  `query annotations` view follows separate origins for a label definition,
  an object's label assignment and its bounding box.
- **VVC hash and parameter set declarations.** `query picture-hashes` pages
  the complete H.274 §8.8 declarations attached to each producer. Physical
  and selected AUs use their own NAL indices and retain the original source.
  The check uses the target SPS, even for a carrier in a different layer.
  Only reconstruction can compare the digest with the sample planes.
  For §8.7, index each layer’s running CLVS assertion separately from the
  current picture’s update. A scoped message may supply a source without
  making a whole-picture assertion. A zero does not cancel a previous one.
- **VVC signed content.** `query signed-content` exposes the SEI 220–222
  declarations and the original NAL and RBSP locations in both views. The
  assembler tracks each system in decoding order. A declared association
  gives the AU distance to its initialization. Missing context and a changed
  verification scope after extraction leave the association unknown. No
  credential lookup or signature verification runs during analysis.
- **VVC face video.** `query face-video` reports GFV and GEFV instances
  (H.274 §8.36) in physical and selected pictures. SEI inspection reuses the
  predictor layout bound at the original NAL in decoding order. At release
  the DPB supplies the base, fusion and translator references in output order.
  Each emitted instance resolves to original NAL and RBSP coordinates. The
  history budget admits all instances for one picture together or retains
  only their count. No network is fetched and no picture is synthesized.
- **VVC neural post-filters.** `query neural-filters` links physical and
  selected 210 and 211 messages to each picture's effective declarations.
  Decoding order selects the first base and the most recent pre-VCL update.
  Output order determines when an activation takes effect or expires. Each
  target keeps the earliest partial and whole-picture boundaries, including
  those from hidden pictures. A DPB bump reports a proven conflict at the
  original activation. Discarding a picture emits no activation. The analyzer
  never fetches a model or runs inference.
- **VVC processing orders.** `query processing-orders` compares physical
  and extracted SPO and PON declarations at each producer. Both views
  share the same index until C.6 changes a declaration or its coordinates.
  The original unit and RBSP offset remain available after promotion.
  The codec counts ignored and partial records against the AU target
  budget. It bounds expanded comparisons and retained history separately
  so one container can address all 256 orders with 256 nested messages
  and up to 128 entries per order. The analyzer does
  not select a processing chain or apply a nested effect to the picture.
- **VVC text and image metadata.** `query text-descriptions` lists local
  updates and effective (purpose, ID) pairs by producer. The selected
  declaration resolves back to its original NAL and RBSP offset, including
  nested messages promoted by C.6. Release snapshots share unchanged pages
  per layer. Text and neural filters share a 64 MiB budget for distinct
  snapshot pages. The index emits
  an omission marker with the count when a new view does not fit. Text and
  translations remain in the original syntax. The same output order governs
  image format metadata and AI usage restriction requests. The analyzer
  neither opens external URIs nor infers permission from a request.
- **AV2 auxiliary displays.** For raw OBU, IVF and MP4 input, the graph
  indexes the role selected by each frame instruction at its first unit.
  Picture queries follow the producer. Display queries follow the explicit
  show instruction or the producer of an implicitly released picture.
  Auxiliary pictures, including unknown or conflicting roles, stay
  addressable by ID without adding playback steps. A pending texture in
  the same record keeps its own clock. Only an independently validated
  MP4 alpha association can supply opacity.
- **OBU stream recovery.**
  For length-prefixed OBUs, advance past a terminated zero length by its exact
  encoded width. On an incomplete length or payload keep the remaining bytes
  in that record. Beyond `Av2ObuStream::MAX_OBUS`, inspection and indexing
  share one `UninspectedTail`. The `IVF_UNIT_LIMIT` warning is independent of
  syntax errors in the inspected prefix.
- **Clocks.** `FrameTime` retains the source ticks, `ClockDomain` and rational time base.
  `checked_micros()` converts elapsed presentation ticks and reports overflow. Choose presentation time for display
  alignment, DTS for decode order and packet `arrival_us` for transport timing.
  [Elementary audio](inputs/src/ingest/audio.rs) uses its native sample clock until
  a rate change requires another time base. Ingest then converts the entire track,
  including earlier frames, to 28,224,000 ticks per second.
  When a secondary tab is linked, the engine can align it by any of these clocks
  or by frame index.

### HTTP and nested inspection

[Transport indexing](core/src/index/wire.rs) keeps independent received and sent byte
streams. A chunk is one transport record including its size line, extensions,
delimiters and data. The [live accumulator](live/src/accumulator.rs) numbers
chunks in transmission order, separately from request and response record IDs.
Only the payload can intersect a media packet. A [transport event](core/src/model.rs)
reports its wire length from the captured HTTP record, including framing, or
from a source range for other protocols. Both the list and inspector use the
[same timestamp rule](app/src/projection/timing.rs). With a capture clock,
zero is a valid first instant. A recording with no arrival clock leaves that
instant unknown. Signaling holds protocol control messages. The shared [byte projection](app/src/projection/bytes.rs)
maps a local syntax offset to display coordinates and back. A four-byte length
split across chunks highlights two disjoint wire spans, leaving the framing intact.
For a complete packet mounted in a chunk, the inspector follows the field's
verified packet ancestor back to the selected record and maps its local span
to media bytes. A split packet already opens in media coordinates. Both paths
use the same field bindings. Decoded attachments keep their own byte domains.

[PacketBranch](app/src/session_state/inspection.rs) keeps the enclosing tree
while opening the complete packet under its payload fragment. The child has
its own syntax node IDs and local offsets. Use `inspected_frame()` and
`inspected_packet()` when an action concerns this child. A switch to media
bytes hides transport framing without deleting captured records. Unmapped bytes
remain selectable via `SourceBytes`. The [FLV file grammar](../formats/flv/src/file.rs)
supplies the header extent, tag boundaries and back-pointer checks for both
offline indexing and HTTP-FLV. The default streaming reader commits a tag
only after validating its pointer. The file index retains a complete tag
even if the pointer is wrong or missing. It follows the declared tag length
and never uses the pointer to resynchronize.

Container findings carry a source range and inspection target without a
frame or packet ID. The [lineage resolver](inputs/src/lineage.rs) can reopen
even an empty range at EOF. A partial tag header stops indexing at the last
known boundary. An unreadable audio or video body remains a damaged
`Unit` on its identified track. It supplies no picture dependency to the
doctor. File indexing publishes these findings once across progressive snapshots.

[Selection](app/src/session_state/selection.rs) keeps the transport row distinct
from its expanded tag. Going back to the row selects the row itself. Going
back to a descendant remounts the tag, resolves the field by path and checks
the byte against its span. Hiding HTTP rebases that path and byte to the tag
root so adjacent bit fields in the same byte keep their identity.

### Opening recordings

The [window](gpui/src/layout/opening.rs) owns the shared services and live input.
With no paths it offers files, a stream or the built-in example. It mounts the
workbench as soon as a source exists. Closing the last source releases its views
and returns to the source picker. Background callbacks use `try_active_tab()`
while no source is selected.
[FileRequest](runtime/src/files.rs) runs detection, parsing, indexing and projection
off the UI thread. [IndexObserver](core/src/indexing.rs) supplies cancellation,
progress and immutable prefixes. A single FLV of at least 4 MiB can publish its
first prefix after 512 records or 2 MiB if still in the first half of the file.
Subsequent partial snapshots are demand-driven by a requested track and time.
Multi-file batches and other formats publish completed recordings.

[MP4 ingest](inputs/src/ingest/mp4/inventory.rs) lists tracks before interpreting samples.
When a sample description is unsupported, the track retains its container metadata
and accessible byte ranges. Browsing the recording does not require a decoder.
The [fragment duration index](inputs/src/ingest/mp4/duration.rs) captures the
adapter's selected declaration before sorting or discarding layout rows.
It links a frame only when the sample is published. Defaults are scoped by
initialization or fragment packet and syntax ordinal. Missing media, a layout
error and an absent duration remain distinguishable. A capture-wide limit
reports omitted rows even when an individual reverse lookup returns no rows.

The [file adapter](gpui/src/stores/engine_store/files.rs) delivers progress and
results by task ID. A partial tab retains its identity and selection when the
full index arrives. Cancelling leaves a published prefix inspectable. A pending
time request becomes available for explicit navigation when its track catches up.
A late result cannot steal focus from another tab or revive a cancelled job.
The [file reducer](app/src/engine/files.rs) pairs each error with its own retry
paths. A new prefix on either side of a locked comparison re-evaluates the
secondary position without moving the primary selection or appending history.

[Clock indexes](core/src/index/clocks.rs) keep the increasing timestamps in
shared snapshot vectors. A separate ordered map retains earlier arrivals and
timestamp rollbacks. Queries search both, breaking ties by capture order. The
builder indexes packet arrivals only when the input supplies a receiver clock.

## Workspace and control flow

The [command interface](app/src/command.rs) separates an intent (`AppCommand`), a request
for outside work (`AppEffect`) and a result (`AppEvent`). Both `WorkspaceEngine::reduce`
and `WorkspaceEngine::apply_event` return `Vec<AppEffect>`. A headless test can drive both
methods with in-memory data. GPUI's [`EngineStore`](gpui/src/stores/engine_store.rs) executes
the effects and feeds results back. Some effects end in the adapter, such as a scroll request.

| Owner | State and lifetime |
| --- | --- |
| [`WorkspaceEngine`](app/src/engine.rs) | Open tabs, active and optional secondary `SessionId`, `SyncLink`, pending tasks and scroll sequence. |
| [`SessionState`](app/src/session_state.rs) | One source, its `AnalysisView`, audio and video focus, byte domain, timeline, filters, selected range, watches and decode generation. |
| [`SelectionState`](app/src/session_state/selection.rs) | One anchor and its resolved entity IDs, lineage, preferred layer and selected syntax node. |
| [`NavigationState` and `FilterState`](app/src/session_state/navigation.rs) | Back and forward history, saved positions, query and track visibility, ordered visible IDs, matches and cursor. |
| [`LiveState`](app/src/session_state/live.rs) | Capture status, follow, frozen publication and pending final snapshot. |
| [`EngineStore`](gpui/src/stores/engine_store.rs) | The engine, capture handles, job queues, per-tab pictures, histograms and GPUI image handles. |
| [`ViewportStore`](gpui/src/stores/viewport.rs) | Canvas zoom, probe, hover, drag, scroll and overlay state. Semantic choices such as graph scope and the comparison target belong to the tab. |

### Navigation and comparison

Each tab owns one selection across five views. Changing views can project the
same presentation instant onto another track. A missing interval has a
`TrackTime` anchor with neighbors and no decoded picture or PCM of its own.
[Locate](app/src/session_state/locate.rs) resolves record, picture, display, time, byte and field
destinations. The [command palette and full location form](gpui/src/layout/locate.rs)
share that resolver. Both accept a record (`#7`), a coded picture (`picture:1`)
or a display occurrence (`display:2`). The palette also accepts a presentation
time (`54ms`), byte address (`0x10`) or field in the current tree (`nalu_length`).
A display anchor identifies the triggering action. Pixel requests follow it
to the producer. Several displays can share the same record and action.
Typing only previews results. Confirmation rechecks the session and destination,
including the anchor for local byte and field addresses. History restores the
view, syntax path, selected byte and media focus. A position mark captures the same [navigation entry](app/src/session_state/navigation.rs),
including the selected reference and probe. The marks menu rechecks
the entry against the active session before restoring it. A watched field stores
a path for comparison. A timeline selection stores inclusive source record IDs
for export. Clearing one of these leaves the other two intact.

[Compare tabs](app/src/engine/comparison.rs) checks clock availability before
aligning two sources. An explicit swap keeps both measured endpoints and reverses
the delta even if a new nearest-neighbor search would choose a different frame.
In a single video track, **Pin frame** fixes one side of a same-coordinate
comparison. **Swap pictures** interchanges the two frames. A reference-slot
comparison instead projects the locked position through its motion vector.

### Selecting a video frame

1. A component calls [`AppServices::dispatch`](gpui/src/stores/mod.rs) with
   `AppCommand::SelectAnchor(EntityAnchor::Frame(id))`. The engine routes it to the active
   tab. `select_anchor` updates history, resolves lineage, moves the filter cursor and
   refreshes inspection. Explicit navigation also turns off live following.
2. [`project_stage_data`](app/src/projection/stage.rs) maps the anchor to a `StageDataKind`.
   When a video stage needs a new picture, the tab emits `DecodeFrame` with the tab ID,
   frame ID, `VideoSelection` and `DecodeGen`. Inspection can proceed while the picture is pending.
3. `EngineStore` includes the selection and channel in the [`DecodeKey`](runtime/src/decode.rs).
   The main `DecodeQueue` coalesces requests per tab and allows two concurrent jobs.
   [Paired references](#paired-references) use a separate serial queue on demand.
   The worker can cancel a superseded seek during GOP replay.
   A [worker cursor](playback/src/providers.rs) selects the registered decoder by codec ID.
   The [desktop build](decode/src/lib.rs) installs the available providers.
   Each returns `Ready`, `CorruptedBestEffort` or `Undecodable`.
4. The provider resolves the requested display event to the coded picture.
   [Replay](decode/src/replay.rs) starts at a verified restart within the track
   and continuity interval. A provider can resolve changing parameter sets at each
   coded unit. A partial or cancelled replay cannot establish a checkpoint.
   A decoder restart alone does not imply an independently exportable keyframe.
5. The provider reports the visible crop, source bit depth and
   [plane layout](playback/src/frame.rs). Probes use the native component grid.
   Preview conversion preserves monochrome and identity-matrix color semantics.
6. The adapter checks the tab, target frame, selection, generation and channel before installing
   a picture. Reusing decoded planes requires the same source and either the
   same revision or a chain of verified appends. `extends_revision` checks the entire chain, including revisions skipped between requests. A late repair breaks that chain. The adapter keeps
   the pixels and sends `FrameDecoded(DecodeSummary)` to the engine for the pending
   request. A slow decode cannot replace a newer selection.
7. The selected picture can carry a [block map](decode/src/blocks.rs). Its backing
   storage belongs to the decoder. Replay intermediates and thumbnails skip map
   allocation. A probe locates a region in visible luma coordinates and can expose
   [partition, reference and sample evidence](playback/src/regions.rs) or a
   [motion grid](playback/src/lib.rs).

### Inspecting a coding block

The [canvas overlay](gpui/src/views/video/blocks.rs) draws boundaries and
luma QP separately from the image. Pixel probes and histograms sample the
visible planes at their native precision. The reference graph shows candidate lists and [measured coverage](#reference-coverage).
The [block projection](app/src/projection/stage.rs)
resolves motion vectors under the pointer through the active slice lists to frame IDs.
Lock a pixel to follow a reference or hover over the block readout for details. The
slice link opens the original syntax and bytes. Derived values such as motion vectors
have no individual byte ranges.

In Picture, **Refs** colors cells by L0, L1, both, no reference or unknown.
A zero motion vector still selects a reference. **Pred** shows the decoder's
prediction mode, including skip and direct. Dense QP, Refs and Pred views use
sampled textures cached with the displayed frame. Detailed views batch interior
CU edges into one path. Probes always use the original block map.
Motion providers [clip the coded grid](decode/src/blocks.rs) to the visible picture.
When zoomed in, a dashed box marks the queried 4×4 luma cell. Prediction and transform
blocks can span several cells.

For AVC frame and field pairs, the decoder owns the mapping from a physical
sample to its macroblock. A field cell spans alternate lines inside its visible
bounds. The prediction and transform matrices retain contiguous rows in that
field. Source reads, dependency addresses and displayed coordinates use the
interleaved picture. Chroma subsampling happens on the coding grid before
interleaving. The display keeps this mapping even when no analysis is captured.
Motion evidence retains each coded field index and vector alongside the picture
slot and field parity needed for projection and reference counts.

The [motion grid](playback/src/lib.rs) exposes slice ownership, prediction
and filter evidence when available. Other [region probes](playback/src/regions.rs)
can describe partitions, segment updates, prediction inputs or post-processing.
The same picture may provide both. A missing sample history leaves the block
map usable. A block with a verified physical span opens its unit at that bit.
For arithmetic coding the span can belong to several decisions. A derived
value without a recorded span links to its owning unit.

File opens, capture starts and exports use a workspace `TaskId` to match completions.
For an export, the adapter pins the snapshot before opening the save dialog, so switching
tabs or receiving a live update cannot change the output. Ongoing capture updates have
their own validation rules below.

## Deep decode inspection

Select a frame, lock a pixel, then follow its prediction to another picture or its
coding decisions to the slice. The goal is to explain how the decoder produced the
sample while keeping the ordinary preview and syntax tree usable independently.

### Reference coverage

Three queries answer different questions about the same picture.

| Question | Evidence | Scope |
| --- | --- | --- |
| Which pictures can a slice select? | [`PictureReferences`](core/src/index/references.rs) from the codec tracker | Ordered L0/L1 slots with duplicates and missing entries. The reverse query `reference_dependents` finds later pictures listing this one. DPB retention alone creates no edge. |
| Which references did a block select? | [`VideoBlockMap::prediction_at`](decode/src/blocks.rs) | A visible portion of a coded 4×4 luma cell. Resolve each vector's `ref_idx` in that cell's own slice and list, including zero vectors. Intra and PCM contribute no inter-picture samples. |
| How much of the picture uses a reference? | [`ReferenceUsage`](app/src/projection/reference_usage.rs) | Measure the visible area of predicting cells. A slot uses the selected slice as denominator. A target frame uses the entire predicting picture, with the union taken across slices and lists. |

The [decode worker](runtime/src/decode.rs) joins the index and prediction probe once
per fresh, ready picture with a block map and resolved candidates. It walks by
clipped cell extents, checks cancellation between rows and retains counts by slot
and target. A missing cell, unresolved selected slot or inconsistent prediction
invalidates the measurement. The [display cache](gpui/src/stores/engine_store.rs)
shares it with the picture across channel changes and verified live appends.
Thumbnails, intermediate replay pictures and repaints do no coverage scans.

In the [reference strip and graph](gpui/src/views/video/references.rs),
arrows run from the reference picture to the picture using it. A solid line marks verified use. A dashed line
indicates a candidate without confirmed use in that slot. Hover a slot for exact
counts and the target's whole-picture percentage. Zero means
no visible sample selected that slot. Unknown means no verified coverage for this
slice. Missing and skipped entries keep their original positions. Before a scan,
**Listed by** links open the first slice that lists the current picture.

In [translation.h265](decode/tests/translation.h265), picture #5 lists #4 and #3
but uses only #3 via L0[1]. That slot covers all 256 cells and 4,096 visible
luma samples. In [avc_cabac.h264](decode/tests/avc_cabac.h264), both lists cover
192 cells and 2,852 visible samples of the B picture. The grid includes partial
cells at cropped edges. The worker counts each cell once and measures its visible
area separately. Percentages use sample counts. Each list can reach 100% because
coverage measures selection. Prediction weights are separate.

### Paired references

Lock a pixel and choose **Compare ref** to keep the selected frame on the left.
The [paired viewer](gpui/src/views/video/paired.rs) starts with the
cell's resolved L0 selection, then tries L1. Without a usable vector it can still
show a resolved candidate. Choosing a slice, list and index changes the right
pane. Moving within that slice keeps the slot. **Close ref** dismisses the pair.
Choosing a slot leaves the main selection in place. **Follow sample** navigates
to a verified projected sample and records a way back. **Open picture** can
open the target when sample correspondence is unavailable.

The amber outline marks the visible part of the source 4×4 luma cell. The cyan
ring marks the projected sample center in the reference. The
[projection](app/src/projection/reference_usage.rs) adds the source crop origin
and signed quarter-sample motion, then subtracts the reference crop origin.
Both origins and coded dimensions come from the
[reconstructed pictures](decode/src/blocks.rs). A point outside the visible window
keeps its signed coordinates with a crop or boundary-extension label. No ring is
drawn there, for an unused slot, or when motion or geometry is unavailable.
Two slots resolving to the same frame can have different vectors. The ring
describes a position. Identifying all interpolation inputs requires a decoder trace.

The [comparison store](gpui/src/stores/engine_store/comparison.rs) holds one foreground pair. Its
auxiliary [decode queue](runtime/src/decode.rs) owns a separate replay cursor,
keeps one target preview and skips histogram and coverage scans. Switching
slots for the same target reuses that preview. A channel switch re-renders both
panes. Fit uses each pane's bounds. Explicit zoom uses the same device scale
on both sides and follows the projected point. Changing the main frame or tab,
entering two-tab comparison, closing the pair or invalidating the source
revision cancels auxiliary work and releases the paired preview.
Late results must still match the main request, source history, target and channel.
They never complete a pending main-frame decode.

### GOP scans and reverse queries

Choose **Scan GOPs** to measure the current GOP on the selected track. The
scan can include the next GOP when references can cross its boundary.
An independent DPB reset ends the window. The [runtime scan](runtime/src/reference_scan.rs) visits
up to 128 pictures in decode order, prioritizing the anchor and later pictures.
It bounds track searches and cold replay to 512 records. An independent decoder
reuses its cursor and releases each preview and block map after aggregation.
If a cold seek confirms a failed prerequisite, subsequent seeks from the
same start skip that failure for the rest of this scan. A new random access
point remains eligible. A failed target preview alone does not block later
pictures. A ready picture with a complete, empty reference list needs no
block map to establish that it has no references.
Only per-picture status, sparse candidate edges, counts and direct users survive.

The [reverse links](gpui/src/views/video/references/reverse.rs) show
**Direct** users with positive measured coverage in the scan. Select **Listed**
to include every indexed candidate, including those outside the scan. A solid
link opens the first slice that used the target. The percentage on the right
covers the entire predicting picture. A measured 0% stays distinct from missing,
damaged, unavailable and unscanned pictures.

Lock a pixel in Picture before scanning to estimate overlap with its cell.
The ≈ count includes each predicting luma sample once if either list projects
its center into that cell. It excludes interpolation taps. The scan retains
the original cell and anchor while following links. **Rescan here** captures
the current selection.

The [order lanes inside the reference graph](gpui/src/views/video/scan_lane.rs) lets either
row select a picture. [Display order](app/src/projection/stage.rs) uses a
common media or RTP clock, or an explicitly marked POC estimate for raw video.
The input must be in strictly increasing decode order. POC epochs follow
codec resets, so a non-resetting CRA shares its epoch with leading pictures.
Ambiguous ordering leaves only the decode row. In
[open_gop.h265](decode/tests/open_gop.h265), six pictures list #4. Only #5,
#7, #12 and #13 use it, with the last two across the GOP boundary.

**Stop scan** keeps completed measurements and labels the untouched suffix
unscanned. **Clear** removes the scan from the graph. The shared timeline stays in place. The
[store](gpui/src/stores/engine_store/scan.rs) discards obsolete work on a seek,
tab switch or source invalidation. Verified live appends preserve the measured
range. Scan again to include new pictures.

### Prediction decisions

**Reference DPB** in the reference graph and `yams-probe inspect` describes
the reference pictures retained before and after the selected picture. The
[AVC](../codec/h264/src/picture.rs) and [HEVC](../codec/hevc/src/picture.rs)
trackers apply reference marking once per picture, after building all slice
lists. The [session index](core/src/index/references/dpb.rs) shares adjacent
snapshots and matches changes by frame ID. A plus indicates an addition, a
minus a release and an arrow a change of slot. **ST** and **LT** mean short
and long term. AVC shows FrameNum or LongTermFrameIdx and the marking
operations. HEVC reports RPS retention or random-access reset. Skipped RASLs
can advance list resolution while the decoded reference buffer stays unchanged.
This history covers reference marking only. Display reordering and pixel
storage remain separate.

In **Picture**, click to lock a visible pixel and choose **Trace pixel**.
The replay opens on **Prediction**.
The [detail view](gpui/src/views/video/prediction.rs) marks the
visible coding unit, prediction partition and sample. Partition coordinates
use the coded luma grid. Motion vectors and differences use quarter-luma
units and the final displacement is also shown in pixels. **Slice** opens
the owning bitstream unit in **Bitstream**.
**Pair** uses a final L0 or L1 slot to compare the locked point. **Open**
in the collocated inputs shows the picture supplying a motion predictor.
An unselected candidate can still have a collocated input.
The [projection](app/src/projection/prediction.rs) preserves candidate order,
duplicate values and the actual selected index.

The [runtime](runtime/src/decode.rs) requests a bounded replay from the
indexed random access point. The worker can reuse a verified checkpoint
when it still precedes the selected picture. The
[store](gpui/src/stores/engine_store/prediction.rs) accepts one request at a
time and discards results after a seek, tab change, close or source repair.
Only the selected slice or segment takes the instrumented path. The
[decoder](decode/src/prediction.rs) checks the replayed preview planes and
block map against the displayed picture, then checks the selected reference
slots, candidate arithmetic and every visible 4×4 cell in the reported
partition, including partially cropped cells. A missing map, unsupported slice,
damaged picture or disagreement leaves the ordinary preview intact. A
[trace](playback/src/prediction.rs) retains one decision, the selected reconstruction
blocks, three small filter windows and native input groups at the locked point.
Frames, decoder scratch and reference handles stay with the decoder.

The [prediction evidence](playback/src/prediction.rs) describes the selected
partition and its actual inputs. Examples include median and Direct predictions,
merge and motion-vector candidates, temporal scaling and weighting. Each
provider retains the decisions its algorithm made, including inferred values.

### Residual and reconstruction

Open **Trace pixel → Reconstruction** to inspect **Y**, **Cb** or **Cr**.
The [inspector](gpui/src/views/video/reconstruction.rs) and
[projection](app/src/projection/reconstruction.rs) use the same completed
replay as **Prediction**. Switching pages, components or matrices takes no
further decoding. The locked pixel uses visible luma coordinates. The block
origin and sample coordinates use the selected component's coded plane.
Add the crop offset first, then apply the plane's horizontal and vertical
sampling factors. Monochrome pictures have no chroma samples.
The decoder visits each component independently. In HEVC, four 4×4 luma
transforms can share one 4×4 chroma transform per chroma plane.

* **Samples** shows the predictor, signed residual and pre-filter result.
  The arrows follow raster order. Click or drag over the grid to inspect
  another cell. **Locked sample** returns to the original point. Grayscale
  spans the native sample range. Blue and orange show negative and positive
  values with magnitude scaled within each signed matrix. **4×4** magnifies
  the selected tile of a larger matrix. The readout retains exact integers.
* **Coefficients** has a separate cursor. A transform mixes the whole block.
  The grid uses raster layout and the arrows follow the decoder's logical
  scan, including AVC CAVLC's four interleaved lists for 8×8. **Levels**
  shows signed decoded levels. **Dequant** shows the actual inverse input
  after scaling. QP′ is the effective component quantizer, including any
  bit-depth offset. For AVC Intra16×16 luma and chroma, **DC**, **Hadamard**
  and **DC out** show the separately coded group. Each Hadamard output
  combines all DC inputs. The inputs and outputs keep independent cursors.
  Outputs step in block raster order. The marked output feeds coefficient
  zero of the selected 4×4 block.

The [capture](decode/src/reconstruction.rs) retains one
[owned block](playback/src/reconstruction.rs) per component. It copies the
predictor and inverse output before addition, then reads the reconstructed
plane immediately before [AVC deblocking](../codec/h264/src/decode/deblock.rs)
or [HEVC in-loop filters](decode/src/hevc/reconstruct.rs). Each sample must
equal the sum clipped to the source bit depth. The readout includes the
unclipped sum when clipping changes it. The final preview may differ after
filtering and conversion to eight bits.

HEVC transform skip retains inverse scaling. Transquant bypass has no
inverse quantization. If rotation or residual DPCM intervenes, **Inverse**
also exposes the values before those operations. Explicitly uncoded blocks
and skipped units use prediction directly. A zero root coded block flag
leaves the whole HEVC coding unit without a transform tree. PCM has raw
samples only. Missing, overlapping or inconsistent observations report a
component error while the original presence flags remain available in
**Picture**. Capability and resource limits apply independently to each probe.

### In-loop filters

Open **Trace pixel → Filters** to compare **Y**, **Cb** or **Cr** at native
precision. **Deblock** compares the reconstructed samples with the deblocked
samples. [HEVC](../codec/hevc/src/decode/filter.rs) also offers **SAO** (sample adaptive offset) and **Total**
(final output minus pre-filter). The [projection](app/src/projection/filters.rs)
computes signed differences and counts changed samples for the active comparison.
The readout always shows the entire path, including changes that cancel out.

Click or drag in any of the [three matrices](gpui/src/views/video/filters.rs)
to move their shared cursor. **Next change** wraps through nonzero differences
in raster order. **Locked sample** returns to the gold marker. The slice or
CTU settings refer to that lock, even when inspecting a neighbor. The
[canvas](gpui/src/views/video/matrix.rs) is shared with Reconstruction.
Changing pages, stages or components uses the same replay. Each page keeps its
own sample selection because a filter window can span several transforms.

The [capture](decode/src/filters.rs) adds the crop origin before chroma
subsampling. Each [window](playback/src/reconstruction.rs) covers up to 8×8
visible samples in coded component coordinates. At the picture edges the
window shifts inward. The decoder copies just those samples at each boundary.

The provider reports applicable stages in processing order, including
deblocking strengths and sample adaptive offset parameters where available.
Filter settings describe inputs. Comparing native samples across a boundary
establishes which pixels changed.

The capture checks sample ranges and agreement with overlapping reconstructed
blocks, verifies disabled stages and per-sample bypass, then compares the
output with the displayed YUV planes after bit-depth conversion. A failed
check leaves the other trace pages available. Ordinary replay, thumbnail
generation and the primary decoder cursor do not collect these windows.

### Sample dependencies

Lock a pixel in **Picture** and open **Trace pixel → Dependencies**.
**Direct** shows the inputs observed during that replay. The toolbar keeps
the visible luma lock while the [detail panel](gpui/src/views/video/dependencies.rs)
uses coded **Y**, **Cb** or **Cr** coordinates. **Area** requests 1×1,
2×2 or 4×4 samples on that component's grid. The square shifts inward at
the crop boundary. Changing component returns to one direct sample.

Choose **1 hop** to reconstruct the sources of the direct inputs. **2 hops**
and **3 hops** continue from those sources. Click **Sample** in a row to
inspect its upstream operations. The left list keeps the lock and all
expanded samples available. **Slice** opens the selected sample's own slice.
For example, at Y (32, 32) in [translation.h265](decode/tests/translation.h265),
#4 reads #3 at (28, 30). At the same lock #5 selects L0[1] and reads #3
at (32, 32). Its other candidate #4 contributes no samples.

**Trace input** replays one chosen row, including a tap beyond the scan
budget. It keeps the lock and the verified chain to that row. Continue up
to three hops or choose a different branch from an earlier sample.
**Back to results** restores the original graph and selection immediately.
Only one previous result is retained. The JSON for a single path marks
`focused` as true and labels unselected branches `deferred`. A focused path
reserves one additional probe beyond the retained nodes. A read that cannot
fit in the export stays at `byte_limit`, or `deferred` if even that label
would exceed the byte budget.

The [capture](decode/src/dependencies.rs) records logical inputs at native
precision. The [graph](playback/src/dependencies.rs) distinguishes four boundaries.

| Operation | Input boundary | Meaning of one row |
| --- | --- | --- |
| Inter prediction | Reference picture output | One interpolation input on the selected list and slot. An arrow between coordinates shows the requested position and the clamped read. Coded padding outside the crop has a value but no visible probe. |
| Intra prediction | Same picture before filtering | A neighbor gathered for the block before substitution or smoothing. A default for a block with no neighbors has no source edge. |
| Deblocking | Immediately before that ordered edge | One sample in the lane or segment consulted by the kernel. Earlier edges can already have changed its value. |
| HEVC SAO | After deblocking | The center and, for edge classification, the available neighbor pair. Band classification uses the center alone. |

[AVC](decode/src/avc/observe.rs) reads the same decoded reference planes as the
block kernel and verifies each list's result after half-pel rounding, clipping
and quarter-pel averaging. [HEVC](decode/src/hevc/inputs.rs) captures the
kernel's reference or padded input, checks it against the decoded picture and
verifies the signed intermediate before weighting. Repeated taps on one
clamped position keep their own coefficients. Discarded inputs and local
filter centers have no upstream replay. A gathered neighbor or filter input
shows a potential dependency. A measured change comes from comparing the
sample before and after an operation.

The [runtime](runtime/src/dependencies.rs) starts with the lock and visits
the rest of the region in raster order before expanding inputs breadth first.
Each depth groups reads by target frame in first-use order. One verified
preview and one replay cursor serve all samples in that group.
Within a component it shares probes by frame, coded position and boundary,
including the deblocking edge order. An upstream value must agree with the
observed input before the graph links it. A mismatched value or crop affects
only the requesting edge. The workbench allows 24 probes
including the lock, 128 KiB of compact JSON and 512 track records per cold
seek. Depth, probe and byte limits leave explicit stops. Missing references,
damaged pictures, unavailable decode stages and mismatched values have
distinct outcomes. **Stop replay** preserves the last completed graph.

**Export JSON** saves the current graph as `yams.pixel-dependencies.v1`.
It includes the source name, byte count, session-local source ID and revision,
track, component, crop, lock, region, limits and root outcomes. Each node
identifies the frame, POC, slice and its half-open byte range in the analyzed
source. Operations retain inputs and weights alongside reconstruction and
filter values. Links index the `nodes` array from zero. The
[workbench](app/src/projection/dependencies.rs) numbers samples from one.
The export retains neither the source buffer nor any decoder surfaces.

### Data ownership and acquisition

| Lifetime | Producer and contract | Consumer |
| --- | --- | --- |
| Immutable snapshot | Codec crates parse syntax and track picture state. Core indexes frame IDs, slice IDs, reference slots and source spans. | Timeline, syntax tree, hex view, candidate graph and CLI. |
| Selected picture and optional reference | Decode owns packed visible planes at the coded bit depth and compact backend maps. Runtime runs work off the UI thread. App projects shared values and summaries without importing decoder libraries. | Picture, Blocks, QP, probe, reference coverage and paired viewer. |
| Requested GOPs | Runtime aggregates a bounded replay into per-picture status, sparse reference measurements and a reverse index. | Decode and display timeline, direct users, listed candidates and overlap estimates. |
| Locked prediction unit | Decode replays the picture, copying the decision and inputs for one selected luma position. App resolves the owning slice and final references. | Prediction trace and paired viewer. |
| Locked reconstruction | Decode copies the selected component blocks, scan positions, inverse stages and native samples during the prediction replay. App projects independent sample and coefficient cursors. | Reconstruction inspector. |
| Locked filter region | Decode retains bounded native windows at each filter boundary. App compares stages, computes signed deltas and locates changed samples. | Filters inspector. |
| Sample dependencies | Decode captures native inputs. Core models stage-specific edges. Runtime verifies upstream samples under replay and size limits. App projects navigation and stop reasons. | Dependencies inspector and JSON export. |

**Request identity.** Bind a detail request to source, revision, track, frame,
decode generation and requested data. A pixel replay includes all available planes
and stages for the locked point. Match the tab and request generation on delivery. Reuse results
only across verified appends. Growing a reverse query requires examining new
pictures even when its original picture is unchanged. Cancel obsolete work on seek,
close or source change. Bound replay, cached bytes and displayed edges independently.
A partial range must report its examined extent and gaps.

**Coordinates and precision.** Preserve coded size, visible crop, chroma subsampling
and source bit depth alongside traces. Convert a displayed luma point to
coded coordinates, add the signed motion vector in quarter-sample units, then
subtract the reference crop origin for display. Preserve fractional and out-of-view
positions. Distinguish coded padding from boundary extension. Show interpolation
support only when the decoder exposes it. Keep native-depth samples and signed
residuals separate from 8-bit previews and overlay textures.

[ProRes](decode/src/prores.rs) pictures carry their own headers. MOV stores
a complete frame while Matroska stores the body following the size and
signature. Resolve slice offsets against the stored representation. For a
field picture, map each source row to its display parity before matching a
pixel or checking a reconstructed block. Keep the alpha plane at its own
depth. Only the display conversion scales it to eight bits.

The decoder preserves the active coded colour description. The input reader
exposes the colour declaration for the exact sample description. Playback
resolves missing fields and owns range expansion, gamut conversion and HDR
mapping for the SDR preview. Probes and thumbnails use the same conversion.
Studio-range sRGB with identity coefficients requires three full-resolution
planes and an unambiguous range. Expand G, B and R at native precision
before converting to the display depth.
Keep conflicting declarations visible and flag unsupported transforms as
approximate. Never feed display-mapped RGB into sample or filter analysis.

**Native VVC and AV2 reconstruction.** The [software providers](decode/src/elementary.rs)
replay the selected producer in coding order. The desktop build and the CLI's
`deep-analysis` feature install both providers. Both expose frames, native
samples and histograms. VVC candidate lists come from the index and remain
available without a pixel decoder. For `video refs --mode used`, VVC unites
the visible luma regions that select each verified reference picture. AV2
resolves pre-refresh slots to producer pictures, including separate pictures
in one record, without inferring a sample count. Incomplete evidence leaves
usage unverified.

For `video trace`, the [native providers](decode/src/elementary/native.rs)
verify each reconstructed component against its inputs. VVC can trace
unscaled translational Skip and residual-free AMVP samples where loop
filters cannot affect the result. A single list can have explicit weights.
A default bidirectional average combines both interpolations before rounding.
Refined motion and other unverified blends stop the trace. AV2 verifies
co-located copies from a wholly inactive BRU picture without display grain.
The [runtime](runtime/src/dependencies/native.rs) tracks each input separately
and preserves a missing or unverifiable dependency at the requested depth.

- [VVC](../codec/vvc/src/decode.rs) replays from a verified IDR, CRA or GDR.
  Before layer selection, the assembler checks SEI composition under H.266
  D.2.2. Filler and direct timing each require their own NAL units.
  When picture timing is common to all output layer sets, PT messages
  must be direct and can share a NAL only with other PT messages.
  The active buffering period determines the syntax of picture timing and
  decoding unit information for matching output layer sets and subpictures.
  Suffix types 0, 1, 130 and 203 remain opaque. Their type codes affect NAL
  composition and extraction but leave the active timing context intact.
  Nested selections share a subpicture ID width across the CVS and agree
  on the number of subpictures in targeted multi-subpicture layers.
  Before extraction, the source CVS binds scalability dimensions, camera
  parameters and view positions under H.274 §§8.19–8.21. It checks ordering,
  view counts and repeated declarations even when inspection detail is capped.
  A projected subset may lack the original declaration. Inspection keeps the
  coded exponent and mantissa fields at their physical bit positions, including
  shared camera parameters and emulation prevention bytes.
  [Display properties](../codec/vvc/src/output/display.rs) advance per layer
  when a picture leaves the DPB for output. Keep the local SEI position
  with the producing access unit and the selected carrier with its active
  state. A partial subpicture update leaves whole-picture results unknown.
  On SARI cancellation use the producer's active VUI. The query preserves
  the coded sample grid even when the bitstream declares a rotation.
  Track preferred transfer and shutter interval in decoding order. Keep
  the physical carrier separate from the selected copy, including nested
  messages promoted during OLS extraction. Resolve the shutter interval
  for the producer's temporal sublayer. Mastering display and ambient
  viewing metadata persist from their carriers. Content light levels
  describe the whole CLVS, so a later retained declaration also annotates
  earlier producers on the same track and layer. Keep the update on its
  original carrier. Content colour volume and source picture timing follow
  the order of pictures released for output.
  Source reference direction and temporal reversal are independent. Neither
  changes the presentation clock.
  Preserve the physical colour transform IDs and their carriers separately
  from the selected group. Share the persistent subset across outputs.
  Resolve phase by cropped grid and compute encoder optimization PicQuant
  on each released picture. A persistent declaration cannot carry a source
  picture flag to another picture. Apply the modality before deciding
  colour volume eligibility. For infrared and ultraviolet output, omit the
  VUI colour description from replay but keep the original SPS evidence.
  Bind frame packing to the producer when it leaves the DPB. For temporal
  interleaving, keep the signalled phase and the effective constituent
  separate. Pair the second constituent with the previous output unit in
  that layer, even when both pictures are released by a later EOB.
  Resolve H.274 §8.15 projection, rotation, region packing and viewport
  changes against that same layer's released packing and cropped grid.
  Keep the physical update separate from the effective message after OLS
  extraction. The picture query reports source coordinates and fixed-point
  angles. Preview leaves the coded projection intact.
  A constrained RASL encoding indication (H.266 §D.10.2) must cover the
  first picture of the CVSS AU and persists through the CVS. Picture
  assembly checks DMVR and reference wraparound. Reference binding checks
  the selected collocated picture against the associated CRA in decoding
  order. Reconstruction checks actual CCLM use in P and B slices, including
  local chroma trees, independently of block-map collection.
  The assembler counts restricted repetitions across direct and nested SEI
  in the same picture unit. A fifth copy
  of the same payload type and RBSP bytes fails even in a discarded layer.
  Within an access unit, layer messages subject to the general equality
  rule must agree on intersecting targets, including whole-layer and
  subpicture selections. The comparison expands up to 65,536 associations.
  Suffix APS dependencies can move the replay point into an earlier access
  unit. A cold CRA skips associated RASL pictures. GDR recovery may require
  suppressed reconstructions. During this interval, missing short-term
  and long-term references in the same layer can use neutral sample planes
  under H.266 §8.3.4. Generated inter-layer or resampled references, mixed
  NAL types and unavailable active references prevent reconstruction. The decoder also
  checks reference geometry. The [resampling path](../codec/vvc/src/decode/rpr.rs)
  uses the post-merge motion field and the two scaling windows. For supported
  blocks it combines scaled prediction, explicit weights and residuals
  before in-loop filtering and insertion into the DPB. Match the decoded POC, crop
  and plane layout to the indexed producer. Decoded picture hash SEI checks
  use the uncropped component planes and belong to that producer.
  [Wavefront decoding](../codec/vvc/src/decode/recovery/rows.rs) transfers
  entropy contexts at row boundaries. A picture-local view applies signalled
  partition overrides to the row reader and reconstruction walker together.
  Row decoding preserves luma and chroma quantization group boundaries.
  With a 32-sample transform limit, supported single-tree and dual-tree intra
  pictures use transform order within each tile. Capture preserves the coded
  partition. Dual-tree intra coding keeps separate
  split neighbours for luma and chroma. The decoder reads each CTU's ALF
  controls once before either tree. For multi-tile pictures, tile-local CTU
  flags populate a picture-wide ALF grid. Filtering observes the signalled
  tile boundaries after reconstruction. [Multi-tile inter pictures](../codec/vvc/tests/decode/blocks/native_tiles.rs)
  keep references in picture coordinates. Disabling filtering across tiles
  still allows prediction across the corresponding reference boundaries.
  [Long-term references](../codec/vvc/tests/decode/long_term.rs) retain
  the signalled marking at each slice's list position. The DPB uses the
  full POC after resolving the optional MSB cycle. Native tile decoding
  reports coding units during reconstruction, including when filters
  operate across tiles. Running out of capture space only stops recording.
  The same decoder owns the reference pictures when capture is disabled,
  enabled or out of budget, including across a PPS change. For
  [subpictures](../codec/vvc/tests/decode/subpictures.rs), the slice's ID
  selects the region. When that region is treated as a picture, sample
  tracing clips each interpolation tap to its component bounds before
  reading the reference. The trace retains the requested coordinate as
  `extended_from`. Filtering obeys separate boundary flags. For independent layers, the full-picture walker
  uses the owning slice's deblocking offsets, SAO settings, ALF and
  cross-component ALF flags. With ALF enabled in the SPS, ordinary
  [multi-slice pictures](../codec/vvc/tests/decode/slices.rs) can use
  different APS orders and component flags per slice. CABAC and filtering
  resolve each CTB against the same slice, including at WPP row starts.
  Multiple subpictures still require one rectangular slice per region.
  Projected and independently filtered passes require shared ALF bindings.
  [Subblock motion](../codec/vvc/src/decode/rpr/subblock.rs)
  checks the reconstructed motion field against the selected collocated
  picture and inter-layer slots before a picture can become a reference.
  For two direct inter-layer references at the same POC, each active
  list slot retains its own layer, prediction weights and scaling window.
  Temporal prediction requires a compatible unscaled collocated picture.
  The other reference can still be resampled during prediction.
  The deblocking pass uses the original coding and transform boundaries
  and the reconstructed subblock motion field.
  [Coding unit capture](decode/src/elementary/vvc_blocks.rs) maps luma leaves
  to the visible crop, with a 32 MiB budget per retained picture. Translational
  units expose each selected reference slot and the spatial vector before
  DMVR in sixteenths of a luma sample. Affine and SbTMVP units keep their
  coded boundaries and resolve each visible 4×4 cell against its own slice.
  The measured area describes reference selection before resampling and
  refinement. Geometric partitions remain unmeasured. An unavailable block
  map leaves decoded pixels accessible.
- [AV2](../codec/av2/src/decode.rs) tracks continuity separately for each
  logical stream. Embedded layers share a reference map within
  that stream. The workspace pins a [rav2d revision](../Cargo.toml) for
  8- and 10-bit monochrome, 4:2:0, 4:2:2 and 4:4:4 reconstruction. For
  4:2:2, 4:4:4 and scaled embedded pictures the decoder checks any active
  raw MD5 declaration against all components before applying film grain.
  An explicit redisplay can supply the first declaration for a producer.
  Reserved hash types remain unverified even alongside a valid MD5.
  A known mismatch takes precedence over an unknown algorithm.
  A grain slot belongs to its logical stream. On an MSDO permutation the
  [decoder input](../codec/av2/src/decode/projection.rs) carries the new X ID
  and the original temporal and embedded layer IDs. The indexed OBU keeps
  its original bytes. The backend checks the selected slot against the
  consuming header and commits slot updates after the complete frame.
  The backend decodes Switch and RAS headers with their own refresh and
  reference-distance rules. Open-loop keys retain leading references for
  tile groups, TIP and explicit redisplays across temporal and embedded
  layers. The first regular unit retires references not refreshed or
  imported by the open key. A fresh stream can start reconstruction at
  an open key or a [random access switch](../codec/av2/tests/decode/switch.rs)
  with all required headers and an empty long-term reference list (§§7.4.4–5).
  A declared key must be available even if only a later picture uses it.
  A RAS may follow ordinary pictures in its temporal unit, including
  inter predictions, Bridge, regular TIP and lower-layer redisplays
  (§§7.3.3–6 and 7.4.1).
  Replay starts with empty reference slots. All inputs to size derivation,
  reference ordering and prediction must resolve within that unit.
  Hidden pictures contribute references without becoming preview outputs.
  Only the open key starts leading-picture suppression. Neither entry
  promotes the sample to a closed key.
  The assembler tracks entry per logical stream across X identifier changes.
  Independent streams can replay local operating point updates and parentless
  layer configurations on their own branch. Shared declarations and explicit
  selection still require the physical assembly order.
  A new stream can skip its leading pictures while an existing stream uses
  its references. A shared restart requires every active stream to restart
  in the same temporal unit (§7.4.6). Discarded leading instructions still
  advance the physical cursor and retain available syntax and sources, but
  produce no pictures, prediction edges or display events. A cold start
  does not certify a closed entry for remuxing or complete input.
  Complete bitstream consumers can call
  `Av2OutputOrder::finish` to release the last pending pictures once per
  logical stream. A segment or a recording cut alone leaves their display
  status unresolved. The decoder joins complete tile groups without
  changing the source index.
  [Block inspection](decode/src/elementary/av2_blocks.rs) binds each luma
  leaf to its coded tile group, including continuations, and resolves ranked
  references through the pre-refresh map to the originating unit. Translations
  use eighths of a luma sample before scaling. A model without a uniform
  translation retains its known references. Redisplays inspect the producer.
  [Reference scans](decode/src/elementary/av2_references.rs) for
  `video refs --mode used` include both sources of a synthesized TIP
  picture and the copied source of an inactive update even without a block
  map. When TIP is a reference, a leaf must select it for the pair to count.
  Map capture has a separate byte budget and can fail without losing pixels.
  Multi-frame
  headers can change the coded dimensions, segmentation table or tile grid.
  The backend copy must preserve each effective boundary. [Bridge pictures](../codec/av2/src/decode/bridge.rs)
  use ungrained references, including coded edges, and can feed ordinary inter
  prediction or another bridge. Backwards reference updates (BRU) preserve inactive
  tiles and reconstruct the active regions before the reference is committed. Picture
  selection returns the reconstruction before film grain synthesis. Display
  selection applies the model and seed of the actual display instruction
  after cropping. SEF can add, replace or remove grain on a fresh display
  copy. Reference planes stay unchanged. Whole-frame and per-plane MD5
  declarations are checked at the requested reconstruction or display step.
  A redisplay has its own verdict. A passing whole-frame declaration cannot
  mask a failing plane or establish a separate result for each component.
  [Custom quantization](../codec/av2/src/decode/quantization.rs) follows the
  selected level and plane, including segment-specific choices. Both modes
  expand coded order hints against eligible pictures and clip relative
  distances to ±127 only where required by the prediction process. They
  reject grid changes that cannot preserve tile boundaries.
  The [selection tests](cli/tests/probe/video.rs) cover delayed and repeated
  presentations, including two displays triggered by one IVF record.

**Display backends.** The [desktop host](gpui/src/main.rs) installs a
[`DisplayBackend`](playback/src/display.rs) factory for playback and thumbnails.
Each consumer owns its cursor. The [shared planner](display-source/src/lib.rs)
checks the source revision, track, active description and replay limits before
submission. A backend returns a bounded BGRA image for the requested record
or declines. The runtime can then use native reconstruction. Only native
reconstruction supplies planes, sample probes and block evidence.

Charge each coded sample against the 16 MiB sample limit and the 64 MiB
replay budget before gathering fragments. Prefetch spends the remaining
budget. Share a contiguous source range directly. Never materialize an
entire capture to read one sample. A device failure delays retries for that
configuration for five seconds. Cancellation leaves other attempts eligible.

For thumbnails, both paths sample at up to twice the final width and
height, within the display budget. The runtime applies the same triangle
filter to both images. A change from a single keyframe to a batch must
keep the sampling grid and filtering consistent.

For MP4 and Matroska display, resolve the signal at the indexed picture
even when the platform reports different colour tags. Use the active ISO
sample entry or Matroska codec record. A VP9 keyframe can initialize
its own WebM replay without turning a derived vpcC into a source record.
Matroska uses the signed presentation timestamp and has no implied DTS.

On macOS, `hardware-video` enables VideoToolbox by default.
The backend accepts 8- or 10-bit bi-planar images for AVC, HEVC,
AV1 and VP9. For ProRes, match the FourCC and picture header. Request
10-bit 4:2:2 or 16-bit 4:4:4 surfaces and require a separate full-range
alpha plane when signalled. Complete body-only records in CoreMedia's
buffer. Hold all Core Video texture views until Metal completes the
conversion. Only a copy of the resulting image crosses the worker boundary.
Discard the resume point on failure.

On Linux and Windows, `gstreamer-video` selects an explicit VA or D3D11
[decoder](gstreamer/src/pipeline.rs) for AVC or HEVC. Associate each NV12 or
P010 output with the original timestamp in its [reference metadata](gstreamer/src/output.rs).
The decoder can rewrite presentation timestamps during reordering. Drain and
verify the entire batch before publishing any image. A missing, duplicate or
unknown timestamp invalidates the batch. Wait for both an empty, ended
AppSink and bus EOS. A bus error takes precedence over missing output.
Report the requested record and, when known, the sample that actually
failed. Plugin messages and source paths stay out of diagnostics.

**Provenance.** Distinguish parsed fields with byte or bit spans, codec-derived
state, decoder observations and computed measurements. A derived value can link
to its owning slice and inputs. Only a recorded span can highlight exact bits.
Keep temporal motion predictor dependencies separate from sample references.
Report unavailable, unsupported, cancelled and damaged data explicitly. Avoid
inferring transform boundaries from identical cells or pixel changes from filter flags.

### Verifying an integration

Exercise a [binding across two readers](inputs/src/video/tests.rs), an
[empty host](core/tests/host.rs) and the installed desktop providers.
Keep [dependency checks](../.github/workflows/ci.yml) for the CLI and minimal
builds. Verify picture order, source ranges, unsupported profiles and damaged
records independently of pixel reconstruction.

For each new observation, compare trace-on and trace-off output, random seeks
and sequential replay. Exercise stale completions, large frames and cancellation
before enabling a default scan. When a library hides a decision, add a narrow
opt-in capture hook there before exposing it in the workbench. Keep audio on its
existing [sample-span and PCM path](runtime/src/context.rs). Its packet boundaries,
gaps and channel measurements have different semantics from video prediction.

## Live snapshots and incremental updates

[`LiveSource`](core/src/capture.rs) records the protocol, transport, delivery
policy and optional container at capture admission. Each snapshot carries that identity
in `summary.live_source`, including when no file format applies or capture
stops early. The CLI, TUI and desktop workbench use the same source label.
For example, a MoQ capture distinguishes native QUIC and WebTransport even
when `summary.format` is unknown. The transport field describes the selected
capture path. The negotiated ICE pair is a separate session observation.

The [protocol registry](inputs/src/protocols.rs) declares `live_delivery`
and `request_keyframe` independently. `yams-probe capabilities --format json`
exposes both under `data.protocols`. The [capture service](live/src/capture.rs)
validates `CaptureOptions.delivery` before dialing and supplies the selected
policy to the client through `SessionOptions`. Ordered delivery preserves the
complete prefix by default. The CLI and TUI accept `--delivery live` for
RTSP and WHEP to allow recovery at decodable boundaries. A successful recovery
can leave gaps in parameter evidence. Queries report the selected policy in
`source.live_source.delivery` and parameter coverage separately. Both policies
stop at the same capture limits.

[`LiveCaptureHandle`](live/src/capture.rs) receives transport taps and media frames in one
bounded inbox. `snapshot_if_changed` drains pending inputs into the
[`LiveSessionAccumulator`](live/src/accumulator.rs) on the caller's thread. GPUI schedules
[`poll_capture`](runtime/src/lib.rs) on a worker. Freezing the snapshot suspends publication while collection
continues. Stopping drains the tail even if the snapshot was frozen. Follow selects the last visible video frame, falling back to the last visible
frame. Turning it off pins the selection while the timeline keeps growing. The default
capture budget is 64 MiB of input or 200,000 records as counted by the inbox. At either
limit, capture stops and retains the prefix so existing IDs remain valid. The
[live bar](gpui/src/layout/live_bar.rs) shows incoming counts separately from
the indexed size of the current snapshot. Capture budget includes queued inputs,
protocol records and reassembly. An HTTP chunk and its reconstructed FLV tags
can therefore both contribute to the budget. Freezing holds the indexed size
steady while received counts and budget use continue to advance.

The [CLI capture monitor](cli/src/capture.rs) flushes NDJSON summaries as revisions
change. A snapshot can extend the last emitted revision only for the same
`SourceId` and a certified stable prefix. A duration limit, interrupt or broken
output pipe still goes through `stop_and_wait`. After the worker stops, the
monitor drains the final snapshot and evaluates the plan once. Capture budget
exhaustion and interruption mark the result partial. A pull error retains its
own failure status even when some records were indexed successfully.

- HTTP-FLV shares [`FlvTagIndexer`](inputs/src/ingest/flv.rs) with file ingest. It reconstructs
  the FLV header and `PreviousTagSize` around accepted tags. RTMP, RTSP and MoQ join
  transport units to media by `TapUnitId` and frame sequence, in either arrival order.
  The opt-in MOQT-23 tap records control and request stream IDs with the original
  encoded bytes, including non-minimal vi64 values. The analyzer masks sensitive
  fields in place and withholds frames it cannot safely classify. Object records
  carry the request ID, optional track alias, group, optional subgroup, object ID,
  status and encoded properties. The tap distinguishes live subgroups, datagrams,
  standalone FETCH and Fill. Fill identifies both its owning subscription and the
  request that opened the stream, including a later update. Catalog objects omit
  the payload. A separate allowlisted snapshot
  describes the committed MSF catalog without carrying tokens or keys.
  [`ExportCapability`](core/src/export.rs) distinguishes supported recordings,
  reconstructed FLV and inputs without a playable sample export, including raw live transport.
- The [parameter timeline](inputs/src/index/parameters.rs) starts each RTSP track
  with its SDP configuration. Later RTP updates replace only the IDs they carry.
  FLV sequence headers replace the full configuration. The picture tracker checks
  the active SPS on the next slice, preserving references across repeated headers.
  A successful installation owns a version identified by its record, physical
  unit or original ordinal, kind and ID. Repetitions leave the owner intact.
  Invalidations clear only the affected slots.
- For live AVC and HEVC, [RTP parameter records](inputs/src/index/parameters/rtp.rs)
  follow the receiver's table and continuity interval. `rtp_parameter_record`
  separates the ordered decisions in `commits`, the selected installation
  version in `binding` and the decoder publication count in `revision`.
  The candidate table receives every committed effect. At `selected_after`
  the index freezes its owners for the picture, even when identical decoder
  bytes suppressed a new publication. Later decisions remain pending. A zero
  cut selects the previous tail and an absent cut keeps the earlier owners.
  A new table clears the previous track's presentation configuration.
  `rtp_parameter_source` follows a specific installation back to SDP or
  packets and the NAL position in an aggregate. A superseded installation
  can have a source without contributing bytes to the delivered picture.
  A copied decoder prefix can restore lost configuration bytes without
  claiming a packet origin. A successful repair can leave the packet list
  incomplete while the media remains intact. Gaps, clipped evidence and
  missing capture events stay explicit. Late links affect only new snapshots.
  [Record and configuration queries](cli/src/query.rs) expose
  `rtp_parameter_record.delivery.state` as `awaiting`, `observed` or `replay`.
  An observed record reports its own `delivery.incomplete`, with `null`
  when no parameter timeline can assess it. A replay points back to
  `delivery.original` and contributes no new decisions.
  For `query parameter-changes`, `change.rtp_commit` indexes the producer's
  decision list within that record. Several decisions can share a physical
  NAL position. When a decision has no surviving unit, its `ordinal` uses
  the decision index. A missing expected unit also marks coverage incomplete.
  The producer's `sample_ordinal` and `config_ordinal` remain available in
  `rtp_commit`. Both changes and declarations expose `rtp_parameter_source`,
  distinguishing negotiation, packet contributors, cached values from before
  a gap, repairs with no unique packet and missing observations.
- The [MP4 index](inputs/src/index/parameters/mp4.rs) consumes the interpreter's
  committed AVC3 and HEV1 batches during ingest. It binds persistent tables to
  the installed video provider before linking records. The prefix snapshot is
  visible to the current picture. A tail starts at the end of this sample and
  can supply a configuration in the next one. A description switch resets the
  chain. When the switch and update produce one configuration, its direct spans
  include the selected decoder record and the contributing NALs. AVC1 and HVC1
  sample bytes remain inspectable without replacing the description's slots.
- [Slice selections](inputs/src/index/references/selections.rs) intern the
  version chain and store a compact key in a sparse copy-on-write page.
  `DecoderParameters::parameter_selection` survives a failed picture or an
  unpaired field. Only a complete picture promotes a selection to
  `parameter_activation` and adds reverse links. A missing VPS remains absent.
  The interpreter retains up to 4,096 decisions per sample. A parameter timeline
  retains up to 65,536 decisions. Each codec index admits up to 1,048,576
  selections, 8,192 pages of 256 slots and 16,384 distinct chains.
  `parameter_coverage` reports the first omitted IDs and the counts for the
  entire snapshot. Losing origins never changes decoding state or field pairing.
- [`ByteSourceBuilder`](core/src/source.rs) shares immutable chunks across revisions.
  Prefer `slice_bytes` for inspection. It shares a single chunk or copies only the requested
  range across chunks. A borrowed cross-chunk `slice` can materialize the entire capture.
  [`SnapshotVec`](core/src/snapshot.rs) shares record storage and supports `range(start..)`
  to visit only the new tail.

### When is it safe to append?

Suppose a tab displays revision 12 and revision 13 arrives. A late packet might now
link to an existing frame. That can change the result of `packet.count > 1` for a row
already on screen. Each layer checks what it can reuse.

| Layer | Reuse condition and fallback |
| --- | --- |
| [Core publication](inputs/src/builder.rs) | The producer calls `mark_prefix_changed()` for late links and `reset_diagnostics()` to replay rules after late loss. A new issue linked to an old row also invalidates the projection prefix. Replacing or evicting history requires a new builder. |
| [Tab preparation](app/src/session_state/live.rs) | `LiveSnapshotBase` uses the last **applied** snapshot and current query. An inline append requires the same source, `append_base_revision() == Some(12)` and at most 1,024 new records across frames, packets, sub-units, signaling and issues. Otherwise the worker prepares a full projection for the new revision. |
| [Tab application](app/src/session_state/live.rs) | The adapter checks the capture handle. The tab rejects foreign sources, stale revisions and mismatched append bases. On append, [`TimelineModel`](app/src/projection/timeline.rs) finalizes provisional durations and `FilterState` evaluates the new frames. If the query changed during a full rebuild, the current query wins. `LiveEnded` can finalize the tab even with no new bytes. |
| [Pinned inspection](core/src/inspect.rs) | A tree can read field context from a later revision of the same source when the producer certifies the intervening prefix as stable. A replay rebuilds the tree and restores the selected field by position. Background results and evidence exports still require an exact snapshot match. |
| [View caches](gpui/src/stores/mod.rs) | `PanelCache<T>` retains entries by tab and prunes closed tabs. `ViewRevision` checks source, snapshot and filter history. A panel can reuse rows across several updates if the prefix stayed stable. Timeline reuse also requires the same dimension and categories. |

## GPUI composition

### Native design inventory

The workbench follows the final design review of 2026-12-15. The development
[gallery](gpui/examples/gallery.rs) and the product render the same primitives.
A host supplies data and actions. Each composed surface has a selection owner,
a keyboard path and a fallback when evidence is unavailable. The review tabs,
scripted answers and sample offsets belong to the prototype only.

| Surface | Composition and initial state | Interaction contract |
| --- | --- | --- |
| Sources and tasks | Source picker, command search, marks, export and five horizontal views | Switching sources restores the session. Switching views keeps the selected entity or time. |
| Overview | Poster with source facts, issue evidence, track rows, key pictures | A poster identifies the picture it shows. A damaged record can link to the last clean picture without replacing the selection. |
| Timing | Layer controls, decode and presentation lanes, interleaving, timing inspector | The same record is highlighted on both lanes. An unavailable clock has no invented value. |
| Records | Optional virtual list, category selector, size and clock columns | Reveal children independently of selecting the row. Keep separate scroll positions per source and category. |
| Bitstream | Layer controls, proportional map, tree and continuous Hex, bit readout | Scrolling browses. Activating a byte selects the enclosing field. A split field keeps its disjoint spans in receive space. |
| Reference graph | Picture nodes, directional edges, reference slots and paired pictures | Comparing keeps the current frame. Following a verified sample navigates and can be undone. |
| Decode inspector | Frame facts, probe, source coverage and detailed measurements | Unknown coverage, measured zero and a used slot with zero displacement are distinct. Lock the sample before requesting details. |
| Audio | Time window, waveform, spectrogram, channel levels and playback | The plots share a time cursor. Only a user gesture starts playback. A missing interval has no sample value. |
| Timeline | Track ruler, video bytes, audio peaks, cursor and range | Hover previews. A drag commits once on release. The record axis handles inputs without clocks. |
| Layout and focus | Optional panes, separators, drawers, shortcut help | F6 traverses visible regions. Escape dismisses the top overlay first. Narrowing a window preserves explicit layout choices. |
| Live | Capture status, receive head, follow and freeze controls | Pausing follow fixes the selection. Freezing holds publication. Only stopping ends reception and publishes the tail. |
| Export | Inclusive endpoints, alignment, configuration list and byte estimate | Preview and retry refer to the same immutable recording. Cancel leaves the source and selection intact. |
| Appearance | Semantic palette, density, text, focus and motion | Frame type retains text and color across accents. Hit targets grow with text. |

**Interaction boundaries.** The primitive owns pointer, keyboard and accessibility
activation. One control emits one intent. A group owns the active option or minimum
number of choices. A panel owns focus, scrolling and pointer capture. The window
owns layout preferences. Only the session changes inspected data and navigation
history. Expanding a row, hovering a graph, changing a split or opening a tool
does not add a history entry.

**Visual checks.** Compare the same source, selected record, density and viewport.
Check normal, focused, selected, disabled and missing states at desktop width,
then narrow the window and enlarge text. Exercise the ten review paths with real
evidence before accepting a page.

| Review path | Observable outcome |
| --- | --- |
| Follow a sample and return | The original frame, coordinates and slot return together. |
| Inspect HEVC candidates | In the translation fixture, #5 uses #3 at zero displacement and leaves #4 unused. |
| Inspect a split field | In the HTTP example, #9 has two pairs of length bytes in receive space and one four-byte media field. |
| Recover from damage | The declared 64 bytes, four available bytes, DTS rollback and next clean keyframe can be inspected independently. |
| Inspect an audio gap | Adjacent records are available without claiming silence. |
| Measure a frequency | The context and single-frame readout agree on time and channel. |
| Recall a mark | Visiting a field does not overwrite a saved probe or an export range. |
| Wait for indexing | Completion enables navigation without moving the cursor. |
| Stop following live media | Reception continues while the chosen record remains fixed. |
| Export a range | Readback agrees with the confirmed endpoints and inserted configuration. |

### Building a native view

[main](gpui/src/main.rs) installs the theme, key bindings and presenter registry.
[AnalyzerWindow](gpui/src/layout/opening.rs) owns the source picker, services
and layout preferences. It mounts one [workbench](gpui/src/layout/workbench.rs)
for all open sources. The [top bar](gpui/src/layout/top_bar.rs) switches sources
through a menu. The five horizontal tabs switch tasks for the **same** source.
The gallery runs as a separate Cargo example for development. From the
workspace root, run `cargo run -p analyzer-gpui --example gallery` to check
controls in isolation or `cargo run -p analyzer-gpui --bin yams-analyzer`
to open the workbench. Pass one or more media paths after `--` to inspect
local recordings.

Start with a projection of the active session. Pass the result and callbacks to
small controls. Compose them into a panel, then place the panel in the
[view shell](gpui/src/layout/workbench/views.rs). A panel that needs focus,
subscriptions or a scroll handle has a GPUI entity. A button, row or legend
usually needs only a render function or a `RenderOnce` value. For example,
the Timing inspector mounts the same syntax tree as Bitstream and the same
media preview used to compare sources. Selecting a field updates the one
session selection, even if the tree is currently in a drawer.

Each view owns its saved panel visibility and split sizes for the lifetime of the
window. Records start closed. Timing, Video and Audio start with an inspector.
[Workspace](gpui/src/design/layout.rs) budgets in logical pixels after applying
the text scale. Below 845 the record list uses a drawer. Below 620 the inspector
also uses a drawer. Bitstream measures its actual panel and stores separate split
positions for its stacked and side-by-side layouts. The window retains those
preferences when the last source closes. Focus and transient drawers leave
with the workbench. F6 skips covered regions. Escape dismisses a drawer before
leaving focus mode or closing the filter.

Guide (F1) displays [contextual explanations](app/src/projection/guide.rs) for
the current selection. The projection reads the same field spans, packet mapping,
diagnostics and timing values as the views. Toggling the note has no navigation
side effects. [Readouts](gpui/src/components/card.rs) expose complete values and
units to accessibility clients independently of visual truncation.

| Layer | Responsibility | Example |
| --- | --- | --- |
| [Design](gpui/src/design/mod.rs) | Appearance, semantic colors, type scale and density metrics shared by the application and [gallery](gpui/examples/gallery.rs). | [Picture categories](gpui/src/design/colors.rs) keep distinct labels across themes and accent changes. |
| [Interactions](gpui/src/interaction.rs) | Apply drawer, focus and region transitions to the saved preferences and available space. | `Transient` and `cycle_region` also run in tests without a window. |
| [Components](gpui/src/components/mod.rs) | Small functions and `RenderOnce` values take data and callbacks. [Slots](gpui/src/components/slots/mod.rs) own recurring geometry. | [MetricCard](gpui/src/components/card.rs), [segmented controls](gpui/src/components/controls.rs), `RowSlot` and `StageShell`. |
| [Widgets](gpui/src/widgets/mod.rs) | Compose components. Stateful `Render` entities own focus, subscriptions, scroll handles and local caches. | [Records](gpui/src/widgets/records/mod.rs) maps visible rows into a virtual list. [MediaInspector](gpui/src/widgets/inspector.rs) renders selected-frame and gap details. |
| [Views](gpui/src/views/mod.rs) | Turn projections into a coherent analysis task. | [Overview](gpui/src/views/overview.rs) and [Timing](gpui/src/views/timing.rs) share [evidence actions](app/src/projection/overview.rs). [Bitstream](gpui/src/views/bitstream/mod.rs) combines the tree, problems and bytes. |
| [Layout](gpui/src/layout/workbench/views.rs) | Compose views, controls and optional regions. Coordinate keyboard focus and responsive placement. | [Go to](gpui/src/layout/locate.rs), [appearance and shortcuts](gpui/src/layout/workbench/preferences.rs) and the shared timeline. |

[AppServices](gpui/src/stores/mod.rs) supplies four GPUI entities.

| Entity | Owns |
| --- | --- |
| [EngineStore](gpui/src/stores/engine_store.rs) | Dispatches semantic commands, runs effects and maintains native results for each source. |
| [ViewportStore](gpui/src/stores/viewport.rs) | Holds local zoom, pointer gestures, overlay choices and canvas measurements. |
| [AudioContextStore](gpui/src/stores/audio_context.rs) | Requests bounded windows of PCM and time-frequency measurements. Controls [playback](gpui/src/stores/playback.rs) and its lifetime. |
| [Previews](gpui/src/stores/previews.rs) | Requests images for the overview poster, key pictures and the visible page of the reference graph. Releases evicted images and rejects cancelled results. |

The timeline owns separate visible batches of images and audio envelopes. It
shares the `Visible` cache implementation with Previews. A source switch or
prefix repair invalidates pending images. A verified append can reuse them.
Panning the timeline cannot cancel requests for reference pictures.

The [record list](gpui/src/widgets/records/rows.rs) caches links to frames,
packets and coding units by ID. The three link types share [one row](gpui/src/widgets/records/frames.rs).
Selection, color and accessibility text are resolved for the visible rows
at render time. Changing the theme does not invalidate the media index or
leave old colors in expanded rows. A large HTTP chunk keeps a range of packet
indices and materializes only the requested children. With focus on Records,
Up and Down traverse the same filtered rows, including linked entities and
skipping read-only transcript lines. Right expands a row or enters its first
linked child. Left returns to the parent or folds it. The list resolves the
cursor after dispatch so a change in row count cannot displace it. One cursor
drives keyboard movement, highlight and accessibility selection. Folding a
child into its parent preserves the inspected entity. When text size or density
changes, [RowScroll](gpui/src/components/slots/row_slot.rs) retains the first
visible row and fractional offset. It reveals the cursor only if it was already
in view, so manual browsing survives a layout change.

The [overview image plan](app/src/projection/overview.rs) keeps the current
selection, the displayed poster and the visible keyframes separate. A damaged
frame can show an earlier clean keyframe on the same track. The caption names
both frames and activating the poster selects the picture it actually shows.
At narrow widths a compact source row keeps the caption above the first issue.
A selected picture reuses its full decode. An issue list replaces the keyframe
strip and removes those thumbnails from the request. [Thumbnail requests](runtime/src/thumbnails.rs)
carry a size for timeline cells, cards or the single enlarged poster. The
cache key includes that size so a small graph image cannot satisfy a poster
request.

Components dispatch semantic commands. The [presenter registry](gpui/src/presenters/registry.rs)
selects [stage](gpui/src/widgets/stage.rs) content and byte renderers. A new
codec parser belongs in the codec crate, independent of these rendering choices.

### Layer controls and byte navigation

[SyntaxScope](app/src/projection/layers.rs) holds the preferred layers and
the path-only setting. The [layer controls](gpui/src/widgets/layers.rs) read
the layers available for the current selection. A single-layer source stays
readable without erasing preferences for other records. Choosing an explicit
field reveals its enclosing path. Back restores the previous scope and clock.

The [interleave projection](app/src/projection/interleave.rs) preserves source
order, including configuration and script records. A timing cell carries a
typed field destination, so selecting a composition offset can resolve the
signed FLV field in the tree. The [byte map](app/src/projection/record_map.rs)
aligns the transport, container and codec lanes on one record's media range.
It uses verified payload intersections for HTTP and parsed spans for headers.
The [widget](gpui/src/widgets/record_map.rs) is shared by Timing and Bitstream.
It draws the full field extent separately from the selected byte. Each lane
keeps up to 64 parts near the cursor, reports omitted parts and preserves the
scale. A click expands a lazy packet before resolving the local byte range.
[RecordPartKind](app/src/projection/record_map.rs) identifies each segment.
The renderer can shorten its label without changing its identity or destination.

A split tag remains under the record where it was opened. Its [byte cursor](app/src/projection/bytes.rs)
can belong to another HTTP record. The footer distinguishes that record from
the tree root. Timing follows the fragment containing the cursor in both
address spaces. Choosing a segment keeps the field selected. Choosing the
gap between segments inspects the intervening framing. The [Hex pane](gpui/src/presenters/inspector/hex_ascii.rs)
keeps row offsets in a short window and shows the column ruler when it fits.

[Field comparison](app/src/session_state/fields.rs) captures the snapshot,
inspection target and complete field path. A worker reads the adjacent records
on that track and distinct candidates from the two reference lists. A field in
a mounted packet uses its media record. A chunk-level field uses the neighboring
chunks. A missing path has no value. A candidate alone cannot establish that
the selected pixel used that reference.

### Video workspace

[Video](gpui/src/views/video/mod.rs) places the reference graph above the
current picture and optional paired reference. A [reference window](gpui/src/stores/engine_store/comparison.rs)
selects the visible page and the thumbnails to request. A [locked probe](gpui/src/views/video/inspector.rs)
leads into prediction, reconstruction, filtering and sample dependencies.
[Matrix fields](app/src/projection/reconstruction.rs) carry their decoding stage,
so a translated label cannot change the highlighted measurement. Numeric grid
text follows the rendered sample luminance under both window themes.

### Audio access units and reconstruction

Each [audio binding](inputs/src/audio.rs) connects codec identity, framing,
configuration syntax, sample syntax, timing and preview constraints. A reader
keeps the envelope and the access units distinct. Several units can share one
FLV tag. A single unit can span several RTP packets. The sample size, bitrate
and evidence links use only its ordered payload fragments. ID3 tags remain
separately inspectable metadata. A dynamic payload type needs a negotiated
mapping before it can select a decoder.

The [sample binding](core/src/session.rs) identifies the declaration, description
and continuity of each record. Keep the bytes originally signalled by a container
even when a validated sample refines the effective configuration. A header in a
sample links to that sample. A [negotiated configuration](inputs/src/audio/demuxed.rs)
can supply a clock and decoder state without creating a byte link. Track discovery,
sample duration and header inspection remain available without a decoder.

Use a sample count and sample rate for each duration. Map presentation edits,
clipped windows and loss intervals back to the original sample indices.
Decode in source order within the same track, source generation, configuration
and continuous run. Reset history on a boundary, cancellation or failure.
Warm-up output is private to the decoder. An unsatisfied dependency is reported
at the affected record. Never insert synthetic samples into measured data.

The [audio request](playback/src/traits.rs) distinguishes listening, verification
and analysis. Verification requires all signalled extensions even when the
decoder can render the core for listening. Only analysis requests keep
AC-3 and E-AC-3 block and spectrum snapshots. Sample-clock continuity uses
the source tick and caps rounding tolerance below half a packet.

[E-AC-3](inputs/src/audio/eac3.rs) keeps an access unit's physical syncframes
together. Count blocks in the primary independent service once. Additional
services and dependent substreams are addressable for inspection but do not
extend the clock or add channels to the primary PCM. The MP4 reader checks
the signalled configuration and flags partial six-block samples. The raw
reader can change block count without resetting decoder overlap.

A field that needs decoder history expands in place. The worker restores
prerequisites on a private cursor and returns a page for the requested unit.
[Mounting a page](core/src/inspect/unit.rs) checks its identity and backing.
Transformed bytes such as Layer III main data open in their own coordinate
space. Physical source links still lead to the contributing records.

The [audio probe](playback/src/audio.rs) associates a half-open sample interval
with named measurements, numeric series and an ordered list of physical bit
ranges. Keep disjoint fragments distinct. Layer III granules can refer to
main data in several earlier frames. AC-3 blocks carry channel and coupling
measurements within a syncframe. Each codec defines its own evidence. A decoded
window and timeline envelopes request PCM only. A selected access unit can also
retain detailed evidence. Native speaker order and full-scale floating-point
samples survive analysis and export. Solo and stereo monitoring affect only
audio output.

### Shared timeline and audio

The [presentation index](app/src/projection/presentation.rs) orders each track by
its real timestamps. The [clock canvas](gpui/src/widgets/timeline/clock.rs)
selects visible intervals and maps drags back to inclusive frame IDs. The
[record canvas](gpui/src/presenters/timeline/mod.rs) preserves source order for
frames and packets. [Visible media](gpui/src/widgets/timeline/media.rs) limits
thumbnail and waveform work to bounded batches.

[VideoHistogram](app/src/projection/timeline.rs) receives the visible records of
one track. At most 768 visible pictures are drawn at their exact presentation
times. Pictures sharing a timestamp contribute to the same column. With more
pictures, the projection chooses a regular interval and sums bytes by picture
type. Missing or mixed slice information stays in a separate group. The
[plot](gpui/src/widgets/timeline/clock/plot.rs) stacks those byte counts and
draws diagnostics separately. The pointer reports the same interval totals
while selection still resolves an individual record at the cursor time.
At wide time scales the audio lane shows coverage until individual PCM
envelopes can be resolved.

[Audio](gpui/src/views/audio/mod.rs) presents a per-channel frame with its
amplitude spectrum or a decoded context with a shared time cursor across the
waveform and spectrogram. [The frame probe](gpui/src/views/audio/frame.rs)
reads the exact signed PCM value at one zero-based sample index across all
channels. A separate bin cursor measures the spectrum. Navigation remembers
both indices. [Context decoding](runtime/src/context.rs) maps window samples
back to the original packet and frame-relative sample, including a frame
clipped at the start of a window. The [context charts](gpui/src/views/audio/context.rs)
share a cursor and time range. The plot and its hit testing use the same
bounds. Waveform height adapts to the number of channels while leaving space
for the frequency and time axes. The [playback controls](gpui/src/views/audio/controls.rs)
adapt to the width left by the docked panels. A frequency probe can open the corresponding
single-frame bin. The two spectra use different windows and can have different
levels at that frequency. [Audio durations](inputs/src/index/audio.rs) come from
sample counts and codec configuration. A loss interval stays distinct from
decoded silence. Playback operates on a bounded sample window with channel and
loop controls. Leaving the audio task or changing source stops the output.

### Export

The [range form](gpui/src/layout/export_dialog.rs) shows the requested inclusive
record IDs, aligned output range, inserted configurations, damaged records and
byte count. The [export plan](inputs/src/export/plan.rs) uses sparse prefix totals
to bound the work of updating the preview. The builder appends export totals
after diagnostic propagation so a long range and its partial boundary blocks
agree on the count of affected frames. The first video frame is checked even
when the selected range begins with audio or configuration. The [writer](core/src/export.rs)
streams a confirmed plan to a temporary file before replacing the destination.
Preview and output refer to the same immutable snapshot. A failed write leaves
a [retry](gpui/src/stores/engine_store/export.rs) on its originating tab. It
preserves the confirmed data and prompts for a new destination. Each attempt
checks open recordings and the paths of pending file jobs, including hard links.

For MP4, preview and output share the [selected tracks](inputs/src/export/mp4.rs).
An ambiguous range requires explicit selection by zero-based Analyzer track number.
Selecting only video or only audio excludes the other kind. A byte-preserving
FLV cut must include the whole tag, counted once. A cut that drops required
Layer III reservoir data fails during planning. Exporting a PCM window
preserves channel positions in the WAVE channel mask when the layout is known.

## Where to make a change

| Change | Start here | Check |
| --- | --- | --- |
| New container or transport | Supply a [reader](inputs/src/ingest/detect.rs) or a [live driver](live/src/capture/drivers.rs). | Check packet links, source spans and [export support](inputs/src/export.rs). |
| New codec analysis | Register a [video binding](inputs/src/video/mod.rs) or [audio binding](inputs/src/audio.rs) and expose its [syntax](inputs/src/inspect.rs). | Verify the track’s own relationships and views with playback disabled. |
| New preview backend | Register a [decoder](decode/src/lib.rs) with its supported probes. | Test configuration changes, cancellation and unsupported samples. |
| New query or diagnostic | Use `syntax.<path>` for an existing syntax value. For a stored field add a descriptor and evaluator to [the schema](core/src/schema.rs). Add stream-wide rules to [the doctor](inputs/src/doctor.rs). | Compare matches and issue links after each append with a fresh analysis. |
| New interaction or view | Define a [command](app/src/command.rs) and reducer behavior for shared state. [`SemanticAction`](app/src/projection/mod.rs) pairs a label with a `ViewTarget`, such as applying a filter or highlighting bytes. For a new stage kind update [the projection](app/src/projection/stage.rs), `stage_for` and [default registration](gpui/src/presenters/registry.rs). | Exercise the reducer without GPUI, then check panel behavior across tab switches, filter changes and late updates. |
