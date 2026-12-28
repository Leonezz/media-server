use crossterm::event::KeyCode::*;
use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::{AnalysisView, AudioScope, WorkspaceEngine};
use analyzer_core::{AnalysisSession, FrameId, FrameKind};
use analyzer_inputs::{Inputs, demo};
use analyzer_playback::{AudioDecoder, ChannelLayout, DecodedAudioChunk};

use super::*;

fn engine(
    session: AnalysisSession,
    frame_id: FrameId,
    analysis: AudioAnalysis,
) -> (WorkspaceEngine, AnalyzedAudio) {
    let (engine, _) = WorkspaceEngine::new(vec![("audio".into(), None, session)]);
    let mut engine = engine.with_playback(analyzer_decode::playback());
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Audio,
        anchor: EntityAnchor::Frame(frame_id),
    });
    engine.reduce(AppCommand::SetAudioScope(AudioScope::Frame));
    let tab = engine.active_tab();
    let key = DecodeKey {
        session_id: tab.id,
        decode_gen: tab.decode_gen,
        frame_id,
        mode: DecodeMode::Audio(tab.decode_program),
        action: tab.decode_action,
    };
    (
        engine,
        AnalyzedAudio {
            key,
            analysis: Ok(analysis),
        },
    )
}

fn aac() -> (WorkspaceEngine, AnalyzedAudio) {
    let session = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
    let frame = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .unwrap()
        .id;
    let decoded = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, frame)
        .unwrap();
    engine(session, frame, decoded.analysis())
}

fn screen(
    ui: &mut Audio,
    tab: &SessionState,
    audio: Option<&AnalyzedAudio>,
    detail: bool,
    w: u16,
    h: u16,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            if detail {
                ui.render_detail(frame, area, tab, audio, true);
            } else {
                ui.render_main(frame, area, tab, audio, true);
            }
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(w as usize)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn right_channel_only_offers_its_own_or_shared_regions() {
    let (mut engine, result) = aac();
    let mut ui = Audio::default();
    let command = ui
        .locate(engine.active_tab(), Some(&result), 512, Some(1))
        .unwrap();
    engine.reduce(command);
    let Ok(view) = ui.view(engine.active_tab(), Some(&result)) else {
        panic!("AAC")
    };
    let evidence = Evidence::new(&view);
    assert!(evidence.partial);
    let page = view.audio.region_page(Some(1), Some(512), 0, MAX_REGIONS);
    let probe = view.audio.probe.as_ref().unwrap();
    assert_eq!(evidence.regions.len(), page.indices.len());
    assert!(
        evidence
            .regions
            .iter()
            .any(|(r, _)| r.channels == analyzer_playback::AudioChannels::Output(1))
    );
    for ((region, _), index) in evidence.regions.iter().zip(page.indices) {
        assert!(std::ptr::eq(*region, &probe.regions[index]));
        assert_ne!(region.channels, analyzer_playback::AudioChannels::Output(0));
    }
}

#[test]
fn alac_frame_and_low_bits_reveal_the_original_packet_and_selected_input() {
    let bytes = include_bytes!("../../../decode/tests/alac-stereo-24.m4a").as_slice();
    let session = Inputs::from_bytes("alac.m4a", bytes.into(), None).unwrap();
    let frame = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .unwrap();
    let id = frame.id;
    let start = frame.payload_range.start as u64 * 8;
    let end = frame.payload_range.end as u64 * 8;
    let decoded = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, id)
        .unwrap();
    let (mut engine, result) = engine(session, id, decoded.analysis());
    let mut ui = Audio::default();
    let detail = screen(&mut ui, engine.active_tab(), Some(&result), true, 100, 48);
    assert!(detail.contains("Frame 1/1 · Enter"), "{detail}");
    let jump = ui
        .key(Enter, engine.active_tab(), Some(&result), true)
        .unwrap();
    let AppCommand::RevealAudioSource(origin) = jump else {
        panic!("expected frame source")
    };
    assert_eq!(origin.frame_id, id);
    assert_eq!(origin.bits.start, start);
    assert!((end - 7..=end).contains(&origin.bits.end));
    let select = ui
        .locate(engine.active_tab(), Some(&result), 4095, Some(0))
        .unwrap();
    engine.reduce(select);
    let summary = screen(&mut ui, engine.active_tab(), Some(&result), false, 100, 20);
    assert!(
        summary.contains("PCM[4095] 6143047 · 24 bit · native #4095"),
        "{summary}"
    );
    // Header, direct low bits, low plane, direct residual.
    for (steps, bits) in [(1, 71_143..71_151), (2, 83_787..83_793)] {
        for _ in 0..steps {
            assert!(
                ui.key(Right, engine.active_tab(), Some(&result), true)
                    .is_none()
            );
        }
        let reveal = ui
            .key(Enter, engine.active_tab(), Some(&result), true)
            .unwrap();
        assert_eq!(
            reveal,
            AppCommand::RevealAudioSource(AudioOrigin { frame_id: id, bits })
        );
    }
}

