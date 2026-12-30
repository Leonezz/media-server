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
   MP4 and Matroska preserve ProRes and E-AC-3 as file track descriptions.
   [MP4 file audio](inputs/src/ingest/mp4/file_audio.rs) binds the selected
   E-AC-3, FLAC or ALAC description to a configuration generation and applies
   presentation edits after the codec establishes the native sample range.
   [FLAC](inputs/src/ingest/mp4/flac.rs) checks each complete frame against
   STREAMINFO and the track clock. A gap ends the numbering check. Neither a
   capture boundary nor a presentation edit proves the last block is short.
   [ALAC](inputs/src/ingest/mp4/alac.rs) resolves the decoder cookie and
   channel layout once per description. It validates absolute packet boundaries
   against the unedited track clock. Unsupported elements retain their sample
   bytes and a warning. A malformed packet carries a separate integrity error.
   The [MP4 writer](inputs/src/export/mp4.rs) checks whether it can reproduce
   each selected entry before writing a clip. These local descriptions do not
   extend the server transport registry.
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
   `raw_bytes` its bit spans address. [InspectMessage](core/src/inspect.rs)
   preserves unsupported coding tools separately from invalid syntax when
   a contextual page is grafted. The decoder supplies the classification
   from the error chain. Views can display the summary, while the CLI emits
   a stable cause code without the original diagnostic text.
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
  A length shortfall needs a complete prefix and a bounded payload. Wire
  coverage is independent and uses verified intersections in receive order.
  Decode order uses the two records compared by the rule, even with audio
  or configuration changes interleaved. The FLV reader also records any
  nanosecond modifier and the preceding access units that advance a sample's
  clock inside a tag. A composition offset receives a presentation clock
  only when the reader identified the exact input field for that record.
  Neither check diagnoses network loss.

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
- **AVC and HEVC Annex B.** Each parameter set has its own entry. An AUD immediately before
  a slice shares its picture. An intervening parameter set leaves the AUD independently
  selectable. [Sample export](inputs/src/export.rs) retains the selected picture's prefix
  and the parameter sets needed for decoding. The first resolved picture supplies
  the track's visible dimensions. Trailing zero bytes belong to the packet.
- **VVC and AV2.** The [elementary readers](inputs/src/ingest/elementary.rs)
  keep one untimed record per VVC Annex B NAL or length-prefixed AV2 OBU.
  The assembly index binds each resolved picture to its coded units and the
  parameter records it used. A record can contribute to more than one picture.
  IVF with FourCC `AV02` keeps its own timestamps. A single IVF record can carry
  multiple AV2 temporal units. Output instructions distinguish immediate,
  implicit, hidden and unknown presentation. From a closed-loop key, the
  [AV2 output tracker](../codec/av2/src/assembly/output.rs) can resolve implicit
  output for a single layer with one coded picture per temporal unit and at most
  one refreshed slot per regular frame. A single action can trigger several
  displays. The picture still points to the original coded bytes. A gap or
  unsupported dependency invalidates the pending order, and a cut recording
  does not establish a decoder flush. Neither codec has a preview decoder.
  [MP4 input](inputs/src/ingest/mp4/av2.rs) uses the active AV2 sample description
  and the physical sample boundary, retaining separate offsets for out-of-band
  parameters. An implicit display uses the coded sample's composition time.
  IVF record times are never assigned to individual AV2 displays.
  VVC tracks in MP4 and Matroska keep opaque samples. The
  [MPEG-TS reader](inputs/src/ingest/mpegts/vvc.rs) joins VVC pictures to
  individual PES and transport packet fragments, including across PES boundaries.
  For RTSP, [demuxed video](inputs/src/video/demuxed.rs) keeps each validated
  VVC access unit with its reconstructed NALs. The capture associates RTP
  packets with the whole record. Only in-band parameter bytes can supply
  physical configuration spans in this reconstructed stream. A changed PPS or
  a suffix APS keeps the origins of unchanged sets across consecutive pictures.
  The assembler records adjacency at commit time, so a gap followed by an
  identical SDP configuration cannot revive earlier byte locations.
  AV2 recovery advances past a terminated zero length by its exact encoded
  width. If the record exceeds `Av2ObuStream::MAX_OBUS`, the index retains
  the remaining bytes as one `UninspectedTail`. Packet inspection uses the
  same boundary and reports partial coverage. The `IVF_UNIT_LIMIT` warning
  is independent of any syntax errors in the inspected prefix.
  Raw export copies the requested units without adding configuration records.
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
[Locate](app/src/session_state/locate.rs) resolves record, time, byte and field
destinations. The [command palette and full location form](gpui/src/layout/locate.rs)
share that resolver. The palette accepts a record (`#7`), presentation time
(`54ms`), byte address (`0x10`) or a field in the current tree (`nalu_length`).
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
   frame ID and `DecodeGen`. Inspection can proceed while the picture is pending.