#[test]
fn flac_pins_the_integer_at_the_original_stream_index_after_a_seek() {
    let bytes = include_bytes!("../../../decode/tests/flac-stereo-24.mp4").as_slice();
    let session = Inputs::from_bytes("flac.mp4", bytes.into(), None).unwrap();
    let id = session
        .frames
        .iter()
        .rfind(|f| f.kind == FrameKind::Audio)
        .unwrap()
        .id;
    let decoded = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, id)
        .unwrap();
    let (mut engine, result) = engine(session, id, decoded.analysis());
    let mut ui = Audio::default();
    for (channel, value) in [(0, 7_000_450), (1, -7_050_449)] {
        let command = ui
            .locate(engine.active_tab(), Some(&result), 22, Some(channel))
            .unwrap();
        engine.reduce(command);
        let text = screen(&mut ui, engine.active_tab(), Some(&result), false, 90, 16);
        assert!(
            text.contains(&format!("PCM[22] {value} · 24 bit · native #150")),
            "{text}"
        );
        let detail = screen(&mut ui, engine.active_tab(), Some(&result), true, 100, 64);
        assert!(detail.contains("Verbatim sample · 22..23"), "{detail}");
        let jump = ui
            .key(Enter, engine.active_tab(), Some(&result), true)
            .unwrap();
        assert_eq!(
            jump,
            AppCommand::RevealAudioSource(AudioOrigin {
                frame_id: id,
                bits: 11_432..11_456,
            })
        );
    }
    for _ in 0..2 {
        assert!(
            ui.key(Right, engine.active_tab(), Some(&result), true)
                .is_none()
        );
    }
    let side = ui
        .key(Enter, engine.active_tab(), Some(&result), true)
        .unwrap();
    assert_eq!(
        side,
        AppCommand::RevealAudioSource(AudioOrigin {
            frame_id: id,
            bits: 12_014..12_039,
        })
    );
    engine.reduce(side);
    assert_eq!(engine.active_tab().analysis_view, AnalysisView::Bitstream);
    engine.reduce(AppCommand::NavigateBack);
    assert_eq!(engine.active_tab().audio_focus.sample, Some(22));
}

#[test]
fn flac_reveals_a_folded_sample_at_its_exact_bit_after_loading_the_unit() {
    let bytes = include_bytes!("../../../decode/tests/flac-rows.mp4").as_slice();
    let session = Inputs::from_bytes("rows.mp4", bytes.into(), None).unwrap();
    let id = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .unwrap()
        .id;
    let decoded = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, id)
        .unwrap();
    let (mut engine, result) = engine(session, id, decoded.analysis());
    let mut ui = Audio::default();
    let select = ui
        .locate(engine.active_tab(), Some(&result), 16_383, Some(0))
        .unwrap();
    engine.reduce(select);
    let jump = ui
        .key(Enter, engine.active_tab(), Some(&result), true)
        .unwrap();
    assert_eq!(
        jump,
        AppCommand::RevealAudioSource(AudioOrigin {
            frame_id: id,
            bits: 29_323..29_324,
        })
    );
    engine.reduce(jump);
    let job = engine.active_tab().unit_job().unwrap();
    let page = job.run().unwrap();
    assert!(engine.active_tab_mut().finish_unit(page));
    let tab = engine.active_tab();
    let tree = &tab.inspect_view.as_ref().unwrap().tree;
    let field = tree
        .find_by_path("subframes[0].samples.residual.partitions[127].sample[16383].values")
        .unwrap();
    assert_eq!(tab.selection.selected_node_id, Some(field.id));
    assert_eq!(tab.selection.selected_bit(), Some(field.span.start));
    assert_eq!(field.span.start.bit, 3);
}