3. `EngineStore` adds the channel to the [`DecodeKey`](runtime/src/decode.rs).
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
6. The adapter checks the tab, target frame, generation and channel before installing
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
luma QP separately from the image. Pixel probes and histograms always sample the
preview. The reference graph shows candidate lists and [measured coverage](#reference-coverage).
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
Keep conflicting declarations visible and flag unsupported transforms as
approximate. Never feed display-mapped RGB into sample or filter analysis.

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

For ER AAC-LD, the channel configuration supplies the order of elements. The
shallow inspection reads the first tag and the optional pair window flag at
their actual bit positions. The decoder shares the checked core configuration
with ingestion and owns the overlap history for 480- or 512-sample windows.
Both low-delay cores select scale factor bands and TNS ceilings at all
13 indexed rates. An explicit rate must match an indexed rate. Validate
any SBR grid independently at the core clock.
Keep the priming packet for synthesis and apply edits when selecting audible
samples. Unsupported resilience tools and long-term prediction are reported
separately from malformed channel syntax.

AAC-ELD uses the same channel ordering but omits the element tag and window
flags. A single channel starts with its gain. A pair starts with shared band
information and the mid/side mask. The asymmetric synthesis window contributes
to three future periods. Retain that history in the decoder and reconstruct it
on seek. Check ELD extensions and error resilience before interpreting a
core-only element.

For LC, LD and core ELD, keep source ranges with the filterbank tails even
during PCM preroll. The core tracks the effective left window, switched
support intervals and contributing channel streams. ELD's third tail ends
at three quarters of the block. In ADTS, several raw blocks may refer to
the same physical input. The codec measures their offsets from the start
of the payload and excludes CRC words. The adapter resolves each interval
against the original record and its fragments. Expose a two-term sum only
when overlap-add is the final stage for that speaker. Independent time-domain
coupling, QMF and spatial synthesis retain their own stage evidence.

For LD-SBR the ordered full-range elements own one header each. Read their
payloads after the core and before the ER tail, including a separate CRC
when signalled. A payload can replace its configuration header. Keep the
updated grid, predictors and complex low-delay filterbank state in the same
decoder transaction. For a seek, first recover any in-band changes to the
ASC frequency tables within the last 512 continuous records. A fresh header
can still depend on earlier envelope deltas. Replay older records in order
for predictors, grid resets and phase. Warm the synthesis banks on the last
32 blocks. At the history limit start with the ASC and the block ordinal
for the initial grid. A prior override outside this window cannot be recovered
until it is signalled again. A frame has 15 or 16 analysis slots at the core
clock and emits 32 or 64 samples per slot. The LFE passes through the banks
without a replication payload. Report source bits per coded element.

For a trimmed MP4 track, shift the audible interval into raw PCM coordinates
by one synthesis slot at the ASC output rate when LD-SBR supplies the QMF
bands. With a standalone LD-MPS analysis and synthesis pair, shift by four
slots. The accepted core configuration supplies this delay. Keep the original
edit for compressed export. An unedited track retains every decoded sample.

The ASC owns the LD-SBR header count, output clock and spatial channel
mapping. Each LD-MPS record is bounded by its own extension length and
aligned relative to its first bit. Decode the stereo tree parameters there
and retain any further spatial-layer octets. Preserve independently known
track properties if one is indeterminate. A mono downmix does not imply
mono output. Reject unsupported spatial rendering before exposing the
downmix as playable audio.

USAC (AOT 42) uses the ASC output clock. Its frame-length code determines
both core and output samples. The USAC reader checks the enclosing rate
and any declared speaker layout before reading decoder elements. Zero in
the outer channel field delegates the mapping to UsacConfig. Preserve the
distinction between coded, rendered and assigned channels. An explicit
mapping can leave elements unassigned (§6.1.4). Preserve those elements
and withhold the program's output count until their use is known. External
MPEG Surround and SAOC require a separate rendering configuration. Their
downmix counts do not determine the rendered count. The AAC raw
block reader and transport plans require an AAC core even when the ASC
can be inspected and its output properties are known.

For local MP4, description inspection returns either a transport configuration
or a checked USAC configuration. The latter is attached to the exact stsd slot
and never becomes an AAC MediaFrame. Timeline edits and durations use the
container clock. The USAC frame reader uses the sample's own description
for ingestion, unit inspection and the sample subtree in mdat. Pre-roll frames
stay within the containing access unit and keep their original bit positions.
Each configured slot retains its position, including absent extensions.
The reader follows SCE, CPE, LFE and extension elements in order. A complete
pre-roll replacement governs the child frames and the remaining slots in
this AU. Histories are matched by element index and channel. For FD channels,
the reader follows the stereo tools, window, noise parameters,
time warp, scalefactors and TNS. Band limits use the configured core length
and SBR ratio. LFE uses its implicit FD syntax and limits nonzero values to
the lowest 24 lines. The arithmetic reader returns
signed quantized coefficients in window order. It needs a reset, a zero-band
window or the preceding window of the same channel. A shared window can
carry distinct band counts. Each stream has its own arithmetic state and
transition flag. FAC gain and AVQ indices follow a completed spectrum.
The second stream begins only at a known first-stream boundary. Pre-roll records can
supply this history on cold entry. An uninterrupted run with the same
configuration uses the actual preceding AU for both syntax and synthesis.
A previous LPD channel or an incompatible transform length rules out an
MDST reference at the use_prev_frame bit. The caller owns track and configuration
continuity. The entire effective layout, including unread slots, core tools,
output rate and speaker assignments, must match before reusing any history.
Compatible frames share that binding. A partial frame can still
supply its known channels. An unresolved pre-roll fragment also breaks
history in both directions.
Standalone MP4 reads start cold and mark missing history before the
unresolved payload. Deep inspection replays up to 512 earlier coded
samples on this track and binding. Ingestion and replay retain one compact
syntax history. Each slot contributes only the modes that were reached,
the last usable arithmetic model per channel and any inherited eSBR
controls, frequency tables, grid overhang and PVC ID. An incomplete AU
can supply a known channel without standing in for a complete predecessor.
The USAC reader owns the entire selected
AU, including its provisional cold verdict. The byte scope stays fixed
when the inner bit reader fails early. Replacing it preserves separate
sample and container errors and the original offsets of neighboring AUs.
A discontinuity or invalid predecessor cuts the history. Missing
state remains explicit when the bounded replay cannot restore it. This
path is independent of PCM eligibility and never runs synthesis.
The LPD reader follows all four divisions, including
transitions, ACELP subframes, TCX spectra and LPC filter parameters.
ACELP uses the integer core rate after SBR rate conversion for adaptive
codebook delays. Each absolute address sets a new relative window.
Both relative addresses in a 192-sample division use the same window.
The raw pitch index remains available at every rate. The reader reports
delay in quarter core samples from 6 through 24 kHz and marks the
derivation unavailable outside that range.
ACELP modes 0–5 expose four fixed-codebook track ranks per subframe.
The 64-bit mode transmits all four section assignments before the ranks.
The reader derives the complete word and signed pulse positions only
after the last rank. Coincident pulses add algebraically in the unscaled
64-sample excitation. The division supplies its mean energy in dB.
Each complete joint gain index identifies a pitch gain and an innovation
correction. When the pitch lag is known, the fixed-codebook pulses also
yield a pre-emphasized, pitch-sharpened vector and its gain before
smoothing. Unknown pitch leaves this last gain unresolved. The ordinary
reader retains only the addresses and does not compute gain or energy.
FAC and LPC share the inverse algebraic vector quantizer. Inspection
keeps the transmitted codebook and Voronoi indices and exposes the
eight signed RE8 coefficients at the end of each complete index. These
derived values consume no bits and precede FAC gain and LPC weighting.
Each complete LPC filter can then expose 16 ordered line spectral
frequencies in the 12.8 kHz reference domain. The reader reconstructs
them on demand in transmission order. Only the terminal absolute LPC4
indices of each complete LPD channel enter syntax history. They supply
LPC0 on a continuous transition. Missing history leaves interpolated
LPC1 unresolved while independently recoverable filters remain available.
Omitted boundaries inside a long TCX block retain a distinct state.
For an ACELP division, both boundaries must be available before
interpolating their cosine roots at the three or four subframe midpoints.
Inspection attaches the monic LP polynomials at the end of LPC1 or LPC3,
using the original division indices even in mixed TCX schedules. An
unresolved boundary prevents only the affected prediction intervals.
The ordinary reader does no interpolation or polynomial expansion.
TCX shares the arithmetic decoder with FD. Within a superframe the next
transform uses the preceding transform's model. An ACELP-only
superframe carries forward the last available model of that channel,
including a model from pre-roll. Random access still starts cold.
The previous coding mode and window sequence can constrain a transition
even when the arithmetic model is missing. An unresolved spectrum stops
the read before the first unknown bit.
After a complete core, eSBR selects its own channel count from the configured
stereo mode. The reader follows the info and header updates, coupling and
harmonic patching fields. Configured defaults require an explicit selection.
A cold read can retain new info while the prior header remains unknown.
A different SBR tool configuration breaks continuity. AAC and USAC share
the envelope grid and differential flag reader. Only USAC accepts eight
fixed envelopes. A coupled pair has one grid and two flag sets. Single-channel
PVC reads noise borders and the variable-length trailing offset. If the
prior PVC mode is unknown and determines the grid syntax, inspection stops
before the grid. A known grid without a prior header stops before inverse
filtering. With a known header, the codec derives the master, high, low and
noise tables for 2:1, 8:3 or 4:1 and reads one inverse filtering mode per
noise band. Coupled channels share one set. A rate change invalidates
previous tables. Both readers use the same Huffman books and channel
ordering for envelope and noise levels. Inspection retains transmitted
indices and signed deltas before prediction, along with inter-TES modes
and harmonic flags. A PVC vector replaces the ordinary envelopes. Its
leading IDs remain unknown when their predecessor is unavailable.
When the stereo configuration requires MPEG Surround, start Mps212Data
at the first bit after the harmonics. CLD and ICC share the LD-MPS
quantizers, Huffman vectors, direct indices, band expansion and STP/GES
syntax. Each reader owns its references and set ordering. LD alignment
and rendering stay in the decoder. USAC resumes at the next bit without
aligning.
With transient steering (TSD), retain the original position codeword and
associate each phase with its selected time slot. The slot combinations
are decoded in reverse order, while phases arrive in increasing time order.
IPD shares the parameter reader. Apply the residual band floor before stride
selection. Its Huffman alphabet uses unsigned single differences and only the
exchange symmetry for pairs. Fine Huffman data separates the low bits from the
vectors. Direct indices already include them.
Low-rate frames have one implicit set. High-rate frames carry up to eight
sets. Keep framing positions separate from the sequence of coded sets.
Only new sets can be paired, even across omitted values. Frequency pairs
use separate vectors. Time pairs share one codebook and, when either set
uses frequency differences, two starting indices. Read the time reference
before the low bits, then smoothing for every set before temporal shaping.

Keep the entropy symbols in coding order. Resolve absolute indices in slot
order and expose them as zero-bit fields under `resolved_set`. The compact
history retains only the last fine-scale rows and their strides for the same
configuration and element. An absent predictor leaves the affected row
unresolved until an absolute set supplies a reference. A phase-off frame
resets IPD to zero. Interpolation uses the two original endpoints in slot
time and wraps phase across zero (ISO/IEC 23003-3:2020 §7.11.2.1).
Replaying this history for inspection does not require spatial synthesis.

Other extension families keep their declared payload spans.
Fill and byte alignment are padding. An aligned AU can still contain opaque
extensions. An extra full octet or malformed field damages only that sample.
The lightweight USAC reader and optional codec-aac decoder share the
configuration gate and the per-AU synthesis checks. Only pre-roll children
needed for a cold start contribute tool restrictions. Missing history is
a decode failure, not evidence of an unsupported tool. The decoder owns
one continuous stream. Arithmetic contexts, noise seeds, tails, pair
prediction, LPD state and QMF state commit together. The compact
syntax history preserves each slot and channel without
retaining a parsed frame, pre-roll children or their spectral pairs. A cold
start uses embedded pre-roll without emitting child audio. An independent
pre-roll in a continuous run is indexed as a seek fallback only after a
separate cold parse succeeds with its own children. After a gap or a
syntax-only run, a successful restart also begins a fresh history for
wire inspection. A seek replays from that restart while it remains in
range, even if a later fallback would also decode. If only the cold
syntax is valid and an unsupported tool prevents synthesis, inspection
inherits the children without adding a playback entry. Ordinary
continuous frames use a single parse.
The shared synthesis plan identifies the contributing children and
the active `applyCrossfade` bit independently. On startup the old signal
is silent. Following FDK AAC 2.0.3, output sample `i` of each channel
uses gain `i / 128` for `0 <= i < 128`, after any eSBR synthesis.
The ramp never enters prediction, overlap or QMF history. The probe
keeps the control bit and the measured prefix before fading in a
separate region per output channel covering samples 0 through 127.
Raw FD overlap-add terms resume at sample 128. Neither the control
bit nor the pre-roll overlap is attributed to the zero-padded tail.
A continuous decoder skips the entire pre-roll for an unchanged
binding, including a repeated config.
A different configuration and fragmented pre-roll still prevent synthesis.
The FD path handles 768 or 1024
samples per core channel without time warping. TNS runs on the
signalled side of M/S or complex stereo upmix. Each pair keeps its own
last reconstructed L/R window and final group's prediction coefficients.
Only short windows within a frame unconditionally reuse the preceding
window for the imaginary downmix. Unsupported tools fail the whole AU.
For each ACELP division the decoder uses the shared pitch, gain,
codebook and LP models. The 6–24 kHz limit applies to the integer core
rate. Each SCE or side of an LPD pair keeps its own unenhanced
excitation, gain threshold, last line spectrum, synthesis memory and bass
post-filter delay. The signal entering LP synthesis uses the enhanced
excitation. Even with bass enhancement disabled, core output is delayed by
half a frame. The transform retains half of its outgoing wing per channel.
The next FD frame expands it with the ordinary right window. An ACELP
successor instead applies a falling sine ramp, even if there is no FAC.
Eight short transforms already include their internal overlaps. Only the
last right wing remains unwindowed. A signalled FAC corrects the incoming
overlap before LP and bass history are seeded. Analysis distinguishes
that overlap from predictor continuation and records its physical input.
A cold initial long overlap can include a FAC residual. A short FAC or a
signalled preceding LPD needs a predecessor.

On the return from speech to FD the current transform selects the transition length.
The decoder joins the pending half-frame of speech, the zero-input response
of the terminal LP filter and the current sine-windowed transform. FAC,
when present, uses the last interpolated subframe filter. The bass filter
drains across this join. An FD correction needs an ACELP predecessor even
on an entropy-independent frame. The analyzer records the speech source
and the actual filtered core PCM for this frame. Ordinary overlap-add
measurements resume on the next FD frame.

Pure TCX uses the same 6–24 kHz core and LP history. One full block, two
half blocks, four quarter blocks or a half block before or after two
quarter blocks span 768 or 1024 samples. Each channel can choose its own
partition. The decoder fills spectral holes, applies adaptive low-frequency
de-emphasis, scales the gain and shapes the spectrum using both weighted
LP responses. It folds the inverse transform into a delayed half-frame.
The last unwindowed flank stays with the terminal LP state. It can feed
another TCX block or an FD frame without FAC. Entering from FD uses the
physical tail and the sine transition, including after eight short windows.
All 26 LPD schedules share one per-channel half-frame delay. At an
ACELP/TCX boundary the transform supplies the gain and low-frequency
weighting for the FAC vectors. When speech ends, its zero-input response
and the weighted correction extend into the transform. When speech
begins, the decoder closes the preceding transform flank and applies the
correction before deriving the adaptive-codebook residual. Only samples
whose overlap is complete enter the predictor. Pitch extension and bass
filter memory can therefore cross a block, packet or pre-roll boundary.
The final block selects the next transition, including a return to FD.
A leading LPD correction between two speech blocks has no adjacent
transform gain and is rejected. A regular channel pair can carry FD
on either side and LPD on the other. Each side keeps its own overlap,
noise and prediction state. Only two FD channels share stereo tools
and a previous downmix. Returning to joint prediction retains the left
FD slope even if the right channel came from LPD. Both channels commit
together after successful synthesis.
For mismatched FD slopes (ISO/IEC 23003-7:2022 §4.3.4.2.2), the
synthesis window uses the shorter overlap and its shape on both halves.
Complex stereo prediction still uses the coded sequence and the
previous FD frame's coded shape. The probe retains the signalled
sequence and reports the effective window, left shape and exact
support of the previous frame.
Conventional eSBR uses a 1024-sample core with 32 analysis bands at 2:1
or a 768-sample core with 24 analysis bands at 8:3. Both produce 32 QMF
slots and 2048 samples per output channel. At 4:1 a 1024-sample core feeds
16 analysis bands for 64 QMF slots and 4096 output samples. Each grid unit
covers four slots and the analysis history retains twelve overlap rows
plus two predictor rows. The frequency tables include the conventional
patch plan derived at the original output rate. Ingestion and playback
check the same result, including any required pre-roll. A quad-rate grid
requiring more than six patches remains inspectable. Mark its sample
unsupported for preview and count decoding as unavailable. An impossible
patch layout is a separate decode failure.
The probe uses the renderer's
nominal slot count to place envelope edges on the output clock, including
when the final envelope extends into the next block.
The USAC reader owns the header selection, frequency tables, grid and
differential symbols. The decoder reuses the AAC level
predictor, patch construction, high-band adjustment and QMF banks. Coupled
channels share timing and inverse filtering while retaining separate
predictors. Embedded pre-roll primes the entire signal path. Publish the
new history only after all elements have rendered successfully.
With an SBR output clock, every LFE advances its own QMF bank using only
the low bands. An LFE carries no SBR data (ISO/IEC 23003-3:2020 §6.2.6).
Keep core inputs separate from output positions. SBR packets and predictor
history use the first output index of each analysis input, even when the
packet list omits preceding LFEs. The probe follows the configured clock
even for LFE-only layouts and attributes those outputs to their core ranges.

For a USAC 2-1-2 pair, use the mono eSBR rows before QMF synthesis. Split
the three lowest bands with the same 13-tap hybrid analysis used by PS.
Read the six following low-band slots from the existing analysis delay.
Maintain independent decorrelation, mixing and hybrid state per pair,
then fold the 71 bins into two separate QMF synthesis banks. Use the
28-band energy grid for all seven parameter resolutions. Share all-pass
sections and matrix interpolation with LD-MPS while keeping the profile's
own delays, normalization and startup rules. A variable grid ending
early repeats its last controls through the remaining slots, advancing
matrix smoothing without inventing a transmitted set. A single-core pair
consumes one coded channel. A two-core pair with zero residual bands still commits
both core histories. Mark the unused residual as unmapped. Both outputs
share the downmix, SBR and spatial controls, including the immediate
spatial predecessor. Reject nonzero residual bands, pseudo-L/R, stereo
SBR in a spatial pair, phase coding and temporal shaping at binding.

Check harmonic transposition and PVC mode on the actual frame, including any
required pre-roll children. For conventional patches, the effective SBR
info controls pre-processing even when the frequency header is inherited.
Fit each channel's low-band power over the active grid up to the first
master border. When that border exceeds the analysis width, retain the
missing bands as neutral points in the fit and leave their samples zero.
Apply the resulting gain to the transposed signal only.
Apply inter-TES independently to each channel and envelope after gain
and noise adjustment and before adding tones. The probe distinguishes
explicit zero from an absent mode. Enabling HBE in the configuration
delays low-band delivery by one core frame even for conventional patches.
Each affected channel analyzes the current overlapped core once and holds
the QMF rows with their predictor prefix and source range. Commit those
rows only when every channel succeeds. Startup without pre-roll feeds
silence to the low bands. Current SBR envelopes,
tones and noise still drive the high bands.
Prime the critically sampled QMF banks even on conventional frames.
The vocoder looks ahead 32 rows. At 2:1 and 8:3 this is the current
analysis block. At 4:1 the input spans the second half of the held
block and the first half of the current one. Keep only the additional
populated analysis bands needed to replay the preceding 64 rows (24
extra rows at 2:1 and 8:3, 18 at 4:1). On a harmonic border change,
reconstruct the overlap with the preceding frame's pitch on the new grid.
Generate the second through fourth orders, adding signalled pitch products
at the configured resolution. At 4:1 fill any fifth and sixth intervals
by repeating the fourth-order bands with matching QMF parity, then fit
inverse filtering in the destination noise bands. The probe includes the
current core in addition to the low-band source and SBR data. Coupled
channels share the patch choice but keep separate filter histories.
For a single-channel element, PVC modes 1 and 2 predict each slot's
QMF energies from the channel's low-band
history. Resolve vector reuse in the syntax reader. Update the power
history only in the analysis path, resetting it when the crossover changes
or conventional envelopes intervene. The probe reports the effective ID,
smoothing length and per-bin targets on the output clock. Preserve any
adjusted leading overlap from conventional SBR. In PVC, transposition
follows `t_E` and can extend one to three slots beyond the nominal frame.
Gain adjustment follows `t_EPVC` and stops at the nominal end. Successive
PVC frames use the new predictions on those retained rows with the previous
frequency grid, final noise floor and sinusoid timing. The probe maps both
inputs, including a predecessor embedded in the same physical sample.
Index smoothed gains and noise relative to the high-band start, so a
crossover change within a prediction frame retains the same smoothing
coordinates. The first ordinary grid after PVC must resume at the
preceding trailing border. Until that point neither frame supplies
high-band targets. Synthesize only the retained low bands and show
this interval separately from the new grid in the probe.
PVC updates noise but leaves
the last transmitted envelope levels intact. A channel that can switch
models retains those levels by high-resolution band index until ordinary
envelopes replace them or the decoder resets. Reject harmonic grids
outside the supported partition (four times the crossover, or six at
4:1) before publishing PCM.
USAC has its own MP4 audio provider and never enters the GA AAC raw-block
reader. The index marks complete, independent synthesis pre-roll points. Ingestion
requires increasing presentation timestamps at the same microsecond
resolution as replay. Only a continuous synthesis run from a binding start or
a complete pre-roll can skip an embedded pre-roll. Resetting arithmetic
alone cannot restore overlap or excitation. A syntax-only predecessor
can inform syntax checks even when playback must start cold. The playback cursor owns
the decoder. It replays up to 512 predecessors in coded order within the
same source and sample description. When a reset is necessary, the cursor
prefers a preceding pre-roll point over the target's own pre-roll so the
target uses real overlap. Random access can still start a new noise
sequence. Pre-roll children never emit extra samples. Verification, playback
and float WAV export keep the original element order. WAVE uses a zero
channel mask when the layout cannot be represented in speaker-bit order.
Only a selected analysis captures intermediate signals. ACELP shows
the original and enhanced excitation, de-emphasized synthesis and
delayed core PCM. TCX shows each shaped spectrum and gain, the synthesis
signal and delayed core PCM. Mixed frames keep each excitation interval
at its original core sample index and each transform in its own frequency
domain. Both use the current and preceding elements for signal and state,
with no FD overlap-add decomposition. FD shows quantized
lines, reconstructed spectrum, inverse transform and windowed samples.
The overlap owner stays
with each channel's tail, even across a PCM-only request. Its element
range refers to the preceding physical sample during continuous playback
or to the last embedded child on cold entry. Short tails end at the
synthesis ramp. The AAC and USAC providers project the same WindowSpan
contract through the sample index for direct overlap-add output. After
QMF synthesis, the providers share a projection from QMF slots to output
sample intervals. Keep core measurements separate from final PCM. Map
the latter to the current SBR data and the low bands selected by the
filterbank. For delayed rows, use the preceding sample or the final embedded
child. Startup silence has no coded core owner. A pair of transform terms
cannot describe a selected output sample after QMF synthesis.
An unsupported active codec constrains whole-track playback. Individual
records use the provider and configuration of their own slot. A recognized
unsupported coding tool blocks that packet. Missing or damaged media stays
eligible for verification so doctor can report the failed attempt.

AAC SSR (AOT 3) requires 1024 samples per core frame. With a matching
configuration the raw reader exposes gain changes for up to three upper
PQF bands. Each channel has its own controls even in a shared window.
Positions increase strictly within each region in steps of eight subband
samples. The flat region of a transition has only 14 positions. Short
windows retain separate gain lists regardless of scale factor grouping.
Use the SSR TNS limits. In MPEG-2 ADTS reject SSR coupling channels and
dedicated mono or stereo mixdowns. Codebook 13 is reserved in MPEG-2.

Synthesize four independent subband transforms, reversing odd bands within
each window. Apply the previous and current gain fragments before combining
short windows. Convolve each block with the 96-tap synthesis filters.
Linearity lets full-rate overlap-add carry the last 92 samples into a second
future block. Keep each intermittent independent coupling channel's tail
and gain fragment with its instance tag. A seek replays the ordered run.
After loss a long left ramp needs two complete preroll blocks, a short
one needs one. Report the subband transforms, full-rate contribution and
prior overlap. Exact per-sample bit provenance remains partial.

AAC LTP (AOT 4) raw blocks share the window and section reader. Preserve
the distinction between an absent window predictor and a disabled channel.
A shared window signals each channel's presence and optional LTP payload in
turn before the stereo mask. Read at most 40 long-window flags. Reject
dependent coupling in program declarations and actual elements. Under ADTS,
only MPEG-4 can signal LTP. MPEG-2 reserves profile 3.

Run LTP after the stereo tools. Each output or independent coupling source
uses its own completed time samples and previous windowed IMDCT tail.
Use the current pair of windows for the forward MDCT. Run TNS analysis on
the estimate before applying the mask, omit noise bands, then synthesize
the combined spectrum. Store history before the independent coupling mix.
Retain the full 11-bit lag range even for 960-sample blocks. On loss,
rebuild a valid right half before retaining new complete samples. Ordered
preroll may advance incomplete history but cannot expose those samples.
The raw inspector needs no prediction history. Report single-sample
provenance as partial for both predictive cores.

AAC Main raw blocks use the same individual channel stream parser as LC.
A long window can signal a reset group and a rate-limited prediction mask.
A common window signals both once for the pair. Short windows have neither.
These controls can be inspected without spectral history. The decoder owns
a two-stage predictor for each retained spectral line, keyed by output
channel or coupling tag. It commits registers and overlap together after
a complete block, or after the last block and CRC of an ADTS record.

Replay Main in coded order. A stream start has initialized registers. Loss
and the replay limit leave unknown registers until a reset group, a short
window or a PNS band restores them. Preroll can advance partially known
state. A requested block must have every estimate it uses and a valid prior
overlap. The probe shows the transmitted mask and reconstructed spectrum.
Keep sample provenance partial because a mask does not identify the earlier
blocks that trained each line.

The raw AAC syntax reader keeps SBR predictors without allocating synthesis
filters. On a seek, restore them in coded order inside the same configuration
and continuity run. The raw reader and the synthesis decoder share the
history search. A PS refresh can require earlier deltas. Multiple SBR
elements can replace their headers on different records.

For an LD-MPS 2-1-2 frame using the current track configuration, preserve
the original sample coordinates through the ancillary header, timing,
CLD and ICC modes, transmitted indices and deltas, smoothing, temporal
shaping and optional downmix gain. Relative spatial alignment ends before
any following AAC fill. The final AAC byte alignment is separate. Keep
fragments and replacement headers opaque. If the complete OTT vectors
leave less than one smoothing mode and only zero padding, retain the
vectors and report the incomplete tail at its start, even if no bit
remains. Never infer a smoothing value from AAC alignment. RawInspector
also resolves CLD, ICC and optional downmix-gain indices to fine-scale
parameter bands. Only the final set of an accepted raw block can update
the next block. Inspection is read-only. A missing smoothing suffix keeps
both OTT vectors. A fragment, replacement header, missing payload or
discontinuity clears the predictors. Replay can recover held and differential
values even without SBR. An LD Time/Frequency pair predicts its first
vector backwards even when the independence flag suppresses the second
direction bit. An independent initial Keep has no predictor. Resolve
dependencies before reporting a later syntax error in a damaged block.
Report missing references explicitly at a run boundary. Reconstructed
indices occupy no input bits.

For stereo playback accept a single complete 2-1-2 payload with fine
quantization, fixed downmix gain, no temporal shaping and a slot grid
matching the output clock. Feed the replicated complex subbands directly
to the stereo renderer when LD-SBR is active. Otherwise analyze the ELD
downmix with the spatial QMF bank. Apply decorrelation, band energy control,
matrix smoothing and slot interpolation before the two synthesis banks.
Commit the core overlap, SBR history, spatial predictors and filters together
after both outputs are finite. Replay all available continuous records within
the 512-record search for spatial streams, including the filter state.
A missing frame, a second frame, a fragment or a replacement configuration
cannot produce standalone downmix PCM.

When the final smoothing mode alone is absent, playback can use the complete
vectors without smoothing that set. For a single independent set with this
short tail, an initial CLD Keep without a predictor can use equal levels in
the renderer. Do not store the fallback as predictor history or present it
as bitstream data. Report these decisions in the audio probe. Strict decode
verification rejects the incomplete mode at its original bit. Both output
waveforms cite the downmix, any replication data and the spatial extension.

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

[FLAC](decode/src/flac.rs) decodes each MP4 sample in isolation using its
bound STREAMINFO and proven frame boundary. The codec returns interleaved
signed integers. Only a selected analysis frame keeps [integer PCM](playback/src/audio/pcm.rs)
and the physical subframes routed to each output. The native index counts
samples per channel before presentation edits. The context applies those
edits once when placing normalized samples on the playback timeline.
The MP4 index distinguishes an empty presentation edit from a packet
whose PCM extent is unavailable. Only the latter can reserve a gap from
its sample clock, limited by the edit. The estimate for an unknown duration
cannot exceed the preceding block length. Neither case supplies samples.
Queries use the measured integers directly, including when two values round
to the same float. The microsecond preview clock requires at least two ticks
per sample. Higher rates share the existing aggregate window budget.
The unit inspector can reopen omitted residuals from that same description,
even when a bad frame checksum prevents playback. Byte queries keep the
first row touching the byte and its successors. Indexed paths reopen the
enclosing partition and keep the selectors for each level. The schema
and block-relative row index apply independently to every coded channel.
All reads share the request budget.

[ALAC](decode/src/alac.rs) reconstructs each bound packet in coded channel
order. [Element evidence](decode/src/alac/evidence.rs) routes the predictor
and residual stream to the outputs selected by the codec's channel matrix.
Each output keeps its own original low bits. Interleaved planes need only a
width and stride to locate a selected code. Runs of zero errors share one
physical length field. Inspection and decoding use the same packet grammar.

For a selected lossless frame, the decoder attaches the codec's sample
runs to the matching output or shared region. [AudioRegionPage](playback/src/audio.rs)
resolves only the visible rows for a measured integer sample. Each
[sample code](playback/src/audio/codes.rs) projects its logical bits through
the parent region's original fragments. The CLI, TUI and desktop can jump
to a residual, low bits, predictor warm-up, literal, constant or shared zero declaration
without replaying folded syntax tables. These are inputs to reconstruction.
Prediction and stereo mixing still require the enclosing subframes or elements.
Playback, waveform generation and verification skip the code index.

[E-AC-3](inputs/src/audio/eac3.rs) keeps an access unit's physical syncframes
together. Count blocks in the primary independent service once. The
[programme view](../codec/ac3/src/eac3/program.rs) scopes dependent IDs to
their independent service. Inspection reports the speaker layout after
channel replacement for each multiplexed programme. Extra substreams do
not extend the clock. The MP4 reader checks the signalled configuration and
flags partial six-block samples. The raw reader can change block count without
resetting decoder overlap.

Deep packet inspection expands all programmes and their dependent
syncframes on the same byte cursor. [Eac3BlockScan](../codec/ac3/src/decode/enhanced.rs)
uses the decoder's frame plan and audio block syntax without synthesizing PCM.
An unsupported tool leaves its diagnostic on the signalling bit. The scan
keeps the unparsed part of that syncframe distinct from verified fill,
checks the trailer and CRC, and can continue into the next syncframe.
Cancellation is checked between syncframes.

The [audio cursor](playback/src/providers.rs) owns the programme selection
and drops its decoder on a change. A fresh cursor for a window or a duration
probe carries the same selection and no history. A fixed decoder rejects
programme requests. The [E-AC-3 adapter](decode/src/ac3/enhanced.rs) defaults
to independent substream 0 and can select another independent programme or
include its dependent speakers. Each output channel links to its syncframe
and coded block, including any shared coupling. These ranges describe the
block, not an individual sample's complete transform history. An absent
programme in a validated preroll packet starts a new history. Its absence
at the selected record fails an explicit request. Other missing packets
stay visible as gaps, which prevent continuous export.

The [input analyser](inputs/src/audio/eac3.rs) projects programme IDs,
independent channel counts and dependent counts from the selected packet.
[Audio focus](app/src/types.rs) stores a track-scoped choice in navigation
history. Selecting a different programme on the same frame advances the
decode generation. The [runtime](runtime/src/decode.rs) passes the choice
to the worker cursor. A programme change also invalidates context playback,
channel readings and filmstrip measurements, even for identical layouts.
The desktop menu and terminal cycle share the same ordered choices.
Terminal replay requests preserve the programme and dependent mode.

A field that needs decoder history expands in place. The worker restores
prerequisites on a private cursor and returns a page for the requested unit.
[Mounting a page](core/src/inspect/unit.rs) checks its identity and backing.
Transformed bytes such as Layer III main data open in their own coordinate
space. Physical source links still lead to the contributing records.

The [audio probe](playback/src/audio.rs) associates a half-open sample interval
with named measurements, numeric series and an ordered list of physical bit
ranges. Keep disjoint fragments distinct. Layer III granules can refer to
main data in several earlier frames. A reused Layer III scalefactor points
back to its original bits in granule zero. Coupled AAC SBR shares one grid
while harmonic flags and reconstructed envelopes follow their own channels.
AC-3 blocks carry channel and coupling measurements within a syncframe. Each codec defines its own evidence and maps
it to PCM output indices in `AudioChannels`. Overlapping intervals alone do
not establish a speaker assignment. Opus uses the decoder's output mapping
for both routing missing frames and attributing evidence. The CLI, TUI and
desktop use `AudioAnalysis::region_page` to filter before pagination. Cursors
count matching rows and indices address the original regions. A sample in a
gap has no evidence rows. Frame origins remain available separately.
Unknown routing and exhausted capture budgets make every page of the same
selection partial. `AudioSynthesis` describes the transform and history that
can contribute to an exact PCM value when bit tracing stops at coded regions.

For Layer III, PCM-only playback and analysis retain the preceding two
granules' coded ranges separately from the byte reservoir. Analysis runs
the same hybrid and polyphase kernels with empty history and with silent
input on a copy of the live state. Only the normal decode advances the
stream. The first 15 slots (480 samples) of each granule can still use two
earlier granules. The last three slots can use only the immediate predecessor.
Each interval links to channel side information, reused scalefactors and
the physical main-data fragments, including both inputs to joint stereo.
The two filter passes can group floating-point additions differently. At
cancellation and rounding boundaries, compare their sum to PCM with a
relative allowance of 64 double-precision epsilons on the sum of the term
magnitudes, then round once to single precision. Keep both measured values
unchanged. Reused scalefactor bits already covered by an earlier granule
appear once while both granules contribute.

For AC-3 and E-AC-3, each substream carries the previous block's coded range
with its window tails. Both reset and commit together, including during PCM-only
preroll. Analysis captures the weighted terms at overlap-add, before clipping.
The adapter maps each term to the final output speaker and translates its
packet-relative range into physical fragments using the track's continuity
rules. Only the first temporal block can refer to a preceding record.
`AudioAnalysis::region_page` returns the two terms independently of the row
cursor only when they have a unique source window and reproduce the measured
PCM exactly. This identifies contributing blocks. Attribution to individual
coefficients remains partial.

A decoded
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

For Opus, the desktop can opt into [gap concealment](runtime/src/context/playout.rs)
for one measured window. The default preview and WAV use silence in gaps.
Only a requested listening pass opens a separate codec instance and replays
the bounded packet list. Timed empty frames may use recent decoded sound.
Clock holes, malformed packets and short payloads do not authorize synthesis.
Each affected signal keeps its source frame, coded offset, output mapping
and synthesized prefix. Only the device mixer can substitute these rows.
Measurements, plots, evidence, verified intervals and exports still use the
original spans. The plot owns cancellation and discards late completions.

The separate codec API `PlayoutDecoder::decode_after_loss` requires both a
confirmed packet duration and its immediate successor. It can recover a
complete SILK redundant layer and identifies its carrier and each protected
interval. The analyzer has no such transport loss signal. It never infers one
from a timestamp jump or an empty frame and does not call this paired API.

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