#[test]
fn real_aac_uses_independent_channel_sample_and_fft_axes() {
    let (mut engine, result) = aac();
    let mut ui = Audio::default();
    let analysis = result.analysis.as_ref().unwrap();
    assert_eq!(analysis.channels.len(), 2);
    let command = ui
        .locate(engine.active_tab(), Some(&result), 912, Some(1))
        .unwrap();
    engine.reduce(command);
    assert_eq!(engine.active_tab().audio_focus.channel, 1);
    let tab = engine.active_tab();
    let text = screen(&mut ui, tab, Some(&result), false, 62, 16);
    assert!(
        text.contains("Waveform") && text.contains("ch 1 · FR"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "PCM[912] {}",
            pcm_level(analysis.sample(1, 912).unwrap())
        )),
        "{text}"
    );
    assert_eq!(
        ui.locate(tab, Some(&result), 0, Some(2)),
        Err("Channel index out of range")
    );
    assert_eq!(
        ui.locate(tab, Some(&result), analysis.samples_per_channel, Some(0)),
        Err("Sample index out of range")
    );
    assert_eq!(tab.audio_focus.channel, 1);
    engine.reduce(ui.key(Up, tab, Some(&result), false).unwrap());
    assert_eq!(engine.active_tab().audio_focus.channel, 0);
    let plot = ui
        .key(Char('w'), engine.active_tab(), Some(&result), false)
        .unwrap();
    engine.reduce(plot);
    let bin = ui
        .key(End, engine.active_tab(), Some(&result), false)
        .unwrap();
    engine.reduce(bin);
    let tab = engine.active_tab();
    let bins = analysis.channels[0].spectrum.magnitudes.len();
    assert_eq!(tab.audio_focus.bin, Some(bins - 1));
    assert_eq!(tab.audio_focus.sample, Some(912));
    let text = screen(&mut ui, tab, Some(&result), false, 64, 14);
    assert!(
        text.contains("Spectrum") && text.contains(&format!("Bin {}", bins - 1)),
        "{text}"
    );
    assert!(text.contains("24000.00 Hz"), "{text}");
    for (w, h) in [(1, 1), (5, 3), (20, 5), (32, 9)] {
        for detail in [true, false] {
            screen(&mut ui, tab, Some(&result), detail, w, h);
        }
    }
}

#[test]
fn gaps_retain_frame_origins_without_a_fake_zero_or_sample_regions() {
    assert_eq!(pcm_level(0.), "+0.0000000");
    assert_eq!(pcm_level(-1e-9), "-1.00000e-9");
    assert_eq!(pcm_level(-1e-60_f64), "-1.00000e-60");
    let (mut engine, mut result) = aac();
    let mut ui = Audio::default();
    let pcm = DecodedAudioChunk {
        sample_rate: 48_000,
        layout: ChannelLayout::mono(),
        probe: result.analysis.as_ref().unwrap().probe.clone(),
        gaps: vec![1..3, 4..6],
        samples: vec![0., 0., 0., 0.75, 0., 0.],
    };
    result.analysis = Ok(pcm.analysis());
    engine.reduce(AppCommand::SetAudioSample(Some(0)));
    let text = screen(&mut ui, engine.active_tab(), Some(&result), false, 42, 12);
    assert!(
        text.contains("PCM[0] +0.0000000") && text.contains('×'),
        "{text}"
    );
    engine.reduce(AppCommand::SetAudioSample(Some(1)));
    let tab = engine.active_tab();
    let detail = screen(&mut ui, tab, Some(&result), true, 40, 24);
    assert!(detail.contains("PCM[1] — gap"), "{detail}");
    assert!(detail.contains("No continuous run for FFT"), "{detail}");
    let Ok(view) = ui.view(tab, Some(&result)) else {
        panic!("AAC")
    };
    let evidence = Evidence::new(&view);
    assert!(evidence.partial && evidence.regions.is_empty());
    assert!(view.audio.probe.as_ref().unwrap().synthesis.is_some());
    assert!(evidence.synthesis.is_none());
    assert!(!evidence.origins.is_empty());
    assert!(evidence.origins.iter().all(|item| item.kind == "Frame"));
    assert_eq!(
        ui.key(Enter, tab, Some(&result), false),
        Some(AppCommand::RevealAudioSource(
            evidence.origins[0].origin.clone()
        ))
    );
}

#[test]
fn an_old_decode_or_missing_frame_cannot_supply_visible_pcm() {
    let (engine, mut result) = aac();
    let mut ui = Audio::default();
    let tab = engine.active_tab();
    result.key.decode_gen = result.key.decode_gen.next();
    for data in [None, Some(&result)] {
        let text = screen(&mut ui, tab, data, false, 50, 6);
        assert!(
            text.contains("Waiting for audio decode") && !text.contains("PCM["),
            "{text}"
        );
        assert!(ui.locate(tab, data, 0, None).is_err());
        assert_eq!(ui.key(Enter, tab, data, false), None);
    }
    result.key.decode_gen = tab.decode_gen;
    result.analysis = Err(DecodeError::FrameNotFound(result.key.frame_id.0));
    let text = screen(&mut ui, tab, Some(&result), true, 36, 6);
    assert!(text.contains("Audio record not found"), "{text}");
}

#[test]
fn long_pcm_is_windowed_and_a_page_can_follow_the_pinned_sample() {
    let (mut engine, mut result) = aac();
    let mut ui = Audio::default();
    let count = MAX_WINDOW * 3;
    result.analysis = Ok(DecodedAudioChunk {
        sample_rate: 48_000,
        layout: ChannelLayout::mono(),
        probe: None,
        gaps: vec![],
        samples: vec![0.; count],
    }
    .analysis());
    engine.reduce(AppCommand::SetAudioSample(Some(0)));
    let tab = engine.active_tab();
    let initial = screen(&mut ui, tab, Some(&result), false, 54, 9);
    assert!(
        initial.contains(&format!("0..{MAX_WINDOW} / {count}")),
        "{initial}"
    );
    assert_eq!(ui.key(Char('+'), tab, Some(&result), false), None);
    assert_eq!(
        ui.key(PageDown, tab, Some(&result), false),
        Some(AppCommand::SetAudioSample(Some(MAX_WINDOW / 2)))
    );
    engine.reduce(AppCommand::SetAudioSample(Some(count - 1)));
    let last = screen(&mut ui, engine.active_tab(), Some(&result), false, 54, 9);
    assert!(last.contains(&format!("..{count} / {count}")), "{last}");
}

#[test]
fn aac_eld_history_navigation_drops_only_the_expired_tail() {
    let bytes = include_bytes!("../../../decode/tests/aac-eld-480.mp4").as_slice();
    let session = Inputs::from_bytes("aac-eld-480.mp4", bytes.into(), None).unwrap();
    let frame = FrameId(4);
    let analysis = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, frame)
        .unwrap()
        .analysis();
    let (mut engine, result) = engine(session, frame, analysis);
    let mut ui = Audio::default();
    for (sample, records) in [(359, &[3, 2, 1][..]), (360, &[3, 2][..])] {
        engine.reduce(AppCommand::SetAudioSample(Some(sample)));
        let tab = engine.active_tab();
        let Ok(view) = ui.view(tab, Some(&result)) else {
            panic!("AAC-ELD frame analysis");
        };
        let mut ids = Evidence::new(&view)
            .origins
            .iter()
            .filter(|part| part.kind == "Synthesis history")
            .map(|part| part.origin.frame_id.0)
            .collect::<Vec<_>>();
        ids.dedup();
        assert_eq!(ids, records);
    }
}

#[test]
fn time_scaling_distinguishes_delayed_pcm_from_an_overlap_tail() {
    let bytes = include_bytes!("../../../decode/tests/transient.eac3").repeat(3);
    let session = Inputs::from_bytes("transient.eac3", bytes.into(), None).unwrap();
    let frame = FrameId(2);
    let analysis = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, frame)
        .unwrap()
        .analysis();
    let (mut engine, result) = engine(session, frame, analysis);
    engine.reduce(AppCommand::SetAudioSample(Some(428)));
    let tab = engine.active_tab();
    let mut ui = Audio::default();
    let detail = screen(&mut ui, tab, Some(&result), true, 100, 64);
    assert!(detail.contains("Original PCM +0.0000000"), "{detail}");
    assert!(detail.contains("Delayed PCM -0.0044984"), "{detail}");
    assert!(!detail.contains("Previous block"));
    let Ok(view) = ui.view(tab, Some(&result)) else {
        panic!("E-AC-3")
    };
    let evidence = Evidence::new(&view);
    assert_eq!(evidence.origins[0].kind, "Original PCM");
    assert_eq!(evidence.origins[1].kind, "Delayed PCM");
    for original in &evidence.origins[..3] {
        assert!(
            !evidence
                .origins
                .iter()
                .any(|other| other.kind == "Region" && other.origin == original.origin)
        );
    }
    assert_eq!(evidence.origins[2].origin.bits, 931..1184);
    assert_eq!(evidence.origins[2].origin.frame_id, FrameId(1));
}

#[test]
fn overlap_terms_open_different_records_and_return_to_the_pinned_sample() {
    let bytes = include_bytes!("../../../decode/tests/programs.eac3").as_slice();
    let session = Inputs::from_bytes("programs.eac3", bytes.into(), None).unwrap();
    let frame = FrameId(1);
    let analysis = analyzer_decode::playback()
        .audio()
        .decode_audio(&session, frame)
        .unwrap()
        .analysis();
    let window = analysis
        .region_page(Some(0), Some(16), 0, 1)
        .window
        .unwrap();
    let previous = window.previous.unwrap();
    let (mut engine, result) = engine(session, frame, analysis);
    engine.reduce(AppCommand::SetAudioSample(Some(16)));
    let tab = engine.active_tab();
    let mut ui = Audio::default();
    let detail = screen(&mut ui, tab, Some(&result), true, 100, 64);
    assert!(
        detail.contains(&format!(
            "Current block {}",
            pcm_level(window.current.value)
        )),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("Synthesis history {}", pcm_level(previous.value))),
        "{detail}"
    );
    assert_eq!(
        ui.key(Enter, tab, Some(&result), true),
        Some(AppCommand::RevealAudioSource(
            window.current.sources[0].clone()
        ))
    );
    assert_eq!(ui.key(Right, tab, Some(&result), true), None);
    let jump = ui.key(Enter, tab, Some(&result), true).unwrap();
    assert_eq!(
        jump,
        AppCommand::RevealAudioSource(previous.sources[0].clone())
    );
    engine.reduce(jump);
    assert_eq!(
        engine.active_tab().selection.selected_frame,
        Some(FrameId(0))
    );
    assert_eq!(engine.active_tab().analysis_view, AnalysisView::Bitstream);
    engine.reduce(AppCommand::NavigateBack);
    assert_eq!(engine.active_tab().selection.selected_frame, Some(frame));
    assert_eq!(engine.active_tab().audio_focus.sample, Some(16));
}

#[test]
fn mp3_reservoir_sources_reveal_the_actual_earlier_record_and_back_restores_the_sample() {
    let bytes = include_bytes!("../../../decode/tests/audio.mp4").as_slice();
    let session = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
    let track = session
        .tracks
        .iter()
        .find(|t| t.source_track_id == Some(1))
        .unwrap()
        .id;
    let mut worker = analyzer_decode::playback().audio();
    let (frame_id, analysis) = session
        .track_frames(track)
        .iter()
        .copied()
        .filter(|&id| session.frame(id).unwrap().kind == FrameKind::Audio)
        .find_map(|id| {
            let pcm = worker.decode_audio(&session, id).unwrap();
            let probe = pcm.probe.as_ref().unwrap();
            (probe.sources.len() > 1 && probe.sources.iter().any(|s| s.frame_id < id))
                .then(|| (id, pcm.analysis()))
        })
        .unwrap();
    let (mut engine, result) = engine(session, frame_id, analysis);
    engine.reduce(AppCommand::SetAudioSample(Some(503)));
    let tab = engine.active_tab();
    let mut ui = Audio::default();
    let Ok(view) = ui.view(tab, Some(&result)) else {
        panic!("decoded MP3")
    };
    let evidence = Evidence::new(&view);
    let window = evidence.window.as_ref().unwrap();
    assert_eq!(window.first_sample, 480);
    assert!(!evidence.origins.iter().any(|part| part.kind == "Region"));
    assert_eq!(window.current.sources[0].frame_id, frame_id);
    let history = &window.previous.as_ref().unwrap().sources;
    assert!(history[0].frame_id < frame_id);
    assert!(
        evidence
            .origins
            .iter()
            .filter(|part| part.kind == "Synthesis history")
            .map(|part| &part.origin)
            .eq(history.iter())
    );
    let (index, part) = evidence
        .origins
        .iter()
        .enumerate()
        .find(|(_, part)| part.kind == "Frame" && part.origin.frame_id < frame_id)
        .unwrap();
    let target = part.origin.clone();
    for _ in 0..index {
        assert_eq!(ui.key(Right, tab, Some(&result), true), None);
    }
    let detail = screen(&mut ui, tab, Some(&result), true, 44, 18);
    assert!(
        detail.contains(&format!("Bits {}..{}", target.bits.start, target.bits.end)),
        "{detail}"
    );
    let jump = ui.key(Enter, tab, Some(&result), true).unwrap();
    assert_eq!(jump, AppCommand::RevealAudioSource(target.clone()));
    engine.reduce(jump);
    let tab = engine.active_tab();
    assert_eq!(tab.analysis_view, AnalysisView::Bitstream);
    assert_eq!(tab.selection.selected_frame, Some(target.frame_id));
    let byte = (target.bits.start / 8) as usize;
    let expected = tab
        .inspect_view
        .as_ref()
        .unwrap()
        .backing
        .local_byte(byte)
        .unwrap();
    assert_eq!(tab.selection.selected_byte_offset, Some(expected));
    engine.reduce(AppCommand::NavigateBack);
    assert_eq!(engine.active_tab().audio_focus.sample, Some(503));
    assert_eq!(engine.active_tab().selection.selected_frame, Some(frame_id));
}
